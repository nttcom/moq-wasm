//! The recordings `recorder bot` makes: `recorder serve` creates each one, and
//! ends it and starts its follow-up jobs when the bot finishes it.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use auth_token::{
    Access, AuthorizeError, SignedToken, VtsClient, key_digest, key_matches, random_hex,
};
use hyper::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedRwLockWriteGuard, RwLock, oneshot};
use tracing::Instrument;

use crate::{
    api_auth::{self, Viewer},
    follow_ups::FollowUps,
    recording_api::{CreateRecording, CreatedRecording, FinishReport},
    recordings::recording_id,
    room_state::{RecordingFormat, RecordingOptions, RoomRecord, RoomState},
    search_index::{SearchIndex, index_if_configured},
    state_sync_task::now_ms,
    store::{RecordingKey, RecordingStore},
};

/// The longest run of a recorder bot (2 h) and an hour to upload and finish.
const RECORDING_KEY_LIFETIME: Duration = Duration::from_secs(3 * 60 * 60);

/// The bot type whose token may create recordings.
const BOT_TYPE: &str = "recorder";

/// What `recorder serve` keeps of a bot's recording to accept its finish, in
/// `state/<id>.key.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct BotAccess {
    /// Only the digest of the recording key is stored.
    pub(crate) key_sha256: String,
    pub(crate) expires_at_ms: u64,
}

