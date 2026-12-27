//! `pinout map` (spec §11.3, BB-3, BB-3a): one read or write of a map of
//! a running application, done by the CLI itself.
//!
//! ```text
//! target ─► instance ─► manifest ─► physical name ─► open the map ─► one libshr call
//!                          │
//!                          └─ access lines + PINOUT_INSTANCE / PINOUT_GROUP ─► the guard
//! ```
//!
//! The supervisor is not involved. Inside an instance of the target
//! application the group's map access applies; it guards against
//! mistakes and is not a security boundary (BB-10).

use std::io::{Read, Write};

use pinout_core::board::access::{self, GroupAccess, MapOp};
use pinout_core::board::seed::SeedValue;
use pinout_core::board::snapshot;
use serde_json::{Value as Json, json};
use shr::{Map, MapError, RecvBuf, Token};

use crate::board::{self, WriteError};
use crate::ctl::{self, Failure};
use crate::discover::Roots;
use crate::exit::ExitCode;
use crate::objects::manifest::Manifest;

/// The arguments of `pinout map`.
#[derive(Debug, Clone, Default)]
pub struct MapArgs {
    /// `<app_id>` or `<app_id>:<pid>`.
    pub target: String,
    /// Logical name of the map.
    pub object: String,
    /// The operation.
    pub op: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// Print JSON.
    pub json: bool,
    /// Do not apply the access guard.
    pub no_guard: bool,
    /// Read the value from standard input.
    pub stdin: bool,
    /// Read the value from this file.
    pub file: Option<String>,
}

/// Who is calling, as far as the guard cares: the instance marker and
/// the group of the calling process (spec §7.2).
#[derive(Debug, Clone, Default)]
pub struct Caller {
    /// `PINOUT_INSTANCE`.
    pub instance: Option<String>,
    /// `PINOUT_GROUP`.
    pub group: Option<String>,
}

impl Caller {
    /// The caller this process is.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            instance: std::env::var("PINOUT_INSTANCE").ok(),
            group: std::env::var("PINOUT_GROUP").ok(),
        }
    }
}

fn op_of(name: &str) -> Option<MapOp> {
    Some(match name {
        "get" => MapOp::Get,
        "add" => MapOp::Add,
        "put" => MapOp::Put,
        "update" => MapOp::Update,
        "delete" => MapOp::Delete,
        "dump" => MapOp::Dump,
        _ => return None,
    })
}

fn usage(message: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Usage, message)
}

fn refused(message: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Command, message)
}

fn runtime(message: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Runtime, message)
}

/// The group's access, from the manifest's `access` lines.
pub(crate) fn group_access(manifest: &Manifest, group: &str) -> GroupAccess {
    let lines = || manifest.access.iter().filter(|a| a.group == group);
    GroupAccess {
        group: group.to_owned(),
        explicit: Vec::new(),
        reads: lines().filter(|a| a.read).map(|a| a.map.clone()).collect(),
        writes: lines().filter(|a| a.write).map(|a| a.map.clone()).collect(),
        // Already applied to the lines' `write`.
        read_only: Vec::new(),
    }
}

/// The access guard (BB-3a).
fn guard(
    caller: &Caller,
    manifest: &Manifest,
    object: &str,
    op: MapOp,
    no_guard: bool,
) -> Result<(), Failure> {
    let target = format!("{}_{}", manifest.app_id, manifest.pid);
    if !access::applies(caller.instance.as_deref(), &target, no_guard) {
        return Ok(());
    }
    let group = caller.group.as_deref().unwrap_or("?");
    access::check(&group_access(manifest, group), object, op).map_err(|d| refused(d.to_string()))
}

/// The value to write: the arguments, or what `--stdin` or `--file`
/// gives.
fn value_of(args: &MapArgs, values: &[String], input: &mut dyn Read) -> Result<SeedValue, Failure> {
    let read = |bytes: Vec<u8>, from: &str| {
        String::from_utf8(bytes)
            .map(SeedValue::Utf8)
            .map_err(|_| usage(format!("{from} is not valid UTF-8")))
    };
    if args.stdin || args.file.is_some() {
        if !values.is_empty() {
            return Err(usage(
                "give the value as arguments, or with --stdin or --file, not both",
            ));
        }
        if let Some(path) = &args.file {
            let bytes =
                std::fs::read(path).map_err(|e| runtime(format!("cannot read {path}: {e}")))?;
            return read(bytes, path);
        }
        let mut bytes = Vec::new();
        input
            .read_to_end(&mut bytes)
            .map_err(|e| runtime(format!("cannot read standard input: {e}")))?;
        return read(bytes, "standard input");
    }
    match values {
        [] => Err(usage("a value is needed")),
        [one] => Ok(SeedValue::Utf8(one.clone())),
        many => Ok(SeedValue::Vector(many.to_vec())),
    }
}

