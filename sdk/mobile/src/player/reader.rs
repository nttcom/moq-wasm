//! Subscription reader tasks: one task per track (catalog, video, audio)
//! owns its `Subscription` and forwards events to the actor.

use std::{sync::Arc, time::Duration};

use moq_wasm::{
    DataStreamResetCode, FilterType, GroupOrder, GroupStartOptions, ReceivedObject,
    RequestErrorCode, Session, SubscribeOptions, Subscription, SubscriptionEvent,
    e2ee::{E2eeError, NamespaceKeys, TrackDecryption},
};
use tokio::sync::{mpsc, watch};

pub(crate) const DELIVERY_TIMEOUT: Duration = Duration::from_millis(2_000);
pub(crate) const RESUBSCRIBE_DELAY: Duration = Duration::from_secs(1);
const CATALOG_PRIORITY: u8 = 0;
const AUDIO_PRIORITY: u8 = 32;
const VIDEO_PRIORITY: u8 = 128;
/// The largest object ID of a joined group before asking for a new group.
const FETCHED_GROUP_OBJECTS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Catalog,
    Video,
    Audio,
}

pub(crate) enum ReaderMessage {
    Started {
        kind: Kind,
        seq: u64,
        subscription: Arc<Subscription>,
    },
    Object {
        kind: Kind,
        seq: u64,
        object: ReceivedObject,
    },
    GroupEnded {
        kind: Kind,
        seq: u64,
        group_id: u64,
        reset: bool,
    },
    Ended {
        kind: Kind,
        seq: u64,
        reason: Option<String>,
    },
    EndBeforeFailed {
        seq: u64,
    },
    /// No key decrypts a video object, so it is lost.
    UndecryptableVideo {
        seq: u64,
    },
    /// No key decrypts the newest catalog object; it is tried again when the
    /// ring gets one.
    CatalogUndecryptable,
}

/// A track a reader subscribes to, and the keys that decrypt it.
pub(crate) struct ReaderTrack {
    pub(crate) namespace: Vec<String>,
    pub(crate) name: String,
    pub(crate) keys: Option<NamespaceKeys>,
    pub(crate) key_added: Option<watch::Receiver<()>>,
}

impl ReaderTrack {
    /// `None` leaves the objects as they are.
    fn decryption(&self, session: &Session) -> Result<Option<TrackDecryption>, E2eeError> {
        TrackDecryption::for_track(
            self.keys.as_ref(),
            session.version(),
            self.namespace.as_slice().into(),
            self.name.as_str().into(),
        )
    }
}

