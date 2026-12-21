//! The config as written: a TOML tree in which every value keeps its span
//! (CFG-2), and readers that turn tables into typed fields while reporting
//! every unknown key, wrong type and missing key they meet, not just the
//! first.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use toml_edit::{ImDocument, Item, Value as TValue};

use crate::diag::{Diagnostics, FileId, Origin, Span};
use crate::model::{DurField, IntField, LimitField, LitValue, Num, SizeField, Text};
use crate::units::{parse_duration, parse_size};
use crate::vars::template::Template;
use crate::vars::value::Value;

/// A value with its span.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// Where it is in the file.
    pub span: Span,
    /// The file it is in, when that is not the file being read: a value an
    /// overlay merged into the config (spec §9 step 6).
    pub file: Option<FileId>,
    /// What it is.
    pub kind: NodeKind,
}

/// One `key = value` of a table.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// The key.
    pub key: String,
    /// Where the key is.
    pub key_span: Span,
    /// The value.
    pub node: Node,
}

/// The kinds of TOML value.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind {
    /// String.
    Str(String),
    /// Integer.
    Int(i64),
    /// Float.
    Float(f64),
    /// Boolean.
    Bool(bool),
    /// Date or time, kept as its RFC 3339 text.
    Datetime(String),
    /// Array (also an array of tables).
    Array(Vec<Node>),
    /// Table (also an inline table).
    Table(Vec<Entry>),
}

impl Node {
    /// The TOML type name, for messages.
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match &self.kind {
            NodeKind::Str(_) => "string",
            NodeKind::Int(_) => "integer",
            NodeKind::Float(_) => "float",
            NodeKind::Bool(_) => "boolean",
            NodeKind::Datetime(_) => "datetime",
            NodeKind::Array(_) => "array",
            NodeKind::Table(_) => "table",
        }
    }

    /// The entries, if this is a table.
    #[must_use]
    pub fn entries(&self) -> Option<&[Entry]> {
        match &self.kind {
            NodeKind::Table(e) => Some(e),
            _ => None,
        }
    }

    /// The plain value: no templates, dates as strings.
    #[must_use]
    pub fn to_value(&self) -> Value {
        match &self.kind {
            NodeKind::Str(s) | NodeKind::Datetime(s) => Value::Str(s.clone()),
            NodeKind::Int(i) => Value::Int(*i),
            NodeKind::Float(f) => Value::Float(*f),
            NodeKind::Bool(b) => Value::Bool(*b),
            NodeKind::Array(a) => Value::List(a.iter().map(Self::to_value).collect()),
            NodeKind::Table(t) => Value::Table(
                t.iter()
                    .map(|e| (e.key.clone(), e.node.to_value()))
                    .collect(),
            ),
        }
    }
}

/// A TOML syntax error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    /// Where.
    pub span: Option<Span>,
    /// What.
    pub message: String,
}

fn span_of(r: Option<std::ops::Range<usize>>, fallback: Span) -> Span {
    r.map_or(fallback, |r| Span::new(r.start, r.end))
}

fn conv_value(v: &TValue, fallback: Span) -> Node {
    let span = span_of(v.span(), fallback);
    let kind = match v {
        TValue::String(s) => NodeKind::Str(s.value().clone()),
        TValue::Integer(i) => NodeKind::Int(*i.value()),
        TValue::Float(f) => NodeKind::Float(*f.value()),
        TValue::Boolean(b) => NodeKind::Bool(*b.value()),
        TValue::Datetime(d) => NodeKind::Datetime(d.value().to_string()),
        TValue::Array(a) => NodeKind::Array(a.iter().map(|x| conv_value(x, span)).collect()),
        TValue::InlineTable(t) => NodeKind::Table(
            t.iter()
                .map(|(k, v)| {
                    let key_span =
                        span_of(t.get_key_value(k).and_then(|(key, _)| key.span()), span);
                    Entry {
                        key: k.to_owned(),
                        key_span,
                        node: conv_value(v, key_span),
                    }
                })
                .collect(),
        ),
    };
    Node {
        span,
        file: None,
        kind,
    }
}

