use crate::modules::{
    executor::{BoxFuture, MaybeSend, MaybeSync},
    moqt::domains::endpoint::CertificateVerification,
    transport::{
        accept_error::AcceptError, application_protocol::ApplicationProtocols,
        connect_target::ConnectTarget, connect_timing::ConnectTiming,
        transport_connection::BoxedConnection,
    },
};
use async_trait::async_trait;
use std::time::Duration;

pub(crate) type TransportAccepting = BoxFuture<anyhow::Result<BoxedConnection>>;

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
pub(crate) trait TransportConnectionCreator: MaybeSend + MaybeSync + 'static {
    const WEB_SOCKET_HEAD_START: Option<Duration> = None;

    fn client(
        verification: &CertificateVerification,
        protocols: ApplicationProtocols,
        max_concurrent_bidi_streams: u32,
    ) -> anyhow::Result<Self>
    where
        Self: Sized;
    fn server(
        cert_path: &str,
        key_path: &str,
        port_num: u16,
        keep_alive_sec: u64,
        protocols: ApplicationProtocols,
        max_concurrent_bidi_streams: u32,
    ) -> anyhow::Result<Self>
    where
        Self: Sized;
    async fn create_new_transport(
        &self,
        target: &ConnectTarget,
        timing: &mut ConnectTiming,
    ) -> anyhow::Result<BoxedConnection>;
    async fn accept_new_transport(&self) -> Result<TransportAccepting, AcceptError>;
    fn refuse_new_connections(&self);
    async fn wait_idle(&self);
    fn local_port(&self) -> anyhow::Result<u16>;
}
