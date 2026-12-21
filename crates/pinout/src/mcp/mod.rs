//! `pinout mcp <target>` (spec §11.7, I-8, BB-9): a Model Context Protocol
//! server on standard input and output, for one running application.
//!
//! ```text
//! client ─► one JSON-RPC message per line ─► handle ─► one line back
//!                                               │
//!                     tools/call ─► manifest ─► guard ─► open the map ─► one libshr call
//! ```
//!
//! It offers the map tools of BB-9: `map_get`, `map_scan`, `map_add`,
//! `map_put`, `map_update` and `map_delete`, each with a `map` argument;
//! and the application tools of I-8 (`app`): `status`, `describe`,
//! `object_metrics`, `output_tail` and `control`.
//! Run inside an instance of the target, it keeps to that group's map
//! access, as `pinout map` does (BB-3a): a tool lists only the maps the
//! group may use for it, and a tool none of them allows is not offered.
//! Outside the application every map is offered. Like the map CLI it is
//! synchronous, and the supervisor is not involved: the manifest is read
//! again for each call, so a reload or a restart of the application is
//! followed.
//!
//! Standard output carries protocol messages only; diagnostics go to
//! standard error.

mod app;

use std::io::{BufRead, Write};

use pinout_core::board::access::{self, MapOp};
use pinout_core::board::seed::SeedValue;
use serde_json::{Map as JsonMap, Value as Json, json};
use shr::{Map, MapError, RecvBuf, Token};

use crate::board::{self, WriteError};
use crate::ctl::Failure;
use crate::discover::Roots;
use crate::exit::ExitCode;
use crate::mapcli::{self, Caller};
use crate::objects::manifest::Manifest;

/// Protocol versions spoken, newest first. A client that asks for another
/// gets the newest, and decides whether to go on.
pub const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// `map_scan` returns at most this many entries unless asked for fewer.
pub const SCAN_DEFAULT: usize = 100;
/// The most `map_scan` returns at once.
pub const SCAN_MAX: usize = 1000;

// JSON-RPC error codes.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// One map tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Get,
    Scan,
    Add,
    Put,
    Update,
    Delete,
}

const TOOLS: [Tool; 6] = [
    Tool::Get,
    Tool::Scan,
    Tool::Add,
    Tool::Put,
    Tool::Update,
    Tool::Delete,
];