/// Reads one track for the player, subscribing again 1 s after it ends or the
/// subscribe fails while the actor still wants it, so a publisher that leaves
/// and comes back is followed again.
pub(crate) async fn run_reader(
    session: Arc<Session>,
    track: ReaderTrack,
    kind: Kind,
    seq: u64,
    sender: mpsc::UnboundedSender<ReaderMessage>,
) {
    let decryption = match track.decryption(&session) {
        Ok(decryption) => decryption,
        Err(error) => return send_ended(&sender, kind, seq, Some(error.to_string())),
    };
    let mut key_added = track.key_added.clone();
    loop {
        match subscribe(&session, &track, kind).await {
            Ok(subscription) => {
                let subscription = Arc::new(subscription);
                let started = ReaderMessage::Started {
                    kind,
                    seq,
                    subscription: subscription.clone(),
                };
                if sender.send(started).is_err() {
                    return;
                }
                // The newest catalog object no key decrypted.
                let mut held: Option<ReceivedObject> = None;
                loop {
                    let event = {
                        // Kept across key changes: dropping it may lose an object.
                        let next = subscription.next_event();
                        tokio::pin!(next);
                        loop {
                            tokio::select! {
                                event = &mut next => break event,
                                () = next_key(&mut key_added), if held.is_some() => {
                                    let Some(object) = held.clone().and_then(|object| {
                                        TrackDecryption::decrypt(decryption.as_ref(), object)
                                    }) else {
                                        continue;
                                    };
                                    held = None;
                                    let message = ReaderMessage::Object { kind, seq, object };
                                    if sender.send(message).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    };
                    let message = match event {
                        Ok(Some(SubscriptionEvent::Object(object))) => {
                            let location = (object.group_id, object.object_id);
                            if held
                                .as_ref()
                                .is_some_and(|held| location < (held.group_id, held.object_id))
                            {
                                continue;
                            }
                            match TrackDecryption::decrypt(decryption.as_ref(), object.clone()) {
                                Some(object) => {
                                    held = None;
                                    ReaderMessage::Object { kind, seq, object }
                                }
                                // An older catalog stays in force until a key
                                // comes; a media object is lost.
                                None if kind == Kind::Catalog => {
                                    held = Some(object);
                                    ReaderMessage::CatalogUndecryptable
                                }
                                None if kind == Kind::Video => {
                                    ReaderMessage::UndecryptableVideo { seq }
                                }
                                None => continue,
                            }
                        }
                        Ok(Some(SubscriptionEvent::Reset { group_id, code })) => {
                            if code == DataStreamResetCode::Cancelled {
                                continue;
                            }
                            ReaderMessage::GroupEnded {
                                kind,
                                seq,
                                group_id,
                                reset: true,
                            }
                        }
                        Ok(Some(SubscriptionEvent::EndOfGroup { group_id, .. })) => {
                            ReaderMessage::GroupEnded {
                                kind,
                                seq,
                                group_id,
                                reset: false,
                            }
                        }
                        Ok(None) => {
                            send_ended(&sender, kind, seq, None);
                            break;
                        }
                        Err(error) => {
                            tracing::debug!(
                                error = %format!("{error:#}"),
                                "player subscription read ended"
                            );
                            let reason = (kind != Kind::Catalog).then(|| format!("{error:#}"));
                            send_ended(&sender, kind, seq, reason);
                            break;
                        }
                    };
                    if sender.send(message).is_err() {
                        return;
                    }
                }
            }
            Err(reason) => send_ended(&sender, kind, seq, reason),
        }
        if wait_to_retry(&sender).await.is_none() {
            return;
        }
    }
}

/// The catalog comes with a joining `FETCH` from the current group, video from
/// the current group start, audio from the largest object. An error is the
/// reason to show, `None` when it only says that the track is not there yet.
async fn subscribe(
    session: &Session,
    track: &ReaderTrack,
    kind: Kind,
) -> Result<Subscription, Option<String>> {
    match kind {
        Kind::Catalog => {
            let options = GroupStartOptions {
                priority: CATALOG_PRIORITY,
                ..GroupStartOptions::default()
            };
            session
                .subscribe_current_group(&track.namespace, &track.name, options)
                .await
                .map_err(|error| match error.code() {
                    RequestErrorCode::TrackDoesNotExist
                    | RequestErrorCode::Timeout
                    | RequestErrorCode::Uninterested => None,
                    _ => Some(format!("SUBSCRIBE failed: {error}")),
                })
        }
        Kind::Video => {
            let options = GroupStartOptions {
                priority: VIDEO_PRIORITY,
                delivery_timeout: Some(DELIVERY_TIMEOUT),
                rendezvous_timeout: None,
                group_order: GroupOrder::Ascending,
            };
            session
                .subscribe_group_start(
                    &track.namespace,
                    &track.name,
                    FETCHED_GROUP_OBJECTS,
                    options,
                )
                .await
                .map_err(|error| Some(error.to_string()))
        }
        Kind::Audio => {
            let options = SubscribeOptions {
                filter: FilterType::LargestObject,
                forward: true,
                priority: AUDIO_PRIORITY,
                delivery_timeout: Some(DELIVERY_TIMEOUT),
                rendezvous_timeout: None,
                group_order: GroupOrder::Ascending,
            };
            session
                .subscribe(&track.namespace, &track.name, options)
                .await
                .map_err(|error| Some(error.to_string()))
        }
    }
}

/// Resolves when a key is added; never without a ring or once it is dropped.
async fn next_key(added: &mut Option<watch::Receiver<()>>) {
    if let Some(added) = added
        && added.changed().await.is_ok()
    {
        return;
    }
    std::future::pending().await
}

fn send_ended(
    sender: &mpsc::UnboundedSender<ReaderMessage>,
    kind: Kind,
    seq: u64,
    reason: Option<String>,
) {
    let _ = sender.send(ReaderMessage::Ended { kind, seq, reason });
}

/// Waits 1 s before subscribing again; `None` when the actor is gone.
async fn wait_to_retry(sender: &mpsc::UnboundedSender<ReaderMessage>) -> Option<()> {
    tokio::select! {
        _ = tokio::time::sleep(RESUBSCRIBE_DELAY) => Some(()),
        _ = sender.closed() => None,
    }
}

#[cfg(test)]
mod tests {
    use moq_wasm::test_support::LocalRelay;

    use super::*;
    use crate::tests::{e2ee::publish_encrypted, support};

    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_object_no_key_decrypts_is_reported() {
        // Arrange
        let relay = LocalRelay::spawn("reader-undecryptable").await;
        let room = support::namespace(&["anon", "secret"]);
        let _publisher = publish_encrypted(&relay, &room).await;
        let session = Arc::new(relay.connect().await);
        let track = ReaderTrack {
            namespace: room,
            name: "video".to_string(),
            keys: Some(NamespaceKeys::receive_only()),
            key_added: None,
        };
        let (sender, mut messages) = mpsc::unbounded_channel();

        // Act
        let _reading = tokio::spawn(run_reader(session, track, Kind::Video, 7, sender));

        // Assert
        support::within(async {
            loop {
                match messages.recv().await.expect("reader stopped") {
                    ReaderMessage::UndecryptableVideo { seq: 7 } => return,
                    ReaderMessage::Object { .. } => panic!("an object was decrypted"),
                    _ => {}
                }
            }
        })
        .await;
    }
}
