//! The tools of I-8 beside the map tools: `status`, `describe`,
//! `object_metrics`, `output_tail` and `control`. Each is one or two
//! control commands (spec §8), sent the way `pinout ctl` sends them.
//!
//! Outside the application they go to the main control queue, which
//! accepts every command. Inside an instance of the target they go to the
//! group's own control queue, where pinout applies the group's `allow`
//! and `approve` (I-6, I-7) as for any of its processes: a tool is offered
//! only if the manifest's `allow` line for the group lists the commands it
//! needs, and a group without one is offered none of these tools.

use std::time::{Duration, Instant};

use pinout_core::control::parse;
use pinout_core::control::{Command, Source};
use pinout_core::objects::{control_queue_name, group_control_queue_name};
use serde_json::{Map as JsonMap, Value as Json, json};
use shr::{Mode, Queue, RecvBuf};

use super::ToolError;
use crate::ctl::{self, Failure};
use crate::discover::{Instance, Roots};
use crate::mapcli::Caller;
use crate::objects::manifest::Manifest;

/// How a tool's description explains instance selectors (spec §8.4).
const SELECTORS: &str = "Instances are chosen by a selector: `*` (every group), a group, or a \
     group and `#<index>` in one word (`worker#2`), or a group and, as a separate word, a \
     pid or `name=value`: `worker 48211`, `worker region=eu`.";

/// The longest `output_tail` listens.
pub const TAIL_MAX_S: u64 = 60;
/// `output_tail` listens this long unless asked otherwise.
pub const TAIL_DEFAULT_S: u64 = 5;
/// The most lines `output_tail` returns.
pub const TAIL_LINES_MAX: usize = 5000;
/// `output_tail` returns at most this many lines unless asked otherwise.
pub const TAIL_LINES_DEFAULT: usize = 200;
/// How long `control` waits for a command a group's `approve` holds, by
/// default: it gets no reply until an operator decides (spec §8.8).
pub const HELD_WAIT: Duration = Duration::from_secs(10);
/// The longest `control` waits, when asked.
pub const CONTROL_WAIT_MAX_S: u64 = 600;

/// One application tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AppTool {
    Status,
    Describe,
    ObjectMetrics,
    OutputTail,
    Control,
}

pub(super) const APP_TOOLS: [AppTool; 5] = [
    AppTool::Status,
    AppTool::Describe,
    AppTool::ObjectMetrics,
    AppTool::OutputTail,
    AppTool::Control,
];

/// Where the caller's commands go, and what it may send there.
pub(super) struct Channel {
    instance: Instance,
    queue: String,
    /// `None` outside the application: every command.
    allow: Option<Vec<String>>,
    approve: bool,
}

impl Channel {
    /// The channel of `caller` to the application of `manifest`, or `None`
    /// for a group that has no control queue of its own.
    pub(super) fn of(
        instance: Instance,
        manifest: &Manifest,
        caller: &Caller,
        guarded: bool,
    ) -> Option<Self> {
        if !guarded {
            return Some(Self {
                queue: control_queue_name(&manifest.app_id, manifest.pid),
                instance,
                allow: None,
                approve: false,
            });
        }
        let group = caller.group.as_deref()?;
        let line = manifest.allow.iter().find(|a| a.group == group)?;
        Some(Self {
            queue: group_control_queue_name(&manifest.app_id, manifest.pid, group),
            instance,
            allow: Some(line.commands.clone()),
            approve: line.approve,
        })
    }

    /// True if the group's commands wait for approval (I-7).
    pub(super) const fn holds(&self) -> bool {
        self.approve
    }

    fn allows(&self, verb: &str) -> bool {
        self.allow
            .as_ref()
            .is_none_or(|a| a.iter().any(|c| c == verb))
    }

    /// True if the caller may use `tool` here.
    pub(super) fn offers(&self, tool: AppTool) -> bool {
        match tool {
            AppTool::Status | AppTool::ObjectMetrics => self.allows("status"),
            AppTool::Describe => self.allows("describe"),
            // Output taps are never held (spec §8.8).
            AppTool::OutputTail => self.allows("tap-output") && self.allows("untap-output"),
            AppTool::Control => self.allow.as_ref().is_none_or(|a| !a.is_empty()),
        }
    }

