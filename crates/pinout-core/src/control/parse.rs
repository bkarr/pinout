//! The control line (spec §8.2):
//!
//! ```text
//! line      := { envelope " " } command { " " arg }
//! envelope  := "@" key "=" value          (keys: id, reply, from)
//! ```
//!
//! Tokens are separated by single spaces. Any byte of a token may be
//! percent-encoded (`%20` for a space), so names and values can hold
//! anything. Syntax characters (`*`, `#`, `=`, `@`) count only when they
//! are written literally. [`render`] is the inverse of [`parse`].
//!
//! `group#index` is one word, so a shell passes it on unquoted, and it is
//! how pinout's log and status name an instance. `group #index`, two
//! words, means the same and is what [`render`] writes: every release
//! reads it.

use std::fmt::Write as _;

use super::{Command, Qualifier, Rejection, Request, Selector, Source};
use crate::model::LogLevel;

/// Longest accepted line, in bytes.
pub const MAX_LINE: usize = 4096;

/// `reload no-overlay` removes the overlay, so no group can have this
/// name.
pub(crate) const NO_OVERLAY: &str = "no-overlay";

const LEVELS: &[(&str, LogLevel)] = &[
    ("debug", LogLevel::Debug),
    ("info", LogLevel::Info),
    ("warning", LogLevel::Warning),
    ("error", LogLevel::Error),
    ("critical", LogLevel::Critical),
];

fn reject<T>(message: impl Into<String>) -> Result<T, Rejection> {
    Err(Rejection(message.into()))
}

const fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b.wrapping_sub(b'0')),
        b'a'..=b'f' => Some(b.wrapping_sub(b'a').wrapping_add(10)),
        b'A'..=b'F' => Some(b.wrapping_sub(b'A').wrapping_add(10)),
        _ => None,
    }
}

/// Decodes the percent-encoding of one token.
pub fn decode(token: &str) -> Result<String, Rejection> {
    if !token.contains('%') {
        return Ok(token.to_owned());
    }
    let mut out = Vec::with_capacity(token.len());
    let mut bytes = token.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let pair = bytes.next().and_then(hex).zip(bytes.next().and_then(hex));
            let Some((hi, lo)) = pair else {
                return reject(format!("bad percent-encoding in {token:?}"));
            };
            out.push(hi.wrapping_shl(4) | lo);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out)
        .or_else(|_| reject(format!("percent-encoding in {token:?} is not UTF-8")))
}

fn encode_with(text: &str, keep: impl Fn(u8) -> bool, out: &mut String) {
    for c in text.chars() {
        if c.is_ascii() {
            let b = u8::try_from(c).unwrap_or(b'?');
            if keep(b) {
                out.push(c);
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        } else {
            out.push(c);
        }
    }
}

/// Encodes a value: everything stays except `%`, space and control
/// characters.
#[must_use]
pub fn encode_value(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    encode_with(text, |b| b > b' ' && b != b'%' && b != 0x7f, &mut out);
    out
}

/// Encodes a name (a group, variable or object): as a value, and also
/// every character that has a meaning in the grammar.
#[must_use]
pub fn encode_name(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    encode_with(
        text,
        |b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/'),
        &mut out,
    );
    out
}

fn number<T: std::str::FromStr>(token: &str, what: &str) -> Result<T, Rejection> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return reject(format!("{what} {token:?} is not a number"));
    }
    token
        .parse()
        .or_else(|_| reject(format!("{what} {token:?} is out of range")))
}

fn name(token: &str, what: &str) -> Result<String, Rejection> {
    if token.contains(['=', '#']) || token.starts_with(['@', '*']) {
        let a = if what == "object" { "an" } else { "a" };
        return reject(format!("{token:?} is not {a} {what} name"));
    }
    let n = decode(token)?;
    if n.is_empty() {
        return reject(format!("empty {what} name"));
    }
    Ok(n)
}

fn pair(token: &str) -> Result<(String, String), Rejection> {
    let Some((n, v)) = token.split_once('=') else {
        return reject(format!("expected name=value, found {token:?}"));
    };
    let n = decode(n)?;
    if n.is_empty() {
        return reject(format!("empty name in {token:?}"));
    }
    Ok((n, decode(v)?))
}

fn is_digits(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit())
}

