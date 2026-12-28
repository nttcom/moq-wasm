use std::sync::{Arc, Weak};

use crate::modules::moqt::domains::{
    connection::{Connection, LogicalRequestId, WireTrackAlias},
    session_context::SessionContext,
};

#[derive(Clone)]
pub(crate) enum SendTargets {
    Connection {
        connection: Weak<Connection>,
        track_alias: WireTrackAlias,
    },
    Publish {
        session: Arc<SessionContext>,
        request_id: LogicalRequestId,
    },
}

pub(crate) fn any_sent(results: Vec<anyhow::Result<()>>) -> anyhow::Result<()> {
    if results.iter().any(Result::is_ok) {
        return Ok(());
    }
    results
        .into_iter()
        .next()
        .unwrap_or_else(|| Err(anyhow::anyhow!("the track has no connection")))
}

impl SendTargets {
    pub(crate) fn resolve(&self) -> Vec<(Arc<Connection>, WireTrackAlias)> {
        match self {
            Self::Connection {
                connection,
                track_alias,
            } => connection
                .upgrade()
                .map(|connection| (connection, *track_alias))
                .into_iter()
                .collect(),
            Self::Publish {
                session,
                request_id,
            } => session.publish_subscription_targets(*request_id),
        }
    }
}
