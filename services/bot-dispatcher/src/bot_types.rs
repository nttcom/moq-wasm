use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use google_cloud::MetadataToken;
use job_launcher::JobLauncher;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

pub(crate) struct BotType {
    pub(crate) launcher: JobLauncher,
    pub(crate) args: Vec<String>,
    pub(crate) grace: Duration,
    pub(crate) max_run: Duration,
    pub(crate) max_running: usize,
    /// Of `max_running`, how many one app's bots may take.
    pub(crate) max_running_per_app: usize,
    /// Held from counting this type's running bots until the new one is in
    /// the active index, so that no other start counts in between.
    pub(crate) counting: Mutex<()>,
    options: Option<BTreeMap<String, Vec<Value>>>,
    choices: Option<Vec<BotChoice>>,
}

impl BotType {
    /// Whether the bot's key is a binding key paired with its Google ID token
    /// instead of a standalone credential. Cloud Run bots read their ID token
    /// from the metadata server; a Cloud Run Job's environment override is
    /// readable by whoever can view executions.
    pub(crate) fn key_binds_id_token(&self) -> bool {
        matches!(
            self.launcher,
            JobLauncher::CloudRun { .. } | JobLauncher::CloudRunService { .. }
        )
    }

    pub(crate) fn accepts(&self, options: Option<&Value>) -> bool {
        if let Some(choices) = &self.choices {
            return options
                .is_some_and(|options| choices.iter().any(|choice| choice.options == *options));
        }
        let (Some(table), Some(options)) = (&self.options, options) else {
            return true;
        };
        let Value::Object(options) = options else {
            return false;
        };
        options.iter().all(|(name, value)| {
            table
                .get(name)
                .is_some_and(|allowed| allowed.contains(value))
        })
    }

    pub(crate) fn choices(&self) -> &[BotChoice] {
        self.choices.as_deref().unwrap_or_default()
    }

    pub(crate) fn options(&self) -> &BTreeMap<String, Vec<Value>> {
        static EMPTY: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        self.options.as_ref().unwrap_or(&EMPTY)
    }
}

