use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt, future::ready, stream};
use redis::AsyncCommands;
use telemetry_otlp::{Dependency, Outcome, counted_dependency_call};
use tokio::sync::watch;

use super::{MigrationCandidate, RelayInfo, RelayRouteRegistry, Route};
use crate::modules::observability::stats_export_task::unix_millis_now;
use crate::modules::{
    domain::track_key::{TrackKey, TrackNamespace},
    namespace_registry::routes::NamespaceRoute,
};

/// Counts `command`, one operation on the registry, by whether it succeeded.
async fn counted<T>(command: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    counted_dependency_call(Dependency::Redis, command, |result| outcome(result.is_ok())).await
}

fn outcome(succeeded: bool) -> Outcome {
    if succeeded {
        Outcome::Ok
    } else {
        Outcome::Error
    }
}

pub(crate) struct RedisRelayRouteRegistry {
    relay: RelayInfo,
    public_host: String,
    migration_target: AtomicBool,
    draining: AtomicBool,
    client_sessions: watch::Receiver<usize>,
    connection: redis::aio::ConnectionManager,
    owned_routes: tokio::sync::Mutex<HashSet<String>>,
}

impl RedisRelayRouteRegistry {
    const RELAY_TTL_SECONDS: u64 = 15;
    const ROUTE_TTL_SECONDS: u64 = 15;
    const ROUTE_REFRESH_CHUNK: usize = 500;
    const ACTIVE_STATUS: &str = "active";
    const DRAINING_STATUS: &str = "draining";
    const PUBLISHER_NAMESPACE_KEY_PREFIX: &str = "route:publisher:namespace:";
    const RELAY_KEY_PREFIX: &str = "relay:";

    pub(crate) async fn connect(
        redis_url: &str,
        relay: RelayInfo,
        public_host: String,
        client_sessions: watch::Receiver<usize>,
    ) -> anyhow::Result<Arc<Self>> {
        let client = redis::Client::open(redis_url)?;
        let registry = counted(async {
            let connection = redis::aio::ConnectionManager::new(client).await?;
            let registry = Arc::new(Self {
                relay,
                public_host,
                migration_target: AtomicBool::new(true),
                draining: AtomicBool::new(false),
                client_sessions,
                connection,
                owned_routes: tokio::sync::Mutex::new(HashSet::new()),
            });
            registry.register_relay().await?;
            Ok(registry)
        })
        .await?;
        registry.spawn_heartbeat();
        Ok(registry)
    }

