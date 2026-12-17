//! Variable values (spec §4.5).

use indexmap::IndexMap;

/// A variable's value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// Text.
    Str(String),
    /// 64-bit signed integer.
    Int(i64),
    /// Float.
    Float(f64),
    /// Boolean.
    Bool(bool),
    /// Ordered list.
    List(Vec<Value>),
    /// Table, in insertion order.
    Table(IndexMap<String, Value>),
}

/// Why a value could not be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValueError {
    /// NS-4c.
    #[error("a table cannot be substituted into a string")]
    TableInString,
    /// NS-2b, CFG-3a.
    #[error("{0} is not an integer")]
    NotInteger(String),
}

impl Value {
    /// The name of the value's type, for messages.
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Str(_) => "string",
            Self::Int(_) => "integer",
            Self::Float(_) => "float",
            Self::Bool(_) => "boolean",
            Self::List(_) => "list",
            Self::Table(_) => "table",
        }
    }

    /// Text form for substitution into a string (spec §4.6): scalars via
    /// `Display`, lists joined by single spaces (NS-4a), tables refused
    /// (NS-4c).
    pub fn render(&self) -> Result<String, ValueError> {
        let mut out = String::new();
        self.render_into(&mut out)?;
        Ok(out)
    }

    fn render_into(&self, out: &mut String) -> Result<(), ValueError> {
        match self {
            Self::Str(s) => out.push_str(s),
            Self::Int(i) => out.push_str(&i.to_string()),
            Self::Float(f) => out.push_str(&f.to_string()),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::List(items) => {
                let mut first = true;
                for item in items {
                    if !first {
                        out.push(' ');
                    }
                    first = false;
                    item.render_into(out)?;
                }
            }
            Self::Table(_) => return Err(ValueError::TableInString),
        }
        Ok(())
    }

    /// The value as an integer: an `Int`, or a string that parses as one
    /// (NS-2b, CFG-3a).
    pub fn as_int(&self) -> Result<i64, ValueError> {
        match self {
            Self::Int(i) => Ok(*i),
            Self::Str(s) => s
                .trim()
                .parse::<i64>()
                .map_err(|_| ValueError::NotInteger(format!("{s:?}"))),
            other => Err(ValueError::NotInteger(format!("a {}", other.type_name()))),
        }
    }

    /// Converts a JSON value. `null` becomes an empty string.
    #[must_use]
    pub fn from_json(v: &serde_json::Value) -> Self {
        match v {
            serde_json::Value::Null => Self::Str(String::new()),
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => n
                .as_i64()
                .map_or_else(|| Self::Float(n.as_f64().unwrap_or(f64::NAN)), Self::Int),
            serde_json::Value::String(s) => Self::Str(s.clone()),
            serde_json::Value::Array(a) => Self::List(a.iter().map(Self::from_json).collect()),
            serde_json::Value::Object(o) => Self::Table(
                o.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        }
    }
}

/// A value with its taint (P-11d) and, in a dry run, whether it is known.
#[derive(Debug, Clone, PartialEq)]
pub struct Tagged {
    /// The value. A placeholder when `unknown`.
    pub value: Value,
    /// True if the value is, or was derived from, a secret.
    pub secret: bool,
    /// True in a dry run for values that depend on something not evaluated
    /// (a shell variable without `--run-shell`, a pid before spawn).
    pub unknown: bool,
}

/// Text shown in place of an unknown value.
pub const UNKNOWN_TEXT: &str = "<unknown>";

impl Tagged {
    /// A known, non-secret value.
    #[must_use]
    pub const fn plain(value: Value) -> Self {
        Self {
            value,
            secret: false,
            unknown: false,
        }
    }

    /// An unknown value.
    #[must_use]
    pub fn unknown(secret: bool) -> Self {
        Self {
            value: Value::Str(UNKNOWN_TEXT.to_owned()),
            secret,
            unknown: true,
        }
    }
}

/// A rendered template: text plus taint.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rendered {
    /// The text. Contains [`UNKNOWN_TEXT`] where `unknown`.
    pub text: String,
    /// True if any input was secret (P-11d).
    pub secret: bool,
    /// True if any input was unknown (dry run only).
    pub unknown: bool,
}

impl Rendered {
    /// Plain known text.
    #[must_use]
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            secret: false,
            unknown: false,
        }
    }

    /// The text, or `***` if secret (P-11e).
    #[must_use]
    pub fn display(&self) -> &str {
        if self.secret {
            super::secret::REDACTED
        } else {
            &self.text
        }
    }
}
