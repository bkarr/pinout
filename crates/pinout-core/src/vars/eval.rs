//! Evaluation: the `resolve` algorithm of spec §4.4, template rendering
//! with taint, and the typed field helpers (numbers, durations, sizes).

use std::collections::BTreeSet;
use std::time::Duration;

use indexmap::IndexMap;

use super::Level;
use super::builtins::{Builtin, ROOT};
use super::draws::Draws;
use super::expr::ArithError;
use super::scope::{PinKey, ScopeId, ScopeKind, Scopes};
use super::secret::REDACTED;
use super::template::{Ref, RefPath, Seg, Step, Template};
use super::value::{Rendered, Tagged, UNKNOWN_TEXT, Value, ValueError};
use crate::diag::Origin;
use crate::host::Host;
use crate::model::{
    App, DefSite, DurField, IntField, LimitField, ListSrc, LitValue, Num, PairsSrc, ShellType,
    SizeField, Text, VarDef, VarKind,
};
use crate::objects::{control_queue_name, group_control_queue_name};
use crate::units::{parse_duration, parse_size};

/// How an evaluation treats the outside world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Run shell variables; a pid must be bound where one is used.
    Real,
    /// Validation (CFG-10): shell-dependent values are unknown unless
    /// `run_shell`, and an unbound pid is unknown.
    DryRun {
        /// Run shell variables (`check --run-shell`, CLI-2a).
        run_shell: bool,
    },
}

/// Why an evaluation failed. Messages never contain secret values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvalError {
    /// CFG-10.
    #[error("undefined variable `{0}`")]
    Undefined(String),
    /// NS-6, NS-6a.
    #[error("{0}")]
    Builtin(String),
    /// The value's level is more specific than the scope asking.
    #[error("`{name}` is evaluated per {level} and is not available here")]
    Level {
        /// The variable.
        name: String,
        /// Its level.
        level: &'static str,
    },
    /// NS-7.
    #[error("dependency cycle: {}", .0.join(" -> "))]
    Cycle(Vec<String>),
    /// A variable that this one needs failed; that failure is reported
    /// separately (see [`Evaluator::take_def_errors`]).
    #[error("variable `{0}` could not be evaluated")]
    Poisoned(String),
    /// NS-4b.
    #[error("`{path}`: no key `{key}`")]
    MissingKey {
        /// The reference.
        path: String,
        /// The missing key.
        key: String,
    },
    /// NS-4d.
    #[error("`{path}`: index {index} is out of range (length {len})")]
    Index {
        /// The reference.
        path: String,
        /// The index asked for.
        index: usize,
        /// The list's length.
        len: usize,
    },
    /// A `.key` or `[i]` on a value that has none.
    #[error("`{path}`: a {ty} has no {what}")]
    NotIndexable {
        /// The reference.
        path: String,
        /// The value's type.
        ty: &'static str,
        /// "keys" or "elements".
        what: &'static str,
    },
    /// NS-4c, NS-2b.
    #[error("{0}")]
    Value(#[from] ValueError),
    /// NS-2b.
    #[error("{0}")]
    Arith(#[from] ArithError),
    /// NS-2a.
    #[error("shell command `{command}` failed: {reason}")]
    Shell {
        /// The command (redacted if secret).
        command: String,
        /// Why.
        reason: String,
    },
    /// P-11b.
    #[error("environment variable `{0}` is not set, and no default is given")]
    Env(String),
    /// P-11c.
    #[error("cannot read file `{path}`: {reason}")]
    File {
        /// The path (redacted if secret).
        path: String,
        /// Why.
        reason: String,
    },
    /// A typed field inside a definition (a counter's start, say).
    #[error("{}", .0.message)]
    Field(Box<FieldError>),
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

impl EvalError {
    /// The diagnostic code for this error.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Undefined(_) => "vars::undefined",
            Self::Builtin(_) => "vars::builtin",
            Self::Level { .. } => "vars::level",
            Self::Cycle(_) => "vars::cycle",
            Self::Shell { .. } => "vars::shell",
            Self::Env(_) => "vars::env",
            Self::Field(f) => f.code,
            _ => "vars::eval",
        }
    }
}