impl Tool {
    const fn name(self) -> &'static str {
        match self {
            Self::Get => "map_get",
            Self::Scan => "map_scan",
            Self::Add => "map_add",
            Self::Put => "map_put",
            Self::Update => "map_update",
            Self::Delete => "map_delete",
        }
    }

    fn of(name: &str) -> Option<Self> {
        TOOLS.into_iter().find(|t| t.name() == name)
    }

    /// The operation the guard checks.
    const fn op(self) -> MapOp {
        match self {
            Self::Get => MapOp::Get,
            Self::Scan => MapOp::Dump,
            Self::Add => MapOp::Add,
            Self::Put => MapOp::Put,
            Self::Update => MapOp::Update,
            Self::Delete => MapOp::Delete,
        }
    }

    const fn description(self) -> &'static str {
        match self {
            Self::Get => {
                "Read one entry of a shared map: its value (a string, or a list of strings), \
                 and the token that map_update and map_delete take to change it only if \
                 nobody else has."
            }
            Self::Scan => {
                "List the entries of a shared map whose keys start with a prefix (all of them \
                 for an empty prefix), sorted by key, without their tokens."
            }
            Self::Add => {
                "Add an entry to a shared map, only if the key is not there yet. Returns its \
                 token; if the key exists, fails and gives the existing entry's token."
            }
            Self::Put => "Set an entry of a shared map, whatever is there now. Returns its token.",
            Self::Update => {
                "Change an entry of a shared map only if it still has the token you read; \
                 if someone changed it since, fails and gives the token it has now, so you can \
                 read it again and retry."
            }
            Self::Delete => {
                "Delete an entry of a shared map: with a token, only if the entry still has \
                 it; without one, whatever it holds."
            }
        }
    }

    fn input_schema(self, maps: &[String]) -> Json {
        let mut props = JsonMap::new();
        props.insert(
            "map".to_owned(),
            json!({ "type": "string", "enum": maps, "description": "The map's name." }),
        );
        let key = json!({ "type": "string", "description": "The entry's key." });
        let token = json!({
            "type": "integer",
            "minimum": 1,
            "description": "The token map_get or a write returned."
        });
        let value = json!({
            "description": "The value: a string, or a list of strings.",
            "anyOf": [
                { "type": "string" },
                { "type": "array", "items": { "type": "string" } }
            ]
        });
        let required: &[&str] = match self {
            Self::Get => {
                props.insert("key".to_owned(), key);
                &["map", "key"]
            }
            Self::Scan => {
                props.insert(
                    "prefix".to_owned(),
                    json!({ "type": "string", "default": "", "description": "Only keys that start with this." }),
                );
                props.insert(
                    "limit".to_owned(),
                    json!({
                        "type": "integer",
                        "minimum": 1,
                        "maximum": SCAN_MAX,
                        "default": SCAN_DEFAULT,
                        "description": "The most entries to return."
                    }),
                );
                &["map"]
            }
            Self::Add | Self::Put => {
                props.insert("key".to_owned(), key);
                props.insert("value".to_owned(), value);
                &["map", "key", "value"]
            }
            Self::Update => {
                props.insert("key".to_owned(), key);
                props.insert("token".to_owned(), token);
                props.insert("value".to_owned(), value);
                &["map", "key", "token", "value"]
            }
            Self::Delete => {
                props.insert("key".to_owned(), key);
                props.insert("token".to_owned(), token);
                &["map", "key"]
            }
        };
        json!({
            "type": "object",
            "properties": props,
            "required": required,
            "additionalProperties": false,
        })
    }

    fn annotations(self) -> Json {
        let read_only = matches!(self, Self::Get | Self::Scan);
        json!({
            "readOnlyHint": read_only,
            "destructiveHint": matches!(self, Self::Put | Self::Update | Self::Delete),
            "idempotentHint": matches!(self, Self::Get | Self::Scan | Self::Put),
            "openWorldHint": false,
        })
    }
}

/// A failed tool call: told to the model as a result with `isError`, so
/// that it can correct itself.
#[derive(Debug, Clone, PartialEq)]
struct ToolError {
    pub(crate) message: String,
    /// The entry's token now, after `exists` or a token mismatch.
    token: Option<i64>,
}

impl ToolError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            token: None,
        }
    }
}

impl From<Failure> for ToolError {
    fn from(f: Failure) -> Self {
        Self::new(f.message)
    }
}

impl From<WriteError> for ToolError {
    fn from(e: WriteError) -> Self {
        let token = match &e {
            WriteError::Map(MapError::Exists { current } | MapError::TokenMismatch { current }) => {
                Some(current.get())
            }
            _ => None,
        };
        Self {
            message: e.to_string(),
            token,
        }
    }
}

impl From<MapError> for ToolError {
    fn from(e: MapError) -> Self {
        WriteError::from(e).into()
    }
}

/// The server's state between messages.
pub struct Server {
    target: String,
    roots: Roots,
    caller: Caller,
    version: Option<String>,
    /// The number of the last reply queue used.
    next_id: u64,
}

impl Server {
    /// A server for `target`, as `caller`.
    #[must_use]
    pub fn new(target: &str, roots: Roots, caller: Caller) -> Self {
        Self {
            target: target.to_owned(),
            roots,
            caller,
            version: None,
            next_id: 0,
        }
    }

    /// The maps the caller may use with `tool`, in manifest order.
    fn maps_for(&self, manifest: &Manifest, tool: Tool) -> Vec<String> {
        let target = format!("{}_{}", manifest.app_id, manifest.pid);
        let guarded = access::applies(self.caller.instance.as_deref(), &target, false);
        let group = self.caller.group.as_deref().unwrap_or("?");
        let rights = mapcli::group_access(manifest, group);
        mapcli::maps_of(manifest)
            .into_iter()
            .map(|(logical, _)| logical)
            .filter(|m| !guarded || access::check(&rights, m, tool.op()).is_ok())
            .collect()
    }

    /// True if the caller runs inside an instance of the application of
    /// `manifest`, so that the group's access applies.
    fn guarded(&self, manifest: &Manifest) -> bool {
        let target = format!("{}_{}", manifest.app_id, manifest.pid);
        access::applies(self.caller.instance.as_deref(), &target, false)
    }

