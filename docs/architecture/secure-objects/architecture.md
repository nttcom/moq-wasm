# `secure-objects` Architecture

## Status
Living document. Update alongside any change to the `secure-objects` crate, `broadcast` E2EE wiring, SDK key APIs, or wire format.

## Scope
End-to-end encryption (E2EE) of MoQT objects per `docs/spec/draft-ietf-moq-secure-objects-01.txt` and `docs/spec/draft-ietf-moq-loc-04.txt` (§3.1, §5), so that neither relays nor any server operated by us (recorder, bots, media/SIP gateways) can read media payloads, sensitive LOC properties, event timelines, or MSF catalogs. Only endpoints hold keys.

- **`crates/secure-objects`** — pure protect/unprotect operations, key types, HKDF key/salt derivation, AEAD limit accounting, and draft-18 Immutable / Encrypted Properties framing over `moqt` object types. Uses RustCrypto `aes-gcm` + `hkdf` + `sha2` on every target including `wasm32-unknown-unknown` ([aes-gcm.md](../decisions/aes-gcm.md)).
- **`crates/broadcast`** — owns per-namespace keys (`NamespaceKeys`), calls `protect` on send and `unprotect` on receive across catalog, LOC media, CMAF siblings, media timelines, and offered event timelines.
- **SDKs (`sdk/js`, `sdk/python`, `sdk/rust`)** — all three expose key configuration and rotation on top of `broadcast::NamespaceKeys`, sharing one crypto path.

### Threat Model & Key Distribution Boundary
- **Untrusted infrastructure**: Relays (`services/relay`) and all our own servers (`recorder`, `egress-gateway`, `sip-gateway`, `ingest-gateway`, AI bots, `live-translate`) are untrusted and never receive room keys. Relays remain payload-opaque and perform no cryptographic operations.
- **What is protected**: Every object payload (video, audio, CMAF fragments, `catalog`, `<video>_timeline`, `chat`, and custom event timelines) and sensitive LOC properties (`AUDIO_LEVEL`, `VIDEO_CONFIG`) are end-to-end encrypted and authenticated. Group ID, Object ID, Publisher Priority, Full Track Name (via HKDF), Key ID, and visible LOC timing properties (`TIMESTAMP`, `TIMESCALE`) are end-to-end authenticated.
- **What remains visible to relays**: Track Namespace, Track Name, Group ID, Object ID, Subgroup ID, Publisher Priority, Key ID, LOC `TIMESTAMP`/`TIMESCALE`, and ciphertext sizes (padding is deferred).
- **Step 1 key distribution**: Applications supply per-namespace key sets (`Key ID -> TrackBaseKey`, plus an active send `Key ID`) and rotate by adding a new `Key ID`. MLS is a later step that feeds the same `NamespaceKeySet` / `NamespaceKeys` input; `secure-objects` and `broadcast` stay unaware of MLS.

## End-to-End Flow

```mermaid
flowchart LR
    subgraph Publisher["Publisher Endpoint (SDK)"]
        AppPub["App supplies NamespaceKeys"] --> MediaPub["MediaSource / Catalog / EventTimeline"]
        MediaPub -->|"Plaintext payload + flat LOC headers"| BroadcastPub["broadcast::ConnectedRelay"]
        BroadcastPub -->|"Partition LOC + protect(location, priority)"| SecPub["secure-objects::protect"]
        SecPub -->|"Ciphertext + 0x0B(KeyID, Timestamp, Timescale)"| Origin["moqt::OriginalPublisher (write_transform)"]
    end

    Origin -->|"MoQT draft-18 (TLS HBH)"| Relay["services/relay (payload-opaque cache & forward)"]

    subgraph Subscriber["Subscriber Endpoint (SDK)"]
        Relay -->|"MoQT draft-18 (unchanged 0x0B & priority)"| MoqSub["moqt::TrackReader / client::Subscription"]
        MoqSub -->|"ReceivedObject (with publisher_priority)"| BroadcastSub["broadcast::unprotect_object"]
        AppSub["App supplies NamespaceKeys"] --> BroadcastSub
        BroadcastSub -->|"unprotect + flatten 0x0B & 0x0A"| SecSub["secure-objects::unprotect"]
        SecSub -->|"Plaintext payload + flat LOC headers"| Consumer["Catalog / LocDemuxer / LivePlayer / EventTimeline"]
    end
```

## 1. Wire Format & Draft-01 Pinning

### Cipher Suite
Only `0x0004` (`AES_128_GCM_SHA256_128`: `Nh = 32`, `Nk = 16`, `Nn = 12`, `Nt = 16`) is implemented in v1 (required by `draft-ietf-moq-secure-objects-01` §7.2 and `draft-ietf-moq-loc-04` §3.1.4). Each key carries its `CipherSuite`, so adding `0x0001`–`0x0003` or `0x0005` later changes no public API.

### LOC Property Placement
Per `draft-ietf-moq-loc-04` §3.1 and §5 (constants in `crates/mediapack/src/loc/object.rs`):

| Property | ID | Wire Placement | Visibility & Protection |
| --- | --- | --- | --- |
| Secure Object Key ID | `0x02` | Inside Immutable Properties (`0x0B`) | Visible to relays, authenticated in AAD |
| Timescale | `0x08` | Inside Immutable Properties (`0x0B`) | Visible to relays, authenticated in AAD |
| Timestamp | `0x10` | Inside Immutable Properties (`0x0B`) | Visible to relays, authenticated in AAD |
| Audio Level | `0x0C` | Inside Encrypted Properties List (`0x0A`) | Encrypted & authenticated in AEAD plaintext |
| Video Config | `0x0D` | Inside Encrypted Properties List (`0x0A`) | Encrypted & authenticated in AEAD plaintext |
| Other mutable headers (e.g. `0x3C` Prior Group ID Gap) | — | Top-level mutable `ExtensionHeaders` | Visible, mutable by transport/relay, outside AAD |

Catalog, media timeline, CMAF, and event timeline objects carry no LOC properties; their `0x0B` Immutable Properties contain only Key ID (`0x02`) and their AEAD plaintext omits the `0x0A` Encrypted Properties List.

