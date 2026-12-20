//! Reading the Informal Trace Format, as far as the models need it.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

/// One state of a trace: the model's variable record, the action that
/// led to it, and the nondeterministic picks of that action.
pub struct State {
    pub v: Value,
    pub action: String,
    pub picks: Value,
}

pub struct Trace {
    pub name: String,
    pub states: Vec<State>,
}

pub fn int(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().expect("an integer"),
        Value::Object(o) => o["#bigint"].as_str().expect("a bigint").parse().unwrap(),
        other => panic!("not an integer: {other}"),
    }
}

pub fn set(v: &Value) -> &Vec<Value> {
    v["#set"].as_array().expect("a set")
}

pub fn tup(v: &Value) -> &Vec<Value> {
    v["#tup"].as_array().expect("a tuple")
}

/// A map with integer keys.
pub fn map(v: &Value) -> BTreeMap<i64, &Value> {
    v["#map"]
        .as_array()
        .expect("a map")
        .iter()
        .map(|kv| (int(&kv[0]), &kv[1]))
        .collect()
}

/// An `Option` pick: `{"tag": "Some", "value": …}`.
pub fn pick<'a>(picks: &'a Value, name: &str) -> Option<&'a Value> {
    let p = picks.get(name)?;
    (p["tag"] == "Some").then(|| &p["value"])
}

pub fn parse(name: &str, text: &str) -> Trace {
    let doc: Value = serde_json::from_str(text).expect("ITF is JSON");
    let var = doc["vars"]
        .as_array()
        .expect("vars")
        .iter()
        .filter_map(Value::as_str)
        // `v` in lifecycle.qnt and reload.qnt, `s` in tap.qnt.
        .find(|v| v.ends_with("::v") || v.ends_with("::s"))
        .expect("the model's state variable")
        .to_owned();
    let states = doc["states"]
        .as_array()
        .expect("states")
        .iter()
        .map(|s| State {
            v: s[&var].clone(),
            action: s["mbt::actionTaken"].as_str().expect("action").to_owned(),
            picks: s["mbt::nondetPicks"].clone(),
        })
        .collect();
    Trace {
        name: name.to_owned(),
        states,
    }
}

pub fn load(path: &Path) -> Trace {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    parse(
        &name,
        &std::fs::read_to_string(path).expect("readable trace"),
    )
}

/// Every `*.itf.json` in a directory, in name order.
/// The traces of `dir`, loaded `batch` at a time and handed to `each`
/// batch by batch: a nightly set is gigabytes once parsed, too much to
/// hold at once. Returns how many there were.
pub fn for_batches(dir: &Path, batch: usize, mut each: impl FnMut(&[Trace])) -> usize {
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".itf.json"))
        .collect();
    paths.sort();
    for chunk in paths.chunks(batch) {
        let traces: Vec<Trace> = chunk.iter().map(|p| load(p)).collect();
        each(&traces);
    }
    paths.len()
}

pub fn load_dir(dir: &Path) -> Vec<Trace> {
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".itf.json"))
        .collect();
    paths.sort();
    paths.iter().map(|p| load(p)).collect()
}

/// A copy of a trace cut after its first `stutter` step, with the
/// per-state metadata dropped: still valid ITF, and much smaller.
pub fn compact(text: &str) -> String {
    let mut doc: Value = serde_json::from_str(text).expect("ITF is JSON");
    let states = doc["states"].as_array_mut().expect("states");
    if let Some(i) = states
        .iter()
        .position(|s| s["mbt::actionTaken"] == "stutter")
    {
        states.truncate(i + 1);
    }
    for s in states.iter_mut() {
        s.as_object_mut().unwrap().remove("#meta");
    }
    doc.as_object_mut().unwrap().remove("#meta");
    let mut vars: Vec<Value> = doc["vars"].as_array().unwrap().clone();
    vars.dedup();
    vars.sort_by_key(ToString::to_string);
    vars.dedup();
    doc["vars"] = Value::Array(vars);
    serde_json::to_string(&doc).unwrap()
}