    /// The commands `control` may send, for its description.
    fn commands(&self) -> String {
        match &self.allow {
            None => "any control command".to_owned(),
            Some(a) => format!("only these commands: {}", a.join(", ")),
        }
    }
}

impl AppTool {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Describe => "describe",
            Self::ObjectMetrics => "object_metrics",
            Self::OutputTail => "output_tail",
            Self::Control => "control",
        }
    }

    pub(super) fn of(name: &str) -> Option<Self> {
        APP_TOOLS.into_iter().find(|t| t.name() == name)
    }

    /// The tool's entry in `tools/list`.
    pub(super) fn listing(self, app: &str, channel: &Channel) -> Json {
        let (description, schema) = match self {
            Self::Status => (
                "The application's status document: its state, each stage, group and \
                 instance with its state, restarts and last exit, and each shared object's \
                 metrics."
                    .to_owned(),
                object_schema(JsonMap::new(), &[]),
            ),
            Self::Describe => (
                "The describe document: the status, plus each instance's command line, \
                 environment and settings, and the data-flow graph of which groups read and \
                 write which objects. With history, the metric samples too."
                    .to_owned(),
                object_schema(
                    props(&[(
                        "history",
                        json!({"type": "boolean", "default": false,
                               "description": "Include the metric history."}),
                    )]),
                    &[],
                ),
            ),
            Self::ObjectMetrics => (
                "The metrics of the shared queues and maps: count, idle time, the age of a \
                 queue's head item, a map's size. One object, or all of them."
                    .to_owned(),
                object_schema(
                    props(&[
                        (
                            "object",
                            json!({"type": "string",
                                   "description": "The object's logical name; all if left out."}),
                        ),
                        (
                            "history",
                            json!({"type": "boolean", "default": false,
                                   "description": "Include the recent samples (needs describe)."}),
                        ),
                    ]),
                    &[],
                ),
            ),
            Self::OutputTail => (
                format!(
                    "Listen to the output of some instances for a few seconds, then return \
                     the lines they wrote, with the instance and the stream of each. \
                     {SELECTORS} Listens {TAIL_DEFAULT_S} s unless told otherwise \
                     (at most {TAIL_MAX_S} s)."
                ),
                object_schema(
                    props(&[
                        (
                            "selector",
                            json!({"type": "string", "description": "Which instances: `*`, `worker`, `worker#2`."}),
                        ),
                        (
                            "seconds",
                            json!({"type": "integer", "minimum": 1, "maximum": TAIL_MAX_S,
                                   "default": TAIL_DEFAULT_S}),
                        ),
                        (
                            "max_lines",
                            json!({"type": "integer", "minimum": 1, "maximum": TAIL_LINES_MAX,
                                   "default": TAIL_LINES_DEFAULT}),
                        ),
                    ]),
                    &["selector"],
                ),
            ),
            Self::Control => {
                let held = if channel.approve {
                    format!(
                        " Commands other than status, describe and output taps are held until \
                         an operator \
                         approves them; this tool waits {} s by default, then says the \
                         command is waiting.",
                        HELD_WAIT.as_secs()
                    )
                } else {
                    String::new()
                };
                (
                    format!(
                        "Send one control command to the application and return its outcome, \
                         e.g. `restart worker#2`, `scale worker 4`, `stop worker`, \
                         `loglevel debug`. {SELECTORS} This session may send {}.{held}",
                        channel.commands()
                    ),
                    object_schema(
                        props(&[
                            (
                                "command",
                                json!({"type": "string", "description": "The command line."}),
                            ),
                            (
                                "timeout_s",
                                json!({"type": "integer", "minimum": 1, "maximum": CONTROL_WAIT_MAX_S,
                                       "description": "How long to wait for the outcome."}),
                            ),
                        ]),
                        &["command"],
                    ),
                )
            }
        };
        let read_only = !matches!(self, Self::Control);
        json!({
            "name": self.name(),
            "title": self.name().replace('_', " "),
            "description": format!("{description} Application `{app}`."),
            "inputSchema": schema,
            "annotations": {
                "readOnlyHint": read_only,
                "destructiveHint": !read_only,
                "idempotentHint": read_only,
                "openWorldHint": false,
            },
        })
    }
}

