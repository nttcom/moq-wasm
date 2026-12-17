use std::{sync::Arc, time::Duration};

use anyhow::Context;

use crate::modules::executor::{MaybeSend, MaybeSync};

/// The claims MoQT token refresh needs from an AUTHORIZATION_TOKEN: the app
/// whose `[appId]/update_auth_token` track receives refreshed tokens, and the
/// token's expiry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenClaims {
    pub app_id: String,
    /// When the token expires, as a duration since the Unix epoch; `None`
    /// when the token does not expire.
    pub expires_at: Option<Duration>,
}

impl TokenClaims {
    pub(crate) fn read(reader: &TokenClaimsReader, token: &str) -> anyhow::Result<Self> {
        reader
            .read(token)
            .context("the token is not a JWT with an appId claim")
    }

    pub(crate) fn later(&self, next: Self) -> anyhow::Result<Self> {
        if next.app_id != self.app_id {
            anyhow::bail!("the refreshed token is of app {}", next.app_id);
        }
        if let (Some(next_expiry), Some(expiry)) = (next.expires_at, self.expires_at)
            && next_expiry <= expiry
        {
            anyhow::bail!("the refreshed token does not expire later than the current one");
        }
        Ok(next)
    }
}

#[cfg(not(target_arch = "wasm32"))]
type ReadFn = dyn Fn(&str) -> Option<TokenClaims> + Send + Sync;
#[cfg(target_arch = "wasm32")]
type ReadFn = dyn Fn(&str) -> Option<TokenClaims>;

/// Reads [`TokenClaims`] from an AUTHORIZATION_TOKEN without verifying its
/// signature. `None` when the token has no readable claims.
#[derive(Clone)]
pub struct TokenClaimsReader(Arc<ReadFn>);

impl TokenClaimsReader {
    pub fn new<F>(read: F) -> Self
    where
        F: Fn(&str) -> Option<TokenClaims> + MaybeSend + MaybeSync + 'static,
    {
        Self(Arc::new(read))
    }

    pub(crate) fn read(&self, token: &str) -> Option<TokenClaims> {
        (self.0)(token)
    }
}

pub(crate) fn auth_token_reader() -> TokenClaimsReader {
    TokenClaimsReader::new(|token| {
        auth_token::decode_unverified_claims(token).map(|claims| TokenClaims {
            app_id: claims.app_id,
            expires_at: claims.exp.map(Duration::from_secs),
        })
    })
}
