//! Variable definitions, the global scope (spec §4.2) and the static
//! analysis of spec §4.3: dependencies, levels, cycles, `per`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;

use crate::diag::{Origin, Sources, Span};
use crate::host::Host;
use crate::model::{
    App, DefSite, IntField, ListSrc, LitValue, Num, PairsSrc, ShellType, Text, VarDef, VarKind,
    VarSource,
};
use crate::raw::{Cx, NodeKind, TableR, Val, parse_toml};
use crate::vars::Level;
use crate::vars::builtins::{Builtin, ROOT};
use crate::vars::eval::level_of_site;
use crate::vars::expr::Expr;
use crate::vars::template::{RefPath, Step, Template, is_ident};
use crate::vars::value::Value;

const KIND_KEYS: &[&str] = &[
    "shell", "counter", "cycle", "map", "expr", "file", "literal",
];

/// Reads one variable definition (spec §4.3).
pub(super) fn read_var(v: &Val<'_, '_, '_>) -> Option<VarDef> {
    let cx = v.cx;
    let config = |kind: VarKind, per, secret| VarDef {
        kind,
        per,
        secret,
        source: VarSource::Config,
        at: v.at.clone(),
    };
    let NodeKind::Table(entries) = &v.node.kind else {
        return Some(config(VarKind::Literal(v.lit()?), None, false));
    };
    let kinds: Vec<&str> = entries
        .iter()
        .map(|e| e.key.as_str())
        .filter(|k| KIND_KEYS.contains(k))
        .collect();
    let kind_key = match kinds.as_slice() {
        [] => return Some(config(VarKind::Literal(v.lit()?), None, false)),
        [one] => *one,
        many => {
            cx.report(
                "vars::kind",
                &v.at,
                format!(
                    "a variable has one kind, found {} (write a table literal as {{ literal = {{ … }} }})",
                    many.join(", ")
                ),
            );
            return None;
        }
    };
    let mut t = v.table()?;
    let per = t.get("per").and_then(|p| {
        let s = p.str()?;
        let l = Level::parse_per(s);
        if l.is_none() {
            cx.report(
                "config::value",
                &p.at,
                format!("{s:?} is not one of: instance, group, stage, global"),
            );
        }
        l
    });
    let secret = t.bool_or("secret", false);
    let kv = t.get(kind_key)?;
    let kind = match kind_key {
        "literal" => VarKind::Literal(kv.lit()?),
        "shell" => {
            let command = kv.text()?.tpl;
            let ty = t.choice_or(
                "type",
                ShellType::String,
                &[
                    ("string", ShellType::String),
                    ("integer", ShellType::Integer),
                    ("lines", ShellType::Lines),
                ],
            );
            let timeout = match t.dur("timeout").map(|d| d.spec) {
                Some(Num::Lit(d)) => d,
                Some(Num::Tpl(_)) => {
                    cx.report(
                        "vars::kind",
                        &t.key_origin("timeout"),
                        "a shell variable's timeout must be a literal duration",
                    );
                    Duration::from_secs(30)
                }
                None => Duration::from_secs(30),
            };
            VarKind::Shell {
                command,
                ty,
                timeout,
            }
        }
        "counter" => {
            let mut c = kv.table()?;
            let start = c.int_or("start", 0, i64::MIN, i64::MAX);
            let step = c.int_or("step", 1, i64::MIN, i64::MAX);
            if step.spec == Num::Lit(0) {
                cx.report("value::range", &step.at, "a counter's step cannot be 0");
            }
            c.finish();
            VarKind::Counter { start, step }
        }
        "cycle" => match &kv.node.kind {
            NodeKind::Str(_) => {
                let tpl = kv.text()?.tpl;
                if tpl.as_single_ref().is_none() {
                    cx.report(
                        "vars::kind",
                        &kv.at,
                        "cycle needs a list, or one reference to a list such as \"${hubs}\"",
                    );
                    return None;
                }
                VarKind::Cycle(ListSrc::Ref(tpl))
            }
            NodeKind::Array(_) => match kv.lit()? {
                LitValue::List(items) => {
                    if items.is_empty() {
                        cx.report("vars::kind", &kv.at, "cycle over an empty list");
                        return None;
                    }
                    VarKind::Cycle(ListSrc::Items(items))
                }
                _ => return None,
            },
            _ => {
                cx.report(
                    "config::type",
                    &kv.at,
                    "expected array or string for `cycle`",
                );
                return None;
            }
        },
        "map" => {
            let key = kv.text()?.tpl;
            let pv = t.req("pairs")?;
            let pairs = match &pv.node.kind {
                NodeKind::Str(_) => {
                    let tpl = pv.text()?.tpl;
                    if tpl.as_single_ref().is_none() {
                        cx.report(
                            "vars::kind",
                            &pv.at,
                            "pairs needs a table, or one reference to a table such as \"${ports}\"",
                        );
                        return None;
                    }
                    PairsSrc::Ref(tpl)
                }
                NodeKind::Table(_) => match pv.lit()? {
                    LitValue::Table(tb) => PairsSrc::Table(tb),
                    _ => return None,
                },
                _ => {
                    cx.report(
                        "config::type",
                        &pv.at,
                        "expected table or string for `pairs`",
                    );
                    return None;
                }
            };
            let default = match t.get("default") {
                Some(d) => Some(d.lit()?),
                None => None,
            };
            VarKind::Map {
                key,
                pairs,
                default,
            }
        }
        "expr" => {
            let text = kv.str()?;
            match Expr::parse(text) {
                Ok(e) => VarKind::Expr(e),
                Err(e) => {
                    cx.report(
                        "expr::syntax",
                        &kv.at,
                        format!("{e} (at offset {})", e.offset),
                    );
                    return None;
                }
            }
        }
        _ => VarKind::File(kv.text()?.tpl),
    };
    t.finish();
    Some(config(kind, per, secret))
}