fn token_of(text: &str) -> Result<Token, Failure> {
    text.parse::<Token>()
        .ok()
        .filter(|t| t.get() != 0)
        .ok_or_else(|| usage(format!("`{text}` is not a token")))
}

/// A stored value as JSON: a string, an array of strings, or the base64
/// form.
pub(crate) fn value_json(v: &SeedValue) -> Json {
    match v {
        SeedValue::Utf8(s) => json!(s),
        SeedValue::Vector(f) => json!(f),
        SeedValue::Raw { type_name, bytes } => json!({
            "base64": pinout_core::board::seed::base64_encode(bytes),
            "type": type_name,
        }),
    }
}

/// What a failed write means for the caller.
fn write_failure(e: WriteError, err: &mut dyn Write, json: bool, out: &mut dyn Write) -> Failure {
    let current = match &e {
        WriteError::Map(MapError::Exists { current } | MapError::TokenMismatch { current }) => {
            Some(*current)
        }
        _ => None,
    };
    if let Some(token) = current {
        // The current token, so that the caller can retry.
        if json {
            let _ = writeln!(out, "{}", json!({ "v": 1, "token": token.get() }));
        } else {
            let _ = writeln!(err, "token {token}");
        }
    }
    match e {
        WriteError::Map(
            MapError::NotFound | MapError::Exists { .. } | MapError::TokenMismatch { .. },
        ) => refused(e.to_string()),
        WriteError::UnknownType(_) => usage(e.to_string()),
        WriteError::Map(_) => runtime(e.to_string()),
    }
}

fn wrote(key: &str, token: Token, json: bool, out: &mut dyn Write, err: &mut dyn Write) {
    if json {
        let _ = writeln!(
            out,
            "{}",
            json!({ "v": 1, "key": key, "token": token.get() })
        );
    } else {
        let _ = writeln!(err, "token {token}");
    }
}