fn props(items: &[(&str, Json)]) -> JsonMap<String, Json> {
    items
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

fn object_schema(props: JsonMap<String, Json>, required: &[&str]) -> Json {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

/// The calls: each sends commands through `channel` and numbers its reply
/// queues from `next_id`.
pub(super) struct Calls<'a> {
    pub(super) channel: &'a Channel,
    pub(super) roots: &'a Roots,
    pub(super) next_id: &'a mut u64,
}

impl Calls<'_> {
    /// Sends one command line and waits for its outcome.
    fn send(&mut self, line: &str, timeout: Option<Duration>) -> Result<ctl::ReplyItem, ToolError> {
        let source = Source::Other(format!("mcp:{}", std::process::id()));
        let request = parse::parse(line.as_bytes(), &source);
        let command = request
            .command
            .clone()
            .map_err(|e| ToolError::new(format!("not a control command: {e}")))?;
        if !self.channel.allows(command.verb()) {
            return Err(ToolError::new(format!(
                "this session may not send `{}`; it may send {}",
                command.verb(),
                self.channel.commands()
            )));
        }
        let holds = self.channel.approve
            && !matches!(
                command,
                Command::Status
                    | Command::Describe { .. }
                    | Command::TapOutput(_)
                    | Command::UntapOutput(_)
            );
        let timeout = timeout.unwrap_or(if holds {
            HELD_WAIT
        } else {
            ctl_timeout(&command)
        });
        *self.next_id = self.next_id.saturating_add(1);
        ctl::exchange(
            &self.channel.instance,
            &self.channel.queue,
            request,
            *self.next_id,
            timeout,
            self.roots,
        )
        .map_err(|f: Failure| {
            let mut e = ToolError::from(f);
            if holds && e.message.starts_with("no outcome") {
                e.message = format!(
                    "`{}` is waiting for an operator's approval: this group's commands are \
                     held until someone runs `pinout ctl {} approve <id>` (the id is in \
                     pinout's log and in the status document's `held`). It runs once approved.",
                    command.verb(),
                    self.channel.instance.app_id
                );
            }
            e
        })
    }

    /// A command whose outcome carries a document.
    fn document(&mut self, line: &str) -> Result<Json, ToolError> {
        let r = self.send(line, None)?;
        if !r.ok {
            return Err(ToolError::new(r.message));
        }
        r.data
            .ok_or_else(|| ToolError::new(format!("`{line}` gave no document")))
    }

    pub(super) fn call(
        &mut self,
        tool: AppTool,
        args: &JsonMap<String, Json>,
    ) -> Result<Json, ToolError> {
        let flag = |name: &str| args.get(name).and_then(Json::as_bool).unwrap_or(false);
        match tool {
            AppTool::Status => self.document("status"),
            AppTool::Describe => self.document(if flag("history") {
                "describe history"
            } else {
                "describe"
            }),
            AppTool::ObjectMetrics => {
                let doc = if flag("history") {
                    self.document("describe history")?
                } else {
                    self.document("status")?
                };
                let all = doc
                    .get("objects")
                    .and_then(Json::as_array)
                    .cloned()
                    .unwrap_or_default();
                let objects: Vec<Json> = match args.get("object").and_then(Json::as_str) {
                    None => all,
                    Some(name) => {
                        let one: Vec<Json> = all
                            .into_iter()
                            .filter(|o| o.get("logical").and_then(Json::as_str) == Some(name))
                            .collect();
                        if one.is_empty() {
                            return Err(ToolError::new(format!("there is no object `{name}`")));
                        }
                        one
                    }
                };
                Ok(json!({ "objects": objects }))
            }
            AppTool::OutputTail => self.tail(args),
            AppTool::Control => {
                let line = args
                    .get("command")
                    .and_then(Json::as_str)
                    .ok_or_else(|| ToolError::new("`command` is missing or not a string"))?;
                let timeout = match args.get("timeout_s") {
                    None => None,
                    Some(v) => Some(Duration::from_secs(
                        v.as_u64()
                            .filter(|n| (1..=CONTROL_WAIT_MAX_S).contains(n))
                            .ok_or_else(|| {
                                ToolError::new(format!(
                                    "`timeout_s` must be from 1 to {CONTROL_WAIT_MAX_S}"
                                ))
                            })?,
                    )),
                };
                let r = self.send(line, timeout)?;
                let mut out = JsonMap::new();
                out.insert("ok".to_owned(), json!(r.ok));
                out.insert("message".to_owned(), json!(r.message));
                if let Some(d) = r.data {
                    out.insert("data".to_owned(), d);
                }
                if r.ok {
                    Ok(Json::Object(out))
                } else {
                    Err(ToolError::new(r.message))
                }
            }
        }
    }

    /// `output_tail`: a tap for a while, then its lines.
    fn tail(&mut self, args: &JsonMap<String, Json>) -> Result<Json, ToolError> {
        let selector = args
            .get("selector")
            .and_then(Json::as_str)
            .filter(|s| !s.trim().is_empty() && !s.contains(['\n', '@']))
            .ok_or_else(|| ToolError::new("`selector` is missing or not a selector"))?;
        let bounded = |name: &str, default: u64, max: u64| -> Result<u64, ToolError> {
            match args.get(name) {
                None => Ok(default),
                Some(v) => v
                    .as_u64()
                    .filter(|n| (1..=max).contains(n))
                    .ok_or_else(|| ToolError::new(format!("`{name}` must be from 1 to {max}"))),
            }
        };
        let seconds = bounded("seconds", TAIL_DEFAULT_S, TAIL_MAX_S)?;
        let max_lines = usize::try_from(bounded(
            "max_lines",
            TAIL_LINES_DEFAULT as u64,
            TAIL_LINES_MAX as u64,
        )?)
        .unwrap_or(TAIL_LINES_DEFAULT);
        let tap = self.document(&format!("tap-output {}", selector.trim()))?;
        let (Some(id), Some(queue)) = (
            tap.get("id").and_then(Json::as_u64),
            tap.get("queue").and_then(Json::as_str),
        ) else {
            return Err(ToolError::new(format!(
                "the tap's reply was not understood: {tap}"
            )));
        };
        let lines = read_tap(queue, Duration::from_secs(seconds), max_lines);
        // Always end the tap, also when reading failed.
        let ended = self.send(&format!("untap-output {id}"), None);
        let (lines, full) = lines?;
        let mut out = JsonMap::new();
        out.insert("lines".to_owned(), json!(lines));
        out.insert("truncated".to_owned(), json!(full));
        match ended {
            Ok(r) if r.ok => {}
            Ok(r) => {
                out.insert("untap".to_owned(), json!(r.message));
            }
            Err(e) => {
                out.insert("untap".to_owned(), json!(e.message));
            }
        }
        Ok(Json::Object(out))
    }
}