/// Checks a variable name (NS-4b, NS-6).
pub(super) fn check_var_name(cx: &Cx<'_>, name: &str, at: &Origin) -> bool {
    if name == ROOT {
        cx.report(
            "names::reserved",
            at,
            "`pinout` is reserved for built-in variables",
        );
        false
    } else if !is_ident(name) {
        cx.report(
            "names::invalid",
            at,
            format!("variable name {name:?} must match [A-Za-z_][A-Za-z0-9_]*"),
        );
        false
    } else {
        true
    }
}

/// Reads a `vars` table.
pub(super) fn read_vars(table: Option<TableR<'_, '_, '_>>) -> IndexMap<String, VarDef> {
    let mut out = IndexMap::new();
    let Some(mut t) = table else { return out };
    let cx = t.cx();
    for (name, key_at, v) in t.all() {
        if !check_var_name(cx, name, &key_at) {
            continue;
        }
        if let Some(def) = read_var(&v) {
            out.insert(name.to_owned(), def);
        }
    }
    out
}

fn literal_def(value: Value, source: VarSource, at: Origin) -> VarDef {
    VarDef {
        kind: VarKind::Value(value),
        per: None,
        secret: false,
        source,
        at,
    }
}

/// Applies steps of a path to a plain value; used for variable-file paths.
fn walk(base: &Value, path: &RefPath) -> Option<Value> {
    let mut cur = base;
    let last = path.steps.len().saturating_sub(1);
    for (i, s) in path.steps.iter().enumerate() {
        cur = match (s, cur) {
            (Step::Key(k), Value::Table(t)) if i == last && k == "length" => {
                return Some(Value::Int(i64::try_from(t.len()).ok()?));
            }
            (Step::Key(k), Value::List(l)) if i == last && k == "length" => {
                return Some(Value::Int(i64::try_from(l.len()).ok()?));
            }
            (Step::Key(k), Value::Table(t)) => t.get(k)?,
            (Step::Index(n), Value::List(l)) => l.get(*n)?,
            _ => return None,
        };
    }
    Some(cur.clone())
}