fn qualifier(token: &str) -> Result<Qualifier, Rejection> {
    if let Some(i) = token.strip_prefix('#') {
        Ok(Qualifier::Index(number(i, "index")?))
    } else if is_digits(token) {
        Ok(Qualifier::Pid(number(token, "pid")?))
    } else if token.contains('=') {
        let (name, value) = pair(token)?;
        Ok(Qualifier::Var { name, value })
    } else {
        reject(format!("{token:?} is not a pid, `#index` or `name=value`"))
    }
}

fn selector(args: &[&str]) -> Result<Selector, Rejection> {
    match args {
        [] => reject("missing selector"),
        ["*"] => Ok(Selector::All),
        ["*", ..] => reject("`*` takes no qualifier"),
        [word, rest @ ..] if word.split_once('#').is_some_and(|(g, _)| !g.is_empty()) => {
            let (g, i) = word.split_once('#').unwrap_or((word, ""));
            if !rest.is_empty() {
                return reject(format!("{word:?} takes no further qualifier"));
            }
            Ok(Selector::Group {
                name: name(g, "group")?,
                qualifier: Some(Qualifier::Index(number(i, "index")?)),
            })
        }
        [g] => Ok(Selector::Group {
            name: name(g, "group")?,
            qualifier: None,
        }),
        [g, q] => Ok(Selector::Group {
            name: name(g, "group")?,
            qualifier: Some(qualifier(q)?),
        }),
        _ => reject("too many arguments for a selector"),
    }
}

fn no_more(args: &[&str], verb: &str) -> Result<(), Rejection> {
    if args.is_empty() {
        Ok(())
    } else {
        reject(format!("`{verb}` takes no more arguments"))
    }
}

fn object_flag(args: &[&str], verb: &str) -> Result<(String, bool), Rejection> {
    match args {
        [o] => Ok((name(o, "object")?, false)),
        [o, "unordered"] => Ok((name(o, "object")?, true)),
        _ => reject(format!("usage: {verb} <object> [unordered]")),
    }
}

fn command(verb: &str, args: &[&str]) -> Result<Command, Rejection> {
    Ok(match verb {
        "shutdown" => {
            no_more(args, verb)?;
            Command::Shutdown
        }
        "abort" => {
            if args.is_empty() {
                Command::Abort(None)
            } else {
                let words: Result<Vec<String>, Rejection> =
                    args.iter().map(|a| decode(a)).collect();
                Command::Abort(Some(words?.join(" ")))
            }
        }
        "stop" => Command::Stop(selector(args)?),
        "restart" => Command::Restart(selector(args)?),
        "tap-output" => Command::TapOutput(selector(args)?),
        "start" => match args {
            [g, count, rest @ ..] if is_digits(count) && *g != "*" => Command::StartNew {
                group: name(g, "group")?,
                count: number(count, "count")?,
                overrides: rest.iter().map(|p| pair(p)).collect::<Result<_, _>>()?,
            },
            _ => Command::Start(selector(args)?),
        },
        "scale" => match args {
            [g, n] => Command::Scale {
                group: name(g, "group")?,
                n: number(n, "instance count")?,
            },
            _ => return reject("usage: scale <group> <n>"),
        },
        "reload" => match args {
            [] => Command::Reload(None),
            [o] if *o == NO_OVERLAY => Command::ReloadOverlay(None),
            [o] if o.starts_with("overlay=") => {
                let (_, path) = pair(o)?;
                if path.is_empty() {
                    return reject("usage: reload overlay=<path>");
                }
                Command::ReloadOverlay(Some(path))
            }
            [g] => Command::Reload(Some(name(g, "group")?)),
            [_, _, ..]
                if args
                    .iter()
                    .any(|a| *a == NO_OVERLAY || a.starts_with("overlay=")) =>
            {
                return reject(
                    "an overlay applies to the whole application: it cannot be combined \
                     with a group",
                );
            }
            _ => return reject("usage: reload [<group> | overlay=<path> | no-overlay]"),
        },
        "status" => {
            no_more(args, verb)?;
            Command::Status
        }
        "describe" => match args {
            [] => Command::Describe { history: false },
            ["history"] => Command::Describe { history: true },
            _ => return reject("usage: describe [history]"),
        },
        "loglevel" => {
            let (level, group) = match args {
                [l] => (*l, None),
                [l, g] => (*l, Some(name(g, "group")?)),
                _ => return reject("usage: loglevel <level> [<group>]"),
            };
            let Some((_, level)) = LEVELS.iter().find(|(n, _)| *n == level) else {
                return reject(format!("unknown log level {level:?}"));
            };
            Command::LogLevel {
                level: *level,
                group,
            }
        }
        "set" => {
            let split = match args {
                ["*", ..] => 1,
                [_, q, ..] if q.starts_with('#') || is_digits(q) => 2,
                [_, ..] => 1,
                [] => 0,
            };
            let (sel, pairs) = args.split_at_checked(split).unwrap_or((args, &[]));
            if pairs.is_empty() {
                return reject("usage: set <selector> name=value…");
            }
            Command::Set {
                selector: selector(sel)?,
                pairs: pairs.iter().map(|p| pair(p)).collect::<Result<_, _>>()?,
            }
        }
        "tap" => {
            let (object, unordered) = object_flag(args, verb)?;
            Command::Tap { object, unordered }
        }
        "untap" => {
            let (object, unordered) = object_flag(args, verb)?;
            Command::Untap { object, unordered }
        }
        "untap-output" => match args {
            [id] => Command::UntapOutput(number(id, "tap id")?),
            _ => return reject("usage: untap-output <tap id>"),
        },
        "snapshot" => match args {
            [o] => Command::Snapshot {
                object: name(o, "object")?,
                path: None,
            },
            [o, p] => Command::Snapshot {
                object: name(o, "object")?,
                path: Some(decode(p)?),
            },
            _ => return reject("usage: snapshot <object> [path]"),
        },
        "approve" | "deny" => match args {
            [id] => {
                let id = number(id, "command id")?;
                if verb == "approve" {
                    Command::Approve(id)
                } else {
                    Command::Deny(id)
                }
            }
            _ => return reject(format!("usage: {verb} <id>")),
        },
        "" => return reject("empty command"),
        other => return reject(format!("unknown command {other:?}")),
    })
}

