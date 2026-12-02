use std::sync::Arc;

use moqt::{
    TokenKeeper, client,
    executor::{self, AbortOnDrop},
};
use tokio::sync::watch;

use super::{SessionEnd, end};

/// Holds the session's `TokenKeeper` and ends the session with
/// `TokenExpired` once its token expired unrefreshed.
pub(super) struct TokenRefreshTask {
    _join_handle: AbortOnDrop,
}

impl TokenRefreshTask {
    pub(super) fn run(
        keeper: TokenKeeper,
        client: Arc<client::Session>,
        end_sender: watch::Sender<Option<SessionEnd>>,
    ) -> Self {
        let join_handle = executor::spawn("moq-wasm-token-refresh", async move {
            keeper.expired().await;
            end(&end_sender, SessionEnd::TokenExpired);
            client.close().await;
        })
        .abort_on_drop();
        Self {
            _join_handle: join_handle,
        }
    }
}