struct Layers {
    /// Winning literals of layers 1 and 2, by name.
    literals: IndexMap<String, VarDef>,
}

impl Layers {
    fn put(&mut self, cx: &Cx<'_>, name: &str, def: VarDef) {
        if check_var_name(cx, name, &def.at) {
            self.literals.insert(name.to_owned(), def);
        }
    }
}

/// Loads a variable file (CFG-7a) into name/value pairs with origins.
fn load_file(
    sources: &mut Sources,
    host: &dyn Host,
    path: &str,
    blame: &Origin,
    cx: &Cx<'_>,
) -> Vec<(String, Value, Origin)> {
    let text = match host.read_file(path) {
        Ok(t) => t,
        Err(e) => {
            cx.report(
                "varfile::missing",
                blame,
                format!("cannot read variable file `{path}`: {e}"),
            );
            return Vec::new();
        }
    };
    let file = sources.add(path, &text);
    let mut out = Vec::new();
    if path.ends_with(".json") {
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(serde_json::Value::Object(o)) => {
                for (k, v) in &o {
                    out.push((k.clone(), Value::from_json(v), Origin::bare(file, k)));
                }
            }
            Ok(_) => cx.report(
                "varfile::syntax",
                &Origin::bare(file, ""),
                "a JSON variable file must be an object of name/value pairs",
            ),
            Err(e) => {
                // serde_json reports 1-based line and column.
                let offset = text
                    .split_inclusive('\n')
                    .take(e.line().saturating_sub(1))
                    .map(str::len)
                    .sum::<usize>()
                    .saturating_add(e.column().saturating_sub(1));
                let at = Origin {
                    file,
                    span: Some(Span::new(offset, offset)),
                    path: Arc::from(""),
                };
                cx.report("varfile::syntax", &at, format!("invalid JSON: {e}"));
            }
        }
    } else {
        match parse_toml(&text) {
            Ok(root) => {
                for e in root.entries().unwrap_or_default() {
                    let at = Origin {
                        file,
                        span: Some(e.key_span),
                        path: Arc::from(e.key.as_str()),
                    };
                    out.push((e.key.clone(), e.node.to_value(), at));
                }
            }
            Err(e) => {
                let at = Origin {
                    file,
                    span: e.span,
                    path: Arc::from(""),
                };
                cx.report(
                    "varfile::syntax",
                    &at,
                    format!("invalid TOML: {}", e.message),
                );
            }
        }
    }
    out
}

/// Renders a variable-file path against the literals known so far. It may
/// not refer to `[vars]` (spec §4.2 step 3).
fn render_file_path(
    cx: &Cx<'_>,
    host: &dyn Host,
    path: &Text,
    known: &IndexMap<String, Value>,
    config_vars: &IndexMap<String, VarDef>,
) -> Option<String> {
    let mut out = String::new();
    for seg in path.tpl.segs() {
        match seg {
            crate::vars::template::Seg::Lit(s) => out.push_str(s),
            crate::vars::template::Seg::Ref(r) => {
                let value = if r.path.root == ROOT {
                    match Builtin::classify(&r.path) {
                        Ok(Builtin::Env(name)) => match (host.env(&name), &r.default) {
                            (Some(v), _) => Value::Str(v),
                            (None, Some(d)) => Value::Str(d.clone()),
                            (None, None) => {
                                cx.report(
                                    "vars::env",
                                    &path.at,
                                    format!("environment variable `{name}` is not set, and no default is given"),
                                );
                                return None;
                            }
                        },
                        Ok(Builtin::Host) => Value::Str(
                            host.hostname()
                                .split('.')
                                .next()
                                .unwrap_or_default()
                                .to_owned(),
                        ),
                        Ok(Builtin::Pid) => Value::Int(i64::from(host.pid())),
                        Ok(_) => {
                            cx.report(
                                "vars::builtin",
                                &path.at,
                                format!("`{}` cannot be used in a variable file path", r.path),
                            );
                            return None;
                        }
                        Err(m) => {
                            cx.report("vars::builtin", &path.at, m);
                            return None;
                        }
                    }
                } else if let Some(v) = known.get(&r.path.root) {
                    match walk(v, &r.path) {
                        Some(v) => v,
                        None => {
                            cx.report(
                                "vars::eval",
                                &path.at,
                                format!("`{}` cannot be resolved", r.path),
                            );
                            return None;
                        }
                    }
                } else if config_vars.contains_key(&r.path.root) {
                    cx.report(
                        "varfile::path",
                        &path.at,
                        format!(
                            "`{}` is defined in [vars]; a variable file path may only use command-line values and earlier variable files",
                            r.path.root
                        ),
                    );
                    return None;
                } else {
                    cx.report(
                        "vars::undefined",
                        &path.at,
                        format!("undefined variable `{}`", r.path.root),
                    );
                    return None;
                };
                match value.render() {
                    Ok(s) => out.push_str(&s),
                    Err(e) => {
                        cx.report("vars::eval", &path.at, e.to_string());
                        return None;
                    }
                }
            }
        }
    }
    Some(out)
}