fn conv_table(t: &toml_edit::Table, fallback: Span) -> Node {
    let span = span_of(t.span(), fallback);
    let mut entries = Vec::new();
    for (k, item) in t {
        let key_span = span_of(t.get_key_value(k).and_then(|(key, _)| key.span()), span);
        if let Some(node) = conv_item(item, key_span) {
            entries.push(Entry {
                key: k.to_owned(),
                key_span,
                node,
            });
        }
    }
    Node {
        span,
        file: None,
        kind: NodeKind::Table(entries),
    }
}

fn conv_item(item: &Item, fallback: Span) -> Option<Node> {
    match item {
        Item::None => None,
        Item::Value(v) => Some(conv_value(v, fallback)),
        Item::Table(t) => Some(conv_table(t, fallback)),
        Item::ArrayOfTables(a) => Some(Node {
            span: span_of(a.span(), fallback),
            file: None,
            kind: NodeKind::Array(a.iter().map(|t| conv_table(t, fallback)).collect()),
        }),
    }
}

/// Parses TOML text into a spanned tree. The root is always a table.
pub fn parse_toml(text: &str) -> Result<Node, SyntaxError> {
    let doc = ImDocument::parse(text.to_owned()).map_err(|e| {
        let message = e.message().trim();
        SyntaxError {
            span: e
                .span()
                .map(|r| Span::new(r.start.min(text.len()), r.end.min(text.len()))),
            message: if message.is_empty() {
                "invalid syntax"
            } else {
                message
            }
            .to_owned(),
        }
    })?;
    Ok(conv_table(doc.as_table(), Span::new(0, 0)))
}

/// Shared state of one file's readers.
#[derive(Debug)]
pub struct Cx<'d> {
    /// The file being read.
    pub file: FileId,
    /// Where diagnostics go.
    pub diags: &'d RefCell<Diagnostics>,
}

impl Cx<'_> {
    /// Reports a diagnostic.
    pub fn report(&self, code: &'static str, at: &Origin, message: impl Into<String>) {
        self.diags.borrow_mut().push(code, at, message);
    }
}

/// A value being read, with its key path.
#[derive(Debug, Clone)]
pub struct Val<'n, 'c, 'd> {
    /// Reader state.
    pub cx: &'c Cx<'d>,
    /// The value.
    pub node: &'n Node,
    /// Where it is.
    pub at: Origin,
}

impl<'n, 'c, 'd> Val<'n, 'c, 'd> {
    /// A reader for `node` at key path `path`.
    #[must_use]
    pub fn new(cx: &'c Cx<'d>, node: &'n Node, path: &str) -> Self {
        Self {
            cx,
            node,
            at: Origin {
                file: node.file.unwrap_or(cx.file),
                span: Some(node.span),
                path: Arc::from(path),
            },
        }
    }

    fn wrong(&self, expected: &str) {
        self.cx.report(
            "config::type",
            &self.at,
            format!("expected {expected}, found {}", self.node.type_name()),
        );
    }

