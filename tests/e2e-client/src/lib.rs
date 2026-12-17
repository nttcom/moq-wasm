use std::env;

use bytes::Bytes;
use moqt::{
    CertificateVerification, ClientConfig, Endpoint, QUIC, Session,
    object::{
        ExtensionHeaders, ForwardingPreference, Location, Object, ObjectStatus, SubgroupStart,
    },
};

const DEFAULT_RELAY_URL: &str = "moqt://127.0.0.1:4433";
const PUBLISHER_PRIORITY: u8 = 128;

/// `MOQT_E2E_RELAY_URL`, or relay-a of `docker compose`.
pub fn relay_url() -> String {
    env::var("MOQT_E2E_RELAY_URL").unwrap_or_else(|_| DEFAULT_RELAY_URL.to_string())
}

/// A session to `url` over QUIC that skips certificate verification.
pub async fn connect(url: &str) -> anyhow::Result<Session> {
    let endpoint = Endpoint::<QUIC>::create_client(&ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        ..ClientConfig::default()
    })?;
    endpoint.connect(url).await?.await
}

/// The header of subgroup 0 of `group_id`, the only subgroup the suites publish.
pub fn subgroup_zero(group_id: u64) -> SubgroupStart {
    SubgroupStart {
        group_id,
        subgroup_id: 0,
        publisher_priority: PUBLISHER_PRIORITY,
        ends_group: false,
    }
}

/// A Normal object of subgroup 0.
pub fn payload_object(group_id: u64, object_id: u64, payload: impl Into<Bytes>) -> Object {
    Object {
        location: Location {
            group_id,
            object_id,
        },
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: PUBLISHER_PRIORITY,
        status: ObjectStatus::Normal,
        extension_headers: ExtensionHeaders::default(),
        payload: payload.into(),
        ends_group: false,
    }
}
