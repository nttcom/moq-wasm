use thiserror::Error;

use crate::{RequestErrorCode, RequestFailure, wire::RequestKind};

/// A failed request; `code` gives the draft's error code for it.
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

    /// The draft's error code for the failure; see [`RequestFailure::code`].
    pub fn code(&self) -> RequestErrorCode {
        self.failure.code()
    }

    /// The peer's reason phrase or a description of the failure; see
    /// [`RequestFailure::reason`].
    pub fn reason(&self) -> String {
        self.failure.reason()
    }
}
