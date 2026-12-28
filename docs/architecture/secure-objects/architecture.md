# `secure-objects` Architecture

## Status
Living document. Update alongside any change to `crates/secure-objects`, `broadcast` E2EE wiring, SDK key APIs, or wire format.

## Scope
End-to-end encryption (E2EE) of MoQT objects per `docs/spec/draft-ietf-moq-secure-objects-01.txt` and `docs/spec/draft-ietf-moq-loc-04.txt` (§3.1, §5), so relays and our own servers (recorder, bots, media/SIP gateways) cannot read media payloads, sensitive LOC properties, event timelines, or MSF catalogs. Only endpoints hold keys.

- **`crates/secure-objects`** — pure protect/unprotect operations, key types, HKDF key/salt derivation, AEAD limit accounting, and draft-18 Immutable / Encrypted Properties framing over `moqt` object types. Uses RustCrypto `aes-gcm` + `hkdf` + `sha2` on all targets including `wasm32-unknown-unknown` ([aes-gcm.md](../decisions/aes-gcm.md)).
- **`crates/broadcast`** — owns per-namespace keys (`NamespaceKeys`) and runs `protect` on send and `unprotect` on receive across catalog, LOC media, CMAF siblings, media timelines, and offered event timelines.
- **SDKs (`sdk/js`, `sdk/python`, `sdk/rust`)** — expose key configuration and rotation over `broadcast::NamespaceKeys`, sharing one crypto path.

### Threat Model & Key Distribution Boundary
- **Untrusted infrastructure**: Relays (`services/relay`) and all our servers (`recorder`, `egress-gateway`, `sip-gateway`, `ingest-gateway`, AI bots, `live-translate`) never receive room keys. Relays remain payload-opaque and perform no cryptographic operations.
- **Protected**: All object payloads (video, audio, CMAF fragments, `catalog`, `<video>_timeline`, `chat`, and custom event timelines) and sensitive LOC properties (`AUDIO_LEVEL`, `VIDEO_CONFIG`) are end-to-end encrypted and authenticated. Group ID, Object ID, Publisher Priority, Full Track Name (via HKDF), Key ID, and visible LOC timing properties (`TIMESTAMP`, `TIMESCALE`) are end-to-end authenticated.
- **Visible to relays**: Track Namespace, Track Name, Group ID, Object ID, Subgroup ID, Publisher Priority, Key ID, LOC `TIMESTAMP`/`TIMESCALE`, and ciphertext sizes and timing (padding is deferred).
- **Accepted leak (voice activity from size and timing)**: Encrypting Audio Level does not hide who speaks when. Variable-bitrate Opus object sizes and DTX gaps expose voice activity, and RFC 6562 notes that VBR packet lengths can reveal spoken phrases under lab conditions. v1 accepts this because the relay already sees namespace membership; a later opt-in (CBR audio without DTX) can close it without an API break.
- **Step 1 key distribution**: Applications supply per-namespace key sets (`Key ID -> TrackBaseKey`, plus an active send `Key ID`) and rotate by adding a new `Key ID`. MLS is a later step feeding the same `NamespaceKeySet` / `NamespaceKeys` input; `secure-objects` and `broadcast` stay unaware of MLS.

## End-to-End Flow

```mermaid
flowchart LR
    subgraph Publisher["Publisher Endpoint (SDK)"]
        AppPub["App supplies NamespaceKeys"] --> MediaPub["MediaSource / Catalog / EventTimeline"]
        MediaPub -->|"Plaintext payload + flat LOC headers"| BroadcastPub["broadcast::ConnectedRelay"]
        BroadcastPub -->|"Partition LOC into PlainObject + DerivedTrackKey::protect(metadata)"| SecPub["secure-objects::DerivedTrackKey::protect"]
        SecPub -->|"ProtectedObject: ciphertext + 0x0B(KeyID, Timestamp, Timescale)"| Origin["moqt::OriginalPublisher (write_transform)"]
    end

    Origin -->|"MoQT draft-18 (TLS HBH)"| Relay["services/relay (payload-opaque cache & forward)"]

    subgraph Subscriber["Subscriber Endpoint (SDK)"]
        Relay -->|"MoQT draft-18 (unchanged 0x0B & priority)"| MoqSub["moqt::TrackReader / client::Subscription"]
        MoqSub -->|"ReceivedObject (with publisher_priority)"| BroadcastSub["broadcast::TrackDecryption"]
        AppSub["App supplies NamespaceKeys"] --> BroadcastSub
        BroadcastSub -->|"DerivedTrackKey::unprotect(metadata, ProtectedObject) + flatten 0x0B & 0x0A"| SecSub["secure-objects::DerivedTrackKey::unprotect"]
        SecSub -->|"Plaintext payload + flat LOC headers"| Consumer["Catalog / LocDemuxer / LivePlayer / EventTimeline"]
    end
```

## 1. Wire Format & Draft-01 Pinning

### Cipher Suite
v1 implements only `0x0004` (`AES_128_GCM_SHA256_128`: `Nh = 32`, `Nk = 16`, `Nn = 12`, `Nt = 16`), required by `draft-ietf-moq-secure-objects-01` §7.2 and `draft-ietf-moq-loc-04` §3.1.4. Each key carries its `CipherSuite`, so adding `0x0001`–`0x0003` or `0x0005` later changes no public API.

### LOC Property Placement
Per `draft-ietf-moq-loc-04` §3.1 and §5 (constants in `crates/mediapack/src/loc/object.rs`):

| Property | ID | Wire Placement | Visibility & Protection |
| --- | --- | --- | --- |
| Secure Object Key ID | `0x02` | Immutable Properties (`0x0B`) | Visible to relays, authenticated in AAD |
| Timescale | `0x08` | Immutable Properties (`0x0B`) | Visible to relays, authenticated in AAD |
| Timestamp | `0x10` | Immutable Properties (`0x0B`) | Visible to relays, authenticated in AAD |
| Audio Level | `0x0C` | Encrypted Properties List (`0x0A`) | Encrypted & authenticated in AEAD plaintext |
| Video Config | `0x0D` | Encrypted Properties List (`0x0A`) | Encrypted & authenticated in AEAD plaintext |
| Other mutable headers (e.g. `0x3C` Prior Group ID Gap) | — | Top-level mutable `ExtensionHeaders` | Visible, mutable by transport/relay, outside AAD |

Any mutable header whose key is one of the protected keys (`0x02`, `0x08`, `0x0A`, `0x0B`, `0x0C`, `0x0D`, `0x10`, `0x32`) is dropped during partitioning, in `unprotect`, and in `into_flat_extension_headers`, so a relay cannot inject a mutable `TIMESTAMP`, `TIMESCALE`, `AUDIO_LEVEL`, or `VIDEO_CONFIG` that shadows the authenticated or decrypted value (LOC readers take the first matching key).

Catalog, media timeline, CMAF, and event timeline objects carry no LOC properties: their `0x0B` Immutable Properties contain only Key ID (`0x02`) and their AEAD plaintext omits `0x0A`.