    /// The string, or a type error.
    pub fn str(&self) -> Option<&'n str> {
        match &self.node.kind {
            NodeKind::Str(s) => Some(s),
            _ => {
                self.wrong("string");
                None
            }
        }
    }

    /// The boolean, or a type error.
    pub fn bool(&self) -> Option<bool> {
        match &self.node.kind {
            NodeKind::Bool(b) => Some(*b),
            _ => {
                self.wrong("boolean");
                None
            }
        }
    }

    /// The table, or a type error.
    pub fn table(&self) -> Option<TableR<'n, 'c, 'd>> {
        match &self.node.kind {
            NodeKind::Table(entries) => Some(TableR {
                cx: self.cx,
                entries,
                at: self.at.clone(),
                used: vec![false; entries.len()],
            }),
            _ => {
                self.wrong("table");
                None
            }
        }
    }

    /// The elements, or a type error.
    pub fn array(&self) -> Option<Vec<Self>> {
        match &self.node.kind {
            NodeKind::Array(items) => Some(
                items
                    .iter()
                    .enumerate()
                    .map(|(i, n)| Val::new(self.cx, n, &format!("{}[{i}]", self.at.path)))
                    .collect(),
            ),
            _ => {
                self.wrong("array");
                None
            }
        }
    }

    /// A list of strings.
    pub fn strings(&self) -> Vec<(String, Origin)> {
        self.array()
            .unwrap_or_default()
            .iter()
            .filter_map(|v| v.str().map(|s| (s.to_owned(), v.at.clone())))
            .collect()
    }

    /// Parses template text found at this value.
    pub fn template(&self, text: &str) -> Option<Template> {
        match Template::parse(text) {
            Ok(t) => Some(t),
            Err(e) => {
                self.cx.report(
                    "template::syntax",
                    &self.at,
                    format!("{e} (at offset {})", e.offset),
                );
                None
            }
        }
    }

    /// A string field as a template.
    pub fn text(&self) -> Option<Text> {
        let s = self.str()?;
        Some(Text {
            tpl: self.template(s)?,
            at: self.at.clone(),
        })
    }

    /// A string as a template, or an integer, float or boolean as the
    /// literal text it reads as (`50`, `0.5`, `true`): a value that is
    /// passed on as text whatever its type, like a managed setting (MP-3).
    pub fn scalar_text(&self) -> Option<Text> {
        let literal = match &self.node.kind {
            NodeKind::Str(_) => return self.text(),
            NodeKind::Int(i) => i.to_string(),
            NodeKind::Bool(b) => b.to_string(),
            NodeKind::Float(x) if x.is_finite() => x.to_string(),
            NodeKind::Float(x) => {
                self.cx.report(
                    "config::value",
                    &self.at,
                    format!("{x} cannot be passed on as a value"),
                );
                return None;
            }
            _ => {
                self.wrong("a string, number or boolean");
                return None;
            }
        };
        Some(Text {
            tpl: Template::literal(&literal),
            at: self.at.clone(),
        })
    }

    /// One of a fixed set of strings.
    pub fn choice<T: Copy>(&self, options: &[(&str, T)]) -> Option<T> {
        let s = self.str()?;
        if let Some((_, v)) = options.iter().find(|(name, _)| *name == s) {
            return Some(*v);
        }
        let names: Vec<&str> = options.iter().map(|(n, _)| *n).collect();
        self.cx.report(
            "config::value",
            &self.at,
            format!("{s:?} is not one of: {}", names.join(", ")),
        );
        None
    }

    /// An integer, or a string template that resolves to one (CFG-3a).
    pub fn int_field(&self, min: i64, max: i64) -> Option<IntField> {
        let spec = match &self.node.kind {
            NodeKind::Int(i) => Num::Lit(*i),
            NodeKind::Str(s) => {
                let t = self.template(s)?;
                match t.as_literal() {
                    Some(lit) => match lit.trim().parse::<i64>() {
                        Ok(n) => Num::Lit(n),
                        Err(_) => {
                            self.cx.report(
                                "value::not_number",
                                &self.at,
                                format!("expected an integer: {lit:?} is not one"),
                            );
                            return None;
                        }
                    },
                    None => Num::Tpl(t),
                }
            }
            _ => {
                self.wrong("integer");
                return None;
            }
        };
        if let Num::Lit(n) = spec {
            if n < min || n > max {
                self.cx.report(
                    "value::range",
                    &self.at,
                    format!("{n} is out of range ({min} to {max})"),
                );
                return None;
            }
        }
        Some(IntField {
            spec,
            min,
            max,
            at: self.at.clone(),
        })
    }

    /// Integer seconds, or a string with a unit (CFG-3b).
    pub fn dur_field(&self) -> Option<DurField> {
        let spec = match &self.node.kind {
            NodeKind::Int(i) => match u64::try_from(*i) {
                Ok(secs) => Num::Lit(Duration::from_secs(secs)),
                Err(_) => {
                    self.cx
                        .report("units::duration", &self.at, "a duration cannot be negative");
                    return None;
                }
            },
            NodeKind::Str(s) => {
                let t = self.template(s)?;
                match t.as_literal() {
                    Some(lit) => match parse_duration(lit) {
                        Ok(d) => Num::Lit(d),
                        Err(e) => {
                            self.cx.report("units::duration", &self.at, e.0);
                            return None;
                        }
                    },
                    None => Num::Tpl(t),
                }
            }
            _ => {
                self.wrong("duration (integer seconds or string)");
                return None;
            }
        };
        Some(DurField {
            spec,
            at: self.at.clone(),
        })
    }

    /// Integer bytes, or a string with a unit.
    pub fn size_field(&self) -> Option<SizeField> {
        let spec = match &self.node.kind {
            NodeKind::Int(i) => match u64::try_from(*i) {
                Ok(n) => Num::Lit(n),
                Err(_) => {
                    self.cx
                        .report("units::size", &self.at, "a size cannot be negative");
                    return None;
                }
            },
            NodeKind::Str(s) => {
                let t = self.template(s)?;
                match t.as_literal() {
                    Some(lit) => match parse_size(lit) {
                        Ok(n) => Num::Lit(n),
                        Err(e) => {
                            self.cx.report("units::size", &self.at, e.0);
                            return None;
                        }
                    },
                    None => Num::Tpl(t),
                }
            }
            _ => {
                self.wrong("size (integer bytes or string)");
                return None;
            }
        };
        Some(SizeField {
            spec,
            at: self.at.clone(),
        })
    }

    /// A resource limit: a size, or `"unlimited"`.
    pub fn limit_field(&self) -> Option<LimitField> {
        if matches!(&self.node.kind, NodeKind::Str(s) if s == "unlimited") {
            return Some(LimitField::Unlimited);
        }
        self.size_field().map(LimitField::Value)
    }

    /// A literal whose strings are templates.
    pub fn lit(&self) -> Option<LitValue> {
        Some(match &self.node.kind {
            NodeKind::Str(s) => LitValue::Str(self.template(s)?),
            NodeKind::Datetime(s) => LitValue::Str(Template::literal(s)),
            NodeKind::Int(i) => LitValue::Int(*i),
            NodeKind::Float(f) => LitValue::Float(*f),
            NodeKind::Bool(b) => LitValue::Bool(*b),
            NodeKind::Array(_) => {
                let mut out = Vec::new();
                for v in self.array()? {
                    out.push(v.lit()?);
                }
                LitValue::List(out)
            }
            NodeKind::Table(entries) => {
                let mut out = indexmap::IndexMap::new();
                for e in entries {
                    let v = Val::new(self.cx, &e.node, &format!("{}.{}", self.at.path, e.key));
                    out.insert(e.key.clone(), v.lit()?);
                }
                LitValue::Table(out)
            }
        })
    }
}