/// Builds the global scope (spec §4.2): `[vars]`, then the config's
/// variable files, then command-line files and pairs. A value from a file
/// or the command line is a literal that replaces the definition entirely
/// (NS-7a).
pub(super) fn build_globals(
    cx: &Cx<'_>,
    sources: &mut Sources,
    host: &dyn Host,
    config_vars: IndexMap<String, VarDef>,
    variable_files: &[Text],
    cli_vars: &[String],
) -> IndexMap<String, VarDef> {
    // Step 1: the command line.
    let cli_text = cli_vars.join(" ");
    let cli_file = sources.add("<command line>", &cli_text);
    let cli_cx = Cx {
        file: cli_file,
        diags: cx.diags,
    };
    let mut cli = Layers {
        literals: IndexMap::new(),
    };
    let mut offset = 0usize;
    for arg in cli_vars {
        let span = Some(Span::new(offset, offset.saturating_add(arg.len())));
        offset = offset.saturating_add(arg.len()).saturating_add(1);
        let at = |path: &str| Origin {
            file: cli_file,
            span,
            path: Arc::from(path),
        };
        let pair = arg.split_once('=').filter(|(name, _)| is_ident(name));
        if let Some((name, value)) = pair {
            cli.put(
                &cli_cx,
                name,
                literal_def(Value::Str(value.to_owned()), VarSource::CliPair, at(name)),
            );
        } else if host.is_file(arg) {
            for (name, value, vat) in load_file(sources, host, arg, &at(""), cx) {
                cli.put(cx, &name, literal_def(value, VarSource::CliFile, vat));
            }
        } else {
            cli_cx.report(
                "cli::bad_var",
                &at(""),
                format!("`{arg}` is neither name=value nor an existing variable file"),
            );
        }
    }

    // Step 3: the config's variable files, each path rendered against the
    // command line and the files before it.
    let mut files = Layers {
        literals: IndexMap::new(),
    };
    for path in variable_files {
        let mut known: IndexMap<String, Value> = IndexMap::new();
        for (name, def) in files.literals.iter().chain(cli.literals.iter()) {
            if let VarKind::Value(v) = &def.kind {
                known.insert(name.clone(), v.clone());
            }
        }
        let Some(rendered) = render_file_path(cx, host, path, &known, &config_vars) else {
            continue;
        };
        for (name, value, vat) in load_file(sources, host, &rendered, &path.at, cx) {
            files.put(cx, &name, literal_def(value, VarSource::VariableFile, vat));
        }
    }

    // Steps 4 and 5: the highest layer wins.
    let mut globals = config_vars;
    for (name, def) in files.literals.into_iter().chain(cli.literals) {
        globals.insert(name, def);
    }
    globals
}