### Wire Encoding & Draft-01 Errata Resolution
`draft-ietf-moq-secure-objects-01` normatively references `draft-ietf-moq-transport-18` (§8.1), with two internal inconsistencies between the draft prose and Appendix B:
1. Appendix B.3/B.4 encodes property types as 16-bit big-endian integers with length-prefixed values (e.g. Key ID 7 as `00 02 01 07`), and §3.3.3 step 4 mentions a 16-bit property type. That framing is not valid MoQT draft-18 `Key-Value-Pair` encoding: placing `00 02 01 07` inside `0x0B` fails `draft18::messages::has_malformed_immutable_properties` (`MALFORMED_TRACK`) because `0x00` parses as even key `0` with value `2`, followed by truncated odd key `1`.
2. §4.3 defines Padding Property `Length (16)` (2-byte big-endian), while §4.3.1 prose mentions a 4-byte length.

`secure-objects` pins the wire format for draft-18 relay interop:
- **Serialized Full Track Name (§3.3.1)**: draft-18 `vi64` namespace field count, each field as `vi64(len) || bytes`, then `vi64(track_name.len()) || track_name_bytes`. Matches Appendix B.1 byte-for-byte. `FullTrackName::new` validates the draft-18 §2.4.1 limits (rejecting empty namespace fields and names over 4096 bytes) and stores the serialized bytes once, so HKDF key and salt labels reuse them without re-encoding.
- **HKDF Key & Salt Derivation (§3.7)**: `moq_secret = HKDF-Extract("", track_base_key)`; `moq_key_label = "MOQ 1.0 Secure Objects Secret key " || serialized_full_track_name || cipher_suite(u16 BE) || key_id(u64 BE)`; `moq_salt_label = "MOQ 1.0 Secret salt " || serialized_full_track_name || cipher_suite(u16 BE) || key_id(u64 BE)`. Matches Appendix B.2 byte-for-byte.
- **CTR & Nonce (§3.6, §3.8)**: `ctr = group_id(u64 BE) || object_id(u32 BE)` (12 bytes); `nonce = ctr XOR moq_salt`. Matches Appendix B.3 byte-for-byte.
- **Immutable Properties (`0x0B`) & AAD (§3.5, §4.1)**: One `KeyValuePair { key: 0x0B, value: Odd(immutable_bytes) }` in `ExtensionHeaders`. `immutable_bytes` is a draft-18 delta-encoded `Key-Value-Pair` sequence sorted by ascending key: Key ID (`0x02`, even `vi64`) followed by any immutable LOC properties (`0x08`, `0x10`). `SECURE_OBJECT_AAD = group_id(u64 BE) || object_id(u32 BE) || publisher_priority(u8) || immutable_bytes`.
- **Plaintext & Encrypted Properties List (§3.3.2, §4.2)**: `pt = vi64(original_payload.len()) || original_payload`, optionally followed (when non-empty) by `vi64(0x0A) || vi64(inner.len()) || inner`, where `inner` is a draft-18 delta-encoded `Key-Value-Pair` sequence sorted by ascending key (`0x0C`, `0x0D`). `inner` is at most 128 KiB, the limit `moqt` sets for unencrypted properties: `protect` fails with `InvalidProperty` and `unprotect` with `MalformedPlaintext` past it.
- **Padding Property (`0x32`, §4.3)**: Publishers omit padding in v1. On receive, if the last entry in `inner` resolves to `0x32`, `unprotect` reads a 2-byte big-endian `u16` length (per §4.3 struct definition), skips that many bytes without inspecting them, and rejects trailing bytes with `MalformedPlaintext`.
- **Test vectors**: Unit tests check Appendix B.1, B.2, B.3 (CTR/nonce), and B.4 (at the raw-AAD/raw-plaintext AEAD core) verbatim, plus `proptest` round-trip and tamper checks over full draft-18 `0x0B`/`0x0A` framing.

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
    pub const fn key_len(self) -> usize;              // 16
    pub const fn nonce_len(self) -> usize;            // 12
    pub const fn tag_len(self) -> usize;              // 16
    pub const fn max_encrypted_blocks(self) -> u64;   // 1 << 36 (draft-irtf-cfrg-aead-limits)
    /// Number of 16-byte AES blocks billed for an encoded Secure Objects plaintext of `plaintext_len` bytes:
    /// `ceil((plaintext_len + 16) / 16) + 1` (equivalently `plaintext_len.div_ceil(16) + 2`).
    pub const fn encrypted_blocks(self, plaintext_len: usize) -> u64;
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
    /// Switches the active send key to an already-present `key_id`.
    pub fn set_send_key(&mut self, key_id: KeyId) -> Result<(), KeyError>;
    /// Removes a retired key; refuses to remove the active send key.
    pub fn remove_key(&mut self, key_id: KeyId) -> Result<(), KeyError>;
    pub fn send_key(&self) -> Option<(KeyId, &TrackBaseKey)>;
    pub fn get(&self, key_id: KeyId) -> Option<&TrackBaseKey>;
}
```

### Derived Track Context & AEAD Invocation Limits (§6.3)
`DerivedTrackKey` caches the HKDF-derived `moq_key` (pre-expanded `Aes128Gcm` key schedule) and 12-byte `moq_salt` per `(FullTrackName, KeyId)`, and holds a shared `Arc<KeyUsage>` with `encrypted_blocks: AtomicU64` and `rotation_signaled: AtomicBool`.

- **Why blocks, not object count**: AES-GCM's confidentiality limit depends on total 16-byte AES block-cipher invocations under one key, not message count. Objects in `broadcast` range from ~80-byte Opus frames to multi-megabyte CMAF fragments, so a fixed object count is not a sound proxy.
- **Block formula & `draft-irtf-cfrg-aead-limits` arithmetic**:
  - For an encoded Secure Objects plaintext `pt` of `plaintext_len` bytes (`vi64(payload.len()) + payload.len()` plus any `0x0A` Encrypted Properties List), `KeyUsage` bills `blocks(plaintext_len) = ceil((plaintext_len + 16) / 16) + 1` (equivalently `plaintext_len.div_ceil(16) + 2`). This upper-bounds the `ceil(plaintext_len / 16)` CTR keystream blocks, the `J0` tag-mask block, and the per-key hash-subkey block `H = E_K(0^128)` (`sum_i (ceil(pt_len_i / 16) + 2) >= 1 + sum_i (ceil(pt_len_i / 16) + 1)` for all `q >= 1`).
  - Under `draft-irtf-cfrg-aead-limits` for AES-GCM with unique 96-bit nonces, the PRP/PRF switching bound gives confidentiality distinguishing advantage `<= B^2 / 2^(128 + 1) = B^2 / 2^129` after `B` block-cipher invocations. Capping `B <= 2^36` blocks (`68,719,476,736` blocks ≈ 1 TiB of plaintext per derived key) holds the advantage to `(2^36)^2 / 2^129 = 2^72 / 2^129 = 2^-57`.
  - Runway per `(FullTrackName, KeyId)`: ~488 hours of 5 Mbps video (30 fps), ~3.6 years of 64 kbps audio (50 fps), or ~262,144 4 MiB CMAF fragments (~72 hours at 1 fragment/s).
- **75% signal & 100% hard stop**:
  - Before encrypting, `DerivedTrackKey::protect` checks `current_blocks + needed <= suite.max_encrypted_blocks()` (`2^36`) and returns `ProtectError::AeadLimitReached` if exceeded.
  - Crossing 75% (`3 * 2^34` blocks) atomically flips `rotation_signaled` from `false` to `true` once and sets `ProtectResult.key_rotation_needed = true`, triggering a one-time `WARN` log and SDK rotation signal in `broadcast::NamespaceKeys` (§3).
- **No decryption-failure counter in v1**: Per `draft-ietf-moq-secure-objects-01` §6.3, encryption volume governs AES-GCM, while decryption counts apply to the deferred AES-CTR-HMAC suites (`0x0001`–`0x0003`). A decryption counter and `UnprotectError::AeadLimitReached` will arrive with those suites.
- **Counter lifetime & placement**:
  - Counters live in `broadcast::NamespaceKeys` (`HashMap<(FullTrackName, KeyId), Arc<KeyUsage>>`), separate from the derived-key cache, so evicting or rebuilding a `DerivedTrackKey` reattaches the existing `Arc<KeyUsage>` and never resets its block count. A counter is dropped only when its `KeyId` is removed or replaced with new key material.
  - Counters are in-memory and per process, so they reset on restart; applications reusing a `(Key ID, TrackBaseKey)` across restarts must rotate keys on their own schedule.
  - The `test-support` feature exposes `KeyUsage::with_encrypted_blocks` so dependent crates' tests can start a counter near the 75% threshold without encrypting that volume.

### Protect / Unprotect Signatures & Error Enums
`crates/moqt` defines only an internal `pub(crate) type FullTrackName = (TrackNamespace, TrackName)` (`crates/moqt/src/modules/moqt/names.rs`), so `secure-objects` exposes `FullTrackName` and `PlainObject` to bundle track identity and plaintext inputs. `FullTrackName` has private fields and validates/serializes once in `new`, so an unvalidated name cannot be constructed and `DerivedTrackKey::new` stays infallible:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FullTrackName {
    namespace: moqt::TrackNamespace,
    track_name: moqt::TrackName,
    serialized: bytes::Bytes,
}

impl FullTrackName {
    /// Validates and serializes the full track name for HKDF key/salt labels.
    /// Fails when a namespace field is empty or the full track name exceeds the
    /// draft-18 §2.4.1 limits.
    pub fn new(
        namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
    ) -> Result<Self, InvalidTrackName>;
    pub fn namespace(&self) -> &moqt::TrackNamespace;
    pub fn track_name(&self) -> &moqt::TrackName;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectMetadata {
    pub location: moqt::object::Location,
    pub publisher_priority: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainObject {
    pub mutable_headers: moqt::object::ExtensionHeaders,
    pub immutable_properties: Vec<moqt::object::KeyValuePair>,
    pub encrypted_properties: Vec<moqt::object::KeyValuePair>,
    pub payload: bytes::Bytes,
}

impl PlainObject {
    /// Constructs a `PlainObject` with no LOC properties (for catalog, media timeline, CMAF, and event timelines).
    pub fn plain(payload: bytes::Bytes) -> Self;
    /// Partitions flat LOC `ExtensionHeaders` per LOC §3.1 and bundles them with `payload`.
    pub fn from_loc(headers: moqt::object::ExtensionHeaders, payload: bytes::Bytes) -> Self;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedObject {
    pub extension_headers: moqt::object::ExtensionHeaders,
    pub payload: bytes::Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectResult {
    pub object: ProtectedObject,
    /// `true` once per `(FullTrackName, KeyId)` when billed encrypted blocks cross 75% of `max_encrypted_blocks`.
    pub key_rotation_needed: bool,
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
    /// flat `ExtensionHeaders` so existing LOC readers work unchanged; mutable
    /// pairs whose keys are protected are dropped so they cannot shadow the
    /// authenticated or decrypted values.
    pub fn into_flat_extension_headers(self) -> (moqt::object::ExtensionHeaders, bytes::Bytes);
}

/// Parses Key ID (`0x02`) from the `0x0B` Immutable Properties block, failing
/// with `MissingKeyId` or `MalformedImmutableProperties`.
pub fn key_id(headers: &moqt::object::ExtensionHeaders) -> Result<KeyId, UnprotectError>;
```