/// A failure tied to the place in the config that caused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    /// Where.
    pub at: Origin,
    /// Diagnostic code.
    pub code: &'static str,
    /// What is wrong.
    pub message: String,
    /// True if this only repeats a failure reported elsewhere.
    pub echo: bool,
}

impl FieldError {
    /// Wraps an evaluation error found at `at`.
    #[must_use]
    pub fn eval(at: &Origin, e: &EvalError) -> Self {
        match e {
            EvalError::Field(inner) => (**inner).clone(),
            _ => Self {
                at: at.clone(),
                code: e.code(),
                message: e.to_string(),
                echo: matches!(e, EvalError::Poisoned(_)),
            },
        }
    }

    fn new(at: &Origin, code: &'static str, message: String) -> Self {
        Self {
            at: at.clone(),
            code,
            message,
            echo: false,
        }
    }
}

/// A resolved resource limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// No limit.
    Unlimited,
    /// This many bytes (or files).
    Value(u64),
}

/// One piece of a rendered template, with its taint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    /// The text.
    pub text: String,
    /// True if it came from a secret value.
    pub secret: bool,
}

/// Evaluates variables and renders templates against a scope tree.
pub struct Evaluator<'a> {
    app: &'a App,
    scopes: &'a mut Scopes,
    draws: &'a Draws,
    host: &'a dyn Host,
    mode: Mode,
    stack: Vec<PinKey>,
    secrets: BTreeSet<String>,
    def_errors: Vec<FieldError>,
    extras: Vec<(String, Tagged)>,
}

impl std::fmt::Debug for Evaluator<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Evaluator")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

struct Taint {
    secret: bool,
    unknown: bool,
}

impl<'a> Evaluator<'a> {
    /// An evaluator over `scopes`, drawing counters and cycles from `draws`.
    pub fn new(
        app: &'a App,
        scopes: &'a mut Scopes,
        draws: &'a Draws,
        host: &'a dyn Host,
        mode: Mode,
    ) -> Self {
        Self {
            app,
            scopes,
            draws,
            host,
            mode,
            stack: Vec::new(),
            secrets: BTreeSet::new(),
            def_errors: Vec::new(),
            extras: Vec::new(),
        }
    }