### Wire Encoding & Draft-01 Errata Resolution
`draft-ietf-moq-secure-objects-01` normatively references `draft-ietf-moq-transport-18` (§8.1). Two internal inconsistencies exist between the draft prose and Appendix B's sample vectors:
1. Appendix B.3/B.4 encodes property types as 16-bit big-endian integers with length-prefixed values (e.g. Key ID 7 as `00 02 01 07`), and §3.3.3 step 4 mentions a 16-bit property type. That framing is **not** valid MoQT draft-18 `Key-Value-Pair` encoding: placing `00 02 01 07` inside `0x0B` fails `draft18::messages::has_malformed_immutable_properties` (`MALFORMED_TRACK`) because `0x00` is parsed as even key `0` with value `2`, followed by truncated odd key `1`.
2. §4.3 defines Padding Property `Length (16)` (2-byte big-endian), while §4.3.1 prose refers to a 4-byte length.

`secure-objects` pins the exact wire format as follows so endpoints interoperate with compliant draft-18 relays:
- **Serialized Full Track Name (§3.3.1)**: draft-18 `vi64` count of namespace fields, each field as `vi64(len) || bytes`, followed by `vi64(track_name.len()) || track_name_bytes`. Matches Appendix B.1 byte-for-byte.
- **HKDF Key & Salt Derivation (§3.7)**: `moq_secret = HKDF-Extract("", track_base_key)`; `moq_key_label = "MOQ 1.0 Secure Objects Secret key " || serialized_full_track_name || cipher_suite(u16 BE) || key_id(u64 BE)`; `moq_salt_label = "MOQ 1.0 Secret salt " || serialized_full_track_name || cipher_suite(u16 BE) || key_id(u64 BE)`. Matches Appendix B.2 byte-for-byte.
- **CTR & Nonce (§3.6, §3.8)**: `ctr = group_id(u64 BE) || object_id(u32 BE)` (12 bytes); `nonce = ctr XOR moq_salt`. Matches Appendix B.3 byte-for-byte.
- **Immutable Properties (`0x0B`) & AAD (§3.5, §4.1)**: Exactly one `KeyValuePair { key: 0x0B, value: Odd(immutable_bytes) }` in the object's `ExtensionHeaders`. `immutable_bytes` is a draft-18 delta-encoded `Key-Value-Pair` sequence sorted by ascending key, starting with Key ID (`0x02`, even `vi64`), followed by any immutable LOC properties (`0x08`, `0x10`). `SECURE_OBJECT_AAD = group_id(u64 BE) || object_id(u32 BE) || publisher_priority(u8) || immutable_bytes`.
- **Plaintext & Encrypted Properties List (§3.3.2, §4.2)**: `pt = vi64(original_payload.len()) || original_payload`, optionally followed (when non-empty) by `vi64(0x0A) || vi64(inner.len()) || inner`, where `inner` is a draft-18 delta-encoded `Key-Value-Pair` sequence sorted by ascending key (`0x0C`, `0x0D`).
- **Padding Property (`0x32`, §4.3)**: Publishers do not emit padding in v1. On receive, if the last entry in `inner` resolves to key `0x32`, `unprotect` reads a 2-byte big-endian `u16` length (per §4.3 struct definition), skips that many bytes without inspecting them, and rejects trailing bytes as `MalformedPlaintext`.
- **Test vectors**: Unit tests verify Appendix B.1, B.2, B.3 (CTR/nonce), and B.4 (at the raw-AAD/raw-plaintext AEAD core) verbatim, plus `proptest` round-trip and tamper tests over the full draft-18 `0x0B`/`0x0A` framing.

## 2. Data Shapes (`crates/secure-objects`)

### Key Types
Illegal states (wrong key length for a cipher suite, dangling active send Key ID, accidental key logging) are unrepresentable:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyId(u64);