/// A table being read. Keys not asked for are reported by [`TableR::finish`].
#[derive(Debug)]
pub struct TableR<'n, 'c, 'd> {
    cx: &'c Cx<'d>,
    entries: &'n [Entry],
    /// Where the table is.
    pub at: Origin,
    used: Vec<bool>,
}

impl<'n, 'c, 'd> TableR<'n, 'c, 'd> {
    /// The reader state.
    #[must_use]
    pub const fn cx(&self) -> &'c Cx<'d> {
        self.cx
    }

    fn child_path(&self, key: &str) -> String {
        if self.at.path.is_empty() {
            key.to_owned()
        } else {
            format!("{}.{key}", self.at.path)
        }
    }

    /// The origin of a key of this table, present or not.
    #[must_use]
    pub fn key_origin(&self, key: &str) -> Origin {
        let (file, span) = self
            .entries
            .iter()
            .find(|e| e.key == key)
            .map_or((self.at.file, self.at.span), |e| {
                (self.file_of(e), Some(e.node.span))
            });
        Origin {
            file,
            span,
            path: Arc::from(self.child_path(key)),
        }
    }

    /// The file an entry is in: its key is where its value is.
    fn file_of(&self, e: &Entry) -> FileId {
        e.node.file.unwrap_or(self.cx.file)
    }

    /// True if the key is present.
    #[must_use]
    pub fn has(&self, key: &str) -> bool {
        self.entries.iter().any(|e| e.key == key)
    }

