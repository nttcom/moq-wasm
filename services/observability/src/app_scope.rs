use auth_token::{ANONYMOUS_APP_ID, TEMPORARY_APP_ID_PREFIX};

pub(crate) const APP_CLIENT_SESSION: &str = "peer = 'client' AND app_id = {app:String}";
pub(crate) const APP_NAMESPACE: &str =
    "(namespace = {app:String} OR startsWith(namespace, concat({app:String}, '/')))";
const DEMO_CLIENT_SESSION: &str = "peer = 'client' AND (app_id = {anonymous:String} OR startsWith(app_id, {temporary_prefix:String}))";
const DEMO_NAMESPACE: &str = "(namespace = {anonymous:String} OR startsWith(namespace, concat({anonymous:String}, '/')) OR startsWith(namespace, {temporary_prefix:String}))";

/// Whose rows a query reads: one app, or the anonymous app and every temporary app together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppScope {
    App(String),
    Demos,
}

impl AppScope {
    pub(crate) fn client_sessions_condition(&self) -> &'static str {
        match self {
            Self::App(_) => APP_CLIENT_SESSION,
            Self::Demos => DEMO_CLIENT_SESSION,
        }
    }

    pub(crate) fn namespaces_condition(&self) -> &'static str {
        match self {
            Self::App(_) => APP_NAMESPACE,
            Self::Demos => DEMO_NAMESPACE,
        }
    }

    pub(crate) fn params(&self) -> Vec<(&'static str, String)> {
        match self {
            Self::App(app_id) => vec![("app", app_id.clone())],
            Self::Demos => vec![
                ("anonymous", ANONYMOUS_APP_ID.to_string()),
                ("temporary_prefix", TEMPORARY_APP_ID_PREFIX.to_string()),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use auth_token::{ANONYMOUS_APP_ID, TEMPORARY_APP_ID_PREFIX};

    use super::{APP_CLIENT_SESSION, APP_NAMESPACE, AppScope};

    #[test]
    fn an_app_scope_keeps_its_conditions_and_app_param() {
        // Arrange
        let scope = AppScope::App("app-1".to_string());

        // Act / Assert
        assert_eq!(scope.client_sessions_condition(), APP_CLIENT_SESSION);
        assert_eq!(scope.namespaces_condition(), APP_NAMESPACE);
        assert_eq!(scope.params(), vec![("app", "app-1".to_string())]);
    }

    #[test]
    fn the_demo_scope_matches_the_anonymous_and_temporary_apps() {
        // Arrange
        let scope = AppScope::Demos;

        // Act / Assert
        assert_eq!(
            scope.client_sessions_condition(),
            "peer = 'client' AND (app_id = {anonymous:String} OR startsWith(app_id, {temporary_prefix:String}))"
        );
        assert_eq!(
            scope.namespaces_condition(),
            "(namespace = {anonymous:String} OR startsWith(namespace, concat({anonymous:String}, '/')) OR startsWith(namespace, {temporary_prefix:String}))"
        );
        assert_eq!(
            scope.params(),
            vec![
                ("anonymous", ANONYMOUS_APP_ID.to_string()),
                ("temporary_prefix", TEMPORARY_APP_ID_PREFIX.to_string()),
            ]
        );
    }
}