// ----- static analysis -----

/// One reference found in a definition or a field.
pub(super) struct FoundRef<'a> {
    pub(super) path: &'a RefPath,
    pub(super) has_default: bool,
}

pub(super) fn tpl_refs<'a>(t: &'a Template, out: &mut Vec<FoundRef<'a>>) {
    out.extend(t.refs().map(|r| FoundRef {
        path: &r.path,
        has_default: r.default.is_some(),
    }));
}

pub(super) fn lit_refs<'a>(l: &'a LitValue, out: &mut Vec<FoundRef<'a>>) {
    match l {
        LitValue::Str(t) => tpl_refs(t, out),
        LitValue::List(items) => items.iter().for_each(|i| lit_refs(i, out)),
        LitValue::Table(t) => t.values().for_each(|i| lit_refs(i, out)),
        LitValue::Int(_) | LitValue::Float(_) | LitValue::Bool(_) => {}
    }
}

fn int_refs<'a>(f: &'a IntField, out: &mut Vec<FoundRef<'a>>) {
    if let Num::Tpl(t) = &f.spec {
        tpl_refs(t, out);
    }
}

/// Every reference in a definition (`deps(v)` of spec §4.3).
pub(super) fn def_refs(def: &VarDef) -> Vec<FoundRef<'_>> {
    let mut out = Vec::new();
    match &def.kind {
        VarKind::Value(_) => {}
        VarKind::Literal(l) => lit_refs(l, &mut out),
        VarKind::Shell { command, .. } => tpl_refs(command, &mut out),
        VarKind::Counter { start, step } => {
            int_refs(start, &mut out);
            int_refs(step, &mut out);
        }
        VarKind::Cycle(ListSrc::Items(items)) => items.iter().for_each(|i| lit_refs(i, &mut out)),
        VarKind::Cycle(ListSrc::Ref(t)) | VarKind::File(t) => tpl_refs(t, &mut out),
        VarKind::Map {
            key,
            pairs,
            default,
        } => {
            tpl_refs(key, &mut out);
            match pairs {
                PairsSrc::Table(t) => t.values().for_each(|i| lit_refs(i, &mut out)),
                PairsSrc::Ref(t) => tpl_refs(t, &mut out),
            }
            if let Some(d) = default {
                lit_refs(d, &mut out);
            }
        }
        VarKind::Expr(e) => {
            let mut paths = Vec::new();
            e.refs(&mut paths);
            out.extend(paths.into_iter().map(|p| FoundRef {
                path: p,
                has_default: false,
            }));
        }
    }
    out
}

/// The sites visible from a site, innermost first (lexical lookup).
pub(super) fn visible_sites(app: &App, site: DefSite) -> Vec<DefSite> {
    match site {
        DefSite::Global => vec![DefSite::Global],
        DefSite::Stage(_) => vec![site, DefSite::Global],
        DefSite::Group(g) => {
            let mut v = vec![site];
            if let Some(s) = app.group(g).and_then(|g| g.stage) {
                v.push(DefSite::Stage(s));
            }
            v.push(DefSite::Global);
            v
        }
    }
}

/// The site that defines `name` as seen from `from`.
pub(super) fn lookup(app: &App, from: DefSite, name: &str) -> Option<DefSite> {
    visible_sites(app, from)
        .into_iter()
        .find(|s| app.defs(*s).is_some_and(|d| d.contains_key(name)))
}

type Key = (DefSite, String);

/// The pseudo-variable behind `pinout.app_id` and `pinout.control_q`: it
/// depends on whatever `[app].id` refers to.
const APP_ID: &str = "pinout.app_id";

struct Analyzer<'a> {
    app: &'a App,
    cx: &'a Cx<'a>,
    done: HashMap<Key, Level>,
    stack: Vec<Key>,
    group_control: bool,
}