    /// The value under `key`, marking the key as known.
    pub fn get(&mut self, key: &str) -> Option<Val<'n, 'c, 'd>> {
        let (i, e) = self
            .entries
            .iter()
            .enumerate()
            .find(|(_, e)| e.key == key)?;
        if let Some(u) = self.used.get_mut(i) {
            *u = true;
        }
        Some(Val::new(self.cx, &e.node, &self.child_path(key)))
    }

    /// The value under a required key; reports it if missing.
    pub fn req(&mut self, key: &str) -> Option<Val<'n, 'c, 'd>> {
        let v = self.get(key);
        if v.is_none() {
            self.cx.report(
                "config::missing_key",
                &self.key_origin(key),
                format!("missing required key `{key}`"),
            );
        }
        v
    }

    /// Every entry, marking all keys as known.
    pub fn all(&mut self) -> Vec<(&'n str, Origin, Val<'n, 'c, 'd>)> {
        self.used.iter_mut().for_each(|u| *u = true);
        self.entries
            .iter()
            .map(|e| {
                let path = self.child_path(&e.key);
                let key_at = Origin {
                    file: self.file_of(e),
                    span: Some(e.key_span),
                    path: Arc::from(path.as_str()),
                };
                (e.key.as_str(), key_at, Val::new(self.cx, &e.node, &path))
            })
            .collect()
    }

    /// The keys present, in file order.
    pub fn keys(&self) -> impl Iterator<Item = &'n str> {
        self.entries.iter().map(|e| e.key.as_str())
    }

    /// Reports every key that was not asked for (CFG-2).
    pub fn finish(self) {
        for (e, used) in self.entries.iter().zip(&self.used) {
            if !used {
                let at = Origin {
                    file: self.file_of(e),
                    span: Some(e.key_span),
                    path: Arc::from(self.child_path(&e.key)),
                };
                self.cx.report(
                    "config::unknown_key",
                    &at,
                    format!("unknown key `{}`", e.key),
                );
            }
        }
    }

    // ----- typed getters with defaults -----

    /// Optional string template.
    pub fn text(&mut self, key: &str) -> Option<Text> {
        self.get(key)?.text()
    }

    /// Required string template.
    pub fn req_text(&mut self, key: &str) -> Option<Text> {
        self.req(key)?.text()
    }

    /// String template with a default.
    pub fn text_or(&mut self, key: &str, default: &str) -> Text {
        self.text(key).unwrap_or_else(|| Text {
            tpl: Template::parse(default).unwrap_or_default(),
            at: self.key_origin(key),
        })
    }

    /// Boolean with a default.
    pub fn bool_or(&mut self, key: &str, default: bool) -> bool {
        self.get(key).and_then(|v| v.bool()).unwrap_or(default)
    }

    /// Integer field with a default.
    pub fn int_or(&mut self, key: &str, default: i64, min: i64, max: i64) -> IntField {
        self.get(key)
            .and_then(|v| v.int_field(min, max))
            .unwrap_or_else(|| IntField {
                spec: Num::Lit(default),
                min,
                max,
                at: self.key_origin(key),
            })
    }

    /// Optional integer field.
    pub fn int(&mut self, key: &str, min: i64, max: i64) -> Option<IntField> {
        self.get(key)?.int_field(min, max)
    }

    /// Duration field with a default in milliseconds.
    pub fn dur_or(&mut self, key: &str, default_ms: u64) -> DurField {
        self.get(key)
            .and_then(|v| v.dur_field())
            .unwrap_or_else(|| DurField {
                spec: Num::Lit(Duration::from_millis(default_ms)),
                at: self.key_origin(key),
            })
    }

    /// Optional duration field.
    pub fn dur(&mut self, key: &str) -> Option<DurField> {
        self.get(key)?.dur_field()
    }

    /// Size field with a default in bytes.
    pub fn size_or(&mut self, key: &str, default: u64) -> SizeField {
        self.get(key)
            .and_then(|v| v.size_field())
            .unwrap_or_else(|| SizeField {
                spec: Num::Lit(default),
                at: self.key_origin(key),
            })
    }

    /// One of a fixed set of strings, with a default.
    pub fn choice_or<T: Copy>(&mut self, key: &str, default: T, options: &[(&str, T)]) -> T {
        self.get(key)
            .and_then(|v| v.choice(options))
            .unwrap_or(default)
    }

    /// A list of strings; empty if absent.
    pub fn strings(&mut self, key: &str) -> Vec<(String, Origin)> {
        self.get(key).map(|v| v.strings()).unwrap_or_default()
    }

    /// A sub-table.
    pub fn table(&mut self, key: &str) -> Option<TableR<'n, 'c, 'd>> {
        self.get(key)?.table()
    }
}