    fn status(&self) -> &'static str {
        if self.draining.load(Ordering::SeqCst) {
            Self::DRAINING_STATUS
        } else {
            Self::ACTIVE_STATUS
        }
    }

    fn spawn_heartbeat(self: &Arc<Self>) {
        let registry = self.clone();
        tokio::task::Builder::new()
            .name("Relay Redis Heartbeat")
            .spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
                loop {
                    interval.tick().await;
                    registry.heartbeat().await;
                }
            })
            .expect("failed to spawn relay redis heartbeat");
    }

    /// Counted as one call, failed when a write fails or a lost route is not
    /// restored.
    async fn heartbeat(&self) {
        let beat = async {
            let registered = self.register_relay().await;
            if let Err(err) = &registered {
                tracing::warn!(error = ?err, relay_id = %self.relay.relay_id, "failed to refresh relay heartbeat");
            }
            let refreshed = self.refresh_owned_routes().await;
            if let Err(err) = &refreshed {
                tracing::warn!(error = ?err, relay_id = %self.relay.relay_id, "failed to refresh owned routes");
            }
            registered.is_ok() && refreshed.unwrap_or(false)
        };
        counted_dependency_call(Dependency::Redis, beat, |succeeded| outcome(*succeeded)).await;
    }

    async fn register_relay(&self) -> anyhow::Result<()> {
        let relay = &self.relay;
        let mut connection = self.connection.clone();
        let key = Self::relay_key(&relay.relay_id);
        let client_sessions = self.client_sessions.borrow().to_string();
        // `migration_candidates` leaves out a relay without a public host.
        let public_host = if self.migration_target.load(Ordering::SeqCst) {
            self.public_host.as_str()
        } else {
            ""
        };
        let _: () = connection
            .hset_multiple(
                &key,
                &[
                    ("relay_id", relay.relay_id.as_str()),
                    ("host", relay.host.as_str()),
                    ("port", &relay.port.to_string()),
                    ("public_host", public_host),
                    ("client_sessions", &client_sessions),
                    ("status", self.status()),
                    ("updated_at", &unix_millis_now().to_string()),
                ],
            )
            .await?;
        let _: () = connection
            .expire(key, Self::RELAY_TTL_SECONDS as i64)
            .await?;
        Ok(())
    }

    fn parse_relay_info(relay_id: &str, values: &HashMap<String, String>) -> Option<RelayInfo> {
        let host = values.get("host")?.clone();
        let port = values.get("port")?.parse::<u16>().ok()?;
        Some(RelayInfo {
            relay_id: relay_id.to_string(),
            host,
            port,
        })
    }

    /// `false` when a route lost from Redis could not be restored.
    async fn refresh_owned_routes(&self) -> anyhow::Result<bool> {
        let mut all_restored = true;
        let keys: Vec<String> = self.owned_routes.lock().await.iter().cloned().collect();
        let mut connection = self.connection.clone();
        for chunk in keys.chunks(Self::ROUTE_REFRESH_CHUNK) {
            let mut pipe = redis::pipe();
            for key in chunk {
                pipe.hexists(key, &self.relay.relay_id)
                    .expire(key, Self::ROUTE_TTL_SECONDS as i64)
                    .ignore();
            }
            let still_registered: Vec<bool> = pipe.query_async(&mut connection).await?;

            for (key, still_registered) in chunk.iter().zip(still_registered) {
                if still_registered {
                    continue;
                }
                // Held across the script, or a route withdrawn since the copy
                // above would come back.
                let owned_routes = self.owned_routes.lock().await;
                if !owned_routes.contains(key) {
                    continue;
                }
                match self.invoke_register_script(key).await {
                    Ok(()) => tracing::warn!(route_key = %key, "restored route lost from redis"),
                    Err(err) => {
                        all_restored = false;
                        tracing::warn!(error = ?err, route_key = %key, "failed to restore route lost from redis")
                    }
                }
            }
        }
        Ok(all_restored)
    }

    /// SCAN rather than KEYS, which blocks Redis for the whole keyspace. SCAN
    /// may return a key twice, hence the set.
    async fn scan_keys(&self, pattern: String) -> anyhow::Result<HashSet<String>> {
        let mut connection = self.connection.clone();
        let mut keys = HashSet::new();
        let mut cursor = 0u64;
        loop {
            let (next, page): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(1000)
                .query_async(&mut connection)
                .await?;
            keys.extend(page);
            if next == 0 {
                return Ok(keys);
            }
            cursor = next;
        }
    }

    async fn find_active_routes(&self, key: String) -> anyhow::Result<Vec<RelayInfo>> {
        let mut connection = self.connection.clone();
        let route_statuses: HashMap<String, String> = connection.hgetall(&key).await?;

        let candidates: Vec<String> = route_statuses
            .into_iter()
            .filter(|(relay_id, status)| {
                relay_id != &self.relay.relay_id && status == Self::ACTIVE_STATUS
            })
            .map(|(relay_id, _)| relay_id)
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let mut pipe = redis::pipe();
        for relay_id in &candidates {
            pipe.hgetall(Self::relay_key(relay_id));
        }
        let relay_hashes: Vec<HashMap<String, String>> = pipe.query_async(&mut connection).await?;

        let mut routes = Vec::new();
        let mut expired = Vec::new();
        for (relay_id, values) in candidates.into_iter().zip(relay_hashes) {
            let Some(relay) = Self::parse_relay_info(&relay_id, &values) else {
                expired.push(relay_id);
                continue;
            };
            if values.get("status").map(String::as_str) == Some(Self::ACTIVE_STATUS) {
                routes.push(relay);
            }
        }
        // In one command: a relay can register again while another's route is removed.
        if !expired.is_empty() {
            let _: () = connection.hdel(&key, expired).await?;
        }
        Ok(routes)
    }

    async fn register_route(&self, key: String) -> anyhow::Result<()> {
        let mut owned_routes = self.owned_routes.lock().await;
        self.invoke_register_script(&key).await?;
        owned_routes.insert(key);
        Ok(())
    }

    async fn invoke_register_script(&self, key: &str) -> anyhow::Result<()> {
        let mut connection = self.connection.clone();
        let _: i64 = redis::Script::new(include_str!("scripts/upsert_route.lua"))
            .key(key)
            .arg(&self.relay.relay_id)
            .arg(Self::ROUTE_TTL_SECONDS)
            .invoke_async(&mut connection)
            .await?;
        Ok(())
    }

    async fn unregister_route(&self, key: &str) -> anyhow::Result<()> {
        let mut owned_routes = self.owned_routes.lock().await;
        owned_routes.remove(key);
        let mut connection = self.connection.clone();
        let _: () = connection.hdel(key, &self.relay.relay_id).await?;
        Ok(())
    }

    async fn scan_migration_candidates(&self) -> anyhow::Result<Vec<MigrationCandidate>> {
        let mut connection = self.connection.clone();
        let keys = self
            .scan_keys(format!("{}*", Self::RELAY_KEY_PREFIX))
            .await?;
        let mut relays = Vec::with_capacity(keys.len());
        for key in keys {
            let Some(relay_id) = key.strip_prefix(Self::RELAY_KEY_PREFIX) else {
                continue;
            };
            let values: HashMap<String, String> = connection.hgetall(&key).await?;
            relays.push((relay_id.to_string(), values));
        }
        Ok(Self::migration_candidates(&self.relay.relay_id, &relays))
    }

    async fn scan_namespace_publishers(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<Vec<(TrackNamespace, Vec<RelayInfo>)>> {
        let pattern = Self::publisher_namespace_pattern(track_namespace_prefix);
        let keys = self.scan_keys(pattern).await?;
        let lookups = keys.into_iter().filter_map(|key| {
            let track_namespace = key
                .strip_prefix(Self::PUBLISHER_NAMESPACE_KEY_PREFIX)
                .and_then(|track_namespace| track_namespace.parse::<TrackNamespace>().ok())
                .filter(|track_namespace| track_namespace.starts_with(track_namespace_prefix))?;
            Some(async move { anyhow::Ok((track_namespace, self.find_active_routes(key).await?)) })
        });
        stream::iter(lookups)
            .buffered(32)
            .try_filter(|(_, relays)| ready(!relays.is_empty()))
            .try_collect()
            .await
    }

    async fn run_find_namespace_subscribers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        let mut prefixes: Vec<TrackNamespace> = track_namespace.prefixes().collect();
        prefixes.reverse();
        let keys: Vec<String> = prefixes
            .iter()
            .map(Self::subscriber_namespace_key)
            .chain([Self::watched_namespace_key(track_namespace)])
            .collect();

        let script = redis::Script::new(include_str!("scripts/find_namespace_subscribers.lua"));
        let mut invocation = script.prepare_invoke();
        invocation.arg(&self.relay.relay_id);
        for key in &keys {
            invocation.key(key);
        }
        let raw: Vec<String> = invocation
            .invoke_async(&mut self.connection.clone())
            .await?;

        let mut routes = Vec::new();
        for chunk in raw.chunks(4) {
            let [relay_id, host, port_str, _active_status] = chunk else {
                continue;
            };
            let port = port_str
                .parse::<u16>()
                .map_err(|_| anyhow::anyhow!("invalid port in relay info: {port_str}"))?;
            routes.push(RelayInfo {
                relay_id: relay_id.clone(),
                host: host.clone(),
                port,
            });
        }

        Ok(routes)
    }

    fn relay_key(relay_id: &str) -> String {
        format!("{}{relay_id}", Self::RELAY_KEY_PREFIX)
    }

    fn migration_candidates(
        self_relay_id: &str,
        relays: &[(String, HashMap<String, String>)],
    ) -> Vec<MigrationCandidate> {
        relays
            .iter()
            .filter(|(relay_id, values)| {
                relay_id != self_relay_id
                    && values.get("status").map(String::as_str) == Some(Self::ACTIVE_STATUS)
            })
            .filter_map(|(relay_id, values)| {
                let public_host = values.get("public_host").filter(|host| !host.is_empty())?;
                let client_sessions = values
                    .get("client_sessions")
                    .and_then(|count| count.parse::<usize>().ok())
                    .unwrap_or(usize::MAX);
                Some(MigrationCandidate {
                    relay_id: relay_id.clone(),
                    public_host: public_host.clone(),
                    client_sessions,
                })
            })
            .collect()
    }

    fn publisher_namespace_key(track_namespace: &TrackNamespace) -> String {
        format!("{}{track_namespace}", Self::PUBLISHER_NAMESPACE_KEY_PREFIX)
    }

    /// Matches characters, not fields (`a-b*` also matches `a-bc`), so filter
    /// each key it returns with `TrackNamespace::starts_with`. The §1.5 form
    /// hex-encodes every glob metacharacter, so the prefix needs no escaping.
    fn publisher_namespace_pattern(track_namespace_prefix: &TrackNamespace) -> String {
        format!(
            "{}{track_namespace_prefix}*",
            Self::PUBLISHER_NAMESPACE_KEY_PREFIX
        )
    }

    fn publisher_track_key(track_key: &TrackKey) -> String {
        format!(
            "route:publisher:track:{}:{}",
            track_key.track_namespace, track_key.track_name
        )
    }

    fn subscriber_namespace_key(track_namespace_prefix: &TrackNamespace) -> String {
        format!("route:subscriber:namespace:{track_namespace_prefix}")
    }

    fn watched_namespace_key(track_namespace: &TrackNamespace) -> String {
        format!("route:subscriber:watched:{track_namespace}")
    }

    fn route_key(route: Route<'_>) -> String {
        match route {
            Route::Namespace(NamespaceRoute::Publisher(track_namespace)) => {
                Self::publisher_namespace_key(track_namespace)
            }
            Route::Namespace(NamespaceRoute::Subscriber(track_namespace_prefix)) => {
                Self::subscriber_namespace_key(track_namespace_prefix)
            }
            Route::Track(track_key) => Self::publisher_track_key(track_key),
            Route::Watched(track_namespace) => Self::watched_namespace_key(track_namespace),
        }
    }
}

