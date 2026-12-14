use std::{mem, sync::Arc};

use super::{
    ControlChannel, RequestEnd, RequestStreamKind, Scope, cancel, cancelled, request_streams,
};
use crate::modules::{
    moqt::{
        control_plane::enums::RequestId, data_plane::stream::stream_sender::StreamSender,
        domains::connection::Connection,
    },
    transport::transport_send_stream::TransportSendError,
};

#[derive(Debug, Clone, Default)]
pub(super) enum ServedFetch<R = Arc<StreamSender>> {
    #[default]
    Open,
    ResponseAttached(R),
    OkSent {
        response: Option<R>,
    },
    ResponseEnded {
        response: Option<R>,
    },
}

impl<R> ServedFetch<R> {
    pub(super) fn attach(self, response: R) -> Self {
        match self {
            Self::Open | Self::ResponseAttached(_) => Self::ResponseAttached(response),
            Self::OkSent { .. } => Self::OkSent {
                response: Some(response),
            },
            Self::ResponseEnded { .. } => Self::ResponseEnded {
                response: Some(response),
            },
        }
    }

    pub(super) fn ok_sent(self) -> Option<Self> {
        match self {
            Self::Open => Some(Self::OkSent { response: None }),
            Self::ResponseAttached(response) => Some(Self::OkSent {
                response: Some(response),
            }),
            Self::OkSent { .. } => Some(self),
            Self::ResponseEnded { .. } => None,
        }
    }

    pub(super) fn response_ended(self) -> Option<Self> {
        match self {
            Self::Open => Some(Self::ResponseEnded { response: None }),
            Self::ResponseAttached(response) => Some(Self::ResponseEnded {
                response: Some(response),
            }),
            Self::ResponseEnded { .. } => Some(self),
            Self::OkSent { .. } => None,
        }
    }

    pub(super) fn response(&self) -> Option<&R> {
        match self {
            Self::Open => None,
            Self::ResponseAttached(response) => Some(response),
            Self::OkSent { response } | Self::ResponseEnded { response } => response.as_ref(),
        }
    }
}

impl ControlChannel {
    pub(super) async fn advance_fetch(
        &self,
        request_id: RequestId,
        progress: impl FnOnce(ServedFetch) -> Option<ServedFetch>,
    ) -> Result<(), TransportSendError> {
        let ended = {
            let mut requests = self.requests();
            let Some(stream) = requests.incoming.get_mut(&request_id) else {
                return Ok(());
            };
            if let Some(fetch) = progress(mem::take(&mut stream.fetch)) {
                stream.fetch = fetch;
                return Ok(());
            }
            requests.incoming.remove(&request_id)
        };
        match ended {
            Some(stream) => stream.sender.close().await,
            None => Ok(()),
        }
    }

    pub(crate) async fn fetch_response_stopped(
        connection: &Arc<Connection>,
        request_id: RequestId,
    ) {
        if let Some(scope) = Scope::of(&Arc::downgrade(connection)) {
            request_streams::incoming::fetch_cancelled(&scope, request_id).await;
        }
    }

    pub(crate) async fn fetch_response_ended(
        &self,
        request_id: RequestId,
    ) -> Result<(), TransportSendError> {
        self.advance_fetch(request_id, ServedFetch::response_ended)
            .await
    }

    pub(crate) fn attach_fetch_response(
        &self,
        request_id: RequestId,
        response: &Arc<StreamSender>,
    ) -> bool {
        match self.requests().incoming.get_mut(&request_id) {
            Some(stream) if stream.kind == RequestStreamKind::Fetch => {
                stream.fetch = mem::take(&mut stream.fetch).attach(response.clone());
                true
            }
            _ => false,
        }
    }

    pub(super) async fn reset_cancelled_fetch(&self, request_id: RequestId) -> bool {
        let Some(stream) = self.take_incoming(request_id, RequestEnd::Closed) else {
            return false;
        };
        let response = stream.fetch.response().cloned();
        if let Err(error) = cancel(Some(stream)).await {
            tracing::debug!(%error, "could not reset the request stream of a cancelled FETCH");
        }
        if let Some(response) = response
            && let Err(error) = response.reset(cancelled()).await
        {
            tracing::debug!(%error, "could not reset the response stream of a cancelled FETCH");
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::ServedFetch;

    #[derive(Debug, Clone, Copy)]
    enum Op {
        Attach(u8),
        OkSent,
        ResponseEnded,
    }

    fn ops() -> impl Strategy<Value = Vec<Op>> {
        let op = prop_oneof![
            (0..4u8).prop_map(Op::Attach),
            Just(Op::OkSent),
            Just(Op::ResponseEnded),
        ];
        vec(op, 0..12)
    }

    proptest! {
        #[test]
        fn ends_once_both_ok_and_response_are_done(ops in ops()) {
            // Arrange
            let mut fetch = Some(ServedFetch::<u8>::Open);
            let (mut ok_sent, mut response_ended, mut response) = (false, false, None);

            for op in ops {
                let Some(current) = fetch.take() else {
                    break;
                };

                // Act
                fetch = match op {
                    Op::Attach(stream) => {
                        response = Some(stream);
                        Some(current.attach(stream))
                    }
                    Op::OkSent => {
                        ok_sent = true;
                        current.ok_sent()
                    }
                    Op::ResponseEnded => {
                        response_ended = true;
                        current.response_ended()
                    }
                };

                // Assert
                prop_assert_eq!(fetch.is_none(), ok_sent && response_ended);
                if let Some(fetch) = &fetch {
                    prop_assert_eq!(fetch.response(), response.as_ref());
                }
            }
        }
    }
}
