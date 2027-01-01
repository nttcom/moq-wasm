//! Reads the traces `docs/architecture/moqt/models/mbt.sh` generates from the
//! Quint models and replays them on the code, for the model-based tests.
//!
//! A model-based test implements [`Driver`] and calls [`replay_all`]. One that
//! needs a loop of its own runs it with [`replay_every_trace`].
//!
//! Everything panics on a missing or malformed trace: only tests use it.

use std::{collections::BTreeMap, fmt::Debug, fs, io::Write, path::PathBuf};

use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, Error},
};
use tokio::runtime::{Builder, RngSeed};

pub use pretty_assertions::assert_eq;
pub use serde_json::Value;

const TRACES_ENV: &str = "MODEL_TRACES";

pub struct Trace {
    /// The place of the trace among those replayed.
    pub index: usize,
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
        .enumerate()
        .map(|(index, path)| {
            let json: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            let states = json["states"].as_array().unwrap().clone();
            Trace {
                index,
                path,
                states,
            }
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

pub fn set(value: &Value) -> &[Value] {
    value["#set"].as_array().unwrap()
}

pub fn map(value: &Value) -> impl Iterator<Item = (&Value, &Value)> {
    value["#map"].as_array().unwrap().iter().map(|entry| {
        let entry = entry.as_array().unwrap();
        (&entry[0], &entry[1])
    })
}

/// Deserializes a model integer that uses a negative value for "none".
pub fn negative_as_none<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    i64::deserialize(deserializer).map(|value| u64::try_from(value).ok())
}

/// Deserializes a model map keyed `0..N` into an array.
pub fn by_index<'de, D, T, const N: usize>(deserializer: D) -> Result<[T; N], D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let mut map = BTreeMap::<usize, T>::deserialize(deserializer)?;
    if !map.keys().copied().eq(0..N) {
        return Err(D::Error::custom(format_args!(
            "the map is not keyed 0..{N}"
        )));
    }
    Ok(std::array::from_fn(|index| map.remove(&index).unwrap()))
}

/// A model sum type whose variants carry no value, by its tag.
#[derive(Debug, PartialEq, Deserialize)]
pub struct Tag {
    pub tag: String,
}

/// One step of a trace: the action the model took and the state it left.
pub struct Step<S> {
    pub action: String,
    pub state: S,
    picks: BTreeMap<String, Value>,
}

impl<S> Step<S> {
    /// The value the action picked for the `nondet` `name`; panics when it
    /// picked none.
    pub fn pick<T: DeserializeOwned>(&self, name: &str) -> T {
        self.try_pick(name)
            .unwrap_or_else(|| panic!("{} picks no {name}", self.action))
    }

    /// As [`Step::pick`], for a `nondet` that only some actions pick.
    pub fn try_pick<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        self.picks.get(name).map(|value| {
            itf::from_value(value.clone()).unwrap_or_else(|error| panic!("pick {name}: {error}"))
        })
    }

    /// Every pick as ` name=value`, for the line a replay prints per step.
    fn picked(&self) -> String {
        self.picks
            .iter()
            .map(|(name, value)| {
                let value = value
                    .get("#bigint")
                    .and_then(Value::as_str)
                    .map_or_else(|| value.to_string(), str::to_owned);
                format!(" {name}={value}")
            })
            .collect()
    }
}

/// Drives the code through one trace. [`replay_all`] makes a new one per trace.
#[expect(
    async_fn_in_trait,
    reason = "replayed on a current-thread runtime, so the futures need no Send bound"
)]
pub trait Driver: Sized {
    /// The model's variables, without the `<instance>::` prefix: the value of
    /// the variable when the model has one, else a record of all of them.
    ///
    /// Sum types arrive as `{tag, value}`: use
    /// `#[serde(tag = "tag", content = "value")]`. Fields that `State` does
    /// not have are ignored.
    type State: DeserializeOwned + Debug;

    /// `index` is [`Trace::index`] and `steps` the whole trace, the initial
    /// state first.
    async fn new(index: usize, steps: &[Step<Self::State>]) -> Self;

    async fn step(&mut self, before: &Self::State, step: &Step<Self::State>);

    /// Asserts that the code is in the model's state; called after `new` and
    /// after every step.
    async fn check(&mut self, model: &Self::State);
}

/// Replays every trace in `MODEL_TRACES` with a [`Driver`] of its own.
pub fn replay_all<D: Driver>() {
    replay_every_trace(replay::<D>);
}

/// Runs `replay` on every trace in `MODEL_TRACES`, each on a runtime of its own
/// with a paused clock. The order of `select!` branches differs between traces
/// and is the same in every run. `replay` counts the steps of each action.
pub fn replay_every_trace(replay: impl AsyncFn(&Trace, &mut BTreeMap<String, usize>)) {
    let mut replayed = BTreeMap::new();
    for trace in traces() {
        Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .rng_seed(RngSeed::from_bytes(&trace.index.to_le_bytes()))
            .build()
            .unwrap()
            .block_on(replay(&trace, &mut replayed));
    }
    // Not `eprintln!`, which a passing test keeps to itself.
    writeln!(std::io::stderr(), "replayed steps: {replayed:?}").unwrap();
}

/// Every state of `trace`, the initial one first.
fn steps<S: DeserializeOwned>(trace: &Trace) -> Vec<Step<S>> {
    let path = trace.path.display();
    trace
        .states
        .iter()
        .enumerate()
        .map(|(index, state)| {
            load(state).unwrap_or_else(|error| panic!("{path} step {index}: {error}"))
        })
        .collect()
}

