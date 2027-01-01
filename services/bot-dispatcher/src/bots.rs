use anyhow::{Context, Result};
use auth_token::{is_within, key_digest, key_matches, random_hex};
use futures_util::{StreamExt, TryStreamExt, stream};
use google_cloud::IdTokenVerifier;
use object_store::UpdateVersion;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    bot_types::{BotType, BotTypes},
    signer::BotTokenSigner,
    store::{BotAuth, BotRecord, BotState, BotStore, RoomHolder, StartOutcome},
};

const HEARTBEAT_TIMEOUT_MS: u64 = 90_000;
/// The first execution of a job after its image changed imports the image
/// first, which took almost 2 min for the AI bots' image.
const STARTUP_TIMEOUT_MS: u64 = 300_000;
const BOT_KEY_ENV: &str = "BOT_DISPATCHER_BOT_KEY";
const BOT_BINDING_KEY_ENV: &str = "BOT_DISPATCHER_BOT_BINDING_KEY";
const RECORDS_READ_AT_ONCE: usize = 16;

#[derive(Debug)]
pub(crate) enum StartError {
    UnknownType,
    InvalidRoom,
    InvalidOptions,
    Conflict,
    Full,
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for StartError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

#[derive(Debug)]
pub(crate) enum BotError {
    /// Also a missing record, so a caller without the bot's credentials
    /// cannot tell whether the ID exists.
    Unauthorized,
    Ended,
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for BotError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct BotView {
    pub(crate) id: String,
    #[serde(rename = "type")]
    pub(crate) bot_type: String,
    pub(crate) namespace_prefix: String,
    pub(crate) state: BotState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) output: Option<Map<String, Value>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct StartRequest {
    pub(crate) namespace_prefix: String,
    pub(crate) options: Option<Value>,
    #[serde(default)]
    pub(crate) stay_when_empty: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Heartbeat {
    pub(crate) state: BotState,
    pub(crate) error: Option<String>,
    pub(crate) output: Option<Map<String, Value>>,
}

pub(crate) struct Bots {
    types: BotTypes,
    store: BotStore,
    signer: Option<BotTokenSigner>,
    id_tokens: Option<IdTokenVerifier>,
    public_url: String,
}

impl Bots {
    pub(crate) fn new(
        types: BotTypes,
        store: BotStore,
        signer: Option<BotTokenSigner>,
        id_tokens: Option<IdTokenVerifier>,
        public_url: String,
    ) -> Self {
        Self {
            types,
            store,
            signer,
            id_tokens,
            public_url,
        }
    }

    pub(crate) fn bot_type(&self, bot_type: &str) -> Option<&BotType> {
        self.types.get(bot_type)
    }

    pub(crate) async fn start(
        &self,
        app_id: &str,
        bot_type: &str,
        request: &StartRequest,
        now_ms: u64,
    ) -> Result<BotView, StartError> {
        let namespace_prefix = request.namespace_prefix.as_str();
        let Some(kind) = self.types.get(bot_type) else {
            return Err(StartError::UnknownType);
        };
        let elements: Vec<&str> = namespace_prefix.split('/').collect();
        if elements.len() < 2 || elements.iter().any(|e| e.is_empty()) {
            return Err(StartError::InvalidRoom);
        }
        if !kind.accepts(request.options.as_ref()) {
            return Err(StartError::InvalidOptions);
        }
        let holder = self.store.room_holder(bot_type, namespace_prefix).await?;
        if let Some(holder) = &holder {
            let current = self.store.read_or_skip(&holder.id).await?;
            if current.is_some_and(|record| is_active(&record, now_ms)) {
                return Err(StartError::Conflict);
            }
        }
        let id = random_hex::<16>()?;
        let key = random_hex::<16>()?;
        let (auth, key_env) = launched_with(kind, &key);
        let record = BotRecord {
            id,
            bot_type: bot_type.to_string(),
            app_id: app_id.to_string(),
            namespace_prefix: namespace_prefix.to_string(),
            state: BotState::Starting,
            error: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            auth,
            output: None,
        };
        self.reserve(kind, &record, holder, now_ms).await?;
        let args = self.bot_args(kind, &record, request);
        let env = vec![(key_env.to_string(), key)];
        let record = match kind.launcher.launch(&record.id, args, env).await {
            Ok(()) => record,
            Err(error) => self.after_failed_launch(record, error).await?,
        };
        Ok(self.view(&record, now_ms).await?)
    }

    /// A launcher can fail after it created its job. Cancels the start, so that
    /// such a job is never admitted, and fails `record`; a job that was admitted
    /// first is running and keeps the room, and its current record is returned.
    async fn after_failed_launch(
        &self,
        record: BotRecord,
        error: anyhow::Error,
    ) -> Result<BotRecord, StartError> {
        let outcome = self
            .store
            .settle_start(&record.id, StartOutcome::Cancelled)
            .await
            .with_context(|| format!("cannot cancel the start of a failed launch: {error:#}"))?;
        if outcome == StartOutcome::Admitted {
            tracing::warn!(
                bot_id = %record.id,
                bot_type = %record.bot_type,
                app_id = %record.app_id,
                error = format!("{error:#}"),
                "bot launcher failed after the bot was admitted"
            );
            return Ok(self.store.read(&record.id).await?.unwrap_or(record));
        }
        let failed = BotRecord {
            state: BotState::Failed,
            error: Some(format!("cannot launch the bot: {error:#}")),
            ..record
        };
        self.store.write(&failed).await?;
        self.store.remove_active(&failed).await?;
        Err(StartError::Internal(error))
    }

    /// Writes `record`, gives it the room and counts it as running, unless its
    /// type or its app is at the limit.
    async fn reserve(
        &self,
        kind: &BotType,
        record: &BotRecord,
        holder: Option<RoomHolder>,
        now_ms: u64,
    ) -> Result<(), StartError> {
        let _counting = kind.counting.lock().await;
        let running = self.active_records(&record.bot_type, None, now_ms).await?;
        let running_apps = running.iter().map(|other| other.app_id.as_str());
        if kind.limit.is_full(&record.app_id, running_apps) {
            return Err(StartError::Full);
        }
        // Before the room is taken: a start that finds this bot as the holder
        // must also find its record, or it would take the room as free.
        self.store.write(record).await?;
        match self
            .store
            .take_room(
                &record.bot_type,
                &record.namespace_prefix,
                &record.id,
                holder,
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                self.remove_unstarted_record(&record.id).await;
                return Err(StartError::Conflict);
            }
            Err(error) => {
                self.remove_unstarted_record(&record.id).await;
                return Err(StartError::Internal(error));
            }
        }
        Ok(self.store.add_active(record).await?)
    }

    async fn remove_unstarted_record(&self, id: &str) {
        if let Err(error) = self.store.remove_record(id).await {
            tracing::warn!(bot_id = id, %error, "cannot remove the unstarted bot record");
        }
    }

    fn bot_args(&self, kind: &BotType, record: &BotRecord, request: &StartRequest) -> Vec<String> {
        let grace = if request.stay_when_empty {
            kind.max_run
        } else {
            kind.grace
        };
        let mut args = kind.args.clone();
        args.extend([
            "--bot-type".to_string(),
            record.bot_type.clone(),
            "--bot-id".to_string(),
            record.id.clone(),
            "--bot-dispatcher-url".to_string(),
            self.public_url.clone(),
            "--namespace-prefix".to_string(),
            record.namespace_prefix.clone(),
            "--grace-seconds".to_string(),
            grace.as_secs().to_string(),
            "--max-seconds".to_string(),
            kind.max_run.as_secs().to_string(),
        ]);
        if let Some(options) = &request.options {
            args.extend(["--options".to_string(), options.to_string()]);
        }
        args
    }

    pub(crate) async fn latest(
        &self,
        bot_type: &str,
        namespace_prefix: &str,
        now_ms: u64,
    ) -> Result<Option<BotView>> {
        let Some(holder) = self.store.room_holder(bot_type, namespace_prefix).await? else {
            return Ok(None);
        };
        let Some(record) = self.store.read_or_skip(&holder.id).await? else {
            return Ok(None);
        };
        Ok(Some(self.view(&record, now_ms).await?))
    }

    pub(crate) async fn room(&self, namespace_prefix: &str, now_ms: u64) -> Result<Vec<BotView>> {
        let mut bots = Vec::new();
        for bot_type in self.types.names() {
            bots.extend(self.latest(bot_type, namespace_prefix, now_ms).await?);
        }
        Ok(bots)
    }

    pub(crate) async fn view(&self, record: &BotRecord, now_ms: u64) -> Result<BotView> {
        let (state, error) = if record.state.has_ended() {
            (record.state, record.error.clone())
        } else if !is_active(record, now_ms) {
            (
                BotState::Failed,
                Some("the bot stopped reporting".to_string()),
            )
        } else if self.store.stop_requested(&record.id).await? {
            (BotState::Stopping, None)
        } else {
            (record.state, record.error.clone())
        };
        Ok(BotView {
            id: record.id.clone(),
            bot_type: record.bot_type.clone(),
            namespace_prefix: record.namespace_prefix.clone(),
            state,
            error,
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
            output: record.output.clone(),
        })
    }

    pub(crate) async fn record(&self, bot_type: &str, id: &str) -> Result<Option<BotRecord>> {
        Ok(self
            .store
            .read(id)
            .await?
            .filter(|record| record.bot_type == bot_type))
    }

    pub(crate) async fn stop(&self, record: &BotRecord, now_ms: u64) -> Result<()> {
        self.store.request_stop(&record.id).await?;
        if record.state == BotState::Starting
            && is_active(record, now_ms)
            && self
                .store
                .settle_start(&record.id, StartOutcome::Cancelled)
                .await?
                == StartOutcome::Cancelled
        {
            let finished = BotRecord {
                state: BotState::Finished,
                updated_at_ms: now_ms,
                ..record.clone()
            };
            self.store.write(&finished).await?;
            self.store.remove_active(&finished).await?;
        }
        Ok(())
    }

    pub(crate) async fn token(
        &self,
        bot_type: &str,
        id: &str,
        bearer: Option<&str>,
        binding_key: Option<&str>,
        now_ms: u64,
    ) -> Result<Option<String>, BotError> {
        let (record, _) = self
            .authenticated_active(bot_type, id, bearer, binding_key, now_ms)
            .await?;
        // `settle_start` alone decides for a bot that has not reported yet: refused
        // here as well, an admitted one would leave without freeing its room.
        if record.state != BotState::Starting && self.must_stop(&record, now_ms).await? {
            return Err(BotError::Ended);
        }
        let Some(signer) = &self.signer else {
            return Ok(None);
        };
        Ok(Some(
            signer
                .sign(
                    &record.app_id,
                    &record.namespace_prefix,
                    &record.bot_type,
                    now_ms / 1000,
                )
                .await?,
        ))
    }

    pub(crate) async fn heartbeat(
        &self,
        bot_type: &str,
        id: &str,
        bearer: Option<&str>,
        binding_key: Option<&str>,
        heartbeat: Heartbeat,
        now_ms: u64,
    ) -> Result<bool, BotError> {
        let (record, version) = self
            .authenticated_active(bot_type, id, bearer, binding_key, now_ms)
            .await?;
        let stop = self.must_stop(&record, now_ms).await?;
        let updated = BotRecord {
            state: heartbeat.state,
            error: heartbeat.error,
            updated_at_ms: now_ms,
            output: heartbeat.output,
            ..record
        };
        // The end of a bot stands whatever another heartbeat wrote meanwhile.
        if updated.state.has_ended() {
            self.store.write(&updated).await?;
            self.store.remove_active(&updated).await?;
        } else if self.store.replace(&updated, version).await? {
            self.store.add_active(&updated).await?;
        } else if self
            .store
            .read(id)
            .await?
            .is_none_or(|current| current.state.has_ended())
        {
            return Err(BotError::Ended);
        }
        Ok(stop)
    }

    async fn must_stop(&self, record: &BotRecord, now_ms: u64) -> Result<bool> {
        let max_run_ms = self
            .types
            .get(&record.bot_type)
            .map(|kind| kind.max_run.as_millis() as u64)
            .unwrap_or_default();
        Ok(now_ms >= record.created_at_ms + max_run_ms
            || self.store.stop_requested(&record.id).await?)
    }

    async fn authenticated_active(
        &self,
        bot_type: &str,
        id: &str,
        bearer: Option<&str>,
        binding_key: Option<&str>,
        now_ms: u64,
    ) -> Result<(BotRecord, UpdateVersion), BotError> {
        let (record, version) = self
            .store
            .read_versioned(id)
            .await?
            .filter(|(record, _)| record.bot_type == bot_type)
            .ok_or(BotError::Unauthorized)?;
        let authentic = match &record.auth {
            BotAuth::Key { key_sha256 } => bearer.is_some_and(|key| key_matches(key_sha256, key)),
            BotAuth::IdTokenAndKey { key_sha256 } => {
                binding_key.is_some_and(|key| key_matches(key_sha256, key))
                    && self.verify_id_token(bearer, id, now_ms).await
            }
        };
        if !authentic {
            Err(BotError::Unauthorized)
        } else if !is_active(&record, now_ms)
            || (record.state == BotState::Starting
                && self.store.settle_start(id, StartOutcome::Admitted).await?
                    == StartOutcome::Cancelled)
        {
            Err(BotError::Ended)
        } else {
            Ok((record, version))
        }
    }

    async fn verify_id_token(&self, bearer: Option<&str>, id: &str, now_ms: u64) -> bool {
        let (Some(bearer), Some(id_tokens)) = (bearer, &self.id_tokens) else {
            return false;
        };
        match id_tokens.verify(bearer, now_ms / 1000).await {
            Ok(()) => true,
            Err(error) => {
                tracing::info!(bot_id = id, %error, "bot identity refused");
                false
            }
        }
    }

    pub(crate) async fn active(
        &self,
        app_id: &str,
        namespace_prefix: &str,
        now_ms: u64,
    ) -> Result<Vec<BotView>> {
        let mut bots = Vec::new();
        for bot_type in self.types.names() {
            let mut records = self.active_records(bot_type, Some(app_id), now_ms).await?;
            records.retain(|record| is_within(namespace_prefix, &record.namespace_prefix));
            records.sort_by_key(|record| record.created_at_ms);
            for record in &records {
                bots.push(self.view(record, now_ms).await?);
            }
        }
        Ok(bots)
    }

    async fn active_records(
        &self,
        bot_type: &str,
        app_id: Option<&str>,
        now_ms: u64,
    ) -> Result<Vec<BotRecord>> {
        let entries = self.store.active_entries(bot_type, app_id).await?;
        let records: Vec<_> = stream::iter(entries)
            .map(|(entry_app_id, id)| async move {
                let record = self.store.read_or_skip(&id).await?;
                anyhow::Ok((entry_app_id, id, record))
            })
            .buffered(RECORDS_READ_AT_ONCE)
            .try_collect()
            .await?;
        let mut active = Vec::new();
        for (entry_app_id, id, record) in records {
            let Some(record) = record else {
                self.store
                    .remove_active_entry(bot_type, &entry_app_id, &id)
                    .await?;
                continue;
            };
            if is_active(&record, now_ms) {
                active.push(record);
            } else {
                self.store.remove_active(&record).await?;
            }
        }
        Ok(active)
    }
}

fn is_active(record: &BotRecord, now_ms: u64) -> bool {
    let timeout_ms = if record.state == BotState::Starting {
        STARTUP_TIMEOUT_MS
    } else {
        HEARTBEAT_TIMEOUT_MS
    };
    !record.state.has_ended() && now_ms.saturating_sub(record.updated_at_ms) < timeout_ms
}

fn launched_with(kind: &BotType, key: &str) -> (BotAuth, &'static str) {
    let key_sha256 = key_digest(key);
    if kind.key_binds_id_token() {
        (BotAuth::IdTokenAndKey { key_sha256 }, BOT_BINDING_KEY_ENV)
    } else {
        (BotAuth::Key { key_sha256 }, BOT_KEY_ENV)
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use auth_token::{decode_unverified_payload, verify_signature};
    use object_store::{
        memory::InMemory,
        throttle::{ThrottleConfig, ThrottledStore},
    };
    use serde_json::json;

    use super::*;
    use crate::{
        store::BotAuth,
        test_support::{
            TestBots, TestIdTokens, give_bot_key, parse_types, test_bots, test_bots_with_id_tokens,
        },
    };

    const NOW: u64 = 1_800_000_000_000;
    const KEY: &str = "bot-key";

    fn launch(room: &str) -> StartRequest {
        StartRequest {
            namespace_prefix: room.to_string(),
            options: None,
            stay_when_empty: false,
        }
    }

    async fn started_with_auth(test: &TestBots, room: &str, auth: BotAuth) -> BotView {
        let bot = test
            .bots
            .start("app", "recorder", &launch(room), NOW)
            .await
            .unwrap();
        let mut record = test.store.read(&bot.id).await.unwrap().unwrap();
        record.auth = auth;
        test.store.write(&record).await.unwrap();
        bot
    }

    async fn started(test: &TestBots, room: &str) -> BotView {
        started_with_auth(
            test,
            room,
            BotAuth::Key {
                key_sha256: key_digest(KEY),
            },
        )
        .await
    }

    async fn started_cloud_run(test: &TestBots, room: &str, key: &str) -> BotView {
        started_with_auth(
            test,
            room,
            BotAuth::IdTokenAndKey {
                key_sha256: key_digest(key),
            },
        )
        .await
    }

    fn heartbeat(state: BotState) -> Heartbeat {
        Heartbeat {
            state,
            error: None,
            output: None,
        }
    }

    fn throttled_store(config: ThrottleConfig) -> BotStore {
        BotStore::over(Arc::new(ThrottledStore::new(InMemory::new(), config)))
    }

    async fn throttled_bots_with_active_records(wait: Duration, count: usize) -> TestBots {
        let mut test = test_bots();
        test.bots.types = parse_types(
            r#"{"recorder": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                             "grace_seconds": 30, "max_seconds": 60, "max_running": 16,
                             "max_running_per_app": 16}}"#,
        )
        .unwrap();
        let store = throttled_store(ThrottleConfig {
            wait_get_per_call: wait,
            ..ThrottleConfig::default()
        });
        test.store = store.clone();
        test.bots.store = store;
        for room in 0..count {
            started(&test, &format!("app/{room}")).await;
        }
        test
    }