impl Analyzer<'_> {
    fn level(&mut self, key: &Key) -> Level {
        if let Some(l) = self.done.get(key) {
            return *l;
        }
        let (site, name) = key;
        let is_app_id = name == APP_ID;
        let def = if is_app_id {
            None
        } else {
            self.app.defs(*site).and_then(|d| d.get(name))
        };
        let at = def.map_or(&self.app.id.at, |d| &d.at);
        if let Some(pos) = self.stack.iter().position(|k| k == key) {
            let mut names: Vec<&str> = self
                .stack
                .get(pos..)
                .unwrap_or_default()
                .iter()
                .map(|k| k.1.as_str())
                .collect();
            names.push(name);
            self.cx.report(
                "vars::cycle",
                at,
                format!("dependency cycle: {}", names.join(" -> ")),
            );
            return level_of_site(*site);
        }
        self.stack.push(key.clone());
        let mut id_refs = Vec::new();
        let refs = match def {
            Some(d) => def_refs(d),
            None => {
                tpl_refs(&self.app.id.tpl, &mut id_refs);
                id_refs
            }
        };
        let mut deps = Level::Global;
        for r in &refs {
            if r.has_default && !r.path.is_env() {
                self.cx.report(
                    "template::default",
                    at,
                    format!(
                        "`${{{}|…}}`: a default is only allowed for pinout.env",
                        r.path
                    ),
                );
            }
            let l = if r.path.root == ROOT {
                match Builtin::classify(r.path) {
                    Ok(Builtin::AppId) => self.level(&(DefSite::Global, APP_ID.to_owned())),
                    Ok(Builtin::ControlQ) => {
                        let l = self.level(&(DefSite::Global, APP_ID.to_owned()));
                        if self.group_control {
                            l.max(Level::Group)
                        } else {
                            l
                        }
                    }
                    Ok(b) => b.level(),
                    Err(m) => {
                        self.cx.report("vars::builtin", at, m);
                        Level::Global
                    }
                }
            } else if let Some(dsite) = lookup(self.app, *site, &r.path.root) {
                self.level(&(dsite, r.path.root.clone()))
            } else {
                self.cx.report(
                    "vars::undefined",
                    at,
                    format!("undefined variable `{}`", r.path.root),
                );
                Level::Global
            };
            deps = deps.max(l);
        }
        self.stack.pop();
        let stateful =
            def.is_some_and(|d| matches!(d.kind, VarKind::Counter { .. } | VarKind::Cycle(_)));
        let per = def.and_then(|d| d.per);
        let mut level = deps.max(level_of_site(*site));
        match per {
            Some(p) => {
                if p < deps.scope_level() {
                    self.cx.report(
                        "vars::per",
                        at,
                        format!(
                            "per = \"{}\" is less specific than what `{name}` depends on ({})",
                            p.as_str(),
                            deps.as_str()
                        ),
                    );
                }
                level = level.max(p);
            }
            None if stateful => level = level.max(Level::Instance),
            None => {}
        }
        self.done.insert(key.clone(), level);
        level
    }
}

/// Computes the level of every definition, reporting undefined names,
/// cycles and inconsistent `per` values.
pub(super) fn analyze(app: &App, cx: &Cx<'_>) -> HashMap<Key, Level> {
    let mut a = Analyzer {
        app,
        cx,
        done: HashMap::new(),
        stack: Vec::new(),
        group_control: app.has_group_control(),
    };
    let mut sites = vec![DefSite::Global];
    sites.extend(app.stages.iter().map(|s| DefSite::Stage(s.id)));
    sites.extend(app.groups.iter().map(|g| DefSite::Group(g.id)));
    for site in sites {
        let names: Vec<String> = app
            .defs(site)
            .map(|d| d.keys().cloned().collect())
            .unwrap_or_default();
        for name in names {
            a.level(&(site, name));
        }
    }
    a.level(&(DefSite::Global, APP_ID.to_owned()));
    a.done
}
