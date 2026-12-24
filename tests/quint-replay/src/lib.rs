//! Reads the traces `docs/architecture/moqt/models/mbt.sh` generates from the
//! Quint models, for the model-based tests that replay them.
//!
//! The readers panic on a missing or malformed trace: only tests use them.

use std::{fs, path::PathBuf};

pub use serde_json::Value;

const TRACES_ENV: &str = "MODEL_TRACES";

pub struct Trace {
    pub path: PathBuf,
    pub states: Vec<Value>,
}

pub fn traces() -> Vec<Trace> {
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

pub fn action(state: &Value) -> &str {
    state["mbt::actionTaken"].as_str().unwrap()
}

pub fn nondet<'a>(state: &'a Value, name: &str) -> Option<&'a Value> {
    let pick = &state["mbt::nondetPicks"][name];
    (tag(pick) == "Some").then(|| &pick["value"])
}

/// The model variable `name`, with or without the `<instance>::` prefix an
/// instance module adds.
pub fn var<'a>(state: &'a Value, name: &str) -> &'a Value {
    let suffix = format!("::{name}");
    state
        .as_object()
        .unwrap()
        .iter()
        .find(|(key, _)| *key == name || key.ends_with(&suffix))
        .map(|(_, value)| value)
        .unwrap_or_else(|| panic!("no variable {name}"))
}

pub fn int(value: &Value) -> i64 {
    value["#bigint"].as_str().unwrap().parse().unwrap()
}

pub fn uint(value: &Value) -> u64 {
    u64::try_from(int(value)).unwrap()
}

pub fn boolean(value: &Value) -> bool {
    value.as_bool().unwrap()
}

pub fn tag(value: &Value) -> &str {
    value["tag"].as_str().unwrap()
}

pub fn tuple(value: &Value) -> &[Value] {
    value["#tup"].as_array().unwrap()
}

pub fn set(value: &Value) -> &[Value] {
    value["#set"].as_array().unwrap()
}

pub fn map(value: &Value) -> impl Iterator<Item = (&Value, &Value)> {
    value["#map"].as_array().unwrap().iter().map(|entry| {
        let entry = entry.as_array().unwrap();
        (&entry[0], &entry[1])
    })
}
