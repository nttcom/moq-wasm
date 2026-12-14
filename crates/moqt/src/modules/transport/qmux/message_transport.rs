use async_trait::async_trait;
use bytes::Bytes;

use crate::modules::executor::MaybeSend;

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
pub(crate) trait MessageSink: MaybeSend + 'static {
    async fn send(&mut self, message: Bytes) -> anyhow::Result<()>;
    async fn close(&mut self, reason: &str) -> anyhow::Result<()>;
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
pub(crate) trait MessageSource: MaybeSend + 'static {
    async fn receive(&mut self) -> anyhow::Result<Option<Bytes>>;
}