pub(crate) struct BotTypes(BTreeMap<String, BotType>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotTypeEntry {
    launcher: LauncherEntry,
    #[serde(default)]
    args: Vec<String>,
    grace_seconds: u64,
    max_seconds: u64,
    max_running: usize,
    max_running_per_app: Option<usize>,
    options: Option<BTreeMap<String, Vec<Value>>>,
    choices: Option<Vec<BotChoice>>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BotChoice {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) options: Value,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum LauncherEntry {
    Local { program: PathBuf },
    CloudRun { job: String },
    CloudRunService { url: String },
    Kubernetes { job: Value },
}

impl BotTypes {
    pub(crate) fn parse(text: &str, metadata_token: &Arc<MetadataToken>) -> Result<Self> {
        let entries: BTreeMap<String, BotTypeEntry> =
            serde_json::from_str(text).context("invalid bot types")?;
        let client = reqwest::Client::new();
        let mut types = BTreeMap::new();
        for (name, entry) in entries {
            ensure!(
                !name.is_empty()
                    && name.bytes().all(|byte| byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'-'),
                "bot type {name:?} is not one element of [a-z0-9-]"
            );
            ensure!(
                entry
                    .max_running_per_app
                    .is_none_or(|per_app| (1..=entry.max_running).contains(&per_app)),
                "max_running_per_app of bot type {name:?} is not between 1 and its max_running"
            );
            ensure!(
                entry.options.is_none() || entry.choices.is_none(),
                "bot type {name:?} has both options and choices"
            );
            if let Some(choices) = &entry.choices {
                ensure!(
                    !choices.is_empty(),
                    "choices of bot type {name:?} are empty"
                );
                let mut ids = BTreeSet::new();
                for choice in choices {
                    ensure!(
                        !choice.id.is_empty()
                            && choice.id.bytes().all(|byte| byte.is_ascii_lowercase()
                                || byte.is_ascii_digit()
                                || byte == b'-'
                                || byte == b'.'),
                        "choice id {:?} of bot type {name:?} is not made of [a-z0-9.-]",
                        choice.id
                    );
                    ensure!(
                        ids.insert(choice.id.as_str()),
                        "choice id {:?} of bot type {name:?} is repeated",
                        choice.id
                    );
                    ensure!(
                        !choice.label.trim().is_empty(),
                        "choice {:?} of bot type {name:?} has no label",
                        choice.id
                    );
                    ensure!(
                        choice.options.is_object(),
                        "options of choice {:?} of bot type {name:?} is not an object",
                        choice.id
                    );
                }
            }
            for (option, values) in entry.options.iter().flatten() {
                ensure!(
                    !values.is_empty()
                        && values.iter().all(|value| matches!(
                            value,
                            Value::String(_) | Value::Bool(_) | Value::Number(_)
                        )),
                    "option {option:?} of bot type {name:?} is not a non-empty array of strings, booleans or numbers"
                );
            }
            let launcher = match entry.launcher {
                LauncherEntry::Local { program } => JobLauncher::Local { program },
                LauncherEntry::CloudRun { job } => JobLauncher::CloudRun {
                    job,
                    client: client.clone(),
                    metadata_token: Arc::clone(metadata_token),
                },
                LauncherEntry::CloudRunService { url } => JobLauncher::CloudRunService {
                    url,
                    client: client.clone(),
                },
                LauncherEntry::Kubernetes { job } => {
                    JobLauncher::kubernetes(job).with_context(|| format!("bot type {name:?}"))?
                }
            };
            types.insert(
                name,
                BotType {
                    launcher,
                    args: entry.args,
                    grace: Duration::from_secs(entry.grace_seconds),
                    max_run: Duration::from_secs(entry.max_seconds),
                    max_running: entry.max_running,
                    max_running_per_app: entry
                        .max_running_per_app
                        .unwrap_or(entry.max_running.div_ceil(2)),
                    counting: Mutex::new(()),
                    options: entry.options,
                    choices: entry.choices,
                },
            );
        }
        Ok(Self(types))
    }

    pub(crate) fn get(&self, name: &str) -> Option<&BotType> {
        self.0.get(name)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<BotTypes> {
        BotTypes::parse(text, &Arc::new(MetadataToken::new(reqwest::Client::new())))
    }

    #[test]
    fn reads_each_type_with_its_launcher() {
        // Arrange
        let text = r#"{
            "recorder": {"launcher": {"kind": "cloud-run", "job": "projects/p/locations/r/jobs/rec"},
                         "args": ["record"], "grace_seconds": 300, "max_seconds": 7200, "max_running": 5},
            "agent": {"launcher": {"kind": "cloud-run-service", "url": "https://bot.example"},
                      "grace_seconds": 30, "max_seconds": 3600, "max_running": 1},
            "chat": {"launcher": {"kind": "local", "program": "/bin/chat"},
                     "grace_seconds": 30, "max_seconds": 3600, "max_running": 1},
            "kubernetes": {"launcher": {"kind": "kubernetes", "job": {
                               "metadata": {"generateName": "kubernetes-"},
                          "spec": {"template": {"spec": {"containers": [{"image": "agent"}]}}}}},
                           "grace_seconds": 30, "max_seconds": 3600, "max_running": 1}
        }"#;

        // Act
        let types = parse(text).unwrap();

        // Assert
        let recorder = types.get("recorder").unwrap();
        assert!(recorder.key_binds_id_token());
        assert_eq!(recorder.args, ["record"]);
        assert_eq!(recorder.grace, Duration::from_secs(300));
        assert!(types.get("agent").unwrap().key_binds_id_token());
        assert!(!types.get("chat").unwrap().key_binds_id_token());
        assert!(!types.get("kubernetes").unwrap().key_binds_id_token());
    }

    #[test]
    fn a_kubernetes_job_needs_a_container() {
        // Arrange
        let text = r#"{"agent": {"launcher": {"kind": "kubernetes", "job": {"metadata": {}}},
                       "grace_seconds": 1, "max_seconds": 1, "max_running": 1}}"#;

        // Act / Assert
        assert!(parse(text).is_err());
    }

    #[test]
    fn a_type_name_must_be_one_namespace_element() {
        // Arrange
        let text = r#"{"a/b": {"launcher": {"kind": "local", "program": "/bin/x"},
                       "grace_seconds": 1, "max_seconds": 1, "max_running": 1}}"#;

        // Act / Assert
        assert!(parse(text).is_err());
    }

    fn with_options(options: &str) -> Result<BotTypes> {
        parse(&format!(
            r#"{{"recorder": {{"launcher": {{"kind": "local", "program": "/bin/x"}},
                 "grace_seconds": 1, "max_seconds": 1, "max_running": 1, "options": {options}}}}}"#
        ))
    }

    #[test]
    fn an_options_table_maps_each_option_to_scalar_values() {
        // Act / Assert
        assert!(
            with_options(r#"{"layout": ["combined"], "composite": [true, false], "fps": [30]}"#)
                .is_ok()
        );
        for invalid in [
            r#"[]"#,
            r#"{"layout": "combined"}"#,
            r#"{"layout": []}"#,
            r#"{"layout": [null]}"#,
            r#"{"layout": [["combined"]]}"#,
            r#"{"layout": [{"name": "combined"}]}"#,
        ] {
            assert!(with_options(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn a_type_with_a_table_accepts_only_the_options_it_names_with_their_values() {
        // Arrange
        let types =
            with_options(r#"{"layout": ["combined", "per-track"], "composite": [true, false]}"#)
                .unwrap();
        let recorder = types.get("recorder").unwrap();

        // Act / Assert
        assert!(recorder.accepts(None));
        assert!(recorder.accepts(Some(&serde_json::json!({}))));
        assert!(recorder.accepts(Some(&serde_json::json!({ "layout": "per-track" }))));
        assert!(recorder.accepts(Some(
            &serde_json::json!({ "layout": "combined", "composite": true })
        )));
        assert!(!recorder.accepts(Some(&serde_json::json!(["layout"]))));
        assert!(!recorder.accepts(Some(&serde_json::json!({ "format": "mp4" }))));
        assert!(!recorder.accepts(Some(&serde_json::json!({ "layout": "grid" }))));
        assert!(!recorder.accepts(Some(&serde_json::json!({ "composite": "true" }))));
    }

    #[test]
    fn a_per_app_maximum_is_between_one_and_the_types_maximum() {
        // Arrange
        let with_per_app = |per_app: usize| {
            parse(&format!(
                r#"{{"recorder": {{"launcher": {{"kind": "local", "program": "/bin/x"}},
                     "grace_seconds": 1, "max_seconds": 1, "max_running": 2,
                     "max_running_per_app": {per_app}}}}}"#
            ))
        };

        // Act / Assert
        assert!(with_per_app(1).is_ok());
        assert!(with_per_app(2).is_ok());
        assert!(with_per_app(0).is_err());
        assert!(with_per_app(3).is_err());
    }

    fn with_choices(choices: &str) -> Result<BotTypes> {
        parse(&format!(
            r#"{{"transcriber": {{"launcher": {{"kind": "local", "program": "/bin/x"}},
                 "grace_seconds": 1, "max_seconds": 1, "max_running": 1, "choices": {choices}}}}}"#
        ))
    }

    #[test]
    fn a_type_with_choices_accepts_only_an_exact_choice_options() {
        // Arrange
        let types = with_choices(
            r#"[{"id": "haas-ja", "label": "Haas-ja (GPU)", "options": {"asr": "haas-ja"}},
                {"id": "haas-ja-intended", "label": "Haas-ja intended (GPU)",
                 "options": {"asr": "haas-ja", "style": "intended"}}]"#,
        )
        .unwrap();
        let transcriber = types.get("transcriber").unwrap();

        // Act / Assert
        assert_eq!(
            transcriber.choices()[0],
            BotChoice {
                id: "haas-ja".to_string(),
                label: "Haas-ja (GPU)".to_string(),
                options: serde_json::json!({ "asr": "haas-ja" }),
            }
        );
        assert!(transcriber.accepts(Some(&serde_json::json!({ "asr": "haas-ja" }))));
        assert!(transcriber.accepts(Some(
            &serde_json::json!({ "style": "intended", "asr": "haas-ja" })
        )));
        assert!(!transcriber.accepts(None));
        assert!(!transcriber.accepts(Some(
            &serde_json::json!({ "asr": "haas-ja", "style": "verbatim" })
        )));
        assert!(!transcriber.accepts(Some(&serde_json::json!({ "asr": "cohere-transcribe-2" }))));
        assert!(!transcriber.accepts(Some(&serde_json::json!("haas-ja"))));
    }

    #[test]
    fn malformed_choices_fail_startup() {
        // Arrange / Act / Assert
        for invalid in [
            r#"[]"#,
            r#"[{"id": "Haas", "label": "Haas", "options": {"asr": "haas-ja"}}]"#,
            r#"[{"id": "haas ja", "label": "Haas", "options": {"asr": "haas-ja"}}]"#,
            r#"[{"id": "haas-ja", "label": " ", "options": {"asr": "haas-ja"}}]"#,
            r#"[{"id": "haas-ja", "label": "Haas", "options": "haas-ja"}]"#,
            r#"[{"id": "haas-ja", "label": "Haas", "options": {}},
                {"id": "haas-ja", "label": "Again", "options": {}}]"#,
        ] {
            assert!(with_choices(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn a_type_cannot_have_both_options_and_choices() {
        // Arrange
        let text = r#"{"transcriber": {"launcher": {"kind": "local", "program": "/bin/x"},
                       "grace_seconds": 1, "max_seconds": 1, "max_running": 1,
                       "options": {"asr": ["haas-ja"]},
                       "choices": [{"id": "haas-ja", "label": "Haas-ja", "options": {"asr": "haas-ja"}}]}}"#;

        // Act / Assert
        assert!(parse(text).is_err());
    }

    #[test]
    fn a_type_without_a_table_accepts_any_options() {
        // Arrange
        let types = parse(
            r#"{"chat": {"launcher": {"kind": "local", "program": "/bin/chat"},
                         "grace_seconds": 30, "max_seconds": 3600, "max_running": 1}}"#,
        )
        .unwrap();

        // Act / Assert
        assert!(
            types
                .get("chat")
                .unwrap()
                .accepts(Some(&serde_json::json!("anything")))
        );
    }

    #[test]
    fn a_type_with_a_table_returns_it() {
        // Arrange
        let types =
            with_options(r#"{"layout": ["combined", "per-track"], "composite": [true, false]}"#)
                .unwrap();

        // Act
        let options = types.get("recorder").unwrap().options();

        // Assert
        assert_eq!(
            options,
            &BTreeMap::from([
                (
                    "composite".to_string(),
                    vec![Value::Bool(true), Value::Bool(false)]
                ),
                (
                    "layout".to_string(),
                    vec![
                        Value::String("combined".to_string()),
                        Value::String("per-track".to_string())
                    ]
                ),
            ])
        );
    }

    #[test]
    fn a_type_without_a_table_returns_an_empty_option_table() {
        // Arrange
        let types = parse(
            r#"{"chat": {"launcher": {"kind": "local", "program": "/bin/chat"},
                         "grace_seconds": 30, "max_seconds": 3600, "max_running": 1}}"#,
        )
        .unwrap();

        // Act
        let options = types.get("chat").unwrap().options();

        // Assert
        assert!(options.is_empty());
    }
}