async fn replay<D: Driver>(trace: &Trace, replayed: &mut BTreeMap<String, usize>) {
    let path = trace.path.display();
    let steps = steps::<D::State>(trace);
    assert_eq!(steps[0].action, "init", "{path}");
    eprintln!("{path} init");
    let mut driver = D::new(trace.index, &steps).await;
    driver.check(&steps[0].state).await;
    for (index, pair) in steps.windows(2).enumerate() {
        let (before, step) = (&pair[0].state, &pair[1]);
        eprintln!(
            "{path} step {}: {}{}",
            index + 1,
            step.action,
            step.picked()
        );
        driver.step(before, step).await;
        driver.check(&step.state).await;
        *replayed.entry(step.action.clone()).or_default() += 1;
    }
}

fn load<S: DeserializeOwned>(state: &Value) -> Result<Step<S>, itf::Error> {
    let record = state.as_object().unwrap();
    let mut variables = serde_json::Map::new();
    for (key, value) in record {
        if key.starts_with("mbt::") || key.starts_with('#') {
            continue;
        }
        let name = key.rsplit("::").next().unwrap();
        let previous = variables.insert(name.to_owned(), value.clone());
        assert!(previous.is_none(), "two variables are named {name}");
    }
    let model = if variables.len() == 1 {
        std::mem::take(variables.values_mut().next().unwrap())
    } else {
        Value::Object(variables)
    };
    let picks = record["mbt::nondetPicks"]
        .as_object()
        .unwrap()
        .keys()
        .filter_map(|name| Some((name.clone(), nondet(state, name)?.clone())))
        .collect();
    Ok(Step {
        action: action(state).to_owned(),
        state: itf::from_value(model)?,
        picks,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;

    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(tag = "tag", content = "value")]
    enum Cut {
        Waiting,
        At(u64),
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Single {
        sent_locations: BTreeSet<(u64, u64)>,
        per_group: BTreeMap<u64, u64>,
        cut: Cut,
        #[serde(deserialize_with = "negative_as_none")]
        newest: Option<u64>,
    }

    fn int(value: i64) -> Value {
        json!({ "#bigint": value.to_string() })
    }

    fn state(action: &str, picks: Value, variables: Value) -> Value {
        let mut state = variables;
        state["#meta"] = json!({ "index": 0 });
        state["mbt::actionTaken"] = json!(action);
        state["mbt::nondetPicks"] = picks;
        state
    }

    fn single(cut: Value, newest: i64) -> Value {
        json!({
            "instance::model::s": {
                "sentLocations": { "#set": [{ "#tup": [int(1), int(2)] }] },
                "perGroup": { "#map": [[int(0), int(3)]] },
                "cut": cut,
                "newest": int(newest),
            }
        })
    }

    struct SingleDriver {
        picked: Vec<u64>,
    }

    impl Driver for SingleDriver {
        type State = Single;

        async fn new(_index: usize, _steps: &[Step<Single>]) -> Self {
            Self { picked: Vec::new() }
        }

        async fn step(&mut self, before: &Single, step: &Step<Single>) {
            assert_eq!(before.cut, Cut::Waiting);
            assert_eq!(before.newest, None);
            self.picked.push(step.pick("g"));
        }

        async fn check(&mut self, model: &Single) {
            assert_eq!(model.sent_locations, BTreeSet::from([(1, 2)]));
            assert_eq!(model.per_group, BTreeMap::from([(0, 3)]));
            if let Cut::At(cut) = model.cut {
                assert_eq!((self.picked.as_slice(), cut), ([7].as_slice(), 4));
                assert_eq!(model.newest, Some(5));
            }
        }
    }

    #[tokio::test]
    async fn a_single_variable_is_the_state() {
        // Arrange
        let waiting = json!({ "tag": "Waiting", "value": { "#tup": [] } });
        let at = json!({ "tag": "At", "value": int(4) });
        let none = json!({ "tag": "None", "value": { "#tup": [] } });
        let some = json!({ "tag": "Some", "value": int(7) });
        let trace = Trace {
            index: 0,
            path: "trace".into(),
            states: vec![
                state("init", json!({ "g": none }), single(waiting, -1)),
                state("advance", json!({ "g": some }), single(at, 5)),
            ],
        };

        let mut replayed = BTreeMap::new();

        // Act
        replay::<SingleDriver>(&trace, &mut replayed).await;

        // Assert
        assert_eq!(replayed, BTreeMap::from([("advance".to_owned(), 1)]));
    }

    #[test]
    fn a_map_keyed_from_zero_is_an_array() {
        // Arrange
        #[derive(Deserialize)]
        struct Keyed(#[serde(deserialize_with = "by_index")] [u64; 2]);
        let full = json!({ "#map": [[int(1), int(5)], [int(0), int(4)]] });
        let gap = json!({ "#map": [[int(0), int(4)], [int(2), int(5)]] });

        // Act
        let full = itf::from_value::<Keyed>(full).unwrap();
        let gap = itf::from_value::<Keyed>(gap);

        // Assert
        assert_eq!(full.0, [4, 5]);
        assert!(gap.is_err());
    }

    #[test]
    fn several_variables_are_a_record() {
        // Arrange
        #[derive(Deserialize)]
        struct Several {
            count: u64,
            done: bool,
        }
        let json = state(
            "init",
            json!({}),
            json!({ "instance::count": int(2), "instance::done": true }),
        );

        // Act
        let step: Step<Several> = load(&json).unwrap();

        // Assert
        assert_eq!((step.state.count, step.state.done), (2, true));
    }

    #[test]
    #[should_panic(expected = "init picks no g")]
    fn picking_what_the_action_did_not_pick_panics() {
        // Arrange
        let none = json!({ "tag": "None", "value": { "#tup": [] } });
        let json = state("init", json!({ "g": none }), json!({ "done": true }));
        let step: Step<bool> = load(&json).unwrap();

        // Act / Assert
        step.pick::<u64>("g");
    }
}
