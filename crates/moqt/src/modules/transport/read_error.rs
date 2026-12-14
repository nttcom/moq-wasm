use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ReadError {
    #[error("stream closed by peer")]
    Closed,
    #[error("stream reset by peer with code {0}")]
    Reset(u64),
    #[error("connection lost")]
    ConnectionLost,
}
