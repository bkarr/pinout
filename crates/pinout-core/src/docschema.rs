//! The JSON Schemas of the status and describe documents (spec §12.5;
//! O-5, I-1, I-2, X-4) and of the list of instances (§14.2), which
//! `pinout schema status`, `describe` and `list` print.
//!
//! A document of format version 1 may gain fields in a later release,
//! but never loses one or changes its type (X-1, X-4). The published
//! schemas therefore accept members they do not list, and describe every
//! member they do: its type, its values, and whether it is always there.
//! The tests use the *strict* form of the same schemas, which refuses
//! unlisted members, so a field the code adds without adding it here
//! fails the gate (`tests/docschema.rs`).

use serde_json::{Map, Value, json};

use crate::managed::tap::SHOWN_PHASES;
use crate::model::Ownership;
use crate::objects::KINDS;
use crate::slot::SlotState;
use crate::status::VERSION;

/// Which document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Document {
    /// `status`.
    Status,
    /// `describe`, with or without `--history`.
    Describe,
}

impl Document {
    /// The name `pinout schema` takes.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Describe => "describe",
        }
    }
}

/// The values of a slot's `state` (spec §7.1).
#[must_use]
pub fn slot_states() -> Vec<&'static str> {
    let all = [
        SlotState::Idle,
        SlotState::Queued,
        SlotState::Evaluating,
        SlotState::Launching,
        SlotState::Starting,
        SlotState::OnReady,
        SlotState::Ready,
        SlotState::Stopping,
        SlotState::Backoff {
            until: crate::event::Time::ZERO,
        },
        SlotState::Exited,
        SlotState::Failed,
        SlotState::Stopped,
        SlotState::Detached,
    ];
    let mut out: Vec<&'static str> = Vec::new();
    for s in all {
        if !out.contains(&s.display()) {
            out.push(s.display());
        }
    }
    out
}

/// One member of an object: its name, schema, and whether it is always
/// present.
struct Member {
    name: &'static str,
    schema: Value,
    required: bool,
}

fn req(name: &'static str, about: &str, schema: Value) -> Member {
    Member {
        name,
        schema: describe(schema, about),
        required: true,
    }
}

fn opt(name: &'static str, about: &str, schema: Value) -> Member {
    Member {
        name,
        schema: describe(schema, about),
        required: false,
    }
}

fn describe(mut schema: Value, about: &str) -> Value {
    if let Value::Object(m) = &mut schema {
        m.insert("description".to_owned(), json!(about));
    }
    schema
}

/// An object with these members. Strict: no others.
fn object(about: &str, members: Vec<Member>, strict: bool) -> Value {
    let mut props = Map::new();
    let mut required = Vec::new();
    for m in members {
        if m.required {
            required.push(json!(m.name));
        }
        props.insert(m.name.to_owned(), m.schema);
    }
    let mut out = Map::new();
    out.insert("type".to_owned(), json!("object"));
    out.insert("description".to_owned(), json!(about));
    out.insert("properties".to_owned(), Value::Object(props));
    out.insert("required".to_owned(), Value::Array(required));
    if strict {
        out.insert("additionalProperties".to_owned(), json!(false));
    }
    Value::Object(out)
}

/// An object whose keys are names, with values of this schema.
fn table(values: Value) -> Value {
    json!({ "type": "object", "additionalProperties": values })
}

fn list(items: Value) -> Value {
    json!({ "type": "array", "items": items })
}

fn one_of(values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values })
}

/// One of a list that a later release of the same format version may add
/// to (REQUIREMENTS §4.1): the published schema only names the values.
fn one_of_so_far(values: &[&str], strict: bool) -> Value {
    if strict {
        one_of(values)
    } else {
        json!({ "type": "string", "examples": values })
    }
}

fn string() -> Value {
    json!({ "type": "string" })
}

fn count() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

fn or_null(mut schema: Value) -> Value {
    if let Some(t) = schema.get_mut("type") {
        *t = json!([t.take(), "null"]);
    }
    if let Some(values) = schema.get_mut("enum").and_then(Value::as_array_mut) {
        values.push(Value::Null);
    }
    schema
}

