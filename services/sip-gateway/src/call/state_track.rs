use anyhow::Result;
use broadcast::Broadcast;
use bytes::Bytes;
use serde::Serialize;

pub(crate) const STATE_TRACK_NAME: &str = "call";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallState {
    Dialing,
    Ringing,
    Answered,
    Ended(EndReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EndReason {
    Status(u16),
    Hangup,
    Timeout,
    Limit,
    Gateway,
}

#[derive(Serialize)]
struct StateObject<'a> {
    state: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl CallState {
    fn to_json(&self) -> Vec<u8> {
        let (state, reason) = match self {
            Self::Dialing => ("dialing", None),
            Self::Ringing => ("ringing", None),
            Self::Answered => ("answered", None),
            Self::Ended(reason) => ("ended", Some(reason.label())),
        };
        serde_json::to_vec(&StateObject { state, reason }).expect("the state serializes")
    }
}

impl EndReason {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Status(status) => status.to_string(),
            Self::Hangup => "hangup".to_string(),
            Self::Timeout => "timeout".to_string(),
            Self::Limit => "limit".to_string(),
            Self::Gateway => "gateway".to_string(),
        }
    }
}

pub(crate) struct StateTrack {
    broadcast: Broadcast,
}

impl StateTrack {
    pub(crate) async fn open(broadcast: Broadcast) -> Result<Self> {
        broadcast
            .declare_tracks(&[STATE_TRACK_NAME.to_string()])
            .await?;
        Ok(Self { broadcast })
    }

    pub(crate) async fn publish(&self, state: &CallState) -> Result<()> {
        self.broadcast
            .send_group(STATE_TRACK_NAME, Bytes::from(state.to_json()))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_is_one_json_object_with_the_reason_only_when_ended() {
        // Act / Assert
        assert_eq!(CallState::Ringing.to_json(), br#"{"state":"ringing"}"#);
        assert_eq!(
            CallState::Ended(EndReason::Status(486)).to_json(),
            br#"{"state":"ended","reason":"486"}"#
        );
        assert_eq!(
            CallState::Ended(EndReason::Hangup).to_json(),
            br#"{"state":"ended","reason":"hangup"}"#
        );
    }
}