LOC partitioning (`partition_loc_headers` / `PartitionedHeaders`) is `pub(crate)`; callers reach it only through `PlainObject::from_loc`. It routes `0x0C` (Audio Level) and `0x0D` (Video Config) to `encrypted`, `0x08` (Timescale) and `0x10` (Timestamp) to `immutable`, drops other protected keys (`0x02`, `0x0A`, `0x0B`, `0x32`), and puts all remaining pairs in `mutable`.

`DerivedTrackKey` exposes `protect(&self, metadata: ObjectMetadata, plain: &PlainObject) -> Result<ProtectResult, ProtectError>` and `unprotect(&self, metadata: ObjectMetadata, protected: &ProtectedObject) -> Result<UnprotectedObject, UnprotectError>` to skip per-object HKDF on the media hot path while accounting encrypted blocks in `Arc<KeyUsage>`. The pure one-shot `protect` and `unprotect` helpers are `pub(crate)` for crate tests only, so the public API always goes through `DerivedTrackKey` and its draft §6.3 `KeyUsage` accounting.

```rust
/// Errors constructing a `FullTrackName`.
#[derive(Debug, thiserror::Error)]
#[error("invalid full track name: empty namespace field or draft-18 §2.4.1 length limit exceeded")]
pub struct InvalidTrackName;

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
    #[error("AEAD authentication failed for key id {}", .key_id.get())]
    AuthenticationFailed { key_id: KeyId },
    #[error("malformed decrypted plaintext or Encrypted Properties List")]
    MalformedPlaintext,
}
```

### Lower-Layer Prerequisites in `crates/moqt`
`moqt` stays unaware of cryptography, with three small additions:
1. **`OriginalPublisher::write_transform` & `write_group_transform`**: `OriginalPublisher::write` takes `OutgoingObject` before `ObjectNumbering::place` assigns `(group_id, object_id)`, and `write_group` hard-codes `ExtensionHeaders::default()`. Because `protect` needs the assigned `Location` and `publisher_priority` before caching and sending, add `ObjectNumbering::preview(group) -> Result<Option<Placement>>` + `commit(placement)` and expose:
   ```rust
   pub async fn write_transform<E>(
       &self,
       namespace: &TrackNamespace,
       track_name: &TrackName,
       group: GroupBoundary,
       build: impl FnOnce(Location, u8) -> Result<(ExtensionHeaders, Bytes), E>,
   ) -> Result<Result<WriteOutcome, E>>
   ```
   and `write_group_transform` for single-object groups such as `catalog` (sending the returned `ExtensionHeaders` instead of `ExtensionHeaders::default()`). Because `preview` does not mutate `ObjectNumbering`, a failed `build` (e.g. `ObjectIdOutOfRange` or `AeadLimitReached`) leaves numbering untouched.
2. **`publisher_priority: u8` on received objects**: Add `pub publisher_priority: u8` to `moqt::TrackObject` (`crates/moqt/src/modules/moqt/domains/track_reader.rs`) and `moqt::client::ReceivedObject` (`crates/moqt/src/modules/client/subscription.rs`) so `broadcast` can reconstruct `SECURE_OBJECT_AAD`.
3. **`client::Session::version(&self) -> Version`**: Expose the negotiated `Version` so `broadcast` can reject E2EE on `Version::Draft14` (§6).

## 3. `broadcast` Integration, SDK APIs & Unknown Key ID Policy