fn audit_text(line: &str) -> String {
    const SHOWN: usize = 256;
    if line.len() <= SHOWN {
        return line.to_owned();
    }
    let mut end = SHOWN;
    while !line.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!("{}…", line.get(..end).unwrap_or_default())
}

/// Parses one control queue item. It never fails: a line that cannot be
/// accepted comes back as a request whose `command` is the reason, with
/// whatever envelope could be read, so it can be logged and answered
/// (C-1c).
///
/// `reader` is the source the reading thread knows: [`Source::Queue`] for
/// the main control queue, [`Source::Group`] for a group's own queue. On
/// the main queue an `@from` token refines it; a group queue's source
/// can't be overridden (I-6).
#[must_use]
pub fn parse(item: &[u8], reader: &Source) -> Request {
    let mut req = Request {
        id: None,
        reply: None,
        source: reader.clone(),
        command: reject("empty command"),
        text: String::new(),
    };
    if item.len() > MAX_LINE {
        req.text = audit_text(&String::from_utf8_lossy(item));
        req.command = reject(format!(
            "line of {} bytes is longer than {MAX_LINE}",
            item.len()
        ));
        return req;
    }
    let Ok(line) = std::str::from_utf8(item) else {
        req.text = audit_text(&String::from_utf8_lossy(item));
        req.command = reject("line is not valid UTF-8");
        return req;
    };
    let line = line.strip_suffix('\n').unwrap_or(line);
    req.text = audit_text(line);
    if line.contains(['\n', '\r', '\0']) {
        req.command = reject("line contains a control character");
        return req;
    }
    let mut tokens: Vec<&str> = line.split(' ').collect();
    // Envelope.
    let mut used = 0usize;
    let mut envelope_error = None;
    for t in &tokens {
        let Some(kv) = t.strip_prefix('@') else { break };
        used = used.saturating_add(1);
        let Some((k, v)) = kv.split_once('=') else {
            envelope_error.get_or_insert(format!("bad envelope token {t:?}"));
            continue;
        };
        let value = match decode(v) {
            Ok(v) => v,
            Err(e) => {
                envelope_error.get_or_insert(e.0);
                continue;
            }
        };
        match k {
            "id" => match number::<u64>(&value, "id") {
                Ok(n) => req.id = Some(n),
                Err(e) => {
                    envelope_error.get_or_insert(e.0);
                }
            },
            "reply" if !value.is_empty() => req.reply = Some(value),
            "from" if !value.is_empty() => {
                if !matches!(reader, Source::Group(_)) {
                    req.source = match value
                        .strip_prefix("cli:")
                        .filter(|p| is_digits(p))
                        .and_then(|p| p.parse().ok())
                    {
                        Some(pid) => Source::Cli(pid),
                        None => Source::Other(value),
                    };
                }
            }
            _ => {
                envelope_error.get_or_insert(format!("bad envelope token {t:?}"));
            }
        }
    }
    if let Some(e) = envelope_error {
        req.command = reject(e);
        return req;
    }
    let rest = tokens.split_off(used.min(tokens.len()));
    let Some((verb, args)) = rest.split_first() else {
        return req;
    };
    req.command = if args.iter().any(|a| a.is_empty()) {
        reject("empty argument (arguments are separated by single spaces)")
    } else {
        command(verb, args)
    };
    req
}