#[derive(Debug)]
pub(crate) enum BotRejection {
    Token(AuthorizeError),
    /// An unknown recording, or a wrong or expired recording key.
    Key,
    Invalid(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for BotRejection {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

pub(crate) struct BotRecordings {
    store: RecordingStore,
    vts: Option<VtsClient>,
    follow_ups: FollowUps,
    search: Option<Arc<SearchIndex>>,
    /// Held while a recording is ended, so that only one finish ends it.
    ending: tokio::sync::Mutex<()>,
    /// Read by each finish until it has started its jobs.
    running: Arc<RwLock<()>>,
    /// Recordings being indexed for search.
    indexing: Mutex<HashSet<RecordingKey>>,
}

impl BotRecordings {
    pub(crate) fn new(
        store: RecordingStore,
        vts: Option<VtsClient>,
        follow_ups: FollowUps,
        search: Option<Arc<SearchIndex>>,
    ) -> Self {
        Self {
            store,
            vts,
            follow_ups,
            search,
            ending: tokio::sync::Mutex::default(),
            running: Arc::default(),
            indexing: Mutex::default(),
        }
    }

    /// Creates a `starting` recording of the room the bot's token publishes its
    /// presence in; without a VTS, of the room the request names.
    pub(crate) async fn create(
        &self,
        headers: &HeaderMap,
        request: Option<CreateRecording>,
    ) -> Result<CreatedRecording, BotRejection> {
        let viewer = api_auth::viewer(headers, self.vts.as_ref())
            .await
            .map_err(BotRejection::Token)?;
        let request = request.ok_or_else(invalid_body)?;
        let namespace_prefix = match viewer {
            Viewer::Anyone => request
                .namespace_prefix
                .ok_or_else(|| invalid("namespace_prefix is required"))?,
            Viewer::Token(token) => {
                bot_room(&token).ok_or(BotRejection::Token(AuthorizeError::Forbidden))?
            }
        };
        let options =
            RecordingOptions::from_json(&request.options).map_err(BotRejection::Invalid)?;
        if options.composite && options.format != RecordingFormat::Mp4 {
            return Err(invalid("composite requires mp4 format"));
        }
        let id = recording_id();
        let key = RecordingKey::in_room(&namespace_prefix, &id)
            .ok_or_else(|| invalid("namespace_prefix names no app"))?;
        let record = RoomRecord {
            id: id.clone(),
            namespace_prefix,
            layout: options.layout,
            format: options.format,
            composite: options.composite,
            transcribe: options.transcribe,
            transcribe_language: options.transcribe_language,
            state: RoomState::Starting,
            members: Vec::new(),
            updated_at_ms: now_ms(),
        };
        let recording_key = random_hex::<32>()?;
        let access = BotAccess {
            key_sha256: key_digest(&recording_key),
            expires_at_ms: record.updated_at_ms + RECORDING_KEY_LIFETIME.as_millis() as u64,
        };
        self.store.write_state(&record).await?;
        self.store.write_bot_access(&key, &access).await?;
        self.store.add_to_room(&record).await?;
        Ok(CreatedRecording {
            recording_id: id,
            recording_key,
        })
    }

    /// Writes the recording's end and starts its follow-up jobs, then indexes
    /// it for search after answering. Only the call that ends the recording
    /// does so: a repeat finds it ended and succeeds. Runs on its own task, so
    /// a caller that disconnects cannot leave the jobs unstarted.
    pub(crate) async fn finish(
        self: &Arc<Self>,
        key: Option<RecordingKey>,
        recording_key: Option<&str>,
        report: Option<FinishReport>,
    ) -> Result<(), BotRejection> {
        // Checked before anything is locked or spawned for the caller.
        let key = key.ok_or(BotRejection::Key)?;
        self.store
            .read_bot_access(&key)
            .await?
            .filter(|access| accepts(access, recording_key, now_ms()))
            .ok_or(BotRejection::Key)?;
        let report = report.ok_or_else(invalid_body)?;
        let running = Arc::clone(&self.running).read_owned().await;
        let (answer, answered) = oneshot::channel();
        let this = Arc::clone(self);
        let request = tracing::Span::current();
        tokio::spawn(async move {
            let ended = async {
                Ok::<_, BotRejection>(match this.end(&key, report).await? {
                    Some(record) => this.follow_ups.launch(&key, &record).await,
                    None => false,
                })
            }
            .instrument(request)
            .await;
            let index = matches!(ended, Ok(true)) && this.search.is_some();
            if index {
                this.indexing().insert(key.clone());
            }
            // A caller that has gone needs no answer.
            let _ = answer.send(ended.map(drop));
            drop(running);
            if index {
                index_if_configured(&this.store, &key, this.search.as_deref()).await;
                this.indexing().remove(&key);
            }
        });
        answered
            .await
            .map_err(|error| BotRejection::Internal(error.into()))?
    }

    /// Waits for the finishes under way to start their jobs, and holds later
    /// ones off for as long as the guard lives. Logs the indexing a shutdown
    /// now cuts off, which `recorder index` can repeat.
    pub(crate) async fn drain(&self) -> OwnedRwLockWriteGuard<()> {
        let drained = Arc::clone(&self.running).write_owned().await;
        for key in self.indexing().iter() {
            tracing::warn!(
                recording_id = key.id(),
                "search indexing cut off by the shutdown"
            );
        }
        drained
    }

    fn indexing(&self) -> MutexGuard<'_, HashSet<RecordingKey>> {
        self.indexing
            .lock()
            .expect("no holder of indexing panics while holding it")
    }

    /// The record with its final state, or `None` when there is nothing left to
    /// start: the recording had ended already, or was cancelled and deleted.
    async fn end(
        &self,
        key: &RecordingKey,
        report: FinishReport,
    ) -> Result<Option<RoomRecord>, BotRejection> {
        let _ending = self.ending.lock().await;
        let mut record = self.store.read_state(key).await?.ok_or(BotRejection::Key)?;
        if !record.state.is_active() {
            return Ok(None);
        }
        record.state = match report {
            FinishReport::Finished => RoomState::Finished,
            FinishReport::Failed { error } => RoomState::Failed(error),
            FinishReport::Cancelled => {
                self.store.remove_recording(&record).await?;
                return Ok(None);
            }
        };
        record.updated_at_ms = now_ms();
        self.store.write_state(&record).await?;
        Ok(Some(record))
    }
}

fn invalid(message: &str) -> BotRejection {
    BotRejection::Invalid(message.to_string())
}

fn invalid_body() -> BotRejection {
    invalid("invalid request body")
}

/// The room of a recorder bot's token: it subscribes to a room of its app and
/// publishes exactly its presence there, which is what `bot-dispatcher` signs.
fn bot_room(token: &SignedToken) -> Option<String> {
    let room = token.permitted_prefix(Access::Subscribe)?;
    let presence = format!("{room}/bots/{BOT_TYPE}");
    (room != token.app_id && token.permitted_prefix(Access::Publish) == Some(presence))
        .then_some(room)
}

fn accepts(access: &BotAccess, recording_key: Option<&str>, now_ms: u64) -> bool {
    recording_key.is_some_and(|key| key_matches(&access.key_sha256, key))
        && now_ms < access.expires_at_ms
}

#[cfg(test)]
mod tests;