### Shared Key Container (`broadcast::NamespaceKeys`)
`broadcast::NamespaceKeys` is a cloneable handle over `Arc<std::sync::RwLock<KeyState>>` (never held across `.await`). `KeyState` holds:
- `keys: NamespaceKeySet`
- `usage: HashMap<(FullTrackName, KeyId), Arc<KeyUsage>>` — persistent per-key block counters (§2)
- `derived: HashMap<(FullTrackName, KeyId), Arc<DerivedTrackKey>>` — derived key/salt cache, invalidated when a key is replaced or removed
- `rotation_needed: tokio::sync::broadcast::Sender<KeyRotationNeeded>` — one-event channel (no policy engine) emitting `KeyRotationNeeded { key_id: KeyId, track: FullTrackName }` once per `(FullTrackName, KeyId)` at the 75% threshold (§2), paired with a one-time `WARN` log (`tracing::warn!(%track_namespace, %track_name, key_id = key_id.get(), "AEAD encryption limit approaching; key rotation needed")`)

Sharing one `NamespaceKeys` across multiple participant namespaces in a room (e.g. `<room>/alice` and `<room>/bob`) is safe because HKDF binds `Serialized Full Track Name` (`namespace || track_name`); applications may also create distinct `NamespaceKeys` per participant.

### Publish Path in `crates/broadcast`
- **`Broadcast::with_keys(session: &Arc<client::Session>, namespace: Vec<String>, keys: NamespaceKeys) -> Result<Self, E2eeError>`**: Rejects `Version::Draft14` with `E2eeError::UnsupportedMoqtVersion(Version::Draft14)` (§6), stores `Some(keys)` on `ConnectedRelay`, and rejects `GroupBoundary::At(_)` on public `Broadcast::send_object` (§4).
- **`ConnectedRelay::send_object`**: When `keys` is `Some`, calls `origin.write_transform(...)`, builds `PlainObject::from_loc(object.extension_headers, object.payload)`, and encrypts via `keys.protect(&track, metadata, &plain)`. Covers all `TrackPublisher` tracks (LOC video, LOC audio stream/datagram, CMAF siblings, `<video>_timeline`), `RenditionTrack`, `CmafVideo`, and `Broadcast::send_object`.
- **`CatalogTrack::send` & `ConnectedRelay::send_group`**: When `keys` is `Some`, calls `origin.write_group_transform(...)` with `PlainObject::plain(payload)`, emitting `0x0B(Key ID)` + encrypted catalog JSON.
- **`Broadcast::publish_track(&self, name: &str, options: PublishTrackOptions) -> Result<BroadcastTrackWriter>`**: Routes `write` / `write_group` through `ConnectedRelay::send_object` / `send_group`, seeds the first Group ID from `wall_clock().micros()` (§4), exposes only `GroupBoundary::Next` / `GroupBoundary::Within`, and handles `u32::MAX` group rollover (§5). In `sdk/rust`, `LocalBroadcast::publish_track` and event timelines (`chat` and custom timelines: `sdk/rust` `LocalBroadcast::event_timeline`, `sdk/python` `LocalBroadcast.event_timeline`, `sdk/js` `EventTimelineWriter`) go through `Broadcast::publish_track` instead of calling `client::Session::publish_track` directly. In `sdk/python` they do when the broadcast has keys. In `sdk/js`, `EventTimelineWriter` and `LocalBroadcast.publishTrack` do; `MoqSession.publishTrack` writes plaintext.

### Receive Path in `crates/broadcast`
One receive helper is used across all subscribers:
```rust
impl TrackDecryption {
    pub fn for_track(
        keys: Option<&NamespaceKeys>,
        version: moqt::Version,
        namespace: moqt::TrackNamespace,
        track_name: moqt::TrackName,
    ) -> Result<Option<Self>, E2eeError>;
    pub fn try_unprotect(
        &self,
        object: moqt::client::ReceivedObject,
    ) -> Result<moqt::client::ReceivedObject, UnprotectError>;
}
```
(`moqt::TrackObject` converts into `ReceivedObject`, so one helper serves both). On success it replaces `payload` with plaintext and `extension_headers` with `UnprotectedObject::into_flat_extension_headers()`, so downstream consumers (`msf::Catalog::parse`, `mediapack::loc::Demuxer`, `LivePlayer`, `PlayingAudioLevel`, `videoDecoder`, Python `codecs.py`) see the same flat LOC headers (`TIMESTAMP_ID`, `TIMESCALE_ID`, `AUDIO_LEVEL_ID`, `VIDEO_CONFIG_ID`) as in a plaintext room.

Wired into:
- `CatalogReader` and `BroadcastReader` take optional `NamespaceKeys` and pass the decryptor to `CatalogReader` and every `TrackReceiveTask`.
- `following::{CatalogStream, TrackFollower, EventTimelineFollower}` take optional `NamespaceKeys` and build their decryptor with `TrackDecryption::for_track`.
- `sdk/js/wasm` (`wasm::Session`) and `sdk/python` (`python::Session`): subscriptions (`subscribe`, `subscribe_current_group`, `subscribe_group_start`) and `fetch` accept an optional `NamespaceKeys` handle and call `broadcast::TrackDecryption` inside Rust/WASM before yielding `MoqObject` / Python `Object` (dropping failed objects in the read loop). TypeScript and Python contain no crypto or header-partitioning code.

### SDK Public APIs
Each SDK separates sender construction `(key_id, key)` from receive-only construction so half-configured senders are unrepresentable, and exposes the 75%-limit rotation signal (`Key ID` + track) without a policy engine:

| SDK | Key Container & Constructors | Rotation Signal (75% Limit) | Publish Entry Point | Subscribe Entry Point |
| --- | --- | --- | --- | --- |
| **Rust** (`sdk/rust`, `moq_wasm::e2ee`) | `NamespaceKeys::new(key_id, key)` / `NamespaceKeys::receive_only()` (`add_key`, `set_send_key`, `remove_key`) | `keys.key_rotation_needed() -> broadcast::Receiver<KeyRotationNeeded>` (`{ key_id, track }`) | `create_broadcast(&session, ns).with_keys(keys)?` | `remote_broadcast.with_keys(keys)?` |
| **JS / Browser** (`sdk/js/src`, `moq-wasm/media`, via `sdk/js/wasm`) | `KeyRing.withSendKey(keyId, key)` / `KeyRing.receiveOnly()` (private constructor; `addKey`, `setSendKey`, `removeKey`) | `keyRing.onKeyRotationNeeded((event) => ...)` (`{ keyId, namespace, trackName }`, returns unsubscribe) | `createBroadcast(session, ns, { keys })` | `new RemoteBroadcast(session, ns, { keys })`, `new LivePlayer({ ..., keys })`, `new BroadcastCatalog(session, ns, { keys })` |
| **Python** (`sdk/python`, `moq_wasm.media`) | `KeyRing.with_send_key(key_id, key)` / `KeyRing.receive_only()` (no optional-arg constructor; `add_key`, `set_send_key`, `remove_key`) | `key_ring.on_key_rotation_needed(callback)` (`KeyRotationNeeded(key_id, namespace, track_name)`, returns unsubscribe) | `LocalBroadcast(session, ns, keys=key_ring)` | `RemoteBroadcast(session, ns, keys=key_ring)` |

In JS and Python, `KeyRing` holds an opaque handle to `broadcast::NamespaceKeys`; raw key bytes are copied into Rust/WASM memory on load and are never readable back.

