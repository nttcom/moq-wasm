use thiserror::Error;

use crate::modules::moqt::domains::session_creator::SetupRejected;

/// Why `Session::connect` failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConnectError {
    /// The server closed the connection before SERVER_SETUP with
    /// UNAUTHORIZED or EXPIRED_AUTH_TOKEN (draft-14 §13.1.1, draft-18
    /// §15.10.1): it refuses the same token again.
    #[error(transparent)]
    Unauthorized(anyhow::Error),
    /// The server could not be reached or did not answer in time, or it
    /// refused the session with another code, such as INTERNAL_ERROR when it
    /// could not verify the token.
    #[error(transparent)]
    Other(anyhow::Error),
}

impl ConnectError {
    pub(super) fn new(error: anyhow::Error) -> Self {
        if error
            .downcast_ref::<SetupRejected>()
            .is_some_and(SetupRejected::refuses_token)
        {
            Self::Unauthorized(error)
        } else {
            Self::Other(error)
        }
    }
}