fn get(
    map: &Map,
    key: &str,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Failure> {
    let mut buf = RecvBuf::new();
    let item = map
        .get(key.as_bytes(), &mut buf)
        .map_err(|e| runtime(e.to_string()))?
        .ok_or_else(|| refused(format!("key not found: {key}")))?;
    if json {
        let doc = json!({
            "v": 1,
            "key": key,
            "value": stored_json(&item.value),
            "token": item.token.get(),
            "type": board::type_name(item.value.ty),
        });
        let _ = writeln!(out, "{doc}");
        return Ok(());
    }
    for (_, bytes) in item.value.fields.iter() {
        let _ = out.write_all(bytes);
        let _ = out.write_all(b"\n");
    }
    let _ = writeln!(err, "token {}", item.token);
    Ok(())
}

/// A stored value as JSON ([`value_json`]); a vector with a field that is
/// not text has every field in its own form.
pub(crate) fn stored_json(value: &shr::ItemRef<'_>) -> Json {
    board::stored_value(value).map_or_else(
        || {
            Json::Array(
                value
                    .fields
                    .iter()
                    .map(|(t, b)| value_json(&snapshot::stored_item(&board::type_name(t), b)))
                    .collect(),
            )
        },
        |v| value_json(&v),
    )
}

/// The manifest of the instance a target names.
pub(crate) fn manifest_of(target: &str, roots: &Roots) -> Result<Manifest, Failure> {
    found(target, roots).map(|(_, m)| m)
}

/// The instance a target names, and its manifest.
pub(crate) fn found(
    target: &str,
    roots: &Roots,
) -> Result<(crate::discover::Instance, Manifest), Failure> {
    let instance = ctl::find(target, roots)?;
    let manifest =
        Manifest::read_for(&roots.shm, &instance.app_id, instance.pid).ok_or_else(|| {
            Failure::new(
                ExitCode::Target,
                format!("{}:{} has no manifest", instance.app_id, instance.pid),
            )
        })?;
    Ok((instance, manifest))
}

/// The maps of a manifest, by logical name, with their physical names.
pub(crate) fn maps_of(manifest: &Manifest) -> Vec<(String, String)> {
    manifest
        .objects
        .iter()
        .filter(|o| o.kind == "map" && o.role != crate::objects::manifest::Role::Control)
        .map(|o| (o.logical.clone(), o.physical.clone()))
        .collect()
}

/// Opens a map by its physical name; `object` names it in messages.
pub(crate) fn open_map(physical: &str, object: &str) -> Result<Map, Failure> {
    Map::open(physical).map_err(|e| {
        if e.is_not_found() {
            Failure::new(ExitCode::Target, format!("map `{object}` no longer exists"))
        } else {
            runtime(e.to_string())
        }
    })
}

fn dump(
    map: &Map,
    app: &str,
    object: &str,
    prefix: &str,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Failure> {
    let failed = |e: shr::ShrError| runtime(e.to_string());
    if json {
        let (text, scanned) =
            board::snapshot_text(app, object, map, prefix.as_bytes()).map_err(failed)?;
        let _ = writeln!(out, "{text}");
        for key in scanned.skipped {
            let _ = writeln!(
                err,
                "pinout map: {key}: a vector that is not text, left out"
            );
        }
        return Ok(());
    }
    let scanned = board::scan(map, prefix.as_bytes()).map_err(failed)?;
    for (key, value) in &scanned.entries {
        let text = |v: &SeedValue| match v {
            SeedValue::Utf8(s) => s.clone(),
            SeedValue::Vector(f) => f.join("\t"),
            SeedValue::Raw { bytes, .. } => String::from_utf8_lossy(bytes).into_owned(),
        };
        let _ = writeln!(out, "{}\t{}", text(key), text(value));
    }
    for key in scanned.skipped {
        let _ = writeln!(
            err,
            "pinout map: {key}: a vector that is not text, left out"
        );
    }
    Ok(())
}

fn map_command(
    args: &MapArgs,
    roots: &Roots,
    caller: &Caller,
    input: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Failure> {
    let op = op_of(&args.op).ok_or_else(|| {
        usage(format!(
            "unknown operation `{}`: one of get, add, put, update, delete, dump",
            args.op
        ))
    })?;
    let instance = ctl::find(&args.target, roots)?;
    let not_found = |what: String| Failure::new(ExitCode::Target, what);
    let manifest =
        Manifest::read_for(&roots.shm, &instance.app_id, instance.pid).ok_or_else(|| {
            not_found(format!(
                "{}:{} has no manifest to look `{}` up in",
                instance.app_id, instance.pid, args.object
            ))
        })?;
    let line = manifest
        .objects
        .iter()
        .find(|o| o.logical == args.object && o.role != crate::objects::manifest::Role::Control)
        .ok_or_else(|| {
            not_found(format!(
                "{}:{} has no object `{}`",
                instance.app_id, instance.pid, args.object
            ))
        })?;
    if line.kind != "map" {
        return Err(not_found(format!(
            "object `{}` is a {}, not a map",
            args.object, line.kind
        )));
    }
    guard(caller, &manifest, &args.object, op, args.no_guard)?;
    let map = Map::open(&line.physical).map_err(|e| {
        if e.is_not_found() {
            not_found(format!("map `{}` no longer exists", args.object))
        } else {
            runtime(e.to_string())
        }
    })?;

    let words: Vec<&str> = args.args.iter().map(String::as_str).collect();
    let needs_key = || {
        usage(format!(
            "usage: pinout map <target> <object> {} <key> …",
            args.op
        ))
    };
    match (op, words.as_slice()) {
        (MapOp::Get, [key]) => get(&map, key, args.json, out, err),
        (MapOp::Dump, []) => dump(
            &map,
            &manifest.app_id,
            &args.object,
            "",
            args.json,
            out,
            err,
        ),
        (MapOp::Dump, [prefix]) => dump(
            &map,
            &manifest.app_id,
            &args.object,
            prefix,
            args.json,
            out,
            err,
        ),
        (MapOp::Add | MapOp::Put, [key, ..]) => {
            let value = value_of(args, args.args.get(1..).unwrap_or_default(), input)?;
            let how = if op == MapOp::Add {
                board::Write::Add
            } else {
                board::Write::Put
            };
            let token = board::write_value(&map, key.as_bytes(), &value, how)
                .map_err(|e| write_failure(e, err, args.json, out))?;
            wrote(key, token, args.json, out, err);
            Ok(())
        }
        (MapOp::Update, [key, token, ..]) => {
            let token = token_of(token)?;
            let value = value_of(args, args.args.get(2..).unwrap_or_default(), input)?;
            let token =
                board::write_value(&map, key.as_bytes(), &value, board::Write::Update(token))
                    .map_err(|e| write_failure(e, err, args.json, out))?;
            wrote(key, token, args.json, out, err);
            Ok(())
        }
        (MapOp::Delete, [key]) => map
            .remove(key.as_bytes())
            .map_err(|e| write_failure(e.into(), err, args.json, out)),
        (MapOp::Delete, [key, token]) => map
            .delete(key.as_bytes(), token_of(token)?)
            .map_err(|e| write_failure(e.into(), err, args.json, out)),
        (MapOp::Update, _) => Err(usage(
            "usage: pinout map <target> <object> update <key> <token> <value…>",
        )),
        (MapOp::Dump, _) => Err(usage("usage: pinout map <target> <object> dump [<prefix>]")),
        (MapOp::Get | MapOp::Delete, [_, ..]) => {
            Err(usage(format!("too many arguments for `{}`", args.op)))
        }
        _ => Err(needs_key()),
    }
}

/// Runs `pinout map`. Returns the exit code of spec §11.3.
pub fn run(args: &MapArgs, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let result = map_command(
        args,
        &Roots::default(),
        &Caller::from_env(),
        &mut std::io::stdin().lock(),
        out,
        err,
    );
    match result {
        Ok(()) => ExitCode::Ok,
        Err(f) => {
            f.print("map", err);
            f.code
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::objects::manifest::AccessLine;

    use super::*;

    fn manifest() -> Manifest {
        let mut m = Manifest::new("demo", 42, 1);
        for (group, map, read, write) in [
            ("planner", "board", true, true),
            ("worker", "board", true, false),
            ("logger", "audit", false, true),
        ] {
            m.access.push(AccessLine {
                group: group.to_owned(),
                map: map.to_owned(),
                read,
                write,
            });
        }
        m
    }

    fn caller(instance: &str, group: &str) -> Caller {
        Caller {
            instance: Some(instance.to_owned()),
            group: Some(group.to_owned()),
        }
    }

    /// verifies: BB-3a; spec: §11.3
    ///
    /// Inside the target application a group gets its map access and no
    /// more; outside it, in another application, or with `--no-guard`,
    /// nothing is refused.
    #[test]
    fn the_guard_applies_inside_the_application_only() {
        let m = manifest();
        let check = |c: &Caller, map: &str, op: MapOp, no_guard: bool| {
            guard(c, &m, map, op, no_guard).map_err(|f| (f.code, f.message))
        };
        let worker = caller("demo_42", "worker");
        assert!(check(&worker, "board", MapOp::Get, false).is_ok());
        assert!(check(&worker, "board", MapOp::Dump, false).is_ok());
        assert_eq!(
            check(&worker, "board", MapOp::Put, false),
            Err((
                ExitCode::Command,
                "access denied: group worker has r on board".to_owned()
            ))
        );
        assert_eq!(
            check(&worker, "audit", MapOp::Get, false).unwrap_err().1,
            "access denied: group worker has no access on audit"
        );
        assert!(
            check(&worker, "board", MapOp::Put, true).is_ok(),
            "--no-guard"
        );
        let planner = caller("demo_42", "planner");
        for op in [MapOp::Add, MapOp::Update, MapOp::Delete, MapOp::Get] {
            assert!(check(&planner, "board", op, false).is_ok());
        }
        let logger = caller("demo_42", "logger");
        assert!(check(&logger, "audit", MapOp::Put, false).is_ok());
        assert_eq!(
            check(&logger, "audit", MapOp::Get, false).unwrap_err().1,
            "access denied: group logger has w on audit"
        );
        // Another instance, another application, no instance at all.
        for outside in [
            caller("demo_43", "worker"),
            caller("other_42", "worker"),
            Caller::default(),
        ] {
            assert!(check(&outside, "board", MapOp::Put, false).is_ok());
        }
        // The marker without a group: nothing is known to be allowed.
        let nameless = Caller {
            instance: Some("demo_42".to_owned()),
            group: None,
        };
        assert!(check(&nameless, "board", MapOp::Get, false).is_err());
    }

    /// verifies: BB-3; spec: §11.3
    #[test]
    fn values_come_from_arguments_or_from_input() {
        let args = MapArgs::default();
        let mut none = std::io::empty();
        let one = value_of(&args, &["a".to_owned()], &mut none).unwrap();
        assert_eq!(one, SeedValue::Utf8("a".to_owned()));
        let many = value_of(&args, &["a".to_owned(), "b".to_owned()], &mut none).unwrap();
        assert_eq!(
            many,
            SeedValue::Vector(vec!["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(
            value_of(&args, &[], &mut none).unwrap_err().code,
            ExitCode::Usage
        );
        let stdin = MapArgs {
            stdin: true,
            ..MapArgs::default()
        };
        let mut text: &[u8] = b"a long answer\nin two lines\n";
        assert_eq!(
            value_of(&stdin, &[], &mut text).unwrap(),
            SeedValue::Utf8("a long answer\nin two lines\n".to_owned())
        );
        let mut bad: &[u8] = &[0xff, 0xfe];
        assert_eq!(
            value_of(&stdin, &[], &mut bad).unwrap_err().code,
            ExitCode::Usage
        );
        assert!(token_of("12").is_ok());
        assert!(token_of("0").is_err());
        assert!(token_of("x").is_err());
    }
}
