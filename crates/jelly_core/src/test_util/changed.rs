use std::fmt;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::{Index, select};
use proptest::test_runner::{Config, RngSeed, TestRunner};
use serde_json::{Value, json};

const TIME_LIMIT: Duration = Duration::from_secs(10);

/// One of the recordings with up to four bytes changed, taken out, or put in, or its end cut off.
pub fn changed_bytes(recordings: Vec<Vec<u8>>) -> impl Strategy<Value = Vec<u8>> {
    let change = (0..5u8, any::<Index>(), any::<u8>());
    (select(recordings), vec(change, 1..=4)).prop_map(|(mut bytes, changes)| {
        for (kind, at, byte) in changes {
            if bytes.is_empty() {
                break;
            }
            let at = at.index(bytes.len());
            match kind {
                0 => bytes[at] = byte,
                1 => bytes[at] ^= 1 << (byte % 8),
                2 => drop(bytes.remove(at)),
                3 => bytes.insert(at, byte),
                _ => bytes.truncate(at),
            }
        }
        bytes
    })
}

/// One of the recorded documents with a value replaced by an extreme one or by one of another type.
pub fn changed_json(recordings: Vec<Value>) -> impl Strategy<Value = Value> {
    (select(recordings), json_change(1)).prop_map(|(json, change)| change.applied(json))
}

/// For a scripted node that changes one of its first `answers` answers as [`changed_json`] does.
pub fn json_change(answers: usize) -> impl Strategy<Value = JsonChange> {
    (0..answers, any::<Index>(), select(extremes()))
        .prop_map(|(answers_before, at, extreme)| JsonChange { answers_before, at, extreme })
}

#[derive(Debug, Clone)]
pub struct JsonChange {
    answers_before: usize,
    at: Index,
    extreme: Value,
}

impl JsonChange {
    /// What a node answers instead of `answer`. Its change is taken out of `pending` once made.
    pub fn answer(pending: &mut Option<Self>, answer: Value) -> Value {
        match pending {
            None => answer,
            Some(change) => match change.answers_before.checked_sub(1) {
                Some(left) => {
                    change.answers_before = left;
                    answer
                }
                None => pending.take().expect("it is pending").applied(answer),
            },
        }
    }

    fn applied(&self, mut json: Value) -> Value {
        let mut paths = Vec::new();
        add_leaves(&json, String::new(), &mut paths);
        let changed = json.pointer_mut(self.at.get(&paths));
        *changed.expect("the path is one of its own") = self.extreme.clone();
        json
    }
}

fn add_leaves(value: &Value, path: String, paths: &mut Vec<String>) {
    match value {
        Value::Object(fields) if !fields.is_empty() => {
            for (name, field) in fields {
                let name = name.replace('~', "~0").replace('/', "~1");
                add_leaves(field, format!("{path}/{name}"), paths);
            }
        }
        Value::Array(items) if !items.is_empty() => {
            for (index, item) in items.iter().enumerate() {
                add_leaves(item, format!("{path}/{index}"), paths);
            }
        }
        Value::Null
        | Value::Bool(_)
        | Value::Number(_)
        | Value::String(_)
        | Value::Array(_)
        | Value::Object(_) => paths.push(path),
    }
}

/// Numbers come as text too, since a node can write them either way.
fn extremes() -> Vec<Value> {
    let numbers = [
        json!(0),
        json!(1),
        json!(-1),
        json!(i64::MAX),
        json!(i64::MIN),
        json!(u64::MAX),
        json!(u64::MAX - 1),
        json!(1e300),
    ];
    let text = numbers.iter().map(|number| json!(number.to_string()));
    let wide = [u128::MAX.to_string(), "f".repeat(64), format!("0x{}", "f".repeat(64))];
    let others = [
        json!(null),
        json!(true),
        json!(""),
        json!("\u{1f980}\u{202e}"),
        json!("a".repeat(5_000)),
        json!([]),
        json!({}),
    ];
    text.chain(wide.map(Value::from)).chain(others).chain(numbers.clone()).collect()
}

/// Fails if `read` panics on one of `cases` values, or takes ten seconds over it.
#[track_caller]
pub fn assert_reads_any<S>(cases: u32, changed: S, read: impl Fn(S::Value) + Send + Sync + 'static)
where
    S: Strategy,
    S::Value: Clone + fmt::Debug + Send + 'static,
{
    let read = Arc::new(read);
    let config = Config {
        cases,
        rng_seed: RngSeed::Fixed(20_261_228),
        failure_persistence: None,
        max_shrink_time: 60_000,
        ..Config::default()
    };
    let outcome = TestRunner::new(config).run(&changed, |value| {
        let (sender, receiver) = mpsc::channel();
        let read = Arc::clone(&read);
        thread::spawn(move || {
            read(value);
            sender.send(())
        });
        let ended = receiver.recv_timeout(TIME_LIMIT);
        prop_assert!(ended.is_ok(), "the reader panicked or did not end: {ended:?}");
        Ok(())
    });
    if let Err(failure) = outcome {
        panic!("{failure}");
    }
}