### Unknown Key ID & Decryption Failure Policy (draft §3.9)
- **Unknown Key ID**: Discard immediately (no buffering) with rate-limited `WARN` logging.
  - Buffering unauthenticated ciphertexts lets a malicious relay exhaust memory with bogus Key IDs and adds latency to real-time media.
  - During rotation, every endpoint calls `add_key(new_id, key)` first, then the sender calls `set_send_key(new_id)`. A broadcast resends its catalog at once when its send key ID or the active send key's bytes change, so a member holding only the new key gets the catalog without waiting for the ≤ 30 s refresh; an app that writes `catalog` itself must write it again. If rotation races, a few frames drop until `add_key` runs and video recovers at the next group; for `catalog`, reopening `CatalogStream` (or waiting for the ≤ 30 s refresh) fetches the cached catalog once the key is installed.
  - **Flood-safe logging (AGENTS.md §7)**: Track seen unknown Key IDs per track, capped at 64 entries per track so a relay spraying random Key IDs cannot exhaust memory or flood `WARN`:
    - First drop for `(FullTrackName, KeyId)`: emit one `WARN` (`tracing::warn!(%track_namespace, %track_name, key_id = key_id.get(), "discarded object with unknown key id")`).
    - Subsequent drops for the same `(FullTrackName, KeyId)` (or any unseen Key ID past the 64-entry cap): increment a counter without logging at `WARN`.
    - Replacing or removing a key also clears the unknown-Key-ID mark of that ID, so a later drop warns again.
- **Other decryption failures**: `MissingKeyId`, `MalformedImmutableProperties`, `AuthenticationFailed`, `MalformedPlaintext` and `ObjectIdOutOfRange` warn once per `(FullTrackName, Option<KeyId>, failure kind)` with `"discarded object that could not be decrypted"`, capped at 64 entries per track in their own set. Replacing a key's bytes or removing the key forgets its marks, so a second wrong key warns again.
- **Indistinguishable discard (§3.9 SHOULD, §6.1.1)**: On any `UnprotectError` (`MissingKeyId`, `MalformedImmutableProperties`, `UnknownKeyId`, `AuthenticationFailed`, `MalformedPlaintext`, `ObjectIdOutOfRange`), the subscriber drops the object without resetting the QUIC stream, sending `UNSUBSCRIBE`, or closing the session, preventing a relay from using transport reactions as a forgery oracle. Local `WARN` lines give the relay no transport oracle.

## 4. Nonce Uniqueness Invariant

In Secure Objects (§3.6–§3.8), `nonce = moq_salt XOR (group_id(u64 BE) || object_id(u32 BE))`, and `(moq_key, moq_salt)` are derived deterministically from `(track_base_key, Serialized Full Track Name, cipher_suite, Key ID)`.

> **Invariant**: Under a given `track_base_key`, no publisher may encrypt two distinct objects with the same `(Key ID, Full Track Name, Group ID, Object ID)` — within one session or across publisher restarts and reconnects.

Reusing a `(moq_key, nonce)` pair under AES-GCM breaks confidentiality (XOR of plaintexts leaks) and integrity (the GHASH key `H` can be recovered, enabling arbitrary forgeries).

How `moqt` and `broadcast` uphold this invariant:
1. **Within one session**: `ObjectNumbering` (`crates/moqt/src/modules/moqt/domains/original_publisher/object_numbering.rs`) enforces strictly increasing `Location`s per track and rejects reused `(group_id, object_id)` or non-advancing `GroupBoundary::At`.
2. **Across publisher restarts and reconnects**: Every E2EE track seeds its first Group ID from wall-clock microseconds (`wall_clock().micros()` / `executor::system_time().as_micros() as u64`), never `0`:
   - Media tracks use `GroupAlignment::new(wall_clock().micros())` (`crates/broadcast/src/track_publisher.rs`), and `ensure_origin_track` (`crates/broadcast/src/relay_connection.rs`) seeds `OriginalPublisher::ensure_track` with wall-clock microseconds for `catalog`, `<video>_timeline`, and all broadcast tracks.
   - `Broadcast::publish_track` seeds its first Group ID from `wall_clock().micros()` and exposes only `GroupBoundary::Next` / `GroupBoundary::Within`.
   - Public `Broadcast::send_object` rejects `GroupBoundary::At(_)` on an E2EE broadcast so callers cannot override `first_group_id` via `ObjectNumbering::place`; crate-internal media writers (`TrackPublisher`, `RenditionTrack`, `CmafVideo`) use an internal aligned-send helper fed only by `GroupAlignment::new(wall_clock().micros())`.
   - Applications running concurrent publishers on one namespace or unable to rule out backward clock steps across rapid restarts must use distinct namespaces or rotate to a fresh `Key ID` per session.
3. **Renditions, CMAF siblings, and aligned audio**: Video renditions (`RenditionTrack`), CMAF siblings (`CmafVideo`), and video-aligned audio share Group IDs with their source video track for switching, but each has a distinct `TrackName` (`video`, `video_720p`, `video_cmaf`, `audio`). Because HKDF binds `Serialized Full Track Name`, each track derives independent `(moq_key, moq_salt)` values.

## 5. Object ID (32-bit) & Group ID (64-bit) Bounds (draft §3.6)

| `broadcast` Track Kind | Group Assignment | Can Object ID exceed `u32::MAX`? |
| --- | --- | --- |
| LOC Video & Renditions | Keyframe starts `GroupBoundary::At(group_id)` | Only if an encoder emits > 4.29B frames with zero keyframes (~414 days at 120 fps) |
| CMAF Video & Audio siblings | Mirrors LOC `GroupBoundary` 1:1 | Same as LOC |
| LOC Audio (following video) | Follows video keyframe groups | Only if video sends zero keyframes for ~2.7 years at 50 fps |
| LOC Audio-only (stream or datagram) | New group every `AUDIO_ONLY_GROUP_DURATION_US` (1 s) in `TrackPublisher::audio_group` | No (~50 objects/group even for `AudioDelivery::Datagram`) |
| Catalog (`catalog`) & Media Timeline (`<video>_timeline`) | Every write uses `GroupBoundary::Next` (`object_id == 0`) | No (always `0`) |
| Event Timelines (`chat`, robotics, custom) | Opens one group (`GroupBoundary::Next`), then writes `GroupBoundary::Within` | Yes without rollover, on long-lived high-rate timelines (~49.7 days at 1,000 events/s) |

Group IDs start from `wall_clock().micros()` (~1.77 × 10^15 ≈ 2^50.6) and increment by 1, fitting 64 bits for millennia.

Handling:
1. `DerivedTrackKey::protect` and `DerivedTrackKey::unprotect` validate `u32::try_from(location.object_id)`, returning `ProtectError::ObjectIdOutOfRange` / `UnprotectError::ObjectIdOutOfRange` and refusing to process any object with `object_id > u32::MAX` (draft §3.6 MUST NOT).
2. `OriginalPublisher::write_transform` previews placement before mutating `ObjectNumbering`, so `ObjectIdOutOfRange` fails the write without advancing the counter.
3. **Single-layer rollover in `broadcast`**: `BroadcastTrackWriter` (from `Broadcast::publish_track`) opens a new group (`GroupBoundary::Next`) whenever the next `GroupBoundary::Within` write would exceed `u32::MAX` (after writing `object_id == u32::MAX`). Because this lives in `broadcast`, all three SDKs inherit it without duplicating rollover logic. Media tracks fail with `ProtectError::ObjectIdOutOfRange` rather than opening a non-keyframe video group.