fn app(strict: bool) -> Value {
    object(
        "The application.",
        vec![
            req("id", "The application id.", string()),
            req("pid", "pinout's pid.", count()),
            req(
                "state",
                "The application's state; `degraded` is a separate flag.",
                one_of(&["starting", "running", "stopping", "exited"]),
            ),
            req(
                "degraded",
                "Running with a failed instance in a non-critical group (S-5b).",
                json!({ "type": "boolean" }),
            ),
            req(
                "uptime_s",
                "Seconds since pinout started the application.",
                count(),
            ),
            req(
                "notifications_dropped",
                "Notifications that could not be written (O-7a).",
                count(),
            ),
            opt(
                "overlay",
                "The overlay applied (spec §9 step 6, C-7f); absent without one.",
                object(
                    "The overlay applied.",
                    vec![
                        req("path", "Its path, as the command gave it.", string()),
                        req("since_s", "Seconds since it was applied.", count()),
                        req("groups", "The groups it names.", list(string())),
                    ],
                    strict,
                ),
            ),
        ],
        strict,
    )
}

fn slot(doc: Document, strict: bool) -> Value {
    let mut members = vec![
        req("index", "The instance's index in its group.", count()),
        req(
            "state",
            "The displayed state (spec §7.1).",
            one_of(&slot_states()),
        ),
        req("pid", "The process, if one runs.", or_null(count())),
        req("generation", "Launches so far.", count()),
        req(
            "uptime_s",
            "Seconds since the current process started; null without one.",
            or_null(count()),
        ),
        req("restarts", "Launches after the first.", count()),
        req(
            "last_exit",
            "How the last process ended: `exit status 3`, `signal 15 (SIGTERM)`, \
             `signal 11 (SIGSEGV, core dumped)`, or `signal 40` for a real-time signal.",
            or_null(string()),
        ),
        req(
            "vars",
            "The values pinned for the instance, and its overrides; secrets as `***`.",
            table(json!({})),
        ),
        req(
            "status",
            "What the managed process last reported as its status.",
            or_null(string()),
        ),
        req(
            "metrics",
            "What the managed process last reported with `metric`, by name (MP-6).",
            table(json!({ "type": "number" })),
        ),
        opt(
            "messages_dropped",
            "Messages of the managed process that were dropped because they came too \
             fast (MP-6); absent when none were.",
            count(),
        ),
        req(
            "resources",
            "What pinout measured of the process; empty without one.",
            object(
                "Use of the host's resources. The children of the process are not counted.",
                vec![
                    opt(
                        "cpu_ms",
                        "Processor time used so far, in milliseconds.",
                        count(),
                    ),
                    opt("rss_bytes", "Resident memory.", count()),
                ],
                strict,
            ),
        ),
    ];
    if doc == Document::Describe {
        members.extend([
            req("argv", "The resolved command line.", list(string())),
            req("working_dir", "The working directory.", string()),
            req(
                "env",
                "The environment the configuration sets (the group's `env` and \
                 `PINOUT_*`), not what the process inherits; secrets as `***`.",
                table(string()),
            ),
            req(
                "settings",
                "The managed settings in force; null if the group is not managed.",
                or_null(table(string())),
            ),
        ]);
    }
    object("One instance.", members, strict)
}

fn group(doc: Document, strict: bool) -> Value {
    object(
        "A process group.",
        vec![
            req("name", "The group's name.", string()),
            req(
                "critical",
                "`false`, `true`, or `{\"min_ready\": n}` (S-5).",
                json!({
                    "anyOf": [
                        { "type": "boolean" },
                        object(
                            "Critical while fewer than `min_ready` instances are ready.",
                            vec![req("min_ready", "The minimum.", count())],
                            strict,
                        ),
                    ]
                }),
            ),
            req("instances", "Number of instances.", count()),
            req("ready", "Number of ready instances.", count()),
            req("slots", "The instances, by index.", list(slot(doc, strict))),
        ],
        strict,
    )
}

fn sample(strict: bool) -> Value {
    object(
        "One sample of an object's metrics.",
        vec![
            req(
                "at_ms",
                "Wall-clock time of the sample, in milliseconds since the epoch.",
                count(),
            ),
            req(
                "count",
                "Items in a queue, entries in a map.",
                or_null(count()),
            ),
            req(
                "idle_ms",
                "Time since the object was last used.",
                or_null(count()),
            ),
            req(
                "head_age_ms",
                "Age of a queue's oldest item.",
                or_null(count()),
            ),
            opt(
                "size_bytes",
                "Maps only: the shared memory the map occupies.",
                count(),
            ),
        ],
        strict,
    )
}