    /// `tools/list`: the tools the caller may use, each with its maps.
    fn tools(&self) -> Result<Json, Failure> {
        let (instance, manifest) = mapcli::found(&self.target, &self.roots)?;
        let mut tools: Vec<Json> = TOOLS
            .into_iter()
            .filter_map(|t| {
                let maps = self.maps_for(&manifest, t);
                (!maps.is_empty()).then(|| {
                    json!({
                        "name": t.name(),
                        "title": t.name().replace('_', " "),
                        "description": format!(
                            "{} Application `{}`.",
                            t.description(),
                            manifest.app_id
                        ),
                        "inputSchema": t.input_schema(&maps),
                        "annotations": t.annotations(),
                    })
                })
            })
            .collect();
        let guarded = self.guarded(&manifest);
        if let Some(channel) = app::Channel::of(instance, &manifest, &self.caller, guarded) {
            tools.extend(
                app::APP_TOOLS
                    .into_iter()
                    .filter(|t| channel.offers(*t))
                    .map(|t| t.listing(&manifest.app_id, &channel)),
            );
        }
        Ok(json!({ "tools": tools }))
    }

    /// `tools/call` for an application tool.
    fn call_app(
        &mut self,
        tool: app::AppTool,
        args: &JsonMap<String, Json>,
    ) -> Result<Json, ToolError> {
        let (instance, manifest) = mapcli::found(&self.target, &self.roots)?;
        let guarded = self.guarded(&manifest);
        let channel =
            app::Channel::of(instance, &manifest, &self.caller, guarded).ok_or_else(|| {
                ToolError::new(format!(
                    "`{}` needs a control queue, and this group has none (`control.allow`)",
                    tool.name()
                ))
            })?;
        if !channel.offers(tool) {
            return Err(ToolError::new(format!(
                "this group's `control.allow` does not allow `{}`",
                tool.name()
            )));
        }
        app::Calls {
            channel: &channel,
            roots: &self.roots,
            next_id: &mut self.next_id,
        }
        .call(tool, args)
    }

