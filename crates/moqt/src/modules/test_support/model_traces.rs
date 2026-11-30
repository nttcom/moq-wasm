//! Reads the traces of a Quint model that `docs/architecture/moqt/models/mbt.sh`
//! generates with `quint run --mbt` (Informal Trace Format) for a
//! model-based test.

use std::{fs, path::PathBuf};

use serde_json::Value;

/// Names the directory holding the `*.itf.json` traces.
const TRACES_ENV: &str = "MODEL_TRACES";

pub(crate) struct Trace {
    pub(crate) path: PathBuf,
    /// The first state is the model's `init`.
    pub(crate) states: Vec<Value>,
}

/// Every trace in the directory `MODEL_TRACES` names; panics when it is unset
/// or holds none.
pub(crate) fn traces() -> Vec<Trace> {
    let dir = std::env::var(TRACES_ENV).unwrap_or_else(|_| panic!("set {TRACES_ENV}"));
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("reading {dir}: {error}"))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(".itf.json"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no traces in {dir}");
    paths
        .into_iter()
        .map(|path| {
            let json: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            let states = json["states"].as_array().unwrap().clone();
            Trace { path, states }
        })
        .collect()
}

/// The action that led to `state`.
pub(crate) fn action(state: &Value) -> &str {
    state["mbt::actionTaken"].as_str().unwrap()
}

/// The value the action picked for its `nondet` binding `name`, if it ran one.
#[allow(
    dead_code,
    reason = "for the model-based tests of models with nondet picks, tuples, sets and maps"
)]
pub(crate) fn nondet<'a>(state: &'a Value, name: &str) -> Option<&'a Value> {
    let pick = &state["mbt::nondetPicks"][name];
    (tag(pick) == "Some").then(|| &pick["value"])
}

/// The model variable `name`, prefixed in the trace with its module path.
pub(crate) fn var<'a>(state: &'a Value, name: &str) -> &'a Value {
    let suffix = format!("::{name}");
    state
        .as_object()
        .unwrap()
        .iter()
        .find(|(key, _)| key.ends_with(&suffix))
        .map(|(_, value)| value)
        .unwrap_or_else(|| panic!("no variable {name}"))
}

pub(crate) fn int(value: &Value) -> i64 {
    value["#bigint"].as_str().unwrap().parse().unwrap()
}

pub(crate) fn boolean(value: &Value) -> bool {
    value.as_bool().unwrap()
}

/// The variant of a sum type value; its payload is `value["value"]`.
pub(crate) fn tag(value: &Value) -> &str {
    value["tag"].as_str().unwrap()
}

#[allow(
    dead_code,
    reason = "for the model-based tests of models with nondet picks, tuples, sets and maps"
)]
pub(crate) fn tuple(value: &Value) -> &[Value] {
    value["#tup"].as_array().unwrap()
}

#[allow(
    dead_code,
    reason = "for the model-based tests of models with nondet picks, tuples, sets and maps"
)]
pub(crate) fn set(value: &Value) -> &[Value] {
    value["#set"].as_array().unwrap()
}

/// The entries of a map, as key-value pairs.
#[allow(
    dead_code,
    reason = "for the model-based tests of models with nondet picks, tuples, sets and maps"
)]
pub(crate) fn map(value: &Value) -> impl Iterator<Item = (&Value, &Value)> {
    value["#map"].as_array().unwrap().iter().map(|entry| {
        let entry = entry.as_array().unwrap();
        (&entry[0], &entry[1])
    })
}