fn shared_object(doc: Document, strict: bool) -> Value {
    let kinds: Vec<&str> = KINDS
        .iter()
        .filter(|k| k.available)
        .map(|k| k.name)
        .collect();
    let owners =
        [Ownership::Owned, Ownership::Exported, Ownership::Imported].map(Ownership::as_str);
    let mut members = vec![
        req("logical", "The name in the configuration.", string()),
        req(
            "kind",
            "The kind of object. A later release may add a kind.",
            one_of_so_far(&kinds, strict),
        ),
        req("physical", "The name in shared memory.", string()),
        req("ownership", "Who creates and destroys it.", one_of(&owners)),
        req(
            "count",
            "Items in a queue, entries in a map; null if it could not be sampled.",
            or_null(count()),
        ),
        req(
            "idle_ms",
            "Time since the object was last used; null if not known.",
            or_null(count()),
        ),
        req(
            "head_age_ms",
            "Age of a queue's oldest item; null if not known.",
            or_null(count()),
        ),
        opt(
            "size_bytes",
            "Maps only: the shared memory the map occupies, in bytes (I-3).",
            count(),
        ),
    ];
    if doc == Document::Describe {
        members.extend([
            req(
                "options",
                "The object's options: for a queue `max_depth`, `discard`, `limit_lifo` \
                 and, when set, `target_delay_ms`, `time_limit_ms` and `level`; for a map \
                 `max_size` and `when_full`.",
                options(strict),
            ),
            opt(
                "history",
                "`describe --history` only: the recent samples, oldest first.",
                list(sample(strict)),
            ),
        ]);
    }
    object("A shared object.", members, strict)
}

fn options(strict: bool) -> Value {
    object(
        "Object options.",
        vec![
            opt("max_depth", "Queue: the depth limit; 0 for none.", count()),
            opt(
                "discard",
                "Queue: drop when full instead of blocking.",
                json!({ "type": "boolean" }),
            ),
            opt(
                "limit_lifo",
                "Queue: when full, drop the newest item.",
                json!({ "type": "boolean" }),
            ),
            opt("target_delay_ms", "Queue: the target delay.", count()),
            opt(
                "time_limit_ms",
                "Queue: the time limit of an item.",
                count(),
            ),
            opt("level", "Queue: the level.", json!({ "type": "integer" })),
            opt("max_size", "Map: the size limit, in bytes.", count()),
            opt(
                "when_full",
                "Map: what an add does when the map is full.",
                one_of(&["evict", "fail"]),
            ),
        ],
        strict,
    )
}

fn edge(strict: bool) -> Value {
    object(
        "An edge of the data-flow graph (I-2).",
        vec![
            opt(
                "from",
                "The group that writes; absent on inferred edges, and when no group \
                 declares a write.",
                string(),
            ),
            req("object", "The object.", string()),
            opt(
                "to",
                "The group that reads; absent on inferred edges, and when no group \
                 declares a read.",
                string(),
            ),
            req(
                "declared",
                "True if the edge comes from `reads` and `writes`; false if it was \
                 inferred from a template that names the object.",
                json!({ "type": "boolean" }),
            ),
            opt(
                "group",
                "On inferred edges: the group whose templates name the object.",
                string(),
            ),
        ],
        strict,
    )
}

fn tap(strict: bool) -> Value {
    object(
        "A tap in place (MP-9, I-4).",
        vec![
            req("id", "The tap's id.", count()),
            req(
                "kind",
                "A queue tap or an output tap.",
                one_of(&["queue", "output"]),
            ),
            req(
                "of",
                "The tapped queue, or the selector of an output tap.",
                string(),
            ),
            req(
                "phase",
                "`starting`, `active` once an observer can read, or `ending`. A later \
                 release may add a phase.",
                one_of_so_far(&SHOWN_PHASES, strict),
            ),
            req(
                "queue",
                "The queue an observer reads (physical name).",
                string(),
            ),
            opt(
                "tap_queue",
                "Queue taps: the tap queue (physical name).",
                string(),
            ),
            opt(
                "dropped",
                "What the tap lost because its observer was not reading fast enough; \
                 absent when not known.",
                count(),
            ),
        ],
        strict,
    )
}