fn push_selector(out: &mut String, s: &Selector) {
    match s {
        Selector::All => out.push_str(" *"),
        Selector::Group { name, qualifier } => {
            out.push(' ');
            out.push_str(&encode_name(name));
            match qualifier {
                None => {}
                Some(Qualifier::Pid(p)) => {
                    let _ = write!(out, " {p}");
                }
                Some(Qualifier::Index(i)) => {
                    let _ = write!(out, " #{i}");
                }
                Some(Qualifier::Var { name, value }) => push_pair(out, name, value),
            }
        }
    }
}

fn push_pair(out: &mut String, name: &str, value: &str) {
    out.push(' ');
    out.push_str(&encode_name(name));
    out.push('=');
    out.push_str(&encode_value(value));
}

fn push_name(out: &mut String, name: &str) {
    out.push(' ');
    out.push_str(&encode_name(name));
}

/// Renders a command as a control line. For every command [`parse`] can
/// produce, `parse(render(c))` gives `c` back.
#[must_use]
pub fn render(c: &Command) -> String {
    let mut out = c.verb().to_owned();
    match c {
        Command::Shutdown | Command::Status => {}
        Command::Abort(reason) => {
            if let Some(r) = reason.as_ref().filter(|r| !r.is_empty()) {
                out.push(' ');
                out.push_str(&encode_value(r));
            }
        }
        Command::Stop(s) | Command::Start(s) | Command::Restart(s) | Command::TapOutput(s) => {
            push_selector(&mut out, s);
        }
        Command::StartNew {
            group,
            count,
            overrides,
        } => {
            push_name(&mut out, group);
            let _ = write!(out, " {count}");
            for (n, v) in overrides {
                push_pair(&mut out, n, v);
            }
        }
        Command::Scale { group, n } => {
            push_name(&mut out, group);
            let _ = write!(out, " {n}");
        }
        Command::Reload(group) => {
            if let Some(g) = group {
                push_name(&mut out, g);
            }
        }
        Command::ReloadOverlay(path) => match path {
            Some(p) => push_pair(&mut out, "overlay", p),
            None => out.push_str(" no-overlay"),
        },
        Command::Describe { history } => {
            if *history {
                out.push_str(" history");
            }
        }
        Command::LogLevel { level, group } => {
            let name = LEVELS
                .iter()
                .find(|(_, l)| l == level)
                .map_or("info", |(n, _)| n);
            out.push(' ');
            out.push_str(name);
            if let Some(g) = group {
                push_name(&mut out, g);
            }
        }
        Command::Set { selector, pairs } => {
            push_selector(&mut out, selector);
            for (n, v) in pairs {
                push_pair(&mut out, n, v);
            }
        }
        Command::Tap { object, unordered } | Command::Untap { object, unordered } => {
            push_name(&mut out, object);
            if *unordered {
                out.push_str(" unordered");
            }
        }
        Command::UntapOutput(id) | Command::Approve(id) | Command::Deny(id) => {
            let _ = write!(out, " {id}");
        }
        Command::Snapshot { object, path } => {
            push_name(&mut out, object);
            if let Some(p) = path.as_ref().filter(|p| !p.is_empty()) {
                out.push(' ');
                out.push_str(&encode_value(p));
            }
        }
    }
    out
}

/// Renders a whole line: the envelope, then the command. The source is
/// written as `@from` only for [`Source::Cli`] and [`Source::Other`].
#[must_use]
pub fn render_request(req: &Request) -> Option<String> {
    let command = req.command.as_ref().ok()?;
    let mut out = String::new();
    if let Some(id) = req.id {
        let _ = write!(out, "@id={id} ");
    }
    if let Some(q) = &req.reply {
        let _ = write!(out, "@reply={} ", encode_value(q));
    }
    match &req.source {
        Source::Cli(pid) => {
            let _ = write!(out, "@from=cli:{pid} ");
        }
        Source::Other(s) => {
            let _ = write!(out, "@from={} ", encode_value(s));
        }
        Source::Group(_) | Source::Queue | Source::Watch(_) => {}
    }
    out.push_str(&render(command));
    Some(out)
}