#[async_trait]
impl RelayRouteRegistry for RedisRelayRouteRegistry {
    async fn withdraw_as_migration_target(&self) -> anyhow::Result<()> {
        self.migration_target.store(false, Ordering::SeqCst);
        // The client notices a lost connection, and opens a new one, only when
        // a command fails.
        counted(async {
            if self.register_relay().await.is_ok() {
                return Ok(());
            }
            self.register_relay().await
        })
        .await
    }

    async fn mark_draining(&self) -> anyhow::Result<()> {
        self.draining.store(true, Ordering::SeqCst);
        counted(self.register_relay()).await
    }

    async fn find_migration_candidates(&self) -> anyhow::Result<Vec<MigrationCandidate>> {
        counted(self.scan_migration_candidates()).await
    }

    async fn register(&self, route: Route<'_>) -> anyhow::Result<()> {
        counted(self.register_route(Self::route_key(route))).await
    }

    async fn unregister(&self, route: Route<'_>) -> anyhow::Result<()> {
        counted(self.unregister_route(&Self::route_key(route))).await
    }

    async fn find_active_namespace_publishers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        counted(self.find_active_routes(Self::publisher_namespace_key(track_namespace))).await
    }

    async fn find_active_track_publishers(
        &self,
        track_key: &TrackKey,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        counted(self.find_active_routes(Self::publisher_track_key(track_key))).await
    }

    async fn find_namespace_publishers_by_prefix(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> anyhow::Result<Vec<(TrackNamespace, Vec<RelayInfo>)>> {
        counted(self.scan_namespace_publishers(track_namespace_prefix)).await
    }

    async fn find_namespace_subscribers(
        &self,
        track_namespace: &TrackNamespace,
    ) -> anyhow::Result<Vec<RelayInfo>> {
        counted(self.run_find_namespace_subscribers(track_namespace)).await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        sync::Arc,
        time::Duration,
    };

    use telemetry_otlp::testing::take_dependency_calls;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        sync::{mpsc, watch},
    };

    use super::{Dependency, Outcome, RedisRelayRouteRegistry, RelayInfo, RelayRouteRegistry};
    use crate::modules::{cascading::route_registry::MigrationCandidate, test_support::ns};

    /// Speaks enough RESP to hand each command to the test, which decides when
    /// and what to reply. Replies go out in the order they are sent.
    struct ScriptedRedis {
        commands: mpsc::UnboundedReceiver<Vec<String>>,
        replies: mpsc::UnboundedSender<String>,
    }

    impl ScriptedRedis {
        async fn command(&mut self) -> Vec<String> {
            tokio::time::timeout(Duration::from_secs(10), self.commands.recv())
                .await
                .expect("no command reached redis")
                .expect("redis connection closed")
        }

        fn reply(&self, reply: &str) {
            self.replies.send(reply.to_string()).expect("writer alive");
        }
    }

    async fn registry_on_scripted_redis(
        owned_routes: &[&str],
    ) -> (Arc<RedisRelayRouteRegistry>, ScriptedRedis) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let (command_sender, commands) = mpsc::unbounded_channel();
        let (replies, mut reply_receiver) = mpsc::unbounded_channel::<String>();
        let setup_replies = replies.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            tokio::spawn(async move {
                while let Some(reply) = reply_receiver.recv().await {
                    write.write_all(reply.as_bytes()).await.unwrap();
                }
            });
            let mut read = BufReader::new(read);
            while let Some(command) = read_command(&mut read).await {
                if command[0] == "CLIENT" {
                    setup_replies.send("+OK\r\n".to_string()).unwrap();
                } else if command_sender.send(command).is_err() {
                    break;
                }
            }
        });
        let client = redis::Client::open(url).unwrap();
        let config = redis::aio::ConnectionManagerConfig::new().set_response_timeout(None);
        let connection = redis::aio::ConnectionManager::new_with_config(client, config)
            .await
            .unwrap();
        let registry = Arc::new(RedisRelayRouteRegistry {
            relay: RelayInfo {
                relay_id: "relay-self".to_string(),
                host: "localhost".to_string(),
                port: 4433,
            },
            public_host: "self.example:4433".to_string(),
            migration_target: true.into(),
            draining: Default::default(),
            client_sessions: watch::channel(0).1,
            connection,
            owned_routes: tokio::sync::Mutex::new(
                owned_routes.iter().map(|key| key.to_string()).collect(),
            ),
        });
        (registry, ScriptedRedis { commands, replies })
    }

    fn array(items: &[String]) -> String {
        format!("*{}\r\n{}", items.len(), items.concat())
    }

    fn bulk(value: &str) -> String {
        format!("${}\r\n{value}\r\n", value.len())
    }

    fn strings(values: &[&str]) -> String {
        array(&values.iter().map(|value| bulk(value)).collect::<Vec<_>>())
    }

    /// Answers one SCAN over two pages that both return `key`.
    async fn scan_returning_twice(redis: &mut ScriptedRedis, pattern: &str, key: &str) {
        for (cursor, next) in [("0", "7"), ("7", "0")] {
            assert_eq!(
                redis.command().await,
                ["SCAN", cursor, "MATCH", pattern, "COUNT", "1000"]
            );
            redis.reply(&array(&[bulk(next), strings(&[key])]));
        }
    }

    #[tokio::test]
    async fn a_namespace_scanned_twice_is_listed_once() {
        // Arrange
        let (registry, mut redis) = registry_on_scripted_redis(&[]).await;
        let find = tokio::spawn(async move {
            registry
                .find_namespace_publishers_by_prefix(&ns("APP"))
                .await
        });

        // Act
        scan_returning_twice(
            &mut redis,
            "route:publisher:namespace:APP*",
            "route:publisher:namespace:APP-a",
        )
        .await;
        assert_eq!(redis.command().await[0], "HGETALL");
        redis.reply(&strings(&["relay-b", "active"]));
        assert_eq!(redis.command().await, ["HGETALL", "relay:relay-b"]);
        redis.reply(&strings(&["host", "b", "port", "4433", "status", "active"]));

        // Assert
        let found = find.await.unwrap().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, ns("APP/a"));
        assert_eq!(found[0].1.len(), 1);
        assert_eq!(found[0].1[0].relay_id, "relay-b");
        assert_eq!(found[0].1[0].host, "b");
        assert_eq!(found[0].1[0].port, 4433);
    }

    #[tokio::test]
    async fn relay_hashes_of_a_route_are_fetched_in_one_pipeline() {
        // Arrange
        let (registry, mut redis) = registry_on_scripted_redis(&[]).await;
        let find = tokio::spawn(async move {
            registry
                .find_active_namespace_publishers(&ns("APP/a"))
                .await
        });

        // Act: every relay hash is sent before any reply comes back
        let route_lookup = redis.command().await;
        redis.reply(&strings(&[
            "relay-a", "active", "relay-b", "active", "relay-c", "active",
        ]));
        let mut relay_lookups = Vec::new();
        for _ in 0..3 {
            relay_lookups.push(redis.command().await);
        }
        for command in &relay_lookups {
            let key = &command[1];
            if key == "relay:relay-a" {
                redis.reply(&strings(&["host", "a", "port", "4433", "status", "active"]));
            } else {
                redis.reply(&strings(&["status", "active"]));
            }
        }
        let mut removal = redis.command().await;
        redis.reply(":2\r\n");
        let routes = find.await.unwrap().unwrap();

        // Assert: the relay with info is returned and the ones without are removed together
        assert_eq!(route_lookup, ["HGETALL", "route:publisher:namespace:APP-a"]);
        for command in &relay_lookups {
            assert_eq!(command[0], "HGETALL");
        }
        let relay_ids: HashSet<&str> = relay_lookups
            .iter()
            .map(|command| command[1].strip_prefix("relay:").unwrap())
            .collect();
        assert_eq!(relay_ids, HashSet::from(["relay-a", "relay-b", "relay-c"]));
        removal[2..].sort();
        assert_eq!(
            removal,
            [
                "HDEL",
                "route:publisher:namespace:APP-a",
                "relay-b",
                "relay-c"
            ]
        );
        let routes: Vec<String> = routes.into_iter().map(|relay| relay.relay_id).collect();
        assert_eq!(routes, ["relay-a"]);
    }

    #[tokio::test]
    async fn namespace_publisher_lookups_run_concurrently() {
        // Arrange
        let (registry, mut redis) = registry_on_scripted_redis(&[]).await;
        let find = tokio::spawn(async move {
            registry
                .find_namespace_publishers_by_prefix(&ns("APP"))
                .await
        });

        // Act: both namespace routes are looked up before one is answered
        let scan = redis.command().await;
        redis.reply(&array(&[
            bulk("0"),
            strings(&[
                "route:publisher:namespace:APP-a",
                "route:publisher:namespace:APP-b",
            ]),
        ]));
        let mut route_lookups = Vec::new();
        for _ in 0..2 {
            route_lookups.push(redis.command().await);
        }
        for _ in 0..2 {
            redis.reply(&strings(&["relay-b", "active"]));
        }
        let mut relay_lookups = Vec::new();
        for _ in 0..2 {
            relay_lookups.push(redis.command().await);
            redis.reply(&strings(&["host", "b", "port", "4433", "status", "active"]));
        }
        let found = find.await.unwrap().unwrap();

        // Assert: both route lookups run before one has an answer
        assert_eq!(
            scan,
            [
                "SCAN",
                "0",
                "MATCH",
                "route:publisher:namespace:APP*",
                "COUNT",
                "1000"
            ]
        );
        for command in &route_lookups {
            assert_eq!(command[0], "HGETALL");
        }
        assert_eq!(
            route_lookups
                .into_iter()
                .map(|command| command[1].clone())
                .collect::<HashSet<_>>(),
            HashSet::from([
                "route:publisher:namespace:APP-a".to_string(),
                "route:publisher:namespace:APP-b".to_string()
            ])
        );
        for command in relay_lookups {
            assert_eq!(command, ["HGETALL", "relay:relay-b"]);
        }
        let mut namespaces: Vec<_> = found
            .into_iter()
            .map(|(track_namespace, relays)| {
                assert_eq!(relays.len(), 1);
                assert_eq!(relays[0].relay_id, "relay-b");
                track_namespace
            })
            .collect();
        namespaces.sort();
        assert_eq!(namespaces, [ns("APP/a"), ns("APP/b")]);
    }

    #[tokio::test]
    async fn a_relay_scanned_twice_is_one_migration_candidate() {
        // Arrange
        let (registry, mut redis) = registry_on_scripted_redis(&[]).await;
        let find = tokio::spawn(async move { registry.find_migration_candidates().await });

        // Act
        scan_returning_twice(&mut redis, "relay:*", "relay:relay-b").await;
        assert_eq!(redis.command().await, ["HGETALL", "relay:relay-b"]);
        redis.reply(&strings(&["public_host", "b:4433", "status", "active"]));

        // Assert
        assert_eq!(find.await.unwrap().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_withdrawal_that_fails_once_still_leaves_the_relay_active_without_a_public_host() {
        // Arrange
        let (registry, mut redis) = registry_on_scripted_redis(&[]).await;

        // Act
        let withdraw = tokio::spawn(async move { registry.withdraw_as_migration_target().await });
        assert_eq!(redis.command().await[0], "HMSET");
        redis.reply("-ERR connection lost\r\n");
        let written = redis.command().await;
        redis.reply("+OK\r\n");
        assert_eq!(redis.command().await[0], "EXPIRE");
        redis.reply(":1\r\n");

        // Assert
        withdraw.await.unwrap().unwrap();
        assert_eq!(written[1], "relay:relay-self");
        let fields: HashMap<_, _> = written[2..]
            .chunks(2)
            .map(|field| (field[0].as_str(), field[1].as_str()))
            .collect();
        assert_eq!(fields["public_host"], "");
        assert_eq!(fields["status"], "active");
    }

    async fn read_command(read: &mut (impl AsyncBufReadExt + Unpin)) -> Option<Vec<String>> {
        async fn length(read: &mut (impl AsyncBufReadExt + Unpin)) -> Option<usize> {
            let mut line = String::new();
            read.read_line(&mut line).await.ok()?;
            line.get(1..)?.trim_end().parse().ok()
        }
        let mut command = Vec::new();
        for _ in 0..length(read).await? {
            let mut argument = vec![0; length(read).await? + 2];
            read.read_exact(&mut argument).await.ok()?;
            argument.truncate(argument.len() - 2);
            command.push(String::from_utf8(argument).ok()?);
        }
        Some(command)
    }

    #[tokio::test]
    async fn a_command_given_up_before_redis_answers_is_counted_as_an_error() {
        // Arrange: redis that never replies, as the drain's time limit meets it
        let (registry, _redis) = registry_on_scripted_redis(&[]).await;
        take_dependency_calls();

        // Act
        let answered =
            tokio::time::timeout(Duration::from_millis(100), registry.mark_draining()).await;

        // Assert
        assert!(answered.is_err());
        assert_eq!(
            take_dependency_calls(),
            [(Dependency::Redis, Outcome::Error)]
        );
    }

    async fn connect_registry(url: &str) -> anyhow::Result<Arc<RedisRelayRouteRegistry>> {
        let relay = RelayInfo {
            relay_id: "relay-self".to_string(),
            host: "localhost".to_string(),
            port: 4433,
        };
        let client_sessions = watch::channel(0).1;
        RedisRelayRouteRegistry::connect(
            url,
            relay,
            "self.example:4433".to_string(),
            client_sessions,
        )
        .await
    }

    #[tokio::test]
    async fn connecting_and_registering_at_start_count_as_one_call() {
        // Arrange: redis that accepts every command
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            while read_command(&mut read).await.is_some() {
                write.write_all(b"+OK\r\n").await.unwrap();
            }
        });
        take_dependency_calls();

        // Act: the heartbeat it starts has not run yet
        let connected = connect_registry(&url).await;

        // Assert
        assert!(connected.is_ok());
        assert_eq!(take_dependency_calls(), [(Dependency::Redis, Outcome::Ok)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_redis_that_cannot_be_reached_at_start_counts_one_error() {
        // Arrange: a port nothing listens on
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        drop(listener);
        take_dependency_calls();

        // Act
        let connected = connect_registry(&url).await;

        // Assert
        assert!(connected.is_err());
        assert_eq!(
            take_dependency_calls(),
            [(Dependency::Redis, Outcome::Error)]
        );
    }

    #[tokio::test]
    async fn a_heartbeat_that_cannot_restore_a_lost_route_is_counted_as_an_error() {
        // Arrange
        let (registry, mut redis) = registry_on_scripted_redis(&["route:a"]).await;
        take_dependency_calls();
        let heartbeat = tokio::spawn(async move { registry.heartbeat().await });

        // Act: both writes succeed, the route is gone and its restore fails
        for reply in ["+OK\r\n", ":1\r\n"] {
            redis.command().await;
            redis.reply(reply);
        }
        redis.command().await;
        redis.command().await;
        redis.reply(":0\r\n");
        redis.reply(":0\r\n");
        assert_eq!(redis.command().await[0], "EVALSHA");
        redis.reply("-ERR refused\r\n");
        heartbeat.await.unwrap();

        // Assert
        assert_eq!(
            take_dependency_calls(),
            [(Dependency::Redis, Outcome::Error)]
        );
    }

    #[tokio::test]
    async fn each_operation_is_counted_once_by_its_result() {
        // Arrange
        let (registry, mut redis) = registry_on_scripted_redis(&[]).await;
        take_dependency_calls();

        // Act: a heartbeat of two commands succeeds, then a lookup fails
        let heartbeat = tokio::spawn({
            let registry = registry.clone();
            async move { registry.heartbeat().await }
        });
        redis.command().await;
        redis.reply("+OK\r\n");
        redis.command().await;
        redis.reply(":1\r\n");
        heartbeat.await.unwrap();
        let lookup = tokio::spawn(async move {
            registry
                .find_active_namespace_publishers(&ns("APP/a"))
                .await
        });
        redis.command().await;
        redis.reply("-ERR unavailable\r\n");
        let found = lookup.await.unwrap();

        // Assert
        assert!(found.is_err());
        assert_eq!(
            take_dependency_calls(),
            [Outcome::Ok, Outcome::Error].map(|outcome| (Dependency::Redis, outcome))
        );
    }

    #[tokio::test]
    async fn a_route_withdrawn_during_a_refresh_is_not_restored() {
        // Arrange: the refresh waits for redis to answer
        let (registry, mut redis) = registry_on_scripted_redis(&["route:a"]).await;
        let mut refresh = tokio::spawn({
            let registry = registry.clone();
            async move { registry.refresh_owned_routes().await }
        });
        assert_eq!(redis.command().await, ["HEXISTS", "route:a", "relay-self"]);
        assert_eq!(redis.command().await[0], "EXPIRE");

        // Act: the route is withdrawn before the refresh learns it is missing
        let withdrawal = tokio::spawn({
            let registry = registry.clone();
            async move { registry.unregister_route("route:a").await }
        });
        assert_eq!(redis.command().await[0], "HDEL");
        redis.reply(":0\r\n");
        redis.reply(":0\r\n");
        redis.reply(":1\r\n");

        // Assert: the refresh finishes without registering it again
        withdrawal.await.unwrap().unwrap();
        tokio::select! {
            result = &mut refresh => assert!(result.unwrap().unwrap()),
            command = redis.command() => panic!("sent {command:?} for a withdrawn route"),
        }
    }

    #[tokio::test]
    async fn a_lost_route_is_restored_while_holding_off_withdrawals() {
        // Arrange
        let (registry, mut redis) = registry_on_scripted_redis(&["route:a"]).await;
        let refresh = tokio::spawn({
            let registry = registry.clone();
            async move { registry.refresh_owned_routes().await }
        });
        redis.command().await;
        redis.command().await;

        // Act
        redis.reply(":0\r\n");
        redis.reply(":0\r\n");
        let restore = redis.command().await;

        // Assert
        assert_eq!(restore[0], "EVALSHA");
        assert!(restore.contains(&"route:a".to_string()));
        assert!(registry.owned_routes.try_lock().is_err());
        redis.reply(":1\r\n");
        assert!(refresh.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn routes_are_refreshed_in_chunks() {
        // Arrange
        let keys: Vec<String> = (0..501).map(|index| format!("route:{index}")).collect();
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let (registry, mut redis) = registry_on_scripted_redis(&keys).await;
        let refresh = tokio::spawn(async move { registry.refresh_owned_routes().await });

        // Act / Assert: the second chunk is sent only after the first is answered
        for chunk in [500, 1] {
            for _ in 0..chunk {
                assert_eq!(redis.command().await[0], "HEXISTS");
                assert_eq!(redis.command().await[0], "EXPIRE");
            }
            assert!(redis.commands.try_recv().is_err());
            for _ in 0..chunk {
                redis.reply(":1\r\n");
                redis.reply(":1\r\n");
            }
        }
        refresh.await.unwrap().unwrap();
    }

    fn relay(status: &str, public_host: &str) -> HashMap<String, String> {
        HashMap::from([
            ("status".to_string(), status.to_string()),
            ("public_host".to_string(), public_host.to_string()),
        ])
    }

    fn loaded_relay(public_host: &str, client_sessions: usize) -> HashMap<String, String> {
        let mut values = relay("active", public_host);
        values.insert("client_sessions".to_string(), client_sessions.to_string());
        values
    }

    #[test]
    fn migration_candidates_are_the_other_active_relays_with_a_public_host() {
        // Arrange
        let relays = [
            ("relay-a".to_string(), relay("draining", "a.example:4433")),
            ("relay-b".to_string(), relay("active", "")),
            ("relay-c".to_string(), loaded_relay("c.example:4433", 3)),
            (
                "relay-self".to_string(),
                loaded_relay("self.example:4433", 0),
            ),
        ];

        // Act
        let candidates = RedisRelayRouteRegistry::migration_candidates("relay-self", &relays);

        // Assert
        assert_eq!(
            candidates,
            vec![MigrationCandidate {
                relay_id: "relay-c".to_string(),
                public_host: "c.example:4433".to_string(),
                client_sessions: 3,
            }]
        );
    }

    #[test]
    fn a_relay_without_a_client_session_count_counts_as_fully_loaded() {
        // Arrange
        let relays = [("relay-a".to_string(), relay("active", "a.example:4433"))];

        // Act
        let candidates = RedisRelayRouteRegistry::migration_candidates("relay-self", &relays);

        // Assert
        assert_eq!(candidates[0].client_sessions, usize::MAX);
    }

    #[test]
    fn publisher_namespace_pattern_hex_encodes_glob_metacharacters_of_the_prefix() {
        // Act / Assert
        assert_eq!(
            RedisRelayRouteRegistry::publisher_namespace_pattern(&ns(r"APP/a*b?c[d]e\f")),
            "route:publisher:namespace:APP-a.2ab.3fc.5bd.5de.5cf*"
        );
    }
}