    /// The application.
    #[must_use]
    pub const fn app(&self) -> &'a App {
        self.app
    }

    /// The host.
    #[must_use]
    pub const fn host(&self) -> &'a dyn Host {
        self.host
    }

    /// The scope tree.
    #[must_use]
    pub fn scopes(&self) -> &Scopes {
        self.scopes
    }

    /// The scope tree, for adding and removing slots.
    pub fn scopes_mut(&mut self) -> &mut Scopes {
        self.scopes
    }

    /// The mode.
    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// Binds an extra root name for the next renderings, e.g. `event` for
    /// event hooks (spec §12.7). It hides a variable of the same name.
    pub fn set_extra(&mut self, root: &str, value: Tagged) {
        self.extras.retain(|(r, _)| r != root);
        self.extras.push((root.to_owned(), value));
    }

    /// Removes every extra binding.
    pub fn clear_extras(&mut self) {
        self.extras.clear();
    }

    /// The secret values seen so far, for the log scrubber (spec §4.9).
    pub fn take_secrets(&mut self) -> BTreeSet<String> {
        std::mem::take(&mut self.secrets)
    }

    /// Failures of variable definitions, each tied to its definition. A
    /// reference to a failed variable yields [`EvalError::Poisoned`].
    pub fn take_def_errors(&mut self) -> Vec<FieldError> {
        std::mem::take(&mut self.def_errors)
    }

    fn note_secret(&mut self, v: &Tagged) {
        if v.secret && !v.unknown {
            if let Ok(text) = v.value.render() {
                if !text.is_empty() {
                    self.secrets.insert(text);
                }
            }
        }
    }

    // ----- resolve (spec §4.4) -----

    /// Resolves a variable name as seen from scope `at`.
    pub fn resolve_name(&mut self, name: &str, at: ScopeId) -> Result<Tagged, EvalError> {
        let chain = self.scopes.chain(at);
        let app = self.app;
        // D: the innermost scope that defines the name.
        let mut found: Option<(usize, DefSite, &'a VarDef)> = None;
        for (pos, (sid, kind)) in chain.iter().enumerate() {
            let Some(site) = kind.site() else {
                if let Some(v) = self.scopes.node(*sid).and_then(|n| n.overrides.get(name)) {
                    return Ok(v.clone());
                }
                continue;
            };
            if let Some(def) = app.defs(site).and_then(|d| d.get(name)) {
                found = Some((pos, site, def));
                break;
            }
        }
        let (dpos, site, def) = found.ok_or_else(|| EvalError::Undefined(name.to_owned()))?;
        // L: the level of the definition. T: the scope of that level on the
        // path from `at` to D (the nearest more specific one if the path
        // has none of exactly that level, as for tool groups and stages).
        let level = app.level(site, name).unwrap_or_else(|| level_of_site(site));
        let want = level.scope_level();
        let target = chain
            .get(..=dpos)
            .unwrap_or_default()
            .iter()
            .filter(|(_, k)| k.level() >= want)
            .min_by_key(|(_, k)| k.level())
            .copied();
        let Some((tid, _)) = target else {
            return Err(EvalError::Level {
                name: name.to_owned(),
                level: level.as_str(),
            });
        };
        let key: PinKey = (site, name.to_owned());
        let spawn = level == Level::InstanceSpawn;
        if let Some(n) = self.scopes.node(tid) {
            let table = if spawn { &n.spawn_pins } else { &n.pins };
            if let Some(v) = table.get(&key) {
                return Ok(v.clone());
            }
            if n.failed.contains(&key) {
                return Err(EvalError::Poisoned(name.to_owned()));
            }
        }
        if self.stack.contains(&key) {
            let mut names: Vec<String> = self.stack.iter().map(|k| k.1.clone()).collect();
            names.push(name.to_owned());
            return Err(EvalError::Cycle(names));
        }
        self.stack.push(key.clone());
        let result = self.evaluate(def, &key, tid);
        self.stack.pop();
        match result {
            Ok(mut v) => {
                v.secret |= def.secret;
                self.note_secret(&v);
                if let Some(n) = self.scopes.node_mut(tid) {
                    let table = if spawn {
                        &mut n.spawn_pins
                    } else {
                        &mut n.pins
                    };
                    table.insert(key, v.clone());
                }
                Ok(v)
            }
            Err(e) => {
                if !matches!(e, EvalError::Poisoned(_)) {
                    self.def_errors.push(FieldError::eval(&def.at, &e));
                }
                if let Some(n) = self.scopes.node_mut(tid) {
                    n.failed.push(key);
                }
                Err(EvalError::Poisoned(name.to_owned()))
            }
        }
    }

    fn evaluate(
        &mut self,
        def: &'a VarDef,
        key: &PinKey,
        at: ScopeId,
    ) -> Result<Tagged, EvalError> {
        match &def.kind {
            VarKind::Value(v) => Ok(Tagged::plain(v.clone())),
            VarKind::Literal(lit) => self.eval_lit(lit, at),
            VarKind::Shell {
                command,
                ty,
                timeout,
            } => self.eval_shell(command, *ty, *timeout, at),
            VarKind::Counter { start, step } => {
                let s = self
                    .int(start, at)
                    .map_err(|e| EvalError::Field(Box::new(e)))?;
                let st = self
                    .int(step, at)
                    .map_err(|e| EvalError::Field(Box::new(e)))?;
                match (s, st) {
                    (Some(s), Some(st)) => self
                        .draws
                        .counter(key, s, st)
                        .map(|v| Tagged::plain(Value::Int(v)))
                        .map_err(|e| EvalError::Other(e.to_string())),
                    _ => Ok(Tagged::unknown(false)),
                }
            }
            VarKind::Cycle(src) => {
                let list = match src {
                    ListSrc::Items(items) => self.eval_lit(&LitValue::List(items.clone()), at)?,
                    ListSrc::Ref(t) => self.resolve_whole(t, at)?,
                };
                if list.unknown {
                    return Ok(Tagged::unknown(list.secret));
                }
                let Value::List(items) = &list.value else {
                    return Err(EvalError::Other(format!(
                        "cycle needs a list, found a {}",
                        list.value.type_name()
                    )));
                };
                if items.is_empty() {
                    return Err(EvalError::Other("cycle over an empty list".to_owned()));
                }
                let i = self.draws.cycle(key, items.len());
                let value = items.get(i).cloned().unwrap_or(Value::Str(String::new()));
                Ok(Tagged {
                    value,
                    secret: list.secret,
                    unknown: false,
                })
            }
            VarKind::Map {
                key: k,
                pairs,
                default,
            } => {
                let rk = self.render(k, at)?;
                let table = match pairs {
                    PairsSrc::Table(t) => self.eval_lit(&LitValue::Table(t.clone()), at)?,
                    PairsSrc::Ref(t) => self.resolve_whole(t, at)?,
                };
                if rk.unknown || table.unknown {
                    return Ok(Tagged::unknown(rk.secret || table.secret));
                }
                let Value::Table(entries) = &table.value else {
                    return Err(EvalError::Other(format!(
                        "map needs a table of pairs, found a {}",
                        table.value.type_name()
                    )));
                };
                let secret = rk.secret || table.secret;
                if let Some(v) = entries.get(&rk.text) {
                    return Ok(Tagged {
                        value: v.clone(),
                        secret,
                        unknown: false,
                    });
                }
                match default {
                    Some(d) => {
                        let mut v = self.eval_lit(d, at)?;
                        v.secret |= secret;
                        Ok(v)
                    }
                    None => Err(EvalError::Other(format!(
                        "map has no entry for key `{}` and no default",
                        rk.display()
                    ))),
                }
            }
            VarKind::Expr(e) => {
                let mut taint = Taint {
                    secret: false,
                    unknown: false,
                };
                let r = e.eval(&mut |p: &RefPath| -> Result<i64, EvalError> {
                    let v = self.resolve_path(p, None, at)?;
                    taint.secret |= v.secret;
                    if v.unknown {
                        taint.unknown = true;
                        return Ok(1);
                    }
                    v.value
                        .as_int()
                        .map_err(|e| redact_value_error(e, v.secret, p))
                });
                if taint.unknown {
                    // Errors may be artefacts of the placeholder value.
                    return match r {
                        Err(e @ (EvalError::Undefined(_) | EvalError::Poisoned(_))) => Err(e),
                        _ => Ok(Tagged::unknown(taint.secret)),
                    };
                }
                Ok(Tagged {
                    value: Value::Int(r?),
                    secret: taint.secret,
                    unknown: false,
                })
            }
            VarKind::File(path) => {
                let p = self.render(path, at)?;
                if p.unknown {
                    return Ok(Tagged::unknown(true));
                }
                match self.host.read_file(&p.text) {
                    Ok(text) => Ok(Tagged {
                        value: Value::Str(text.trim().to_owned()),
                        secret: true,
                        unknown: false,
                    }),
                    Err(reason) => Err(EvalError::File {
                        path: p.display().to_owned(),
                        reason,
                    }),
                }
            }
        }
    }

    fn eval_shell(
        &mut self,
        command: &Template,
        ty: ShellType,
        timeout: Duration,
        at: ScopeId,
    ) -> Result<Tagged, EvalError> {
        let cmd = self.render(command, at)?;
        if cmd.unknown || self.mode == (Mode::DryRun { run_shell: false }) {
            return Ok(Tagged::unknown(cmd.secret));
        }
        let global = self.scopes.global();
        let shell = self.render(&self.app.shell.tpl, global)?;
        let fail = |reason: String| EvalError::Shell {
            command: cmd.display().to_owned(),
            reason,
        };
        let out = self
            .host
            .run_shell(&shell.text, &cmd.text, timeout)
            .map_err(fail)?;
        match out.status {
            Some(0) => {}
            Some(n) => return Err(fail(format!("exit status {n}"))),
            None => return Err(fail("killed by a signal".to_owned())),
        }
        let text = out.stdout.trim_end_matches(['\n', '\r']);
        let value = match ty {
            ShellType::String => Value::Str(text.to_owned()),
            ShellType::Integer => Value::Int(
                text.trim()
                    .parse::<i64>()
                    .map_err(|_| fail("output is not an integer".to_owned()))?,
            ),
            ShellType::Lines => {
                Value::List(text.lines().map(|l| Value::Str(l.to_owned())).collect())
            }
        };
        Ok(Tagged {
            value,
            secret: cmd.secret,
            unknown: false,
        })
    }

    /// Evaluates a config literal: strings are rendered as templates.
    pub fn eval_lit(&mut self, lit: &LitValue, at: ScopeId) -> Result<Tagged, EvalError> {
        let mut taint = Taint {
            secret: false,
            unknown: false,
        };
        let value = self.eval_lit_inner(lit, at, &mut taint)?;
        Ok(Tagged {
            value,
            secret: taint.secret,
            unknown: taint.unknown,
        })
    }

    fn eval_lit_inner(
        &mut self,
        lit: &LitValue,
        at: ScopeId,
        taint: &mut Taint,
    ) -> Result<Value, EvalError> {
        Ok(match lit {
            LitValue::Str(t) => {
                let r = self.render(t, at)?;
                taint.secret |= r.secret;
                taint.unknown |= r.unknown;
                Value::Str(r.text)
            }
            LitValue::Int(i) => Value::Int(*i),
            LitValue::Float(f) => Value::Float(*f),
            LitValue::Bool(b) => Value::Bool(*b),
            LitValue::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for i in items {
                    out.push(self.eval_lit_inner(i, at, taint)?);
                }
                Value::List(out)
            }
            LitValue::Table(t) => {
                let mut out = IndexMap::with_capacity(t.len());
                for (k, v) in t {
                    out.insert(k.clone(), self.eval_lit_inner(v, at, taint)?);
                }
                Value::Table(out)
            }
        })
    }

    /// The value a template stands for when it is exactly one reference
    /// (`"${list}"`); otherwise its rendering, as a string.
    fn resolve_whole(&mut self, t: &Template, at: ScopeId) -> Result<Tagged, EvalError> {
        if let Some(r) = t.as_single_ref() {
            return self.resolve(r, at);
        }
        let r = self.render(t, at)?;
        Ok(Tagged {
            value: Value::Str(r.text),
            secret: r.secret,
            unknown: r.unknown,
        })
    }

    /// Resolves one reference as seen from scope `at`.
    pub fn resolve(&mut self, r: &Ref, at: ScopeId) -> Result<Tagged, EvalError> {
        self.resolve_path(&r.path, r.default.as_deref(), at)
    }

    /// Resolves a reference path as seen from scope `at`.
    pub fn resolve_path(
        &mut self,
        path: &RefPath,
        default: Option<&str>,
        at: ScopeId,
    ) -> Result<Tagged, EvalError> {
        let base = if let Some((_, v)) = self.extras.iter().find(|(r, _)| *r == path.root) {
            v.clone()
        } else if path.root == ROOT {
            return self.builtin(path, default, at);
        } else {
            self.resolve_name(&path.root, at)?
        };
        if base.unknown {
            return Ok(base);
        }
        let mut cur = &base.value;
        let last = path.steps.len().saturating_sub(1);
        for (i, step) in path.steps.iter().enumerate() {
            match (step, cur) {
                (Step::Key(k), Value::Table(t)) if i == last && k == "length" => {
                    return Ok(Tagged {
                        value: int_len(t.len()),
                        ..base
                    });
                }
                (Step::Key(k), Value::List(l)) if i == last && k == "length" => {
                    return Ok(Tagged {
                        value: int_len(l.len()),
                        ..base
                    });
                }
                (Step::Key(k), Value::Table(t)) => {
                    cur = t.get(k).ok_or_else(|| EvalError::MissingKey {
                        path: path.to_string(),
                        key: k.clone(),
                    })?;
                }
                (Step::Index(n), Value::List(l)) => {
                    cur = l.get(*n).ok_or_else(|| EvalError::Index {
                        path: path.to_string(),
                        index: *n,
                        len: l.len(),
                    })?;
                }
                (Step::Key(_), other) => {
                    return Err(EvalError::NotIndexable {
                        path: path.to_string(),
                        ty: other.type_name(),
                        what: "keys",
                    });
                }
                (Step::Index(_), other) => {
                    return Err(EvalError::NotIndexable {
                        path: path.to_string(),
                        ty: other.type_name(),
                        what: "elements",
                    });
                }
            }
        }
        Ok(Tagged {
            value: cur.clone(),
            secret: base.secret,
            unknown: false,
        })
    }

    fn builtin(
        &mut self,
        path: &RefPath,
        default: Option<&str>,
        at: ScopeId,
    ) -> Result<Tagged, EvalError> {
        let b = Builtin::classify(path).map_err(EvalError::Builtin)?;
        let chain = self.scopes.chain(at);
        let unavailable =
            |what: &str| EvalError::Builtin(format!("`{path}` is only available {what}"));
        let plain = |v: Value| Ok(Tagged::plain(v));
        match b {
            Builtin::AppId => self.app_id().map(|r| Tagged {
                value: Value::Str(r.text),
                secret: r.secret,
                unknown: r.unknown,
            }),
            Builtin::Pid => plain(Value::Int(i64::from(self.host.pid()))),
            Builtin::Host => {
                let h = self.host.hostname();
                plain(Value::Str(
                    h.split('.').next().unwrap_or_default().to_owned(),
                ))
            }
            Builtin::ControlQ => {
                let id = self.app_id()?;
                if id.unknown {
                    return Ok(Tagged::unknown(id.secret));
                }
                let own = chain.iter().find_map(|(_, k)| match k {
                    ScopeKind::Group(g) | ScopeKind::Instance { group: g, .. } => {
                        self.app.group(*g).filter(|g| g.control.is_some())
                    }
                    _ => None,
                });
                let pid = self.host.pid();
                let name = own.map_or_else(
                    || control_queue_name(&id.text, pid),
                    |g| group_control_queue_name(&id.text, pid, &g.name),
                );
                plain(Value::Str(name))
            }
            Builtin::Env(name) => {
                let value = match (self.host.env(&name), default) {
                    (Some(v), _) => v,
                    (None, Some(d)) => d.to_owned(),
                    (None, None) => return Err(EvalError::Env(name)),
                };
                let v = Tagged {
                    value: Value::Str(value),
                    secret: true,
                    unknown: false,
                };
                self.note_secret(&v);
                Ok(v)
            }
            Builtin::Stage => chain
                .iter()
                .find_map(|(_, k)| match k {
                    ScopeKind::Stage(s) => self.app.stage(*s),
                    _ => None,
                })
                .map(|s| Tagged::plain(Value::Str(s.name.clone())))
                .ok_or_else(|| unavailable("in a stage and the groups in it")),
            Builtin::Group => chain
                .iter()
                .find_map(|(_, k)| match k {
                    ScopeKind::Group(g) | ScopeKind::Instance { group: g, .. } => {
                        self.app.group(*g)
                    }
                    _ => None,
                })
                .map(|g| Tagged::plain(Value::Str(g.name.clone())))
                .ok_or_else(|| unavailable("in a group")),
            Builtin::Instance => chain
                .iter()
                .find_map(|(_, k)| match k {
                    ScopeKind::Instance { index, .. } => Some(*index),
                    _ => None,
                })
                .map(|i| Tagged::plain(Value::Int(i64::from(i))))
                .ok_or_else(|| unavailable("per instance")),
            Builtin::InstancePid => {
                let inst = chain
                    .iter()
                    .find(|(_, k)| matches!(k, ScopeKind::Instance { .. }))
                    .ok_or_else(|| unavailable("per instance, after spawn"))?;
                match (self.scopes.node(inst.0).and_then(|n| n.pid), self.mode) {
                    (Some(pid), _) => plain(Value::Int(i64::from(pid))),
                    (None, Mode::DryRun { .. }) => Ok(Tagged::unknown(false)),
                    (None, Mode::Real) => Err(unavailable("after the process has been spawned")),
                }
            }
        }
    }

    /// The rendered application id (`pinout.app_id`).
    pub fn app_id(&mut self) -> Result<Rendered, EvalError> {
        let key: PinKey = (DefSite::Global, "pinout.app_id".to_owned());
        let global = self.scopes.global();
        if let Some(v) = self.scopes.node(global).and_then(|n| n.pins.get(&key)) {
            return Ok(Rendered {
                text: v.value.render().unwrap_or_default(),
                secret: v.secret,
                unknown: v.unknown,
            });
        }
        if self.stack.contains(&key) {
            let mut names: Vec<String> = self.stack.iter().map(|k| k.1.clone()).collect();
            names.push(key.1);
            return Err(EvalError::Cycle(names));
        }
        self.stack.push(key.clone());
        let r = self.render(&self.app.id.tpl, global);
        self.stack.pop();
        let r = r?;
        if let Some(n) = self.scopes.node_mut(global) {
            n.pins.insert(
                key,
                Tagged {
                    value: Value::Str(r.text.clone()),
                    secret: r.secret,
                    unknown: r.unknown,
                },
            );
        }
        Ok(r)
    }

    // ----- rendering -----

    /// Renders a template into pieces that keep their taint, so a caller
    /// can tell which words of a command line hold a secret.
    pub fn render_pieces(
        &mut self,
        t: &Template,
        at: ScopeId,
    ) -> Result<(Vec<Piece>, bool), EvalError> {
        let mut pieces = Vec::with_capacity(t.segs().len());
        let mut unknown = false;
        for seg in t.segs() {
            match seg {
                Seg::Lit(s) => pieces.push(Piece {
                    text: s.clone(),
                    secret: false,
                }),
                Seg::Ref(r) => {
                    let v = self.resolve(r, at)?;
                    if v.unknown {
                        unknown = true;
                        pieces.push(Piece {
                            text: UNKNOWN_TEXT.to_owned(),
                            secret: v.secret,
                        });
                    } else {
                        let text = v.value.render()?;
                        pieces.push(Piece {
                            text,
                            secret: v.secret,
                        });
                    }
                }
            }
        }
        Ok((pieces, unknown))
    }

    /// Renders a template as seen from scope `at`. The result is secret if
    /// any referenced value is (P-11d).
    pub fn render(&mut self, t: &Template, at: ScopeId) -> Result<Rendered, EvalError> {
        let (pieces, unknown) = self.render_pieces(t, at)?;
        let mut out = Rendered {
            text: String::new(),
            secret: false,
            unknown,
        };
        for p in pieces {
            out.text.push_str(&p.text);
            out.secret |= p.secret;
        }
        Ok(out)
    }

    // ----- typed fields -----

    /// Renders a string field.
    pub fn text(&mut self, f: &Text, at: ScopeId) -> Result<Rendered, FieldError> {
        self.render(&f.tpl, at)
            .map_err(|e| FieldError::eval(&f.at, &e))
    }

    /// Resolves an integer field and checks its range (CFG-3a). `None`
    /// means unknown (dry run only).
    pub fn int(&mut self, f: &IntField, at: ScopeId) -> Result<Option<i64>, FieldError> {
        let n = match &f.spec {
            Num::Lit(n) => *n,
            Num::Tpl(t) => {
                let v = self
                    .resolve_whole(t, at)
                    .map_err(|e| FieldError::eval(&f.at, &e))?;
                if v.unknown {
                    return Ok(None);
                }
                v.value.as_int().map_err(|e| {
                    let shown = if v.secret {
                        REDACTED.to_owned()
                    } else {
                        e.to_string()
                    };
                    FieldError::new(
                        &f.at,
                        "value::not_number",
                        format!("expected an integer: {shown}"),
                    )
                })?
            }
        };
        if n < f.min || n > f.max {
            return Err(FieldError::new(
                &f.at,
                "value::range",
                format!("{n} is out of range ({} to {})", f.min, f.max),
            ));
        }
        Ok(Some(n))
    }

    /// Resolves a duration field (CFG-3b).
    pub fn dur(&mut self, f: &DurField, at: ScopeId) -> Result<Option<Duration>, FieldError> {
        match &f.spec {
            Num::Lit(d) => Ok(Some(*d)),
            Num::Tpl(t) => {
                let r = self
                    .render(t, at)
                    .map_err(|e| FieldError::eval(&f.at, &e))?;
                if r.unknown {
                    return Ok(None);
                }
                parse_duration(&r.text).map(Some).map_err(|e| {
                    let m = if r.secret {
                        "not a duration".to_owned()
                    } else {
                        e.0
                    };
                    FieldError::new(&f.at, "units::duration", m)
                })
            }
        }
    }

    /// Resolves a size field.
    pub fn size(&mut self, f: &SizeField, at: ScopeId) -> Result<Option<u64>, FieldError> {
        match &f.spec {
            Num::Lit(n) => Ok(Some(*n)),
            Num::Tpl(t) => {
                let r = self
                    .render(t, at)
                    .map_err(|e| FieldError::eval(&f.at, &e))?;
                if r.unknown {
                    return Ok(None);
                }
                parse_size(&r.text).map(Some).map_err(|e| {
                    let m = if r.secret {
                        "not a size".to_owned()
                    } else {
                        e.0
                    };
                    FieldError::new(&f.at, "units::size", m)
                })
            }
        }
    }

    /// Resolves a resource limit.
    pub fn limit(&mut self, f: &LimitField, at: ScopeId) -> Result<Option<Limit>, FieldError> {
        match f {
            LimitField::Unlimited => Ok(Some(Limit::Unlimited)),
            LimitField::Value(s) => {
                if let Num::Tpl(t) = &s.spec {
                    let r = self
                        .render(t, at)
                        .map_err(|e| FieldError::eval(&s.at, &e))?;
                    if !r.unknown && r.text.trim() == "unlimited" {
                        return Ok(Some(Limit::Unlimited));
                    }
                }
                Ok(self.size(s, at)?.map(Limit::Value))
            }
        }
    }
}

fn int_len(n: usize) -> Value {
    Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

fn redact_value_error(e: ValueError, secret: bool, p: &RefPath) -> EvalError {
    if secret {
        EvalError::Other(format!("`{p}` is not an integer"))
    } else {
        EvalError::Other(format!("`{p}`: {e}"))
    }
}

/// The level of values defined at a site when nothing makes them more
/// specific.
#[must_use]
pub const fn level_of_site(site: DefSite) -> Level {
    match site {
        DefSite::Global => Level::Global,
        DefSite::Stage(_) => Level::Stage,
        DefSite::Group(_) => Level::Group,
    }
}