## 6. MoQT Versions (`draft-14` vs `draft-18`) & Relay Verification

### `draft-14` vs `draft-18` Immutable Properties
Both drafts use property type `0x0B` (`ExtensionHeaderType::ImmutableExtensions` in draft-14 §11.2; `IMMUTABLE_PROPERTIES` in draft-18 §12.7), with incompatible inner encodings:
- **`draft-14`**: QUIC 2-bit-prefix varints with absolute keys; multiple `0x0B` entries allowed.
- **`draft-18`**: `vi64` 1-bit-prefix varints with delta-encoded non-decreasing keys; at most one `0x0B` entry allowed.

`crates/moqt` validates `0x0B` on every received subgroup object, datagram, and FETCH object against the session's negotiated `Version` (`crates/moqt/src/modules/moqt/data_plane/immutable_properties.rs`), rejecting mismatches as `MALFORMED_TRACK`. A relay cannot translate `0x0B` between drafts because `SECURE_OBJECT_AAD` authenticates the exact `Serialized Immutable Properties` bytes (and draft-18 §12.7 forbids altering their serialization).

**Decision**: E2EE requires MoQT `draft-18` only.
- `draft-ietf-moq-secure-objects-01` §8.1 normatively references `draft-ietf-moq-transport-18`.
- `DEFAULT_VERSIONS` (`crates/moqt/src/modules/moqt/version.rs`) prefers `Version::Draft18` over `Version::Draft14`, so current clients and relays negotiate `draft-18` by default.
- Attaching `NamespaceKeys` to a `Broadcast` or subscriber on `Version::Draft14` fails immediately with `E2eeError::UnsupportedMoqtVersion`. Plaintext rooms still work on both drafts.

### Relay Audit (`services/relay`)
`services/relay` requires no changes for draft-18 E2EE (paths under `services/relay/src/modules/data_plane/`):
- **Ingress** (`ingress/stream_reader.rs`, `ingress/datagram_reader.rs`, `ingress/fetch_ingest.rs`): receives `moqt::object::Object` after `moqt` validates `0x0B` and stores it verbatim in `CachedObject`.
- **In-memory cache** (`cache/cached_object.rs`, `cache/track_cache.rs`): preserves `object.extension_headers` and `object.publisher_priority` untouched; `conflicts_with` treats differing `publisher_priority` as `MALFORMED_TRACK` and keeps the first object's headers on duplicate arrival.
- **Disk cache** (`cache/disk_cache.rs`, `cache/cached_object.rs`): spills only `object.payload` (`without_memory_payload()`); `extension_headers` and `publisher_priority` stay in RAM and reattach verbatim on `CachedObject::load()`.
- **Egress** (`egress/group_sender.rs`, `egress/fetch_delivery.rs`, `crates/moqt/src/modules/moqt/version/draft18/objects.rs`): `SubgroupEncoder::header` and `encode_datagram` always write `publisher_priority` explicitly (never `SUBGROUP_DEFAULT_PRIORITY` / `DATAGRAM_DEFAULT_PRIORITY`); `FetchEncoder` emits `FETCH_PRIORITY` on the first object and on any change; `put_properties` stable-sorts top-level pairs without modifying the inner `Bytes` of `0x0B`.

## 7. Recorder (`services/recorder`)

**Decision**: Server-side recording (`services/recorder`, both MP4 and MoQ archive/replay) is unsupported in E2EE rooms in v1. LOC `Timestamp` (`0x10`) and `Timescale` (`0x08`) remain in `0x0B` Immutable Properties so a later ciphertext-recording step needs no wire-format change.

Why ciphertext MoQ archiving is deferred from v1:
1. **Track discovery requires `catalog`**: `archive.rs` and `recorder.rs` parse `catalog` JSON for track names, codecs, and config switches; `room_recording.rs` rejects forwarded `PUBLISH` with `UNINTERESTED`.
2. **Immutable timing**: `recording_clock.rs` rewrites LOC `TIMESTAMP_ID` (`0x10`) into media time with `Timescale = 1_000_000` and rewrites event timeline JSON `T` → `M`. Neither is possible when `0x10` is inside authenticated `0x0B` and event timelines are encrypted.
3. **VOD synthesis**: `vod.rs` parses stored catalogs to synthesize `isLive: false`, `isComplete: true` VOD catalogs and `<video>_timeline`; an untrusted server cannot encrypt synthesized tracks.
4. **HKDF Full Track Name binding**: `replay.rs` serves archives under a replay namespace (`<room>/recordings/<id>/<member>/<content>/<index>`), which differs from the original `TrackNamespace` bound into `moq_key_label` (draft §3.7). Replaying ciphertext would require out-of-band original-namespace metadata, client-side wall-clock timeline reconstruction, and application key escrow.

**Fail-fast in v1**:
- `services/recorder/src/archive_receiver.rs` (`CatalogFeed`) is the single catalog reader for recording, archive, `--list-tracks`, and room recording: an object whose `0x0B` carries a Key ID and whose payload is not parseable MSF JSON fails the feed with the non-retryable error `"broadcast is end-to-end encrypted; server-side recording is unsupported"` and one `WARN` line (`track_namespace`, `key_id`). `archive.rs` creates its archive lazily, so no file is written.
- `services/recorder/src/room_recording.rs` surfaces that error in the member's `RoomRecord` status as soon as the member task ends instead of waiting for `--max-seconds`.

## 8. Plaintext Consumers Audit

