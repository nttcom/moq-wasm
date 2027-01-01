# Log Field Vocabulary

Shared by all agents.

Use only field names from this table; add new names here before using them:

| Field | Meaning |
| --- | --- |
| `session_id` | Session the event is about |
| `publisher_session_id` / `subscriber_session_id` | Both sessions of a track when both are involved |
| `session_peer` | `client` or `relay` |
| `app_id` | Application of the session's token |
| `expires_at` | Unix time a token expires |
| `expires_in_secs` | Seconds until a token expires, negative once it has |
| `client_id` | Browser page load ID sent with telemetry |
| `request_id` | Draft Request ID (not `subscribe_id`) |
| `message_type` | Control message type when not named in the message |
| `response` | Response message read for a request, formatted as `?response` |
| `track_namespace` / `track_name` | Track identifier (not `track_key` or `namespace`) |
| `video_track_name` / `audio_track_name` | Video and audio track names of one source when both are logged |
| `track_namespace_prefix` | `SUBSCRIBE_NAMESPACE` prefix |
| `media_source` | Broadcast source in a browser, named by video track (`camera`, `screen`, …) |
| `ready_state` | `MediaStreamTrack.readyState` (`live` or `ended`) |
| `call_id` / `direction` / `call_end_reason` | SIP gateway call ID, `outbound`/`inbound`, and end reason (`hangup`, `timeout`, `limit`, `gateway`, or SIP status) |
| `sip_call_id` / `sip_status` | SIP dialog Call-ID and response status |
| `bot_id` / `bot_type` / `bot_state` | Bot ID, type (`recorder`, …), and reported state (`running`, `finished`, …) |
| `recording_id` / `stop_reason` | Recorder recording ID and why it stopped (`SIGTERM`, `bot-dispatcher`, a limit) |
| `recorder_mode` | Mode of `recorder` that failed (`bot`, `composite`, `transcribe`, `serve`, …, `record`) |
| `passage_count` | Number of search passages indexed for a recording |
| `sampled_frame_count` / `kept_frame_count` / `indexed_frame_count` | Video frames sampled for visual search indexing, frames kept after near-duplicate filtering, and visual points indexed |
| `indexed_count` / `skipped_count` / `failed_count` | Recordings indexed, skipped, and failed by a search backfill |
| `result_count` | Number of recording groups a recording search returned |
| `deleted_before_ms` | Unix ms before which a search retention run deleted passages |
| `file_path` / `object_key` | Local file path and object storage key |
| `track_alias` | Track alias on the session |
| `group_id` / `subgroup_id` / `object_id` | Object Group ID, Subgroup ID, and Object ID |
| `forward` | Forward State set by a message or held by a subscription |
| `new_group_request` | `NEW_GROUP_REQUEST` value: largest known Group ID + 1, or `0` |
| `supported_versions` / `selected_version` | Versions offered by `CLIENT_SETUP` and picked by `SERVER_SETUP` |
| `moqt_version` | Negotiated draft of a session (`draft-14`, `draft-18`) |
| `peer_implementation` | A peer's `MOQT_IMPLEMENTATION` (SDK or service name and version), cut to 64 characters with control characters replaced |
| `error` | Failure, formatted as `%error` or `?error` |
| `dropped_records` | Telemetry records evicted before they were reported |
| `receive_buffer_bytes` | Receive buffer in bytes the OS granted a bound UDP socket (half of what Linux reports) |
| `memory_cache_bytes` | Bytes the cached and unfinished objects of all tracks count against the memory cap after an eviction pass |
| `is_relay` | Whether the token's app is a relay |
| `connect_id` | Random ID of one client transport open, shared by its dial attempts |
| `connect_attempt_id` | Random ID of one dial, logged by both ends (the initial destination connection ID on QUIC and WebTransport, an upgrade header on WebSocket) |
| `pending_phase_ms` | Milliseconds spent in the unfinished phase up to failure or cancellation |
| `pending_phase` | Phase a failed or cancelled connect, dial or accept was in (`dns`, `transport`, `quic_handshake`, …) |
| `start_offset_ms` | Milliseconds from the start of a transport open to the start of a dial attempt |
| `dns_ms` / `quic_handshake_ms` / `tcp_connect_ms` / `tls_handshake_ms` | Milliseconds a finished connect phase took |
| `web_transport_connect_ms` / `web_transport_accept_ms` / `web_transport_respond_ms` | Milliseconds of the client's WebTransport CONNECT, the server's wait for it, and its response |
| `web_socket_upgrade_ms` / `qmux_setup_ms` | Milliseconds of the WebSocket upgrade and of the QMux transport parameter exchange |
| `outcome` | Request result (`ok`, `rejected`, `timeout`, `failed`), transport open, dial or accept result (`ok`, `failed`, `cancelled`) or service call result (`relay.vts.verify`: `verified`/`unauthorized`/`unavailable`; `vts.request`: `verified`/`malformed_token`/`unknown_app`/`invalid_signature`) |
| `relay_hostname` | Relay host on every root span (carried on each stdout line) |
| `url` / `fallback_url` | Connection URL and `wss://` fallback URL |
| `retry_delay_ms` | Milliseconds before the next retry attempt |
| `attempt` | 1-based attempt number of a retried request |
| `http_status` | HTTP response status from a service the process calls |
| `service` | Service a request was sent to (`ASR`, `embedding`, `recorder`) |
| `encoding` | RTP encoding name of an RTSP or RTP stream (`H264`, `MPEG4-GENERIC`, …) |
| `profile_token` / `profile_name` | ONVIF media profile token and name |
| `soap_operation` / `ptz_command` / `ptz_limits` | ONVIF SOAP operation, received PTZ command, and the camera's pan/tilt limits |
| `transport` | Opened transport: `QUIC`, `WebTransport`, or `WebSocket` |
| `remote_address` / `previous_remote_address` | Peer address (or SIP trunk TLS address) and the address replaced on migration |
| `duration_ms` | Milliseconds from writing a request to receiving its response |
| `timeout_ms` | Milliseconds the relay holds a `SUBSCRIBE` for a publisher: the requested `RENDEZVOUS_TIMEOUT` capped by the relay (draft-18 §10.2.6) |
| `wasm_load_wait_ms` | Milliseconds `MoqSession.connect` waited for wasm to load |
| `driver` | Namespace driving a robot relative to its room (`operators/<id>`, `bots/policy`); omitted when idle |
| `hold_reason` | Why a robot holds still: `stale` (no driver or no fresh action) or `session` (relay session ended) |
| `control_reason` | Robot `control` record reason: `action`, `left`, `stale`, or `episode` |
| `episode_id` | Robot's open episode ID |
| `loop_latency_ms` | `now − basis` of an applied robot action (ms from observation to arrival on robot clock) |
| `listen_address` | Bound address a listener listens on (`host:port`) |
| `listen_port` / `inner_listen_port` | Bound listening port, and the relay's inner QUIC listening port |
| `relay_id` | This relay's ID |
| `peer_relay_id` / `peer_relay_host` / `peer_relay_port` | Another relay's ID, host, and port (a session peer, an upstream relay, or a dialed relay) |
| `token_relay_id` | Relay ID named by `AUTH_RELAY_TOKEN` |
| `app_count` | Number of apps in the loaded registry, or moved by one change |
| `registry_part` | Part of the registry a reading service left out as invalid (`app`, `phone`, `phone_number`, `stream_key`) |
| `project_id` / `member_role` | Console project ID, and a member's role in it (`Owner` or `Member`) |
| `stream_key_id` | Ingest stream key ID (`sk_…`; public, unlike its secret) |
| `rtmp_app` | RTMP application name |
| `rtmp_command` | RTMP AMF0 command name received from the publisher |
| `publish_mode` | RTMP publish mode (`Live`, `Record`, `Append`) |
| `rtmp_message_type_id` / `payload_bytes` | RTMP message type ID and payload size in bytes of an unhandled message |
| `recording_content` | Broadcast content a recording selects (`Camera`, `ScreenShare`) |
| `file_paths` | Local file paths of a recording's segments |
| `video_codec` | Video codec identifier of a catalog track or RTMP stream |
| `width` / `height` | Video frame width and height in pixels of an ingested source |
| `rendition` / `renditions` | Rendition name, or every rendition name, of an ingested video source |
| `media_kind` | RTP media kind (`Video` or `Audio`) |
| `packet_count` / `discontinuity_count` | Transport packets received on a stream, and discontinuities observed |
| `rx_loss` / `rx_dropped` / `rx_retransmit` | SRT receiver packet counts: lost, dropped, and retransmitted |
| `sender_restarted` | Whether an RTP sender restarted with a new SSRC |
| `capture_origin_us` | Capture origin timestamp in microseconds of a recorded file |
| `subscription_expires` | `Expires` value from an upstream `SUBSCRIBE_OK` (`0` when absent) |
| `malformed_track` | Whether the upstream refusal was `MALFORMED_TRACK` |
| `subscription_request_id` | Request ID of the subscription a `SUBSCRIBE_UPDATE` or joining `FETCH` targets |
| `upstream_request_id` | Request ID a publisher assigned to the relay's upstream `SUBSCRIBE` or `FETCH` |
| `upstream_relay_id` | Relay ID of the upstream publisher of a forwarded request |
| `current_delivery_control` / `requested_delivery_control` | Subscription delivery control before an update, and the one the update requests |
| `event_type` | `MoqtSessionEvent` kind of a `relay.session.event` span |
| `session_event` | Session event the relay does not handle, formatted as `?event` |
| `content_exists` | `Content Exists` parameter of a `PUBLISH` |
| `group_order` | `Group Order` of a `PUBLISH` or `SUBSCRIBE` |
| `filter_type` | `FilterType` of a `SUBSCRIBE` or `SUBSCRIBE_UPDATE` (`None` when unchanged) |
| `subscriber_priority` | `Subscriber Priority` of a `SUBSCRIBE` or `SUBSCRIBE_UPDATE` |
| `fetch_params` | `FetchParams` of a `FETCH` |
| `new_session_uri` | New Session URI sent in `GOAWAY` |
| `new_track_namespace_prefix` | New prefix requested by a `SUBSCRIBE_NAMESPACE` update |
| `interest` | `NamespaceInterest` of a `SUBSCRIBE_NAMESPACE` or update |
| `namespace_subscription` | `SUBSCRIBE_NAMESPACE` subscription state (interest, peer, forward) |
| `released_upstream_subscriptions` | Upstream subscriptions released when a downstream subscription ended |
| `stream_count` | `PUBLISH_DONE` Stream Count (streams opened, or 2^62-1 when unknown) |
| `route_key` | Route registry key of a namespace or track route |
| `table_name` | ClickHouse table name being created or rebuilt |
| `elapsed_ms` | Milliseconds an operation took |
| `lag_ms` | Milliseconds a consumer is behind (the decode backlog of a browser video decoder) |
| `otlp_metrics` / `otlp_logs` / `otlp_traces` | Whether OTLP metrics, logs, and traces export is configured |
| `token_verification` | Whether VTS token verification is configured |
| `client_sessions` / `relay_sessions` | Client and relay-peer session counts (at drain start) |
| `remaining_client_sessions` | Client sessions still connected when the drain timeout expired |
| `migration_targets` | Migration target hosts of a drain with the client sessions sent to each (`host=count,...`; `""` when none) |
| `drain_timeout_secs` | Shutdown drain timeout in seconds |
| `track_count` | Number of tracks a departing upstream relay fed |
| `disk_cache_dir` / `disk_cache_max_bytes` | Disk cache directory and byte limit |
| `dropped_objects` | Objects left in memory because the disk cache write queue was full |
| `object_count` | Objects served to a `FETCH`, or stored so far in a recorded track |
| `pending_objects` | Objects buffered for track aliases not yet registered |
| `lagged_messages` | Broadcast messages skipped by a lagging receiver |
| `error_code` | MoQT request or termination error code |
| `exit_code` | Process exit code a Cloud Run service bot reports when its stream ends |
| `error_reason` | Reason phrase sent with a MoQT error or rejection |
| `transport_close` | How a transport connection closed |
| `publish_done_status_code` | `PUBLISH_DONE` status code |
| `last_location` | Last `Location` of a range a `FETCH` reports as unknown |
| `start_location` | First `Location` of the range a `FETCH` sent again asks for |
| `http.request.method` / `url.path` / `http.response.status_code` | HTTP request method, path, and response status of a request span (OpenTelemetry semantic conventions) |
| `sdp_port` | RTP port of an SDP media section that is not bridged |
| `key_id` | Secure Object Key ID (draft-ietf-moq-secure-objects-01 §4.1) |
| `queued` / `capacity` | Entries waiting in a publish queue, and the number it holds |
| `dropped_video` / `dropped_audio` | Video and audio samples a full publish queue dropped |
| `pts_us` / `nearest_source_keyframe_us` | Presentation time of a media sample, and of the source keyframe nearest to it, in microseconds |
| `pad` | GStreamer pad name |
| `exit_status` | Exit status of a job process started locally |
| `service_name` / `resource_attributes` | OpenTelemetry service name and resource attributes of the process |
| `otlp_protocol` | OTLP export protocol |