impl KeyId {
    pub const fn new(id: u64) -> Self { Self(id) }
    pub const fn get(self) -> u64 { self.0 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CipherSuite {
    Aes128GcmSha256_128 = 0x0004,
}

impl CipherSuite {
    pub const fn id(self) -> u16;
    pub fn from_id(id: u16) -> Option<Self>;
    pub const fn key_len(self) -> usize;         // 16
    pub const fn nonce_len(self) -> usize;       // 12
    pub const fn tag_len(self) -> usize;         // 16
    pub const fn max_encryptions(self) -> u64;   // 1 << 23 (draft-irtf-cfrg-aead-limits)
    pub const fn max_decrypt_failures(self) -> u64; // 1 << 36
}

/// Carries both the cipher suite and exact-length key material.
/// Custom `Debug` prints `[REDACTED]`; `Drop` zeroizes the key bytes.
#[derive(Clone)]
#[non_exhaustive]
pub enum TrackBaseKey {
    Aes128GcmSha256_128([u8; 16]),
}

impl TrackBaseKey {
    pub fn from_bytes(suite: CipherSuite, bytes: &[u8]) -> Result<Self, KeyError>;
    pub const fn suite(&self) -> CipherSuite;
}

/// Per-namespace key set (draft §3.2).
/// Invariant: whenever `send_key_id` is `Some(id)`, `id` is present in `keys`.
#[derive(Clone, Debug)]
pub struct NamespaceKeySet {
    keys: BTreeMap<KeyId, TrackBaseKey>,
    send_key_id: Option<KeyId>,
}

impl NamespaceKeySet {
    /// Publisher (or bidirectional) key set with a guaranteed-present send key.
    pub fn new(send_key_id: KeyId, key: TrackBaseKey) -> Self;
    /// Receive-only key set with no send key.
    pub fn receive_only() -> Self;
    /// Adds or replaces a decryption key without changing the active send key.
    pub fn add_key(&mut self, key_id: KeyId, key: TrackBaseKey);
    /// Atomically adds `key_id` and switches the active send key to it; retains prior keys for in-flight decryption.
    pub fn rotate_send_key(&mut self, key_id: KeyId, key: TrackBaseKey);
    /// Switches the active send key to an already-present `key_id`.
    pub fn set_send_key(&mut self, key_id: KeyId) -> Result<(), KeyError>;
    /// Removes a retired key; refuses to remove the active send key.
    pub fn remove_key(&mut self, key_id: KeyId) -> Result<(), KeyError>;
    pub fn send_key(&self) -> Option<(KeyId, &TrackBaseKey)>;
    pub fn get(&self, key_id: KeyId) -> Option<&TrackBaseKey>;
}
```

### Derived Track Context & AEAD Invocation Limits (§6.3)
`DerivedTrackKey` caches the HKDF-derived `moq_key` (as a pre-expanded `Aes128Gcm` key schedule) and 12-byte `moq_salt` per `(TrackNamespace, TrackName, KeyId)`, plus atomic counters (`encryptions: AtomicU64`, `decrypt_failures: AtomicU64`).
- Before encrypting, `DerivedTrackKey` checks `encryptions < suite.max_encryptions()` (`2^23` ≈ 8.39M objects per track per key: ~77 h at 30 fps video or ~46 h at 50 fps audio). At 75% it emits a one-time `WARN`; at 100% it returns `ProtectError::AeadLimitReached`.
- On failed decryption, `DerivedTrackKey` increments `decrypt_failures`; once it reaches `suite.max_decrypt_failures()` (`2^36`), further decryptions under that key return `UnprotectError::AeadLimitReached`.

### Protect / Unprotect Signatures & Error Enums

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectMetadata {
    pub location: moqt::object::Location,
    pub publisher_priority: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedObject {
    pub extension_headers: moqt::object::ExtensionHeaders,
    pub payload: bytes::Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnprotectedObject {
    pub key_id: KeyId,
    pub payload: bytes::Bytes,
    pub mutable_headers: moqt::object::ExtensionHeaders,
    /// Decoded from `0x0B`, excluding Key ID (`0x02`).
    pub immutable_properties: Vec<moqt::object::KeyValuePair>,
    /// Decoded from `0x0A`, excluding any trailing Padding (`0x32`).
    pub encrypted_properties: Vec<moqt::object::KeyValuePair>,
}

impl UnprotectedObject {
    /// Merges mutable, immutable (without Key ID), and encrypted properties into
    /// flat `ExtensionHeaders` so existing LOC readers work unchanged.
    pub fn into_flat_extension_headers(self) -> (moqt::object::ExtensionHeaders, bytes::Bytes);
}

#[derive(Debug, Clone, Default)]
pub struct PartitionedHeaders {
    pub mutable: moqt::object::ExtensionHeaders,
    pub immutable: Vec<moqt::object::KeyValuePair>,
    pub encrypted: Vec<moqt::object::KeyValuePair>,
}

/// Splits flat LOC headers per LOC §3.1:
/// `0x0C` (Audio Level) and `0x0D` (Video Config) -> `encrypted`;
/// `0x08` (Timescale) and `0x10` (Timestamp) -> `immutable`;
/// all other pairs -> `mutable`.
pub fn partition_loc_headers(headers: moqt::object::ExtensionHeaders) -> PartitionedHeaders;

/// Returns `true` if `headers` contains an `0x0B` Immutable Properties block carrying Key ID (`0x02`).
pub fn has_key_id(headers: &moqt::object::ExtensionHeaders) -> bool;

/// Pure one-shot protect (derives key/salt per call). Used by tests and `DerivedTrackKey`.
pub fn protect(
    namespace: &moqt::TrackNamespace,
    track_name: &moqt::TrackName,
    key_id: KeyId,
    base_key: &TrackBaseKey,
    metadata: ObjectMetadata,
    mutable_headers: moqt::object::ExtensionHeaders,
    immutable_properties: &[moqt::object::KeyValuePair],
    encrypted_properties: &[moqt::object::KeyValuePair],
    payload: &[u8],
) -> Result<ProtectedObject, ProtectError>;

/// Pure one-shot unprotect (derives key/salt per call).
pub fn unprotect(
    namespace: &moqt::TrackNamespace,
    track_name: &moqt::TrackName,
    keys: &NamespaceKeySet,
    metadata: ObjectMetadata,
    extension_headers: &moqt::object::ExtensionHeaders,
    ciphertext: &[u8],
) -> Result<UnprotectedObject, UnprotectError>;
```

`DerivedTrackKey` exposes `protect_with_cache` and `unprotect_with_cache` with the same inputs/outputs to avoid per-object HKDF on the media hot path.

```rust
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum KeyError {
    #[error("invalid key length for {suite:?}: expected {expected} bytes, got {actual}")]
    InvalidKeyLength { suite: CipherSuite, expected: usize, actual: usize },
    #[error("key id {} is not in the key set", .0.get())]
    UnknownKeyId(KeyId),
    #[error("cannot remove active send key id {}; rotate first", .0.get())]
    ActiveSendKey(KeyId),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProtectError {
    #[error("object id {object_id} exceeds 32-bit Secure Objects limit")]
    ObjectIdOutOfRange { object_id: u64 },
    #[error("no active send key configured")]
    NoSendKey,
    #[error("AEAD encryption limit reached for key id {}", .key_id.get())]
    AeadLimitReached { key_id: KeyId },
    #[error("invalid object property {key:#x}: {reason}")]
    InvalidProperty { key: u64, reason: &'static str },
    #[error("AEAD encryption failed")]
    EncryptFailed,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnprotectError {
    #[error("object id {object_id} exceeds 32-bit Secure Objects limit")]
    ObjectIdOutOfRange { object_id: u64 },
    #[error("missing Secure Object Key ID property")]
    MissingKeyId,
    #[error("malformed Immutable Properties header")]
    MalformedImmutableProperties,
    #[error("unknown key id {}", .key_id.get())]
    UnknownKeyId { key_id: KeyId },
    #[error("AEAD invocation limit reached for key id {}", .key_id.get())]
    AeadLimitReached { key_id: KeyId },
    #[error("AEAD authentication failed for key id {}", .key_id.get())]
    AuthenticationFailed { key_id: KeyId },
    #[error("malformed decrypted plaintext or Encrypted Properties List")]
    MalformedPlaintext,
}
```

### Lower-Layer Prerequisites in `crates/moqt`
`moqt` stays completely unaware of cryptography, but three small gaps in `moqt` must be closed first:
1. **`OriginalPublisher::write_transform` & `write_group_transform`**: `OriginalPublisher::write` currently accepts `OutgoingObject` before assigning `(group_id, object_id)` via `ObjectNumbering::place`, and `OriginalPublisher::write_group` hard-codes `ExtensionHeaders::default()`. Because `protect` requires the assigned `Location` and `publisher_priority` before the object is cached and sent, add `ObjectNumbering::preview(group) -> Result<Option<Placement>>` + `commit(placement)` and expose:
   ```rust
   pub async fn write_transform<E>(
       &self,
       namespace: &TrackNamespace,
       track_name: &TrackName,
       group: GroupBoundary,
       build: impl FnOnce(Location, u8) -> Result<(ExtensionHeaders, Bytes), E>,
   ) -> Result<Result<WriteOutcome, E>>
   ```
   (and `write_group_transform` for single-object groups such as `catalog`, which sends the returned `ExtensionHeaders` on the group object instead of `ExtensionHeaders::default()`). Because `preview` does not mutate `ObjectNumbering`, a failed `build` (e.g. `ObjectIdOutOfRange` or `AeadLimitReached`) leaves track numbering untouched.
2. **`publisher_priority: u8` on received objects**: `moqt::TrackObject` (`domains/track_reader.rs`) and `moqt::client::ReceivedObject` (`client/subscription.rs`) currently drop `object.publisher_priority` when converting from `moqt::object::Object`. Add `pub publisher_priority: u8` to both so `broadcast` can reconstruct `SECURE_OBJECT_AAD`.
3. **`client::Session::version(&self) -> Version`**: Expose the negotiated `Version` on `moqt::client::Session` so `broadcast` can reject E2EE on `Version::Draft14` sessions immediately.

## 3. `broadcast` Integration, SDK APIs & Unknown Key ID Policy

### Shared Key Container (`broadcast::NamespaceKeys`)
`broadcast` defines a cloneable `NamespaceKeys` handle backed by `Arc<std::sync::RwLock<KeyState>>` (never held across `.await`). `KeyState` holds a `NamespaceKeySet` and a cache of `(TrackNamespace, TrackName, KeyId) -> DerivedTrackKey` invalidated whenever a key is replaced or removed.

Sharing one `NamespaceKeys` across multiple participant namespaces in a room (e.g. `<room>/alice` and `<room>/bob`) is cryptographically safe because HKDF binds `Serialized Full Track Name` (`namespace || track_name`). Applications may equally construct distinct `NamespaceKeys` per participant namespace.

### Publish Path in `crates/broadcast`
- `Broadcast::with_keys(session: &Arc<client::Session>, namespace: Vec<String>, keys: NamespaceKeys) -> Result<Self, E2eeError>`: checks `session.version() == Version::Draft18`, otherwise returns `Err(E2eeError::UnsupportedMoqtVersion(Version::Draft14))`. Stores `Some(keys)` on `ConnectedRelay`.
- **`ConnectedRelay::send_object`**: When `keys` is `Some`, calls `origin.write_transform(...)`, splits `object.extension_headers` with `partition_loc_headers`, and encrypts with `keys.protect(...)`. All `TrackPublisher` tracks (LOC video, LOC audio stream/datagram, CMAF siblings, `<video>_timeline`), `RenditionTrack`, `CmafVideo`, and direct `Broadcast::send_object` callers pass through here automatically.
- **`CatalogTrack::send` & `ConnectedRelay::send_group`**: When `keys` is `Some`, calls `origin.write_group_transform(...)` with empty `immutable_properties` and `encrypted_properties`, producing `0x0B(Key ID)` + encrypted catalog JSON.
- **Event timelines & custom tracks (`Broadcast::publish_track`)**: Today `sdk/rust` (`LocalBroadcast::event_timeline` / `publish_track`), `sdk/python` (`LocalBroadcast.event_timeline` / `publish_track`), and `sdk/js` (`EventTimelineWriter`) call `client::Session::publish_track` directly, bypassing `ConnectedRelay`. Add `Broadcast::publish_track(&self, name: &str, options: PublishTrackOptions) -> Result<BroadcastTrackWriter>` in `broadcast` whose `write` / `write_group` route through `ConnectedRelay::send_object` / `send_group`. All three SDKs route `LocalBroadcast::publish_track` and `event_timeline` (`chat` and custom timelines) through `Broadcast::publish_track`, ensuring every track under an E2EE broadcast is encrypted through one path.

### Receive Path in `crates/broadcast`
`broadcast` provides one receive helper used everywhere:
```rust
pub fn unprotect_received_object(
    namespace: &TrackNamespace,
    track_name: &TrackName,
    keys: &NamespaceKeys,
    object: moqt::client::ReceivedObject,
) -> Result<moqt::client::ReceivedObject, UnprotectError>
```
(and `unprotect_track_object` for `moqt::TrackObject`). On success it replaces `payload` with the decrypted plaintext and replaces `extension_headers` with `UnprotectedObject::into_flat_extension_headers()`, so every downstream consumer (`msf::Catalog::parse`, `mediapack::loc::Demuxer`, `LivePlayer`, `PlayingAudioLevel`, `videoDecoder`, Python `codecs.py`) sees the exact same flat LOC headers (`TIMESTAMP_ID`, `TIMESCALE_ID`, `AUDIO_LEVEL_ID`, `VIDEO_CONFIG_ID`) as in a plaintext room.

Wired into:
- `CatalogReader::open_with_keys` and `BroadcastReader::run_with_keys` (passes `keys` to `CatalogReader` and every `TrackReceiveTask`).
- `following::CatalogStream::open_with_keys`, `following::TrackFollower::with_keys`, `following::EventTimelineFollower::with_keys`.
- `sdk/js/wasm` (`wasm::Session`) and `sdk/python` (`python::Session`): subscriptions (`subscribe`, `subscribe_current_group`, `subscribe_group_start`) and `fetch` accept an optional `NamespaceKeys` handle and call `broadcast::unprotect_received_object` inside Rust/WASM before yielding `MoqObject` / Python `Object` (dropping failed objects inside the read loop). TypeScript and Python contain zero crypto or header-partitioning code.

### SDK Public APIs

| SDK | Key Container | Publish Entry Point | Subscribe Entry Point |
| --- | --- | --- | --- |
| **Rust** (`sdk/rust`, `moq_wasm::e2ee`) | `NamespaceKeys` (`new`, `receive_only`, `add_key`, `rotate_send_key`, `set_send_key`, `remove_key`) | `create_broadcast(&session, ns).with_keys(keys)?` | `remote_broadcast.with_keys(keys)?` |
| **JS / Browser** (`sdk/js/src`, `moq-wasm/media`, via `sdk/js/wasm`) | `KeyRing` (`new KeyRing(initial?)`, `addKey`, `rotateSendKey`, `removeKey`) | `createBroadcast(session, ns, { keys })` | `new RemoteBroadcast(session, ns, { keys })`, `new LivePlayer({ ..., keys })`, `new BroadcastCatalog(session, ns, { keys })` |
| **Python** (`sdk/python`, `moq_wasm.media`) | `KeyRing` (`KeyRing(key_id?, key?)`, `add_key`, `rotate_send_key`, `remove_key`) | `LocalBroadcast(session, ns, keys=key_ring)` | `RemoteBroadcast(session, ns, keys=key_ring)` |

In JS and Python, `KeyRing` holds only an opaque handle to `broadcast::NamespaceKeys`; raw key bytes are copied into Rust/WASM memory on load and never readable back from JS/Python.

### Unknown Key ID & Decryption Failure Policy (draft §3.9)
- **Unknown Key ID**: **Discard immediately and log at `WARN` (do not buffer).**
  - Buffering unauthenticated ciphertexts creates a memory-exhaustion vector for a malicious relay injecting bogus Key IDs and adds latency to real-time media that expires within hundreds of milliseconds.
  - Under application-supplied rotation, receivers call `add_key(new_id, key)` before senders call `rotate_send_key(new_id, key)`. If a rotation races, at most a few frames drop until `add_key` runs and video recovers at the next group; for `catalog`, re-opening `CatalogStream` (or waiting for the ≤ 30 s refresh) fetches the cached catalog from the relay immediately once the key is installed.
- **Indistinguishable discard (§3.9 SHOULD, §6.1.1)**: On any `UnprotectError` (`MissingKeyId`, `MalformedImmutableProperties`, `UnknownKeyId`, `AuthenticationFailed`, `MalformedPlaintext`, `ObjectIdOutOfRange`, `AeadLimitReached`), the subscriber drops the object silently without resetting the QUIC stream, sending `UNSUBSCRIBE`, or closing the session, preventing a relay from using transport reactions as a forgery oracle.

## 4. Object ID (32-bit) & Group ID (64-bit) Bounds (draft §3.6)

| `broadcast` Track Kind | Group Assignment | Can Object ID exceed `u32::MAX`? |
| --- | --- | --- |
| LOC Video & Renditions | Keyframe starts `GroupBoundary::At(group_id)` | Only if an encoder emits > 4.29B frames with zero keyframes (~414 days at 120 fps) |
| CMAF Video & Audio siblings | Mirrors LOC `GroupBoundary` 1:1 | Same as LOC |
| LOC Audio (following video) | Follows video keyframe groups | Only if video sends zero keyframes for ~2.7 years at 50 fps |
| LOC Audio-only (stream or datagram) | New group every `AUDIO_ONLY_GROUP_DURATION_US` (1 s) in `TrackPublisher::audio_group` | No (~50 objects/group even for `AudioDelivery::Datagram`) |
| Catalog (`catalog`) & Media Timeline (`<video>_timeline`) | Every write uses `GroupBoundary::Next` (`object_id == 0`) | No (always `0`) |
| Event Timelines (`chat`, robotics, custom) | Currently opens one group (`new_group = true`) then writes `GroupBoundary::Within` indefinitely | **Yes**, on long-lived high-rate timelines (~49.7 days at 1,000 events/s) |

Group IDs are seeded from `wall_clock().micros()` (~1.77 × 10^15 ≈ 2^50.6) and increment by 1, fitting 64 bits for millennia.

**Handling**:
1. `secure-objects::protect` and `unprotect` strictly validate `u32::try_from(location.object_id)`, returning `ProtectError::ObjectIdOutOfRange` / `UnprotectError::ObjectIdOutOfRange` and refusing to encrypt or process any object with `object_id > u32::MAX` (draft §3.6 MUST NOT).
2. `OriginalPublisher::write_transform` previews the placement before mutating `ObjectNumbering`, so an `ObjectIdOutOfRange` error fails the write cleanly without advancing the counter.
3. For SDK `EventTimeline` writers (`sdk/js` `EventTimelineWriter`, `sdk/rust` `EventTimeline`, `sdk/python` `EventTimeline`), start a new group (`new_group = true`) when the current group's object count reaches a safe rollover cap (e.g. `u32::MAX`) so long-running high-rate timelines never hit the 32-bit limit. Media tracks fail the write rather than opening a non-keyframe video group.

## 5. MoQT Versions (`draft-14` vs `draft-18`) & Relay Verification

### `draft-14` vs `draft-18` Immutable Properties
Both drafts use extension/property type `0x0B` (`ExtensionHeaderType::ImmutableExtensions` in draft-14 §11.2; `IMMUTABLE_PROPERTIES` in draft-18 §12.7), but their inner encodings are mutually incompatible:
- **`draft-14`**: inner bytes are QUIC 2-bit-prefix varints with **absolute** keys; multiple `0x0B` entries are allowed.
- **`draft-18`**: inner bytes are `vi64` 1-bit-prefix varints with **delta-encoded non-decreasing** keys; at most one `0x0B` entry is allowed.

`crates/moqt` validates `0x0B` on every received subgroup object, datagram, and FETCH object using the receiving session's negotiated `Version` (`crates/moqt/src/modules/moqt/data_plane/immutable_properties.rs`), rejecting mismatched inner bytes as `MALFORMED_TRACK`. A relay cannot translate `0x0B` between drafts because `SECURE_OBJECT_AAD` authenticates the exact `Serialized Immutable Properties` bytes (and draft-18 §12.7 forbids relays from altering their serialization).

**Decision: E2EE requires MoQT `draft-18` only.**
- `draft-ietf-moq-secure-objects-01` §8.1 normatively references `draft-ietf-moq-transport-18`.
- `DEFAULT_VERSIONS` in `crates/moqt/src/modules/moqt/version.rs` already prefers `Version::Draft18` over `Version::Draft14`, so all current clients and relays negotiate `draft-18` by default.
- Attaching `NamespaceKeys` to a `Broadcast` or subscriber on a `Version::Draft14` session fails immediately with `E2eeError::UnsupportedMoqtVersion`. Plaintext rooms continue to work on both `draft-14` and `draft-18`.

### Relay Audit (`services/relay`)
Code inspection of `services/relay` confirms it requires **no changes** for draft-18 E2EE:
- **Ingress** (`ingress/stream_reader.rs`, `ingress/datagram_reader.rs`, `ingress/fetch_ingest.rs`): receives `moqt::object::Object` after `moqt` validates `0x0B` and stores it verbatim in `CachedObject`.
- **In-memory cache** (`cache/cached_object.rs`, `cache/track_cache.rs`): preserves `object.extension_headers` and `object.publisher_priority` untouched; `conflicts_with` treats differing `publisher_priority` as `MALFORMED_TRACK` and retains the first object's headers on duplicate arrival.
- **Disk cache** (`cache/disk_cache.rs`, `cache/cached_object.rs`): spills only `object.payload` to disk (`without_memory_payload()`); `extension_headers` and `publisher_priority` stay in RAM and are reattached verbatim on `CachedObject::load()`.
- **Egress** (`egress/group_sender.rs`, `egress/fetch_delivery.rs`, `crates/moqt/src/modules/moqt/version/draft18/objects.rs`): `SubgroupEncoder::header` and `encode_datagram` always write `publisher_priority` explicitly (never `SUBGROUP_DEFAULT_PRIORITY` / `DATAGRAM_DEFAULT_PRIORITY`); `FetchEncoder` emits `FETCH_PRIORITY` on the first object and on any change; `put_properties` stable-sorts top-level pairs without modifying the inner `Bytes` of `0x0B`.

## 6. Recorder (`services/recorder`)

**Decision: Server-side recording (`services/recorder`, both MP4 and MoQ archive/replay) is unsupported in E2EE rooms in v1.**

Why not ciphertext MoQ archiving in v1:
1. **No track discovery without `catalog`**: `archive.rs` and `recorder.rs` parse `catalog` JSON to discover track names, codecs, and config switches; `room_recording.rs` currently rejects forwarded `PUBLISH` with `UNINTERESTED`.
2. **Immutable timing**: `recording_clock.rs` rewrites LOC `TIMESTAMP_ID` (`0x10`) into media time with `Timescale = 1_000_000` and rewrites event timeline JSON `T` → `M`. Neither is possible when `0x10` is inside authenticated `0x0B` Immutable Properties and event timelines are encrypted.
3. **VOD synthesis**: `vod.rs` parses stored catalogs to synthesize a new `isLive: false`, `isComplete: true` VOD catalog and `<video>_timeline`; an untrusted server cannot encrypt synthesized catalogs or timelines.
4. **HKDF Full Track Name binding**: `replay.rs` serves archives under a new replay namespace (`<room>/recordings/<id>/<member>/<content>/<index>`), which differs from the original publisher's `TrackNamespace` baked into `moq_key_label` (§3.7). Replaying ciphertext would require out-of-band original-namespace metadata plus client-side wall-clock timeline reconstruction and application key escrow.

**Smallest v1 change (fail-fast)**:
- In `services/recorder` (`recorder.rs`, `archive.rs`, `track_list.rs`): before calling `msf::Catalog::parse`, check `secure_objects::has_key_id(&object.extension_headers)`. When true, return an explicit non-retryable error (`"broadcast is end-to-end encrypted; server-side recording is unsupported"`) instead of looping on malformed JSON errors.
- In `room_recording.rs`: surface that error cleanly in `RoomRecord` rather than waiting for `--max-seconds`.

## 7. Plaintext Consumers Audit

| Component | Reads | Behavior in an E2EE Room |
| --- | --- | --- |
| `services/relay` | `0x0B` syntax check only, `publisher_priority` | **Works unchanged** (draft-18 sessions) |
| `services/vts`, `temporary-apps`, `console`, `bot-dispatcher` | Control/auth metadata only | **Works unchanged** |
| `services/observability`, `crates/telemetry`, `crates/telemetry-report`, `crates/telemetry-otlp` | `ClientReport` (`PlayerStats`, `PublisherStats`, logs, spans) — no audio levels, video configs, catalogs, or payloads | **Works unchanged** (`viewer_delay_ms` / `arrival_delay_ms` use `TIMESTAMP_ID`, visible in `0x0B` and preserved after `unprotect`) |
| `services/recorder` | `catalog`, LOC media (`loc::Demuxer`), `TIMESTAMP_ID`, event timelines | **Unsupported in v1**; fails fast on encrypted `catalog` |
| `services/egress-gateway` | `catalog`, LOC media via `BroadcastReader` | **Unsupported** (untrusted server, holds no room keys) |
| `services/sip-gateway` | `catalog`, LOC audio via `BroadcastReader` | **Unsupported** (untrusted server, holds no room keys) |
| `services/ingest-gateway` | Publishes plaintext via `Broadcast` | **Plaintext only** (untrusted server; not an E2EE endpoint) |
| `crates/broadcast` | All broadcast tracks | **E2EE boundary** (`protect` on send, `unprotect` on receive) |
| `crates/mediapack`, `crates/msf` | Plaintext `LocObject`, `Catalog` | **Works unchanged** (runs before `protect` and after `unprotect`) |
| `crates/robotics` | `Broadcast` event timelines (`state`, `control`, `episode`, `action`) | **Works** when given a `Broadcast::with_keys` (cloud policies excluded unless trusted endpoint) |
| `sdk/js` (`LivePlayer`, `PlayingAudioLevel`, `onAudioLevel`, `DeliveryObserver`, `videoDecoder`, `BroadcastCatalog`, `EventTimelineWriter`) | `catalog`, LOC `TIMESTAMP_ID`/`TIMESCALE_ID`/`AUDIO_LEVEL_ID`/`VIDEO_CONFIG_ID`, payloads | **Full E2EE** — `wasm::Session` unprotects via `broadcast::unprotect_received_object` and flattens `0x0B`/`0x0A` into `locHeader` before JS sees objects; `LivePlayer.playingAudioLevel()` and `onAudioLevel` work client-side without leaking audio level to relays or `observability` |
| `sdk/python` (`RemoteBroadcast`, `codecs.py`, `Object`) | `catalog`, `VIDEO_CONFIG_ID`, `TIMESTAMP_ID`, payloads | **Full E2EE** — `_native.Subscription` unprotects via `broadcast::unprotect_received_object` |
| `sdk/rust` (`RemoteBroadcast`, `loc_timestamp_micros`) | `catalog`, `TIMESTAMP_ID`, payloads | **Full E2EE** — `broadcast::following` unprotects via `NamespaceKeys` |
| `sdk/gstreamer` (`gst-plugin-moqt`) | Publishes via `Broadcast` | Plaintext in v1 (can opt into `Broadcast::with_keys` later) |
| `examples/python/moq-meeting-transcriber`, `moq-ai-voice-agent`, `moq-camera-detection`, `moq-chat-moderation`, `moq-ptz-tracking` | `catalog`, LOC audio/video, `chat` via `moq_wasm.pipecat` | **Unsupported** in E2EE rooms (server-side AI bots hold no keys) |
| `examples/rust/live-translate` | `catalog`, LOC audio via `RemoteBroadcast` | **Unsupported** in E2EE rooms (server-side translation holds no keys) |
| `examples/rust/moq-cli` | `catalog`, raw tracks (`subscribe.rs`) | Plaintext by default; optional `--e2ee-key` flag in final PR |
| `examples/browser/examples/meeting` (and `media`) | `LocalBroadcast`, `RemoteBroadcast`, `LivePlayer` | **E2EE-capable** via `KeyRing` (wired in final PR) |

## 8. RFC 2119 Scope Proposal (`draft-ietf-moq-secure-objects-01`)

For user review before implementation:

| Section | Requirement | Proposal | Rationale |
| --- | --- | --- | --- |
| §2 | Payload portion `MAY` be E2E encrypted | **Implement** | Opt-in per broadcast/namespace via `NamespaceKeys`; plaintext rooms remain supported. |
| §3.3.3 | If plaintext/Encrypted Properties parsing fails at any stage, receiver `MUST` drop the object | **Implement** | `unprotect` returns `MalformedPlaintext` and `broadcast` discards the object. |
| §3.5 | Serialized Immutable Properties `MUST` include the Secure Object Key ID property | **Implement** | `protect` always encodes `0x02` inside `0x0B` before constructing AAD. |
| §3.6 | Fail if Group ID > 2^64-1 or Object ID > 2^32-1; object `MUST NOT` be processed further | **Implement** | `u32::try_from(object_id)` rejects out-of-range IDs before crypto or delivery. |
| §3.9 | Missing or unparsable Key ID property in Immutable Properties `MUST` discard object | **Implement** | Returns `MissingKeyId` / `MalformedImmutableProperties`; `broadcast` drops object. |
| §3.9 | Unknown Key ID `MAY` buffer ciphertext and retry when key arrives | **Defer** | Discard immediately with `WARN` to avoid unauthenticated buffer DoS and media staleness. |
| §3.9 | Decryption failure for any other reason `MUST` discard ciphertext | **Implement** | All `UnprotectError` variants drop the object before decoders or parsers. |
| §3.9 | Invalid ciphertexts `SHOULD` be discarded indistinguishably from valid ones | **Implement** | Constant-time AES-GCM verification plus silent drop (no stream reset, unsubscribe, or close). |
| §4.1 | All protected objects `MUST` include Key ID property (`0x02`) in Immutable Properties | **Implement** | Enforced unconditionally by `protect` on every track including `catalog`. |
| §4.3 | Padding bytes `SHOULD` be set to `0x00` (sender) | **Defer** | Traffic-analysis padding is not emitted in v1. |
| §4.3 | Receivers `MUST` ignore contents of Padding field | **Implement** | `unprotect` skips trailing `0x32` padding bytes without inspecting values. |
| §4.3 | Padding Property `MUST` be the last property in Encrypted Properties List if present | **Implement** | `unprotect` rejects bytes after `0x32` with `MalformedPlaintext`. |
| §5 | Track-associated data needing E2E auth `SHOULD` go in first object's Immutable Properties | **Not applicable** | Track metadata lives in the encrypted MSF `catalog` track rather than MoQT Track Properties. |
| §6.1.1 | Large fan-out (`2^x` clients, `2^y` messages) `SHOULD` use `(x+y)`-bit longer keys | **Defer** | v1 ships `AES_128_GCM_SHA256_128` (`0x0004`); `TrackBaseKey` allows adding `0x0005` (256-bit) without API changes. |
| §6.3 | Implementations `MUST` track AEAD encryption/decryption counts per `moq_key` within `[AEAD-LIMITS]` | **Implement** | `DerivedTrackKey` tracks atomic encrypt (`2^23`) and decrypt-failure (`2^36`) counts per key. |
| §6.3 | When approaching limits, implementations `MUST` arrange new keying material before exceeding | **Implement** | Emit `WARN` at 75% and hard-fail with `AeadLimitReached` at 100% so caller/MLS rotates keys. |
| §6.4.2 | Non-sequential IDs with intentional gaps `MUST` put Prior Group/Object ID Gap in Immutable Properties | **Defer** | `moqt::TrackWriter` emits `0x3C` as a mutable header; relay deletion detection is deferred from v1. |
| §6.4.2 | Absent Prior Group/Object ID Gap `MUST` assume gap of 1 (for deletion detection) | **Not applicable** | Optional relay deletion detection (§6.4) is not enabled in v1. |
| §6.5 | `RECOMMENDED` to signal completion; publishers `SHOULD` send End of Group (`0x3`) and End of Track (`0x4`) | **Partial / defer `0x4`** | `moqt::TrackWriter` already sends `EndOfGroup` (`0x3`); `EndOfTrack` (`0x4`) is deferred (`PUBLISH_DONE` used today). |
| §7.2 | Implementations `MUST` support `AES_128_GCM_SHA256_128` (`0x0004`) | **Implement** | Implemented as `CipherSuite::Aes128GcmSha256_128`. |
| §7.2 | Implementations `SHOULD` support `AES_128_CTR_HMAC_SHA256_80` (`0x0001`) | **Defer** | Not needed for LOC; `CipherSuite` / `TrackBaseKey` are `#[non_exhaustive]` for future addition. |

## 9. Delivery Plan

Each PR is small, self-contained, and stacked lower layers first. All unit tests follow Arrange / Act / Assert (`.agents/rules/testing.md`).

| PR | Scope & Key Files | What It Proves | Tests |
| --- | --- | --- | --- |
| **1. `moqt` prerequisites** | `crates/moqt`: `object_numbering.rs` (`preview`/`commit`), `original_publisher.rs` (`write_transform`, `write_group_transform`), `track_reader.rs` & `client/subscription.rs` (`pub publisher_priority: u8`), `client/session.rs` (`version() -> Version`). | `OriginalPublisher` can run a pure fallible transform with assigned `(Location, publisher_priority)` without advancing numbering on error; subscribers receive `publisher_priority` on subgroup, datagram, and FETCH objects. | Unit tests for `preview`/`commit` rollback, `write_transform`/`write_group_transform`, and `publisher_priority` propagation across draft-14 and draft-18; `proptest` on `ObjectNumbering` preview-then-commit equivalence; `cargo clippy --target wasm32-unknown-unknown`. |
| **2. `crates/secure-objects`** | `Cargo.toml` (workspace), `crates/secure-objects/Cargo.toml`, `src/{lib,keys,cipher,framing,error}.rs`. | Spec-compliant `0x0004` HKDF, CTR/nonce, AAD, draft-18 `0x0B`/`0x0A` framing, `0x32` padding skip, `u32` Object ID check, AEAD invocation limits, and LOC header partitioning on native and `wasm32`. | Exact Appendix B.1, B.2, B.3, and B.4 test vectors; Arrange/Act/Assert unit tests for every `ProtectError`/`UnprotectError` variant and key rotation/removal invariants; `proptest` round-trip over arbitrary namespaces/tracks/LOC headers/payloads, single-bit tamper rejection on ciphertext/AAD/`publisher_priority`/Group ID/Object ID/track name, and boundary generators (`object_id` at `0`, `u32::MAX`, `u32::MAX + 1`; empty payloads; varint edges); `wasm32` clippy check. |
| **3. `crates/broadcast` E2EE** | `crates/broadcast/Cargo.toml`, `src/{e2ee.rs,broadcast.rs,relay_connection.rs,relay_connection/catalog_track.rs,catalog_reader.rs,reader.rs,reader/track_receive_task.rs,following.rs}`. | `NamespaceKeys`, `Broadcast::with_keys`, `Broadcast::publish_track`, encrypted catalog/media/CMAF/timelines on send, `unprotect_received_object` + flat LOC reassembly on receive, draft-14 rejection, and silent discard on unknown/invalid keys. | Unit tests with `FakeRelay` covering encrypted `Broadcast` → `BroadcastReader` and `following` (`CatalogStream`, `TrackFollower`, `EventTimelineFollower`), key rotation across in-flight objects, unknown-key discard without stream reset, `AUDIO_LEVEL`/`VIDEO_CONFIG` absent from wire `0x0B` and restored after `unprotect`, and `draft-14` rejection. |
| **4. Rust SDK (`sdk/rust`)** | `sdk/rust/Cargo.toml`, `src/{lib.rs,e2ee.rs,media/local_broadcast.rs,media/remote_broadcast.rs,media/event_timeline.rs}`. | `BroadcastBuilder::with_keys`, `RemoteBroadcast::with_keys`, `EventTimeline` routing through `Broadcast::publish_track` with group rollover before `u32::MAX`. | Integration test against a real `services/relay` binary: Rust publisher → relay (verifying relay cache holds ciphertext and `0x0B` with Key ID + Timestamp only, no `AUDIO_LEVEL`/`VIDEO_CONFIG` or plaintext catalog JSON) → Rust subscriber decrypting catalog, LOC media, and event timeline across a key rotation. |
| **5. Python SDK (`sdk/python`)** | `sdk/python/Cargo.toml`, `src/{lib.rs,e2ee.rs,media_broadcast.rs,session.rs,subscription.rs}`, `python/moq_wasm/media/{__init__.py,_e2ee.py,_local_broadcast.py,_remote_broadcast.py}`. | `KeyRing` exposed to Python; `LocalBroadcast(..., keys=)` and `RemoteBroadcast(..., keys=)` encrypt/decrypt all tracks including `event_timeline` and `publish_track`; `codecs.py` sees decrypted `VIDEO_CONFIG_ID`. | `uv run pyright && uv run pytest` covering `KeyRing` validation/rotation, round-trip encrypt/decrypt through native bindings, and unknown-key discard; real-relay cross-SDK test (Rust ↔ Python). |
| **6. Browser SDK (`sdk/js` + `wasm`)** | `sdk/js/wasm/{Cargo.toml,lib.rs,e2ee.rs,media_broadcast.rs,session.rs}`, `sdk/js/src/media/{index.ts,keyRing.ts,localBroadcast.ts,remoteBroadcast.ts,eventTimelineWriter.ts,player/livePlayer.ts,player/broadcastCatalog.ts,player/trackSubscriptions.ts}`. | `KeyRing` in `moq-wasm/media`; `createBroadcast`, `RemoteBroadcast`, `LivePlayer`, `BroadcastCatalog`, and `EventTimelineWriter` encrypt/decrypt in WASM while keeping `LivePlayer.playingAudioLevel()`, `onAudioLevel`, `videoDecoder`, and `DeliveryObserver` working transparently. | `npm run wasm -w moq-wasm && npm run build -w moq-wasm`, `npm test --workspaces`, Prettier check, and browser E2E test (`tests/browser-e2e/`) through a real relay verifying E2EE video, audio + audio level, chat, and key rotation between two browser tabs (plus browser ↔ Rust/Python interop). |
| **7. Recorder fail-fast & example wiring** | `services/recorder/Cargo.toml`, `services/recorder/src/{recorder.rs,archive.rs,track_list.rs,room_recording.rs}`; `examples/browser/examples/meeting/` (optional E2EE room key UI) & `examples/rust/moq-cli/` (optional `--e2ee-key`). | Recorder fails fast with a clear error when pointed at an E2EE broadcast; browser meeting example demonstrates E2EE end to end. | Recorder unit tests feeding a `secure-objects`-protected catalog to `recorder`, `archive`, and `track_list` asserting immediate `Err` with clear message; end-to-end smoke test of encrypted meeting room through a real relay. |