| Component | Reads | Behavior in an E2EE Room |
| --- | --- | --- |
| `services/relay` | `0x0B` syntax check, `publisher_priority` | Works unchanged (draft-18 sessions) |
| `services/vts`, `temporary-apps`, `console`, `bot-dispatcher` | Control/auth metadata only | Works unchanged |
| `services/observability`, `crates/telemetry`, `crates/telemetry-report`, `crates/telemetry-otlp` | `ClientReport` (`PlayerStats`, `PublisherStats`, logs, spans) — no audio levels, video configs, catalogs, or payloads | Works unchanged (`viewer_delay_ms` / `arrival_delay_ms` use `TIMESTAMP_ID`, visible in `0x0B` and preserved after `unprotect`) |
| `services/recorder` | `catalog`, LOC media (`loc::Demuxer`), `TIMESTAMP_ID`, event timelines | Unsupported in v1; fails fast on encrypted `catalog` |
| `services/egress-gateway` | `catalog`, LOC media via `BroadcastReader` | Unsupported (untrusted server, holds no keys) |
| `services/sip-gateway` | `catalog`, LOC audio via `BroadcastReader` | Unsupported (untrusted server, holds no keys) |
| `services/ingest-gateway` | Publishes plaintext via `Broadcast` | Plaintext only (untrusted server; not an E2EE endpoint) |
| `crates/broadcast` | All broadcast tracks | E2EE boundary (`protect` on send, `unprotect` on receive) |
| `crates/mediapack`, `crates/msf` | Plaintext `LocObject`, `Catalog` | Works unchanged (runs before `protect` and after `unprotect`) |
| `crates/robotics` | `Broadcast` event timelines (`state`, `control`, `episode`, `action`) | Works with `Broadcast::with_keys`; the robot decrypts `action` with its own broadcast's keys, so that key set must hold every driver's key |
| `sdk/js` (`LivePlayer`, `PlayingAudioLevel`, `onAudioLevel`, `DeliveryObserver`, `videoDecoder`, `BroadcastCatalog`, `EventTimelineWriter`, `LocalBroadcast.publishTrack`) | `catalog`, LOC `TIMESTAMP_ID`/`TIMESCALE_ID`/`AUDIO_LEVEL_ID`/`VIDEO_CONFIG_ID`, payloads | Full E2EE — `wasm::Session` unprotects via `broadcast::TrackDecryption` and flattens `0x0B`/`0x0A` into `locHeader`; `LivePlayer.playingAudioLevel()` and `onAudioLevel` work client-side without leaking audio level |
| `sdk/python` (`RemoteBroadcast`, `codecs.py`, `Object`) | `catalog`, `VIDEO_CONFIG_ID`, `TIMESTAMP_ID`, payloads | Full E2EE — `_native.Subscription` unprotects via `broadcast::TrackDecryption` |
| `sdk/rust` (`RemoteBroadcast`, `loc_timestamp_micros`) | `catalog`, `TIMESTAMP_ID`, payloads | Full E2EE — `broadcast::following` unprotects via `NamespaceKeys` |
| `sdk/gstreamer` (`gst-plugin-moqt`) | Publishes via `Broadcast` | Plaintext in v1 (can opt into `Broadcast::with_keys` later) |
| `examples/python/moq-meeting-transcriber`, `moq-ai-voice-agent`, `moq-camera-detection`, `moq-chat-moderation`, `moq-ptz-tracking` | `catalog`, LOC audio/video, `chat` via `moq_wasm.pipecat` | Unsupported in E2EE rooms (server-side AI bots hold no keys) |
| `examples/rust/live-translate` | `catalog`, LOC audio via `RemoteBroadcast` | Unsupported in E2EE rooms (server-side translation holds no keys) |
| `examples/rust/moq-cli` | `catalog`, raw tracks (`subscribe.rs`) | Plaintext only in v1 |
| `examples/browser/examples/meeting` (and `media`) | `LocalBroadcast`, `RemoteBroadcast`, `LivePlayer` | E2EE-capable via `KeyRing` (optional room passphrase in the example UI; server-side recording and transcription unavailable) |

## 9. RFC 2119 Scope (`draft-ietf-moq-secure-objects-01`)

| Section | Requirement | Decision | Rationale |
| --- | --- | --- | --- |
| §2 | Payload portion `MAY` be E2E encrypted | Implement | Opt-in per broadcast/namespace via `NamespaceKeys`; plaintext rooms remain supported. |
| §3.3.3 | If plaintext/Encrypted Properties parsing fails at any stage, receiver `MUST` drop the object | Implement | `unprotect` returns `MalformedPlaintext`; `broadcast` discards the object. |
| §3.5 | Serialized Immutable Properties `MUST` include the Secure Object Key ID property | Implement | `protect` encodes `0x02` inside `0x0B` before constructing AAD. |
| §3.6 | Fail if Group ID > 2^64-1 or Object ID > 2^32-1; object `MUST NOT` be processed further | Implement | `u32::try_from(object_id)` rejects out-of-range IDs before crypto or delivery (§5). |
| §3.9 | Missing or unparsable Key ID property in Immutable Properties `MUST` discard object | Implement | Returns `MissingKeyId` / `MalformedImmutableProperties`; `broadcast` drops the object. |
| §3.9 | Unknown Key ID `MAY` buffer ciphertext and retry when key arrives | Defer | Discard immediately with rate-limited `WARN` to avoid unauthenticated buffer DoS, log floods, and stale media (§3). |
| §3.9 | Decryption failure for any other reason `MUST` discard ciphertext | Implement | All `UnprotectError` variants drop the object before decoders or parsers. |
| §3.9 | Invalid ciphertexts `SHOULD` be discarded indistinguishably from valid ones | Implement | Constant-time AES-GCM verification; the object is dropped with no transport reaction and a rate-limited `WARN` (§3). |
| §4.1 | All protected objects `MUST` include Key ID property (`0x02`) in Immutable Properties | Implement | Enforced by `protect` on every track including `catalog`. |
| §4.3 | Padding bytes `SHOULD` be set to `0x00` (sender) | Defer | Padding is omitted in v1; the voice-activity leak is accepted (Threat Model). |
| §4.3 | Receivers `MUST` ignore contents of Padding field | Implement | `unprotect` skips trailing `0x32` padding bytes without inspecting values. |
| §4.3 | Padding Property `MUST` be the last property in Encrypted Properties List if present | Implement | `unprotect` rejects bytes after `0x32` with `MalformedPlaintext`. |
| §5 | Track-associated data needing E2E auth `SHOULD` go in first object's Immutable Properties | Not applicable | Track metadata lives in the encrypted MSF `catalog` track rather than MoQT Track Properties. |
| §6.1.1 | Large fan-out (`2^x` clients, `2^y` messages) `SHOULD` use `(x+y)`-bit longer keys | Defer | v1 ships `AES_128_GCM_SHA256_128` (`0x0004`); `TrackBaseKey` allows adding `0x0005` (256-bit) without API changes. |
| §6.3 | Implementations `MUST` track AEAD encryption/decryption counts per `moq_key` within `[AEAD-LIMITS]` | Implement (AES-GCM blocks) | `NamespaceKeys` tracks per-`(FullTrackName, KeyId)` encrypted 16-byte blocks up to `2^36` (§2); decryption counters arrive with CTR-HMAC suites. |
| §6.3 | When approaching limits, implementations `MUST` arrange new keying material before exceeding | Implement | Emit one SDK rotation signal and `WARN` log per `(FullTrackName, KeyId)` at 75% (`3 * 2^34` blocks), and fail with `ProtectError::AeadLimitReached` at 100% (`2^36` blocks) (§2, §3). |
| §6.4.2 | Non-sequential IDs with intentional gaps `MUST` put Prior Group/Object ID Gap in Immutable Properties | Defer | `moqt::TrackWriter` emits `0x3C` as a mutable header; relay deletion detection is deferred from v1. |
| §6.4.2 | Absent Prior Group/Object ID Gap `MUST` assume gap of 1 (for deletion detection) | Not applicable | Optional relay deletion detection (§6.4) is not enabled in v1. |
| §6.5 | `RECOMMENDED` to signal completion; publishers `SHOULD` send End of Group (`0x3`) and End of Track (`0x4`) | Partial / defer `0x4` | `moqt::TrackWriter` sends `EndOfGroup` (`0x3`); `EndOfTrack` (`0x4`) is deferred (`PUBLISH_DONE` used). |
| §7.2 | Implementations `MUST` support `AES_128_GCM_SHA256_128` (`0x0004`) | Implement | Implemented as `CipherSuite::Aes128GcmSha256_128`. |
| §7.2 | Implementations `SHOULD` support `AES_128_CTR_HMAC_SHA256_80` (`0x0001`) | Defer | Not needed for LOC; `CipherSuite` and `TrackBaseKey` are `#[non_exhaustive]`. |

## 10. Delivery Plan

PRs are small, self-contained, and stacked lower layers first. Unit tests follow Arrange / Act / Assert (`.agents/rules/testing.md`).

