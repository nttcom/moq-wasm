use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use app_registry::{App, RegistryStore};
use auth_token::{Claims, sign_token, unix_now};
use rsipstack::{
    dialog::dialog::{DialogState, DialogStateReceiver},
    sip::StatusCode,
};
use serde::Deserialize;
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::{
    sync::CancellationToken,
    task::{TaskTracker, task_tracker::TaskTrackerToken},
};

use crate::{
    call::{self, AnsweringInvite, CallContext, CallPlan, Direction, RINGING_TIMEOUT, reject},
    call_auth::AuthorizedCall,
    media::rtp_leg::RtpLeg,
    sip_trunk::InboundInvite,
    webhook::{CallWebhook, Decision, IncomingCall},
};

const ANONYMOUS_CALLER: &str = "anonymous";
const RELAY_TOKEN_MARGIN: Duration = Duration::from_secs(5 * 60);

pub(crate) struct Calls {
    context: Arc<CallContext>,
    registry: Option<Arc<RegistryStore>>,
    webhook: CallWebhook,
    slots: CallSlots,
}

struct CallSlots {
    max_calls_per_app: usize,
    shutdown: CancellationToken,
    tasks: TaskTracker,
    app_by_call: Arc<Mutex<HashMap<String, String>>>,
}

impl CallSlots {
    fn new(max_calls_per_app: usize) -> Self {
        Self {
            max_calls_per_app,
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            app_by_call: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// `None` when the app is at its limit or the gateway is shutting down.
    fn reserve(&self, app_id: &str) -> Option<CallSlot> {
        let tracked = self.tasks.token();
        if self.shutdown.is_cancelled() {
            return None;
        }
        let mut app_by_call = self.app_by_call.lock().expect("calls lock");
        let in_progress = app_by_call.values().filter(|id| *id == app_id).count();
        if in_progress >= self.max_calls_per_app {
            return None;
        }
        let call_id = random_hex();
        let hang_up = self.shutdown.child_token();
        app_by_call.insert(call_id.clone(), app_id.to_string());
        Some(CallSlot {
            call_id,
            hang_up,
            app_by_call: self.app_by_call.clone(),
            _tracked: tracked,
        })
    }

    async fn shut_down(&self) {
        self.shutdown.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

pub(crate) struct CallSlot {
    pub(crate) call_id: String,
    pub(crate) hang_up: CancellationToken,
    app_by_call: Arc<Mutex<HashMap<String, String>>>,
    /// Shutdown waits for a reserved call that is not spawned yet.
    _tracked: TaskTrackerToken,
}

impl Drop for CallSlot {
    fn drop(&mut self) {
        self.app_by_call
            .lock()
            .expect("calls lock")
            .remove(&self.call_id);
    }
}

#[derive(Deserialize)]
pub(crate) struct CallRequest {
    pub(crate) namespace_prefix: String,
    pub(crate) peer: String,
    pub(crate) to: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PlacedCall {
    pub(crate) call_id: String,
    pub(crate) namespace: String,
}

#[derive(Debug)]
pub(crate) enum PlaceError {
    InvalidPeer,
    Busy,
    Failed(anyhow::Error),
}

impl Calls {
    pub(crate) fn new(
        context: CallContext,
        max_calls_per_app: usize,
        registry: Option<Arc<RegistryStore>>,
    ) -> Self {
        Self {
            context: Arc::new(context),
            registry,
            webhook: CallWebhook::default(),
            slots: CallSlots::new(max_calls_per_app),
        }
    }

    pub(crate) fn place(
        &self,
        authorized: AuthorizedCall,
        request: CallRequest,
    ) -> Result<PlacedCall, PlaceError> {
        let reservation = self
            .slots
            .reserve(&authorized.app_id)
            .ok_or(PlaceError::Busy)?;
        let direction = Direction::Outbound {
            from: authorized
                .from
                .unwrap_or_else(|| ANONYMOUS_CALLER.to_string()),
            to: request.to,
        };
        let plan = self.plan(
            reservation,
            authorized.app_id,
            authorized.secret.as_deref(),
            &request.namespace_prefix,
            &request.peer,
            direction,
        )?;
        let placed = PlacedCall {
            call_id: plan.slot.call_id.clone(),
            namespace: plan.namespace.join("/"),
        };
        let context = self.context.clone();
        self.slots.tasks.spawn(call::run(context, plan));
        Ok(placed)
    }

    async fn answer(&self, mut invite: InboundInvite) {
        let Some(registry) = &self.registry else {
            return reject(&invite.dialog, StatusCode::NotFound);
        };
        let Ok(apps) = registry.load().await else {
            return reject(&invite.dialog, StatusCode::ServiceUnavailable);
        };
        let Some((app, webhook_url)) = apps.iter().find_map(|app| {
            let phone = app.phone.as_ref()?;
            phone
                .numbers
                .contains(&invite.to)
                .then_some((app, phone.call_webhook.clone()?))
        }) else {
            tracing::info!(
                sip_call_id = invite.dialog.id().call_id,
                "INVITE to an unknown number"
            );
            return reject(&invite.dialog, StatusCode::NotFound);
        };
        let Some(reservation) = self.slots.reserve(&app.app_id) else {
            return reject(&invite.dialog, StatusCode::BusyHere);
        };
        let (leg, answer, negotiated) =
            match RtpLeg::answer_offer(&invite.offer, self.context.media_address).await {
                Ok(answered) => answered,
                Err(error) => {
                    tracing::warn!(%error, call_id = reservation.call_id, "SDP offer refused");
                    return reject(&invite.dialog, StatusCode::NotAcceptableHere);
                }
            };
        if let Err(error) = invite.dialog.ringing(None, None) {
            tracing::warn!(%error, call_id = reservation.call_id, "180 not sent");
        }
        tracing::info!(
            call_id = reservation.call_id,
            app_id = app.app_id,
            sip_status = 180,
            "INVITE provisional response sent"
        );
        let call = IncomingCall {
            call_id: reservation.call_id.clone(),
            from: invite.from.clone(),
            to: invite.to.clone(),
        };
        let decision = webhook_decision(
            &self.webhook,
            &webhook_url,
            app,
            &call,
            &mut invite.states,
            &reservation.hang_up,
        )
        .await;
        let (namespace_prefix, peer) = match decision {
            Ok(room) => room,
            Err(status) => {
                leg.close();
                if let Some(status) = status {
                    reject(&invite.dialog, status);
                }
                return;
            }
        };
        let dialog = invite.dialog.clone();
        let direction = Direction::Inbound(AnsweringInvite {
            invite,
            leg,
            answer,
            negotiated,
        });
        let call_id = reservation.call_id.clone();
        let plan = match self.plan(
            reservation,
            app.app_id.clone(),
            Some(&app.secret),
            &namespace_prefix,
            &peer,
            direction,
        ) {
            Ok(plan) => plan,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    call_id,
                    app_id = app.app_id,
                    track_namespace_prefix = namespace_prefix,
                    track_namespace = peer,
                    "call webhook named no room of the app"
                );
                return reject(&dialog, StatusCode::ServerInternalError);
            }
        };
        tracing::info!(
            call_id = plan.slot.call_id,
            app_id = plan.app_id,
            direction = "inbound",
            "call answered"
        );
        call::run(self.context.clone(), plan).await;
    }

    pub(crate) async fn hang_up_all(&self) {
        self.slots.shut_down().await;
    }

    fn plan(
        &self,
        slot: CallSlot,
        app_id: String,
        secret: Option<&str>,
        namespace_prefix: &str,
        peer: &str,
        direction: Direction,
    ) -> Result<CallPlan, PlaceError> {
        let peer_elements = peer_of_room(namespace_prefix, peer)?;
        let namespace = format!("{namespace_prefix}/phone/{}", slot.call_id);
        let relay_token = secret
            .map(|secret| {
                relay_token(
                    &app_id,
                    secret,
                    &namespace,
                    peer,
                    unix_now(),
                    self.context.max_duration + RELAY_TOKEN_MARGIN,
                )
            })
            .transpose()
            .map_err(PlaceError::Failed)?;
        Ok(CallPlan {
            slot,
            app_id,
            direction,
            namespace: split(&namespace),
            peer: peer_elements,
            relay_token,
        })
    }
}

pub(crate) struct InboundTask {
    join_handle: JoinHandle<()>,
}

impl InboundTask {
    pub(crate) fn run(
        calls: Arc<Calls>,
        mut invites: mpsc::UnboundedReceiver<InboundInvite>,
    ) -> Self {
        let join_handle = tokio::spawn(async move {
            while let Some(invite) = invites.recv().await {
                if calls.slots.shutdown.is_cancelled() {
                    reject(&invite.dialog, StatusCode::BusyHere);
                    continue;
                }
                let answering = calls.clone();
                calls
                    .slots
                    .tasks
                    .spawn(async move { answering.answer(invite).await });
            }
        });
        Self { join_handle }
    }
}

impl Drop for InboundTask {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

async fn webhook_decision(
    webhook: &CallWebhook,
    url: &str,
    app: &App,
    call: &IncomingCall,
    states: &mut DialogStateReceiver,
    hang_up: &CancellationToken,
) -> Result<(String, String), Option<StatusCode>> {
    let decision = tokio::select! {
        decision = tokio::time::timeout(
            RINGING_TIMEOUT,
            webhook.ask(url, &app.app_id, &app.secret, call, unix_now()),
        ) => decision,
        () = cancelled(states) => {
            tracing::info!(call_id = call.call_id, "CANCEL received");
            return Err(None);
        }
        () = hang_up.cancelled() => return Err(Some(StatusCode::ServiceUnavailable)),
    };
    match decision {
        Ok(Ok(Decision::Answer {
            namespace_prefix,
            peer,
        })) => Ok((namespace_prefix, peer)),
        Ok(Ok(Decision::Reject { reject: refusal })) => {
            tracing::info!(
                call_id = call.call_id,
                app_id = app.app_id,
                "call refused by the webhook"
            );
            Err(Some(StatusCode::from(refusal.sip_status())))
        }
        Ok(Err(error)) => {
            tracing::warn!(error = %format!("{error:#}"), call_id = call.call_id, app_id = app.app_id, "call webhook failed");
            Err(Some(StatusCode::TemporarilyUnavailable))
        }
        Err(_) => {
            tracing::warn!(
                call_id = call.call_id,
                app_id = app.app_id,
                "call webhook timed out"
            );
            Err(Some(StatusCode::TemporarilyUnavailable))
        }
    }
}

async fn cancelled(states: &mut DialogStateReceiver) {
    while let Some(state) = states.recv().await {
        if matches!(state, DialogState::Terminated(..)) {
            return;
        }
    }
}

fn peer_of_room(namespace_prefix: &str, peer: &str) -> Result<Vec<String>, PlaceError> {
    let relative = peer
        .strip_prefix(namespace_prefix)
        .and_then(|rest| rest.strip_prefix('/'))
        .ok_or(PlaceError::InvalidPeer)?;
    let elements = split(relative);
    if elements.iter().any(String::is_empty) || elements.first().is_some_and(|e| e == "phone") {
        return Err(PlaceError::InvalidPeer);
    }
    Ok(split(peer))
}

fn relay_token(
    app_id: &str,
    secret: &str,
    namespace: &str,
    peer: &str,
    now: u64,
    lifetime: Duration,
) -> Result<String> {
    let relative = |path: &str| {
        path.strip_prefix(app_id)
            .and_then(|rest| rest.strip_prefix('/'))
            .map(str::to_string)
            .with_context(|| format!("{path} is not a namespace of {app_id}"))
    };
    let claims = Claims::issued(
        app_id.to_string(),
        Some(relative(namespace)?),
        Some(relative(peer)?),
        now,
        lifetime,
    );
    sign_token(&claims, secret)
}

fn split(namespace: &str) -> Vec<String> {
    namespace.split('/').map(str::to_string).collect()
}

fn random_hex() -> String {
    let mut bytes = [0u8; 16];
    aws_lc_rs::rand::fill(&mut bytes).expect("the system random number generator works");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use auth_token::{decode_unverified_payload, verify_signature};
    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn a_call_that_released_its_slot_is_still_hung_up_at_shutdown() {
        // Arrange
        let slots = CallSlots::new(1);
        let slot = slots.reserve("app").unwrap();
        let hang_up = slot.hang_up.clone();
        drop(slot);

        // Act
        slots.shut_down().await;

        // Assert
        assert!(hang_up.is_cancelled());
    }

    #[tokio::test]
    async fn shutdown_waits_for_a_reserved_call_that_has_not_started() {
        // Arrange
        let slots = CallSlots::new(1);
        let slot = slots.reserve("app").unwrap();

        // Act
        let with_the_slot = timeout(Duration::ZERO, slots.shut_down()).await;
        drop(slot);
        let without_it = timeout(Duration::ZERO, slots.shut_down()).await;

        // Assert
        assert!(with_the_slot.is_err());
        assert!(without_it.is_ok());
    }

    #[tokio::test]
    async fn no_slot_is_reserved_after_shutdown() {
        // Arrange
        let slots = CallSlots::new(1);

        // Act
        slots.shut_down().await;
        let slot = slots.reserve("app");

        // Assert
        assert!(slot.is_none());
    }

    #[test]
    fn an_app_gets_its_slot_back_when_a_call_ends() {
        // Arrange
        let slots = CallSlots::new(1);
        let slot = slots.reserve("app").unwrap();

        // Act
        let blocked = slots.reserve("app");
        drop(slot);
        let next = slots.reserve("app");

        // Assert
        assert!(blocked.is_none());
        assert!(next.is_some());
    }

    #[test]
    fn the_peer_is_a_broadcast_of_the_room_other_than_a_call() {
        // Act / Assert
        assert_eq!(
            peer_of_room("app/room", "app/room/alice/call").unwrap(),
            vec!["app", "room", "alice", "call"]
        );
        assert!(matches!(
            peer_of_room("app/room", "app/room2/alice"),
            Err(PlaceError::InvalidPeer)
        ));
        assert!(matches!(
            peer_of_room("app/room", "app/room"),
            Err(PlaceError::InvalidPeer)
        ));
        assert!(matches!(
            peer_of_room("app/room", "app/room/phone/1234"),
            Err(PlaceError::InvalidPeer)
        ));
        assert!(matches!(
            peer_of_room("app/room", "app/room/alice//call"),
            Err(PlaceError::InvalidPeer)
        ));
    }

    #[test]
    fn the_relay_token_publishes_the_call_and_subscribes_to_the_peer_only() {
        // Act
        let token = relay_token(
            "app",
            "app-secret",
            "app/room/phone/abc",
            "app/room/alice/call",
            100,
            Duration::from_secs(3_900),
        )
        .unwrap();

        // Assert
        verify_signature(&token, "app-secret").unwrap();
        let payload = decode_unverified_payload(&token).unwrap();
        assert_eq!(payload["publish"], "room/phone/abc");
        assert_eq!(payload["subscribe"], "room/alice/call");
        assert_eq!(payload["exp"], 4_000);
    }
}