    #[tokio::test]
    async fn a_room_runs_one_bot_of_a_type_and_the_type_its_maximum() {
        // Arrange
        let test = test_bots();
        started(&test, "app/a").await;

        // Act
        let same_room = test
            .bots
            .start("app", "recorder", &launch("app/a"), NOW)
            .await;
        started(&test, "app/b").await;
        let third = test
            .bots
            .start("app", "recorder", &launch("app/c"), NOW)
            .await;

        // Assert
        assert!(matches!(same_room, Err(StartError::Conflict)));
        assert!(matches!(third, Err(StartError::Full)));
    }

    /// Bots of one `broken` type, whose launcher always fails, over a store
    /// whose writes take a second.
    fn bots_with_a_failing_launcher() -> TestBots {
        let mut test = test_bots();
        test.bots.types = parse_types(
            r#"{"broken": {"launcher": {"kind": "local", "program": "/no/such/bot"},
                           "grace_seconds": 30, "max_seconds": 60, "max_running": 2}}"#,
        )
        .unwrap();
        let store = throttled_store(ThrottleConfig {
            wait_put_per_call: Duration::from_secs(1),
            ..ThrottleConfig::default()
        });
        test.store = store.clone();
        test.bots.store = store;
        test
    }

    #[tokio::test(start_paused = true)]
    async fn a_bot_admitted_while_its_launch_fails_keeps_the_room() {
        // Arrange: the job takes its token before the launcher reports its failure
        let test = bots_with_a_failing_launcher();
        let request = launch("app/a");
        let job = async {
            let id = loop {
                if let Some(id) = test.store.record_ids().await.unwrap().pop() {
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            give_bot_key(&test.store, &id, KEY).await;
            test.bots
                .token("broken", &id, Some(KEY), None, NOW)
                .await
                .unwrap()
        };

        // Act
        let (started, token) = tokio::join!(test.bots.start("app", "broken", &request, NOW), job);
        let second = test.bots.start("app", "broken", &request, NOW).await;

        // Assert
        assert!(token.is_some());
        assert_eq!(started.unwrap().state, BotState::Starting);
        assert!(matches!(second, Err(StartError::Conflict)), "{second:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_launch_cancels_the_start_and_frees_the_room() {
        // Arrange
        let test = bots_with_a_failing_launcher();

        // Act
        let started = test
            .bots
            .start("app", "broken", &launch("app/a"), NOW)
            .await;

        // Assert: a job the launcher did create is never admitted
        assert!(matches!(started, Err(StartError::Internal(_))));
        let id = test.store.record_ids().await.unwrap().pop().unwrap();
        let record = test.store.read(&id).await.unwrap().unwrap();
        assert_eq!(record.state, BotState::Failed);
        assert_eq!(
            test.store
                .settle_start(&id, StartOutcome::Admitted)
                .await
                .unwrap(),
            StartOutcome::Cancelled
        );
        assert!(
            test.store
                .active_ids("broken", None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn one_app_cannot_take_every_bot_of_a_type() {
        // Arrange: `half` leaves the per-app maximum to the default, `whole` raises it
        let mut test = test_bots();
        test.bots.types = parse_types(
            r#"{"half": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                         "grace_seconds": 30, "max_seconds": 60, "max_running": 2},
                "whole": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                          "grace_seconds": 30, "max_seconds": 60, "max_running": 2,
                          "max_running_per_app": 2}}"#,
        )
        .unwrap();
        let start = async |app: &str, bot_type: &str, room: &str| {
            test.bots.start(app, bot_type, &launch(room), NOW).await
        };
        start("app", "half", "app/a").await.unwrap();
        start("app", "whole", "app/a").await.unwrap();

        // Act
        let same_app = start("app", "half", "app/b").await;
        let other_app = start("other", "half", "other/a").await;
        let raised = start("app", "whole", "app/b").await;

        // Assert
        assert!(matches!(same_app, Err(StartError::Full)));
        assert!(other_app.is_ok());
        assert!(raised.is_ok());
    }

    #[tokio::test]
    async fn temporary_apps_cannot_take_every_bot_of_a_type_together() {
        // Arrange
        let mut test = test_bots();
        test.bots.types = parse_types(
            r#"{"half": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                         "grace_seconds": 30, "max_seconds": 60, "max_running": 2}}"#,
        )
        .unwrap();
        let start =
            async |app: &str, room: &str| test.bots.start(app, "half", &launch(room), NOW).await;
        start("temp-1", "temp-1/a").await.unwrap();

        // Act
        let other_temporary = start("temp-2", "temp-2/a").await;
        let registered = start("app", "app/a").await;

        // Assert
        assert!(matches!(other_temporary, Err(StartError::Full)));
        assert!(registered.is_ok());
    }

    #[tokio::test]
    async fn concurrent_starts_in_one_room_start_one_bot() {
        for attempt in 0..20 {
            // Arrange: each start begins one store access after the previous
            // one, so some look at the room while another is taking it
            let test = test_bots();
            let request = launch("app/a");
            let start = |accesses_before| {
                let (test, request) = (&test, &request);
                async move {
                    for _ in 0..accesses_before {
                        test.store.read("none").await.unwrap();
                    }
                    test.bots.start("app", "agent", request, NOW).await
                }
            };

            // Act
            let (a, b, c, d, e, f) =
                tokio::join!(start(0), start(1), start(2), start(3), start(4), start(5));

            // Assert: only the winner's record remains
            let results = [a, b, c, d, e, f];
            let winners: Vec<_> = results
                .iter()
                .filter_map(|result| result.as_ref().ok())
                .collect();
            assert_eq!(winners.len(), 1, "attempt {attempt}: {results:?}");
            assert_eq!(
                test.store.record_ids().await.unwrap(),
                [winners[0].id.clone()],
                "attempt {attempt}: {results:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_starts_in_different_rooms_keep_the_type_to_its_maximum() {
        for attempt in 0..50 {
            // Arrange: every store access waits on the paused clock, so the two
            // starts advance in step
            let mut test = test_bots();
            test.bots.types = parse_types(
                r#"{"solo": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                             "grace_seconds": 30, "max_seconds": 60, "max_running": 1}}"#,
            )
            .unwrap();
            let wait = Duration::from_millis(1);
            test.bots.store = throttled_store(ThrottleConfig {
                wait_get_per_call: wait,
                wait_put_per_call: wait,
                wait_list_with_delimiter_per_call: wait,
                ..ThrottleConfig::default()
            });
            let (first, second) = (launch("app/a"), launch("app/b"));

            // Act
            let (a, b) = tokio::join!(
                test.bots.start("app", "solo", &first, NOW),
                test.bots.start("app", "solo", &second, NOW),
            );

            // Assert
            let results = [a, b];
            let full = results
                .iter()
                .filter(|result| matches!(result, Err(StartError::Full)))
                .count();
            let started = results.iter().filter(|result| result.is_ok()).count();
            assert_eq!((started, full), (1, 1), "attempt {attempt}: {results:?}");
        }
    }

    #[tokio::test]
    async fn only_a_room_of_the_app_with_a_known_type_is_started() {
        // Arrange
        let test = test_bots();

        // Act / Assert
        for room in ["app", "app//a"] {
            let result = test.bots.start("app", "recorder", &launch(room), NOW).await;
            assert!(matches!(result, Err(StartError::InvalidRoom)), "{room}");
        }
        let unknown = test.bots.start("app", "chat", &launch("app/a"), NOW).await;
        assert!(matches!(unknown, Err(StartError::UnknownType)));
    }

    #[tokio::test]
    async fn a_room_is_free_again_once_its_bot_ends_or_stops_reporting() {
        // Arrange
        let test = test_bots();
        let finished = started(&test, "app/a").await;
        started(&test, "app/b").await;
        test.bots
            .heartbeat(
                "recorder",
                &finished.id,
                Some(KEY),
                None,
                heartbeat(BotState::Finished),
                NOW,
            )
            .await
            .unwrap();

        // Act
        let after_finish = test
            .bots
            .start("app", "recorder", &launch("app/a"), NOW)
            .await;
        let after_silence = test
            .bots
            .start(
                "app",
                "recorder",
                &launch("app/b"),
                NOW + STARTUP_TIMEOUT_MS,
            )
            .await;

        // Assert
        assert!(after_finish.is_ok());
        assert!(after_silence.is_ok());
    }

    #[tokio::test]
    async fn a_room_whose_holder_record_is_unreadable_starts_again_and_lists_as_empty() {
        // Arrange
        let test = test_bots();
        let old = started(&test, "app/a").await;
        let legacy = json!({
            "id": old.id,
            "bot_type": "recorder",
            "app_id": "app",
            "namespace_prefix": "app/a",
            "state": "finished",
            "created_at_ms": NOW,
            "updated_at_ms": NOW,
        });
        test.store
            .write_raw(&old.id, &serde_json::to_vec(&legacy).unwrap())
            .await
            .unwrap();

        // Act
        let latest = test.bots.latest("recorder", "app/a", NOW).await;
        let room = test.bots.room("app/a", NOW).await;
        let again = test
            .bots
            .start("app", "recorder", &launch("app/a"), NOW)
            .await;
        let active = test.store.active_ids("recorder", None).await.unwrap();

        // Assert
        assert!(latest.unwrap().is_none());
        assert!(room.unwrap().is_empty());
        assert!(again.is_ok());
        assert!(!active.contains(&old.id));
    }

    #[tokio::test]
    async fn a_silent_bot_shows_as_failed() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();

        // Act
        let latest = test
            .bots
            .latest("recorder", "app/a", NOW + HEARTBEAT_TIMEOUT_MS)
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!((latest.id, latest.state), (bot.id, BotState::Failed));
    }

    #[tokio::test]
    async fn a_bot_that_has_not_reported_yet_has_longer_to_start() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;

        // Act
        let starting = test
            .bots
            .latest("recorder", "app/a", NOW + HEARTBEAT_TIMEOUT_MS)
            .await
            .unwrap()
            .unwrap();
        let silent = test
            .bots
            .latest("recorder", "app/a", NOW + STARTUP_TIMEOUT_MS)
            .await
            .unwrap()
            .unwrap();

        // Assert: an image import longer than the heartbeat timeout does not fail it; a start that never reports does
        assert_eq!(starting.state, BotState::Starting);
        assert_eq!((silent.id, silent.state), (bot.id, BotState::Failed));
    }

    #[tokio::test]
    async fn a_bot_with_its_key_gets_a_token_for_its_room() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;

        // Act
        let token = test
            .bots
            .token("recorder", &bot.id, Some(KEY), None, NOW)
            .await
            .unwrap()
            .unwrap();

        // Assert
        verify_signature(&token, "app-secret").unwrap();
        let payload = decode_unverified_payload(&token).unwrap();
        assert_eq!(payload["subscribe"], "a");
        assert_eq!(payload["publish"], "a/bots/recorder");
    }

    #[tokio::test]
    async fn a_cloud_run_bot_needs_its_own_binding_key_with_its_id_token() {
        // Arrange
        let id_tokens = TestIdTokens::new().await;
        let token = id_tokens.token();
        let test = test_bots_with_id_tokens(Some(id_tokens.verifier()));
        let bot_a = started_cloud_run(&test, "app/a", "key-a").await;
        let bot_b = started_cloud_run(&test, "app/b", "key-b").await;

        // Act
        let own = test
            .bots
            .token("recorder", &bot_a.id, Some(&token), Some("key-a"), NOW)
            .await;
        let without_key = test
            .bots
            .token("recorder", &bot_b.id, Some(&token), None, NOW)
            .await;
        let with_a_key = test
            .bots
            .token("recorder", &bot_b.id, Some(&token), Some("key-a"), NOW)
            .await;
        let with_b_key = test
            .bots
            .token("recorder", &bot_b.id, Some(&token), Some("key-b"), NOW)
            .await;
        let heartbeat_with_a_key = test
            .bots
            .heartbeat(
                "recorder",
                &bot_b.id,
                Some(&token),
                Some("key-a"),
                heartbeat(BotState::Running),
                NOW,
            )
            .await;
        let heartbeat_with_b_key = test
            .bots
            .heartbeat(
                "recorder",
                &bot_b.id,
                Some(&token),
                Some("key-b"),
                heartbeat(BotState::Running),
                NOW,
            )
            .await;

        // Assert
        assert!(own.is_ok());
        assert!(matches!(without_key, Err(BotError::Unauthorized)));
        assert!(matches!(with_a_key, Err(BotError::Unauthorized)));
        assert!(matches!(heartbeat_with_a_key, Err(BotError::Unauthorized)));
        assert!(with_b_key.is_ok());
        assert!(!heartbeat_with_b_key.unwrap());
    }

    #[tokio::test]
    async fn a_binding_key_without_an_id_token_is_refused_for_a_cloud_run_bot() {
        // Arrange
        let id_tokens = TestIdTokens::new().await;
        let test = test_bots_with_id_tokens(Some(id_tokens.verifier()));
        let bot = started_cloud_run(&test, "app/a", "key-a").await;

        // Act
        let key_as_bearer = test
            .bots
            .token("recorder", &bot.id, Some("key-a"), None, NOW)
            .await;
        let key_without_bearer = test
            .bots
            .token("recorder", &bot.id, None, Some("key-a"), NOW)
            .await;
        let key_as_both = test
            .bots
            .token("recorder", &bot.id, Some("key-a"), Some("key-a"), NOW)
            .await;

        // Assert
        assert!(matches!(key_as_bearer, Err(BotError::Unauthorized)));
        assert!(matches!(key_without_bearer, Err(BotError::Unauthorized)));
        assert!(matches!(key_as_both, Err(BotError::Unauthorized)));
    }

    #[test]
    fn cloud_run_launches_use_a_binding_key_while_local_and_kubernetes_use_the_key_alone() {
        // Arrange
        let types = parse_types(
            r#"{"cloud": {"launcher": {"kind": "cloud-run", "job": "projects/p/locations/r/jobs/j"},
                          "grace_seconds": 30, "max_seconds": 60, "max_running": 1},
                "service": {"launcher": {"kind": "cloud-run-service", "url": "https://bot.example"},
                            "grace_seconds": 30, "max_seconds": 60, "max_running": 1},
                "local": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                          "grace_seconds": 30, "max_seconds": 60, "max_running": 1},
                "kubernetes": {"launcher": {"kind": "kubernetes", "job": {
                                   "metadata": {"generateName": "bot-"},
                                   "spec": {"template": {"spec": {"containers": [{"image": "bot"}]}}}}},
                               "grace_seconds": 30, "max_seconds": 60, "max_running": 1}}"#,
        )
        .unwrap();
        let key = "launch-key";
        let hash = BotAuth::Key {
            key_sha256: key_digest(key),
        };

        // Act
        let (cloud_auth, cloud_env) = launched_with(types.get("cloud").unwrap(), key);
        let (service_auth, service_env) = launched_with(types.get("service").unwrap(), key);
        let (local_auth, local_env) = launched_with(types.get("local").unwrap(), key);
        let (kubernetes_auth, kubernetes_env) =
            launched_with(types.get("kubernetes").unwrap(), key);

        // Assert
        assert_eq!(cloud_env, BOT_BINDING_KEY_ENV);
        assert_eq!(
            cloud_auth,
            BotAuth::IdTokenAndKey {
                key_sha256: key_digest(key)
            }
        );
        assert!(!serde_json::to_string(&cloud_auth).unwrap().contains(key));
        assert_eq!(service_env, BOT_BINDING_KEY_ENV);
        assert_eq!(service_auth, cloud_auth);
        assert_eq!(local_env, BOT_KEY_ENV);
        assert_eq!(local_auth, hash);
        assert_eq!(kubernetes_env, BOT_KEY_ENV);
        assert_eq!(kubernetes_auth, hash);
    }

    #[tokio::test]
    async fn a_bot_is_found_only_under_its_own_type() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;

        // Act
        let other_type = test.bots.token("chat", &bot.id, Some(KEY), None, NOW).await;

        // Assert
        assert!(matches!(other_type, Err(BotError::Unauthorized)));
        assert!(test.bots.record("chat", &bot.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_wrong_key_an_unknown_bot_or_an_ended_one_gets_no_token() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;
        let ended = started(&test, "app/b").await;
        test.bots
            .heartbeat(
                "recorder",
                &ended.id,
                Some(KEY),
                None,
                heartbeat(BotState::Failed),
                NOW,
            )
            .await
            .unwrap();

        // Act / Assert
        assert!(matches!(
            test.bots
                .token("recorder", &bot.id, Some("other"), None, NOW)
                .await,
            Err(BotError::Unauthorized)
        ));
        assert!(matches!(
            test.bots.token("recorder", &bot.id, None, None, NOW).await,
            Err(BotError::Unauthorized)
        ));
        assert!(matches!(
            test.bots
                .token("recorder", "missing", Some(KEY), None, NOW)
                .await,
            Err(BotError::Unauthorized)
        ));
        assert!(matches!(
            test.bots
                .token("recorder", &ended.id, Some(KEY), None, NOW)
                .await,
            Err(BotError::Ended)
        ));
    }

    #[tokio::test]
    async fn a_bot_asked_to_stop_shows_as_stopping_before_its_heartbeat() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();

        // Act
        let record = test
            .bots
            .record("recorder", &bot.id)
            .await
            .unwrap()
            .unwrap();
        test.bots.stop(&record, NOW).await.unwrap();

        // Assert
        let latest = test.bots.latest("recorder", "app/a", NOW).await.unwrap();
        assert_eq!(latest.unwrap().state, BotState::Stopping);
    }

    #[tokio::test]
    async fn a_heartbeat_asks_to_stop_once_stopped_or_at_the_longest_run() {
        // Arrange
        let test = test_bots();
        let stopped = started(&test, "app/a").await;
        let long = started(&test, "app/b").await;
        test.bots
            .heartbeat(
                "recorder",
                &stopped.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();
        let record = test
            .bots
            .record("recorder", &stopped.id)
            .await
            .unwrap()
            .unwrap();
        test.bots.stop(&record, NOW).await.unwrap();

        // Act
        let stop_requested = test
            .bots
            .heartbeat(
                "recorder",
                &stopped.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();
        let before_max = test
            .bots
            .heartbeat(
                "recorder",
                &long.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW + 59_000,
            )
            .await
            .unwrap();
        let at_max = test
            .bots
            .heartbeat(
                "recorder",
                &long.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW + 60_000,
            )
            .await
            .unwrap();

        // Assert
        assert!(stop_requested && !before_max && at_max);
        let latest = test
            .bots
            .latest("recorder", "app/b", NOW + 60_000)
            .await
            .unwrap();
        assert_eq!(latest.unwrap().state, BotState::Running);
    }

    #[tokio::test]
    async fn a_bot_asked_to_stop_gets_no_token() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();
        test.bots
            .token("recorder", &bot.id, Some(KEY), None, NOW)
            .await
            .unwrap()
            .unwrap();
        let record = test
            .bots
            .record("recorder", &bot.id)
            .await
            .unwrap()
            .unwrap();
        test.bots.stop(&record, NOW).await.unwrap();

        // Act
        let token = test
            .bots
            .token("recorder", &bot.id, Some(KEY), None, NOW)
            .await;

        // Assert
        assert!(matches!(token, Err(BotError::Ended)));
    }

    #[tokio::test]
    async fn a_bot_at_its_longest_run_gets_no_token() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/b").await;
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();

        // Act
        let before_max = test
            .bots
            .token("recorder", &bot.id, Some(KEY), None, NOW + 59_000)
            .await;
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW + 60_000,
            )
            .await
            .unwrap();
        let at_max = test
            .bots
            .token("recorder", &bot.id, Some(KEY), None, NOW + 60_000)
            .await;

        // Assert
        assert!(before_max.unwrap().is_some());
        assert!(matches!(at_max, Err(BotError::Ended)));
    }

    #[tokio::test]
    async fn a_starting_bot_that_has_its_token_keeps_the_room_until_it_ends() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;
        test.bots
            .token("recorder", &bot.id, Some(KEY), None, NOW)
            .await
            .unwrap();

        // Act
        let record = test
            .bots
            .record("recorder", &bot.id)
            .await
            .unwrap()
            .unwrap();
        test.bots.stop(&record, NOW).await.unwrap();
        let token = test
            .bots
            .token("recorder", &bot.id, Some(KEY), None, NOW)
            .await;
        let while_starting = test
            .bots
            .start("app", "recorder", &launch("app/a"), NOW)
            .await;
        let stop = test
            .bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Finished),
                NOW,
            )
            .await
            .unwrap();
        let after_finish = test
            .bots
            .start("app", "recorder", &launch("app/a"), NOW)
            .await;

        // Assert
        assert!(token.is_ok());
        assert!(matches!(while_starting, Err(StartError::Conflict)));
        assert!(stop);
        assert!(after_finish.is_ok());
    }

    /// Reports `held`, and `other` while `held` has read the record but not yet
    /// written it. Returns the answer to `held` after checking that the bot
    /// ended and freed its room.
    async fn overtaken_heartbeat(held: BotState, other: BotState) -> Result<bool, BotError> {
        tokio::time::pause();
        let mut test = test_bots();
        let wait = Duration::from_secs(2);
        let slow = Arc::new(ThrottledStore::new(
            InMemory::new(),
            ThrottleConfig::default(),
        ));
        test.store = BotStore::over(slow.clone());
        test.bots.store = test.store.clone();
        let bot = started(&test, "app/a").await;
        let report = |state| {
            test.bots
                .heartbeat("recorder", &bot.id, Some(KEY), None, heartbeat(state), NOW)
        };
        report(BotState::Running).await.unwrap();

        slow.config_mut(|config| config.wait_put_per_call = wait);
        let (answer, ()) = tokio::join!(report(held), async {
            tokio::time::sleep(wait / 2).await;
            slow.config_mut(|config| config.wait_put_per_call = Duration::ZERO);
            report(other).await.unwrap();
        });

        let latest = test.bots.latest("recorder", "app/a", NOW).await;
        assert_eq!(latest.unwrap().unwrap().state, BotState::Finished);
        let restarted = test
            .bots
            .start("app", "recorder", &launch("app/a"), NOW)
            .await;
        assert!(restarted.is_ok());
        answer
    }

    #[tokio::test]
    async fn a_late_running_heartbeat_does_not_revive_a_finished_bot() {
        // Arrange / Act
        let late = overtaken_heartbeat(BotState::Running, BotState::Finished).await;

        // Assert
        assert!(matches!(late, Err(BotError::Ended)));
    }

    #[tokio::test]
    async fn a_finished_heartbeat_overtaken_by_a_late_running_one_still_ends_the_bot() {
        // Arrange / Act
        let finished = overtaken_heartbeat(BotState::Finished, BotState::Running).await;

        // Assert
        assert!(finished.is_ok());
    }

    #[tokio::test]
    async fn a_running_bot_keeps_the_room_after_stop_until_it_ends() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();

        // Act
        let record = test
            .bots
            .record("recorder", &bot.id)
            .await
            .unwrap()
            .unwrap();
        test.bots.stop(&record, NOW).await.unwrap();
        let while_running = test
            .bots
            .start("app", "recorder", &launch("app/a"), NOW)
            .await;
        let stop = test
            .bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Finished),
                NOW,
            )
            .await
            .unwrap();
        let after_finish = test
            .bots
            .start("app", "recorder", &launch("app/a"), NOW)
            .await;

        // Assert
        assert!(matches!(while_running, Err(StartError::Conflict)));
        assert!(stop);
        assert!(after_finish.is_ok());
    }

    #[tokio::test]
    async fn stopping_a_starting_bot_twice_frees_the_room() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;

        // Act
        let record = test
            .bots
            .record("recorder", &bot.id)
            .await
            .unwrap()
            .unwrap();
        test.bots.stop(&record, NOW).await.unwrap();
        let record = test
            .bots
            .record("recorder", &bot.id)
            .await
            .unwrap()
            .unwrap();
        test.bots.stop(&record, NOW).await.unwrap();

        // Assert
        let record = test.store.read(&bot.id).await.unwrap().unwrap();
        let next = test
            .bots
            .start("app", "recorder", &launch("app/a"), NOW)
            .await;
        assert_eq!(record.state, BotState::Finished);
        assert!(next.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_token_raced_by_a_stop_never_both_issues_a_token_and_ends_the_bot() {
        for attempt in 0..40 {
            // Arrange
            let test = test_bots();
            let bot = started(&test, "app/a").await;

            // Act
            let record = test
                .bots
                .record("recorder", &bot.id)
                .await
                .unwrap()
                .unwrap();
            let (token, stopped) = tokio::join!(
                test.bots.token("recorder", &bot.id, Some(KEY), None, NOW),
                test.bots.stop(&record, NOW),
            );
            stopped.unwrap();

            // Assert
            let record = test.store.read(&bot.id).await.unwrap().unwrap();
            let issued = token.is_ok();
            let ended = record.state == BotState::Finished;
            assert!(
                !(issued && ended),
                "attempt {attempt}: token {token:?}, record state {:?}",
                record.state
            );
            if !issued {
                assert!(matches!(token, Err(BotError::Ended)), "attempt {attempt}");
                assert!(ended, "attempt {attempt}");
            }
        }
    }

    #[tokio::test]
    async fn the_output_is_what_the_latest_heartbeat_reported() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;
        let output = |id: &str| json!({ "recording_id": id }).as_object().cloned();
        let beat = |output| Heartbeat {
            output,
            ..heartbeat(BotState::Running)
        };

        // Act
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                beat(output("r1")),
                NOW,
            )
            .await
            .unwrap();
        let reported = test.bots.latest("recorder", "app/a", NOW).await.unwrap();
        test.bots
            .heartbeat("recorder", &bot.id, Some(KEY), None, beat(None), NOW)
            .await
            .unwrap();
        let dropped = test.bots.latest("recorder", "app/a", NOW).await.unwrap();
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                beat(output("r2")),
                NOW,
            )
            .await
            .unwrap();
        let replaced = test.bots.latest("recorder", "app/a", NOW).await.unwrap();

        // Assert
        assert_eq!(bot.output, None);
        assert_eq!(reported.unwrap().output, output("r1"));
        assert_eq!(dropped.unwrap().output, None);
        assert_eq!(replaced.unwrap().output, output("r2"));
    }

    #[tokio::test]
    async fn a_room_lists_its_latest_bot_of_each_type_that_had_one() {
        // Arrange
        let test = test_bots();
        let recorder = started(&test, "app/a").await;
        let agent = test
            .bots
            .start("app", "agent", &launch("app/a"), NOW)
            .await
            .unwrap();
        started(&test, "app/b").await;

        // Act
        let both = test.bots.room("app/a", NOW).await.unwrap();
        let empty = test.bots.room("app/c", NOW).await.unwrap();
        test.bots
            .heartbeat(
                "recorder",
                &recorder.id,
                Some(KEY),
                None,
                heartbeat(BotState::Finished),
                NOW,
            )
            .await
            .unwrap();
        let ended = test.bots.room("app/a", NOW).await.unwrap();
        let replacement = started(&test, "app/a").await;
        let replaced = test.bots.room("app/a", NOW).await.unwrap();

        // Assert: in type name order; a room without bots lists none; a bot
        // that ended stays listed until the room's next one of its type
        let ids = |bots: &[BotView]| bots.iter().map(|bot| bot.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&both), [agent.id.clone(), recorder.id.clone()]);
        assert!(empty.is_empty());
        assert_eq!(ids(&ended), ids(&both));
        assert_eq!(ended[1].state, BotState::Finished);
        assert_eq!(ids(&replaced), [agent.id, replacement.id]);
    }

    #[tokio::test]
    async fn the_maximum_counts_indexed_bots_and_drops_ended_or_silent_ones() {
        // Arrange
        let test = test_bots();
        let finished = started(&test, "app/a").await;
        let silent = started(&test, "app/b").await;
        test.bots
            .heartbeat(
                "recorder",
                &finished.id,
                Some(KEY),
                None,
                heartbeat(BotState::Finished),
                NOW,
            )
            .await
            .unwrap();
        let after_finish = test.store.active_ids("recorder", None).await.unwrap();

        // Act
        let later = NOW + STARTUP_TIMEOUT_MS;
        let replacement = test
            .bots
            .start("app", "recorder", &launch("app/c"), later)
            .await
            .unwrap();

        // Assert: the finished bot left at its last heartbeat, the silent one at the next count
        assert_eq!(after_finish, [silent.id]);
        assert_eq!(
            test.store.active_ids("recorder", None).await.unwrap(),
            [replacement.id]
        );
    }

    #[tokio::test]
    async fn a_heartbeat_indexes_a_bot_missing_from_the_index() {
        // Arrange
        let test = test_bots();
        let bot = started(&test, "app/a").await;
        let record = test.store.read(&bot.id).await.unwrap().unwrap();
        test.store.remove_active(&record).await.unwrap();

        // Act
        test.bots
            .heartbeat(
                "recorder",
                &bot.id,
                Some(KEY),
                None,
                heartbeat(BotState::Running),
                NOW,
            )
            .await
            .unwrap();

        // Assert
        assert_eq!(
            test.store.active_ids("recorder", None).await.unwrap(),
            [bot.id]
        );
    }

    #[tokio::test]
    async fn the_active_bots_are_those_of_the_app_under_the_prefix_not_ended() {
        // Arrange
        let test = test_bots();
        let recorder = started(&test, "app/a").await;
        let agent = test
            .bots
            .start("app", "agent", &launch("app/a/b"), NOW)
            .await
            .unwrap();
        let sibling = test
            .bots
            .start("app", "agent", &launch("app/ab"), NOW + 1)
            .await
            .unwrap();
        test.bots
            .start("other", "recorder", &launch("other/a"), NOW)
            .await
            .unwrap();

        // Act
        let whole_app = test.bots.active("app", "app", NOW + 1).await.unwrap();
        let room = test.bots.active("app", "app/a", NOW + 1).await.unwrap();
        test.bots
            .heartbeat(
                "recorder",
                &recorder.id,
                Some(KEY),
                None,
                heartbeat(BotState::Finished),
                NOW + 1,
            )
            .await
            .unwrap();
        let after_finish = test.bots.active("app", "app", NOW + 1).await.unwrap();

        // Assert: in type name and then launch order; a prefix covers whole elements only
        let ids = |bots: &[BotView]| bots.iter().map(|bot| bot.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(&whole_app),
            [agent.id.clone(), sibling.id.clone(), recorder.id.clone()]
        );
        assert_eq!(ids(&room), [agent.id.clone(), recorder.id]);
        assert_eq!(ids(&after_finish), [agent.id, sibling.id]);
    }

    #[tokio::test(start_paused = true)]
    async fn active_records_read_bots_together_so_listing_waits_for_one_read() {
        // Arrange
        let wait = Duration::from_millis(100);
        let test = throttled_bots_with_active_records(wait, 8).await;

        // Act
        let before = tokio::time::Instant::now();
        let records = test
            .bots
            .active_records("recorder", None, NOW)
            .await
            .unwrap();
        let elapsed = before.elapsed();

        // Assert: one delayed read instead of one per bot
        assert_eq!(records.len(), 8);
        assert!(elapsed < wait * 2, "listing took {elapsed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn reading_active_records_removes_stale_entries() {
        // Arrange: one live record, one ended record still indexed, and one index entry without a record
        let wait = Duration::from_millis(100);
        let test = throttled_bots_with_active_records(wait, 3).await;
        let ids = test.store.active_ids("recorder", None).await.unwrap();
        let ended = test.store.read(&ids[1]).await.unwrap().unwrap();
        test.store
            .write(&BotRecord {
                state: BotState::Finished,
                ..ended
            })
            .await
            .unwrap();
        test.store.remove_record(&ids[2]).await.unwrap();

        // Act
        let records = test
            .bots
            .active_records("recorder", None, NOW)
            .await
            .unwrap();

        // Assert
        assert_eq!(
            records
                .iter()
                .map(|record| record.id.clone())
                .collect::<Vec<_>>(),
            [ids[0].clone()]
        );
        assert_eq!(
            test.store.active_ids("recorder", None).await.unwrap(),
            [ids[0].clone()]
        );
    }

    #[tokio::test]
    async fn a_launch_with_options_its_type_refuses_takes_no_room() {
        // Arrange
        let test = test_bots();
        let refused_options = StartRequest {
            options: Some(json!({ "layout": "grid" })),
            ..launch("app/a")
        };
        let allowed_options = StartRequest {
            options: Some(json!({ "layout": "per-track" })),
            ..launch("app/a")
        };

        // Act
        let refused = test
            .bots
            .start("app", "recorder", &refused_options, NOW)
            .await;
        let holder = test.store.room_holder("recorder", "app/a").await.unwrap();
        let allowed = test
            .bots
            .start("app", "recorder", &allowed_options, NOW)
            .await;

        // Assert
        assert!(matches!(refused, Err(StartError::InvalidOptions)));
        assert!(holder.is_none());
        assert!(allowed.is_ok());
    }

    #[tokio::test]
    async fn a_type_without_an_options_table_forwards_any_options() {
        // Arrange
        let test = test_bots();
        let options = StartRequest {
            options: Some(json!({ "anything": [1, 2] })),
            ..launch("app/a")
        };

        // Act
        let started = test.bots.start("app", "agent", &options, NOW).await;

        // Assert
        assert!(started.is_ok());
    }

    #[tokio::test]
    async fn a_bot_that_stays_when_empty_gets_its_longest_run_as_grace_period() {
        // Arrange
        let test = test_bots();
        let staying = StartRequest {
            stay_when_empty: true,
            ..launch("app/a")
        };
        let default = launch("app/a");
        let kind = test.bots.types.get("recorder").unwrap();
        let record = test
            .store
            .read(&started(&test, "app/a").await.id)
            .await
            .unwrap()
            .unwrap();
        let grace = |args: Vec<String>| {
            let at = args
                .iter()
                .position(|arg| arg == "--grace-seconds")
                .unwrap();
            args[at + 1].clone()
        };

        // Act
        let staying_grace = grace(test.bots.bot_args(kind, &record, &staying));
        let default_grace = grace(test.bots.bot_args(kind, &record, &default));

        // Assert: the type's max_seconds (60) instead of its grace_seconds (30)
        assert_eq!(staying_grace, "60");
        assert_eq!(default_grace, "30");
    }

    #[test]
    fn a_launch_whose_stay_when_empty_is_not_a_boolean_is_malformed() {
        // Act
        let parsed = serde_json::from_value::<StartRequest>(json!({
            "namespace_prefix": "app/a",
            "stay_when_empty": "yes",
        }));

        // Assert
        assert!(parsed.is_err());
    }

    #[test]
    fn a_heartbeat_whose_output_is_not_an_object_is_malformed() {
        // Act
        let parsed = serde_json::from_value::<Heartbeat>(json!({
            "state": "running",
            "output": "r1",
        }));

        // Assert
        assert!(parsed.is_err());
    }
}
