use thiserror::Error;

use crate::{Redirect, RequestErrorCode, RequestFailure, wire::RequestKind};

#[derive(Debug, Error)]
#[non_exhaustive]
#[error("{kind:?} failed: {failure}")]
pub struct RequestError {
    pub kind: RequestKind,
    pub failure: RequestFailure,
}

/// A FETCH that did not succeed: the peer did not accept it (`Request`), or
/// its response stream did not arrive (`Stream`), as when the session ends
/// first.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum FetchError {
    #[error(transparent)]
    Request(#[from] RequestError),
    #[error(transparent)]
    Stream(anyhow::Error),
}

impl RequestError {
    pub(super) fn of(kind: RequestKind) -> impl FnOnce(RequestFailure) -> Self {
        move |failure| Self { kind, failure }
    }

    pub fn code(&self) -> RequestErrorCode {
        self.failure.code()
    }

    pub fn reason(&self) -> String {
        self.failure.reason()
    }

    /// Where the peer's REDIRECT sends the request; see
    /// [`RequestFailure::redirect`].
    pub fn redirect(&self) -> Option<&Redirect> {
        self.failure.redirect()
    }
}