| PR | Scope & Key Files | What It Proves | Tests |
| --- | --- | --- | --- |
| **1. `moqt` prerequisites** | `crates/moqt`: `object_numbering.rs` (`preview`/`commit`), `original_publisher.rs` (`write_transform`, `write_group_transform`), `track_reader.rs` & `client/subscription.rs` (`pub publisher_priority: u8`), `client/session.rs` (`version() -> Version`). | `OriginalPublisher` runs a fallible transform with assigned `(Location, publisher_priority)` without advancing numbering on error; subscribers receive `publisher_priority` on subgroup, datagram, and FETCH objects. | Unit tests for `preview`/`commit` rollback, `write_transform`/`write_group_transform`, and `publisher_priority` across draft-14 and draft-18; `proptest` for `ObjectNumbering` preview-then-commit equivalence; `cargo clippy --target wasm32-unknown-unknown`. |
| **2. `crates/secure-objects`** | `Cargo.toml` (workspace), `crates/secure-objects/Cargo.toml`, `src/{lib,keys,cipher,framing,error}.rs`. | Spec-compliant `0x0004` HKDF, CTR/nonce, AAD, draft-18 `0x0B`/`0x0A` framing, `0x32` padding skip, `u32` Object ID check, `FullTrackName` / `PlainObject`, per-block AEAD limit (`2^36` blocks, 75% signal, 100% hard-fail), and LOC header partitioning on native and `wasm32`. | Appendix B.1–B.4 vectors; unit tests for all `ProtectError`/`UnprotectError` variants, `encrypted_blocks` accounting (small audio to multi-MiB CMAF, 75% one-shot signal, 100% hard-fail), and key rotation/removal invariants; `proptest` round-trip over arbitrary `FullTrackName`s/LOC headers/payloads, single-bit tamper rejection on ciphertext/AAD/`publisher_priority`/Group ID/Object ID/track name, and boundary inputs (`object_id` at `0`, `u32::MAX`, `u32::MAX + 1`; empty payloads; varint edges); `wasm32` clippy. |
| **3. `crates/broadcast` E2EE** | `crates/broadcast/Cargo.toml`, `src/{e2ee.rs,broadcast.rs,relay_connection.rs,relay_connection/catalog_track.rs,catalog_reader.rs,reader.rs,reader/track_receive_task.rs,following.rs}`. | `NamespaceKeys` (persistent `KeyUsage`, `key_rotation_needed`), `Broadcast::with_keys`, `Broadcast::publish_track` (wall-clock seeding + `u32::MAX` rollover), encrypted catalog/media/CMAF/timelines on send, `TrackDecryption` + flat LOC reassembly on receive, draft-14 rejection, and dropping failed objects with no transport reaction and a rate-limited `WARN`. | `FakeRelay` unit tests: encrypted `Broadcast` → `BroadcastReader` and `following` (`CatalogStream`, `TrackFollower`, `EventTimelineFollower`); two sequential publisher sessions with the same key never colliding on `(group_id, object_id)`; `Broadcast::with_keys` rejecting caller `GroupBoundary::At(_)`; `BroadcastTrackWriter` rollover past `u32::MAX`; `KeyUsage` surviving cache rebuilds and firing `KeyRotationNeeded` once at 75%; key rotation across in-flight objects; unknown-key discard logging `WARN` once per `(track, Key ID)` and counting subsequent drops without stream reset; `wrong_key_warns_once_per_failure_kind_and_key_id`, `plaintext_object_with_keys_warns_once`, `an_authentication_failure_warns_after_64_unknown_keys`, and `replacing_or_removing_a_key_forgets_decryption_failure_marks` covering other decryption failures and key changes; `AUDIO_LEVEL`/`VIDEO_CONFIG` absent from wire `0x0B` and restored after `unprotect`; `draft-14` rejection. |
| **4. Rust SDK (`sdk/rust`)** | `sdk/rust/Cargo.toml`, `src/{lib.rs,e2ee.rs,media/local_broadcast.rs,media/remote_broadcast.rs,media/event_timeline.rs}`. | `BroadcastBuilder::with_keys`, `RemoteBroadcast::with_keys`, `NamespaceKeys::key_rotation_needed()`, and `EventTimeline` routing through `Broadcast::publish_track`. | Integration test against `services/relay`: Rust publisher → relay (cache holds ciphertext and `0x0B` with Key ID + Timestamp only, no `AUDIO_LEVEL`/`VIDEO_CONFIG` or plaintext catalog JSON) → Rust subscriber decrypting catalog, LOC media, and event timeline across key rotation. |
| **5. Python SDK (`sdk/python`)** | `sdk/python/Cargo.toml`, `src/{lib.rs,e2ee.rs,media_broadcast.rs,session.rs,subscription.rs}`, `python/moq_wasm/{_e2ee.py,_session.py}`, `python/moq_wasm/media/{__init__.py,_local_broadcast.py,_remote_broadcast.py}`. | `KeyRing.with_send_key` / `KeyRing.receive_only` and `on_key_rotation_needed`; `LocalBroadcast(..., keys=)` and `RemoteBroadcast(..., keys=)` encrypt/decrypt all tracks including `event_timeline` and `publish_track`; `codecs.py` sees decrypted `VIDEO_CONFIG_ID`. | `uv run pyright && uv run pytest` for `KeyRing` constructors/validation/rotation/signal, round-trip encrypt/decrypt, and unknown-key discard; real-relay cross-SDK test (Rust ↔ Python). |
| **6. Browser SDK (`sdk/js` + `wasm`)** | `sdk/js/Cargo.toml`, `sdk/js/wasm/{lib.rs,e2ee.rs,media_broadcast.rs,session.rs}`, `sdk/js/src/media/{index.ts,keyRing.ts,localBroadcast.ts,remoteBroadcast.ts,eventTimelineWriter.ts,player/livePlayer.ts,player/broadcastCatalog.ts,player/trackSubscriptions.ts}`. | `KeyRing.withSendKey` / `KeyRing.receiveOnly` and `onKeyRotationNeeded` in `moq-wasm/media`; `createBroadcast`, `LocalBroadcast.publishTrack`, `RemoteBroadcast`, `LivePlayer`, `BroadcastCatalog`, and `EventTimelineWriter` encrypt/decrypt in WASM while keeping `LivePlayer.playingAudioLevel()`, `onAudioLevel`, `videoDecoder`, and `DeliveryObserver` working. | `npm run wasm -w moq-wasm && npm run build -w moq-wasm`, `npm test --workspaces`, Prettier check, and browser E2E (`tests/browser-e2e/`) through a real relay testing E2EE video, audio + audio level, chat, and key rotation between two browser tabs (plus browser ↔ Rust/Python interop). |
| **7. Recorder fail-fast & example wiring** | `services/recorder/Cargo.toml`, `services/recorder/src/{archive_receiver.rs,recorder.rs,archive.rs,room_recording.rs}`; `examples/browser/examples/meeting/` (optional E2EE room passphrase UI). | Recorder fails fast on an E2EE broadcast; browser meeting example exercises E2EE end to end. | Recorder unit tests feeding a `secure-objects`-protected catalog to `CatalogFeed`, recording, archive, `--list-tracks`, and room recording asserting immediate `Err`; end-to-end smoke test of an encrypted meeting room through a real relay. |