/// The default wait for a command's outcome, as `pinout ctl` has it.
fn ctl_timeout(command: &Command) -> Duration {
    match command {
        Command::Restart(_) | Command::Reload(_) | Command::ReloadOverlay(_) => ctl::LONG_TIMEOUT,
        _ => ctl::SHORT_TIMEOUT,
    }
}

/// Reads a tap queue for `wait`, or until `max` lines: the lines, and
/// whether `max` stopped it.
fn read_tap(queue: &str, wait: Duration, max: usize) -> Result<(Vec<Json>, bool), ToolError> {
    let q = Queue::open(queue, Mode::Read)
        .map_err(|e| ToolError::new(format!("cannot open the tap queue: {e}")))?;
    let deadline = Instant::now().checked_add(wait);
    let mut buf = RecvBuf::new();
    let mut lines = Vec::new();
    while lines.len() < max {
        let left = deadline.map_or(Duration::ZERO, |d| {
            d.saturating_duration_since(Instant::now())
        });
        if left.is_zero() {
            return Ok((lines, false));
        }
        let item = q
            .remove_timeout(&mut buf, left.min(Duration::from_millis(250)))
            .map_err(|e| ToolError::new(format!("cannot read the tap queue: {e}")))?;
        let Some(item) = item else { continue };
        let fields: Vec<String> = item
            .fields
            .iter()
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            .collect();
        if let [_stage, group, index, pid, stream, line] = fields.as_slice() {
            lines.push(json!({
                "group": group,
                "index": index.parse::<u64>().ok(),
                "pid": pid.parse::<u64>().ok(),
                "stream": stream,
                "line": line,
            }));
        }
    }
    Ok((lines, true))
}