    /// `tools/call` for a tool that exists: its result, or why it failed.
    fn call(&self, tool: Tool, args: &JsonMap<String, Json>) -> Result<Json, ToolError> {
        let text = |name: &str| -> Result<String, ToolError> {
            args.get(name)
                .and_then(Json::as_str)
                .map(str::to_owned)
                .ok_or_else(|| ToolError::new(format!("`{name}` is missing or not a string")))
        };
        let object = text("map")?;
        let manifest = mapcli::manifest_of(&self.target, &self.roots)?;
        let (_, physical) = mapcli::maps_of(&manifest)
            .into_iter()
            .find(|(logical, _)| *logical == object)
            .ok_or_else(|| ToolError::new(format!("there is no map `{object}`")))?;
        let target = format!("{}_{}", manifest.app_id, manifest.pid);
        if access::applies(self.caller.instance.as_deref(), &target, false) {
            let group = self.caller.group.as_deref().unwrap_or("?");
            access::check(&mapcli::group_access(&manifest, group), &object, tool.op())
                .map_err(|d| ToolError::new(d.to_string()))?;
        }
        let map = mapcli::open_map(&physical, &object)?;
        let token = || -> Result<Token, ToolError> {
            args.get("token")
                .and_then(Json::as_i64)
                .filter(|n| *n > 0)
                .map(Token)
                .ok_or_else(|| ToolError::new("`token` is missing or not a positive integer"))
        };
        match tool {
            Tool::Get => get(&map, &text("key")?),
            Tool::Scan => {
                let prefix = match args.get("prefix") {
                    None => String::new(),
                    Some(_) => text("prefix")?,
                };
                let limit = match args.get("limit") {
                    None => SCAN_DEFAULT,
                    Some(v) => v
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| (1..=SCAN_MAX).contains(n))
                        .ok_or_else(|| {
                            ToolError::new(format!("`limit` must be from 1 to {SCAN_MAX}"))
                        })?,
                };
                scan(&map, &prefix, limit)
            }
            Tool::Add | Tool::Put | Tool::Update => {
                let key = text("key")?;
                let value = value_of(args.get("value"))?;
                let how = match tool {
                    Tool::Add => board::Write::Add,
                    Tool::Put => board::Write::Put,
                    _ => board::Write::Update(token()?),
                };
                let token = board::write_value(&map, key.as_bytes(), &value, how)?;
                Ok(json!({ "key": key, "token": token.get() }))
            }
            Tool::Delete => {
                let key = text("key")?;
                if args.contains_key("token") {
                    map.delete(key.as_bytes(), token()?)?;
                } else {
                    map.remove(key.as_bytes())?;
                }
                Ok(json!({ "key": key, "deleted": true }))
            }
        }
    }

    /// One message in, at most one message out (none for a
    /// notification or a response).
    pub fn handle(&mut self, line: &str) -> Option<Json> {
        let msg: Json = match serde_json::from_str(line) {
            Ok(m) => m,
            Err(e) => return Some(error(&Json::Null, PARSE_ERROR, &format!("not JSON: {e}"))),
        };
        let Some(obj) = msg.as_object() else {
            let what = if msg.is_array() {
                "batches are not supported"
            } else {
                "a message is a JSON object"
            };
            return Some(error(&Json::Null, INVALID_REQUEST, what));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Json::as_str) else {
            // A response to us (we send no requests), or nonsense.
            return id
                .filter(|_| !obj.contains_key("result") && !obj.contains_key("error"))
                .map(|id| error(&id, INVALID_REQUEST, "no `method`"));
        };
        // A notification: nothing to answer.
        let id = id?;
        let params = obj.get("params").cloned().unwrap_or(Json::Null);
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => self.tools().map_err(|f| (INVALID_REQUEST, f.message)),
            "tools/call" => self.tools_call(&params),
            other => Err((METHOD_NOT_FOUND, format!("method not found: {other}"))),
        };
        Some(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err((code, message)) => error(&id, code, &message),
        })
    }

    fn initialize(&mut self, params: &Json) -> Json {
        let asked = params.get("protocolVersion").and_then(Json::as_str);
        let version = asked
            .filter(|v| VERSIONS.contains(v))
            .or_else(|| VERSIONS.first().copied())
            .unwrap_or_default();
        self.version = Some(version.to_owned());
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": {
                "name": "pinout",
                "title": "pinout",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": self.instructions(),
        })
    }

    /// What the client is told at `initialize`, for the access it has:
    /// the maps it may read and write, with the compare-and-swap advice
    /// where `map_update` is offered, and the application tools.
    fn instructions(&self) -> String {
        let mut text = format!("Tools for the pinout application `{}`.", self.target);
        let Ok((instance, manifest)) = mapcli::found(&self.target, &self.roots) else {
            return text;
        };
        let readable = self.maps_for(&manifest, Tool::Get);
        let writable = self.maps_for(&manifest, Tool::Update);
        if !readable.is_empty() || !writable.is_empty() {
            text.push_str(" Its shared maps hold strings or lists of strings.");
            if writable.is_empty() {
                text.push_str(&format!(
                    " This session may only read maps, and only {}.",
                    names(&readable)
                ));
            } else {
                text.push_str(
                    " To change an entry without overwriting someone else's change, read it \
                     with map_get, then map_update with its token; on a token mismatch, read \
                     it again and retry.",
                );
            }
        }
        let guarded = self.guarded(&manifest);
        if let Some(channel) = app::Channel::of(instance, &manifest, &self.caller, guarded) {
            let offered: Vec<String> = app::APP_TOOLS
                .into_iter()
                .filter(|t| channel.offers(*t))
                .map(|t| t.name().to_owned())
                .collect();
            if !offered.is_empty() {
                text.push_str(&format!(
                    " To look at the application and act on it: {}.",
                    names(&offered)
                ));
            }
            if channel.holds() {
                text.push_str(
                    " Commands this session sends, other than status, describe and output \
                     taps, wait for \
                     an operator's approval before they run.",
                );
            }
        }
        text
    }

    fn tools_call(&mut self, params: &Json) -> Result<Json, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Json::as_str)
            .ok_or((INVALID_PARAMS, "`name` is missing".to_owned()))?;
        let empty = JsonMap::new();
        let args = match params.get("arguments") {
            None | Some(Json::Null) => &empty,
            Some(Json::Object(a)) => a,
            Some(_) => return Err((INVALID_PARAMS, "`arguments` is not an object".to_owned())),
        };
        let outcome = if let Some(tool) = Tool::of(name) {
            self.call(tool, args)
        } else if let Some(tool) = app::AppTool::of(name) {
            self.call_app(tool, args)
        } else {
            return Err((INVALID_PARAMS, format!("unknown tool: {name}")));
        };
        Ok(match outcome {
            Ok(data) => json!({
                "content": [{ "type": "text", "text": data.to_string() }],
                "structuredContent": data,
                "isError": false,
            }),
            Err(e) => {
                let mut data = JsonMap::new();
                data.insert("error".to_owned(), json!(e.message));
                if let Some(t) = e.token {
                    data.insert("token".to_owned(), json!(t));
                }
                let data = Json::Object(data);
                json!({
                    "content": [{ "type": "text", "text": data.to_string() }],
                    "structuredContent": data,
                    "isError": true,
                })
            }
        })
    }
}