fn held(strict: bool) -> Value {
    object(
        "A command from a group's queue held for approval (I-7, spec §8.8).",
        vec![
            req("id", "The id that `approve` and `deny` take.", count()),
            req("group", "The group whose queue it came from.", string()),
            req("command", "The command, without its envelope.", string()),
            req("age_s", "Seconds it has been held.", count()),
        ],
        strict,
    )
}

fn fanout_drop(strict: bool) -> Value {
    object(
        "Copies a fan-out could not write to one of its outputs (BB-7).",
        vec![
            req("fanout", "The fan-out's name.", string()),
            req("output", "The output queue's logical name.", string()),
            req("dropped", "Copies dropped since pinout started.", count()),
        ],
        strict,
    )
}

/// The JSON Schema (draft 7) of a document. `strict` refuses members the
/// schema does not list; the published schema is not strict, since a
/// later release of format version 1 may add members.
#[must_use]
pub fn json_schema(doc: Document, strict: bool) -> Value {
    let mut members = vec![
        req(
            "v",
            "The format version (X-4). A document of a later version may differ in \
             any way; one of this version only gains members.",
            json!({ "const": VERSION }),
        ),
        req("app", "The application.", app(strict)),
        req(
            "stages",
            "The stages, in start order.",
            list(object(
                "A stage.",
                vec![
                    req("name", "The stage's name.", string()),
                    req(
                        "state",
                        "The stage's state.",
                        one_of(&["pending", "starting", "started", "stopping", "stopped"]),
                    ),
                    req("groups", "Its groups.", list(group(doc, strict))),
                ],
                strict,
            )),
        ),
        req(
            "tools",
            "The tool groups (no stage).",
            list(group(doc, strict)),
        ),
        req(
            "objects",
            "The shared objects, in creation order.",
            list(shared_object(doc, strict)),
        ),
    ];
    if doc == Document::Describe {
        members.push(req(
            "graph",
            "The data-flow graph: which groups write and read which objects.",
            list(edge(strict)),
        ));
    }
    members.extend([
        opt(
            "taps",
            "The taps in place; absent when there are none.",
            list(tap(strict)),
        ),
        opt(
            "fanout_drops",
            "Copies dropped by the fan-outs, one entry per output that dropped any; \
             absent when there are none.",
            list(fanout_drop(strict)),
        ),
        opt(
            "held",
            "Commands held for approval, oldest first; absent when there are none.",
            list(held(strict)),
        ),
    ]);
    let title = match doc {
        Document::Status => "pinout status document",
        Document::Describe => "pinout describe document",
    };
    let about = match doc {
        Document::Status => {
            "What `pinout status --json` prints and the `status` command answers \
             (spec §12.5)."
        }
        Document::Describe => {
            "What `pinout describe --json` prints and the `describe` command answers: \
             the status document, with each instance's command line, environment and \
             settings, each object's options, and the data-flow graph (spec §12.5)."
        }
    };
    root(title, about, members, strict)
}

/// The JSON Schema of what `pinout list --json` prints (CLI-1c, spec
/// §14.2), `strict` as for [`json_schema`].
#[must_use]
pub fn list_schema(strict: bool) -> Value {
    let members = vec![
        req(
            "v",
            "The format version (X-4). A document of a later version may differ in \
             any way; one of this version only gains members.",
            json!({ "const": VERSION }),
        ),
        req(
            "instances",
            "The application instances of this host.",
            list(object(
                "An application instance.",
                vec![
                    req("id", "The application id.", string()),
                    req("pid", "pinout's pid.", count()),
                    req(
                        "alive",
                        "False if its pinout is gone; `pinout clean` removes what it left.",
                        json!({ "type": "boolean" }),
                    ),
                    req(
                        "uptime_s",
                        "Seconds since its pinout started; null if it is gone.",
                        or_null(count()),
                    ),
                ],
                strict,
            )),
        ),
    ];
    root(
        "pinout list document",
        "What `pinout list --json` prints (spec §14.2).",
        members,
        strict,
    )
}

fn root(title: &str, about: &str, members: Vec<Member>, strict: bool) -> Value {
    let mut root = Map::new();
    root.insert(
        "$schema".to_owned(),
        json!("http://json-schema.org/draft-07/schema#"),
    );
    root.insert("title".to_owned(), json!(title));
    if let Value::Object(mut body) = object(about, members, strict) {
        root.append(&mut body);
    }
    Value::Object(root)
}
