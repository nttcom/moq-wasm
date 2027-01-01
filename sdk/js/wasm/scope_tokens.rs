use std::collections::{HashMap, VecDeque};

/// How many closed sessions keep their token, for the records they still emit.
const KEPT_CLOSED_SESSIONS: usize = 8;

/// The token each session's telemetry records are sent under, by tracing scope.
#[derive(Default)]
pub(crate) struct ScopeTokens {
    tokens: HashMap<u64, String>,
    closed: VecDeque<u64>,
}

impl ScopeTokens {
    pub(crate) fn set(&mut self, scope: u64, token: String) {
        self.tokens.insert(scope, token);
    }

    pub(crate) fn get(&self, scope: u64) -> Option<String> {
        self.tokens.get(&scope).cloned()
    }

    /// `scope`'s session is over. Its token goes once `KEPT_CLOSED_SESSIONS`
    /// later ones are.
    pub(crate) fn close(&mut self, scope: u64) {
        if !self.tokens.contains_key(&scope) {
            return;
        }
        self.closed.push_back(scope);
        if self.closed.len() > KEPT_CLOSED_SESSIONS
            && let Some(oldest) = self.closed.pop_front()
        {
            self.tokens.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_closed_sessions_keep_their_token() {
        // Arrange: one session that stays open and one more closed one than are kept
        let mut tokens = ScopeTokens::default();
        let closed = 1..=KEPT_CLOSED_SESSIONS as u64 + 1;
        tokens.set(0, "open".to_string());
        for scope in closed.clone() {
            tokens.set(scope, format!("token {scope}"));
        }

        // Act
        for scope in closed.clone() {
            tokens.close(scope);
        }

        // Assert
        assert_eq!(tokens.get(0).as_deref(), Some("open"));
        assert_eq!(tokens.get(1), None);
        assert!(closed.skip(1).all(|scope| tokens.get(scope).is_some()));
    }

    #[test]
    fn a_session_without_a_token_takes_no_place_among_the_closed_ones() {
        // Arrange
        let mut tokens = ScopeTokens::default();
        tokens.set(0, "closed first".to_string());
        tokens.close(0);

        // Act
        for scope in 1..=KEPT_CLOSED_SESSIONS as u64 {
            tokens.close(scope);
        }

        // Assert
        assert!(tokens.get(0).is_some());
    }
}