/// Map names for a sentence: `board`, `board` and `facts`, or nothing.
fn names(maps: &[String]) -> String {
    let quoted: Vec<String> = maps.iter().map(|m| format!("`{m}`")).collect();
    match quoted.as_slice() {
        [] => "no map".to_owned(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

fn error(id: &Json, code: i64, message: &str) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// A value from a tool's arguments.
fn value_of(v: Option<&Json>) -> Result<SeedValue, ToolError> {
    match v {
        Some(Json::String(s)) => Ok(SeedValue::Utf8(s.clone())),
        Some(Json::Array(items)) => items
            .iter()
            .map(|i| i.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .map(SeedValue::Vector)
            .ok_or_else(|| ToolError::new("`value` must be a string or a list of strings")),
        _ => Err(ToolError::new(
            "`value` is missing, or not a string or a list of strings",
        )),
    }
}

fn get(map: &Map, key: &str) -> Result<Json, ToolError> {
    let mut buf = RecvBuf::new();
    let item = map
        .get(key.as_bytes(), &mut buf)
        .map_err(|e| ToolError::new(e.to_string()))?
        .ok_or_else(|| ToolError::new(format!("key not found: {key}")))?;
    Ok(json!({
        "key": key,
        "value": mapcli::stored_json(&item.value),
        "token": item.token.get(),
        "type": board::type_name(item.value.ty),
    }))
}

fn scan(map: &Map, prefix: &str, limit: usize) -> Result<Json, ToolError> {
    let scanned = board::scan(map, prefix.as_bytes()).map_err(|e| ToolError::new(e.to_string()))?;
    let total = scanned.entries.len();
    let entries: Vec<Json> = scanned
        .entries
        .iter()
        .take(limit)
        .map(|(k, v)| json!({ "key": mapcli::value_json(k), "value": mapcli::value_json(v) }))
        .collect();
    let mut doc = JsonMap::new();
    doc.insert("entries".to_owned(), json!(entries));
    doc.insert("truncated".to_owned(), json!(total > limit));
    if !scanned.skipped.is_empty() {
        doc.insert("skipped".to_owned(), json!(scanned.skipped));
    }
    Ok(Json::Object(doc))
}

/// Serves `input` until it ends. Returns false if `output` failed.
pub fn serve(server: &mut Server, input: &mut dyn BufRead, output: &mut dyn Write) -> bool {
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(e) => {
                eprintln!("pinout mcp: cannot read standard input: {e}");
                return true;
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle(line.trim_end_matches(['\r', '\n'])) {
            if writeln!(output, "{reply}")
                .and_then(|()| output.flush())
                .is_err()
            {
                return false;
            }
        }
    }
}

/// Runs `pinout mcp`: checks the target, then serves standard input.
pub fn run(target: &str, err: &mut dyn Write) -> ExitCode {
    let roots = Roots::default();
    if let Err(f) = mapcli::manifest_of(target, &roots) {
        f.print("mcp", err);
        return f.code;
    }
    let mut server = Server::new(target, roots, Caller::from_env());
    if serve(
        &mut server,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout().lock(),
    ) {
        ExitCode::Ok
    } else {
        ExitCode::Runtime
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn server() -> (tempfile::TempDir, Server) {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots {
            shm: dir.path().to_path_buf(),
            proc: PathBuf::from("/proc"),
        };
        (dir, Server::new("nothing_here", roots, Caller::default()))
    }

    fn ask(s: &mut Server, msg: &Json) -> Option<Json> {
        s.handle(&msg.to_string())
    }

    /// verifies: I-8; spec: §11.7
    ///
    /// The handshake: a version both sides speak is kept, another gets
    /// the newest; the server offers tools.
    #[test]
    fn initialize_agrees_on_a_version() {
        let (_d, mut s) = server();
        for (asked, got) in [
            ("2025-06-18", "2025-06-18"),
            ("2024-11-05", "2024-11-05"),
            ("1999-01-01", VERSIONS[0]),
        ] {
            let r = ask(
                &mut s,
                &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                        "params": {"protocolVersion": asked, "capabilities": {},
                                   "clientInfo": {"name": "t", "version": "0"}}}),
            )
            .unwrap();
            assert_eq!(r["id"], 1);
            assert_eq!(r["result"]["protocolVersion"], got, "{r}");
            assert_eq!(r["result"]["serverInfo"]["name"], "pinout");
            assert!(r["result"]["capabilities"]["tools"].is_object());
        }
    }

    /// verifies: I-8; spec: §11.7
    ///
    /// JSON-RPC: notifications and responses get no answer; malformed
    /// messages, batches and unknown methods get the standard errors,
    /// with the request's id when there is one.
    #[test]
    fn the_message_layer_answers_as_json_rpc_does() {
        let (_d, mut s) = server();
        let ping = ask(
            &mut s,
            &json!({"jsonrpc": "2.0", "id": "a", "method": "ping"}),
        )
        .unwrap();
        assert_eq!(ping, json!({"jsonrpc": "2.0", "id": "a", "result": {}}));
        assert_eq!(
            ask(
                &mut s,
                &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
            ),
            None
        );
        assert_eq!(
            ask(&mut s, &json!({"jsonrpc": "2.0", "id": 4, "result": {}})),
            None
        );
        let code = |r: Option<Json>| r.unwrap()["error"]["code"].as_i64().unwrap();
        assert_eq!(code(s.handle("{not json")), PARSE_ERROR);
        assert_eq!(code(s.handle("[]")), INVALID_REQUEST);
        assert_eq!(code(s.handle("3")), INVALID_REQUEST);
        let unknown = ask(
            &mut s,
            &json!({"jsonrpc": "2.0", "id": 7, "method": "resources/list"}),
        );
        assert_eq!(unknown.as_ref().unwrap()["id"], 7);
        assert_eq!(code(unknown), METHOD_NOT_FOUND);
        let call = |name: &str| {
            json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call",
                   "params": {"name": name, "arguments": {}}})
        };
        assert_eq!(code(ask(&mut s, &call("frobnicate"))), INVALID_PARAMS);
        // A known tool whose target is gone: a tool error, for the model.
        let r = ask(&mut s, &call("map_get")).unwrap();
        assert_eq!(r["result"]["isError"], true, "{r}");
        // tools/list needs the target.
        let r = ask(
            &mut s,
            &json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"}),
        )
        .unwrap();
        assert!(
            r["error"]["message"]
                .as_str()
                .unwrap()
                .contains("nothing_here"),
            "{r}"
        );
    }

    /// verifies: BB-9; spec: §11.7
    #[test]
    fn values_are_strings_or_lists_of_strings() {
        assert_eq!(
            value_of(Some(&json!("a"))).unwrap(),
            SeedValue::Utf8("a".into())
        );
        assert_eq!(
            value_of(Some(&json!(["a", "b"]))).unwrap(),
            SeedValue::Vector(vec!["a".into(), "b".into()])
        );
        for bad in [json!(1), json!(["a", 2]), json!({"a": 1})] {
            assert!(value_of(Some(&bad)).is_err(), "{bad}");
        }
        assert!(value_of(None).is_err());
    }

    /// verifies: BB-9; spec: §11.7
    #[test]
    fn every_tool_has_a_schema_that_requires_a_known_map() {
        for t in TOOLS {
            let s = t.input_schema(&["board".to_owned()]);
            assert_eq!(s["properties"]["map"]["enum"], json!(["board"]));
            assert!(s["required"].as_array().unwrap().contains(&json!("map")));
            assert_eq!(Tool::of(t.name()), Some(t));
        }
    }
}
