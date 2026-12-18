//! Seed entries (spec §11.1, BB-1): what a value written in a config, a
//! TOML seed file or a JSON seed file is stored as.
//!
//! | Value | Stored as |
//! |---|---|
//! | string | one UTF-8 item |
//! | array of strings | a vector of UTF-8 fields |
//! | `{ base64 = "…", type = "<sh_type name>" }` (exactly these keys) | raw bytes of that type |
//! | number, boolean | its decimal or `true`/`false` text |
//! | any other table, or an array not entirely of strings | compact JSON text, keys sorted |
//!
//! The conversion happens only on the way in: pinout never parses a
//! stored value.

use serde_json::Value as Json;

use crate::vars::value::Value;

/// The seed and snapshot format this build reads and writes (X-3).
pub const FORMAT: u64 = 1;

/// The libshr type name of a UTF-8 item.
pub const UTF8_TYPE: &str = "SH_UTF8_T";

/// What a seed entry's key or value is stored as.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SeedValue {
    /// One UTF-8 item (`put`).
    Utf8(String),
    /// A vector of UTF-8 fields (`putv`).
    Vector(Vec<String>),
    /// Raw bytes of a named libshr type.
    Raw {
        /// The `sh_type` name, e.g. `SH_INT64_T`. The runtime checks it.
        type_name: String,
        /// The bytes.
        bytes: Vec<u8>,
    },
}

/// Why a seed could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SeedError {
    /// The file is not TOML or JSON, by name or by content.
    #[error("{0}")]
    Syntax(String),
    /// The document is not in the seed-file shape.
    #[error("{0}")]
    Shape(String),
    /// `format` is newer than this build supports (X-3).
    #[error("format {0} is newer than this pinout supports ({FORMAT})")]
    Format(u64),
    /// The `base64` text is not base64.
    #[error("entry {0}: invalid base64")]
    Base64(String),
    /// A float that JSON cannot express (`inf`, `nan`).
    #[error("a non-finite number cannot be stored")]
    NonFinite,
}

// ----- base64 (standard alphabet, padded) -----

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn sextet(n: u32, shift: u32) -> char {
    let i = usize::try_from((n >> shift) & 63).unwrap_or(0);
    ALPHABET.get(i).copied().map_or('A', char::from)
}

/// Encodes bytes as padded standard base64.
#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3).saturating_mul(4));
    for chunk in bytes.chunks(3) {
        let b = |i: usize| chunk.get(i).copied().map_or(0u32, u32::from);
        let n = (b(0) << 16) | (b(1) << 8) | b(2);
        out.push(sextet(n, 18));
        out.push(sextet(n, 12));
        out.push(if chunk.len() > 1 { sextet(n, 6) } else { '=' });
        out.push(if chunk.len() > 2 { sextet(n, 0) } else { '=' });
    }
    out
}

/// Decodes padded standard base64. `None` if the text is not canonical
/// base64 (wrong length, alphabet, padding or trailing bits).
#[must_use]
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let value = |c: u8| -> Option<u32> {
        ALPHABET
            .iter()
            .position(|a| *a == c)
            .and_then(|p| u32::try_from(p).ok())
    };
    let mut out = Vec::with_capacity((bytes.len() / 4).saturating_mul(3));
    let last = (bytes.len() / 4).saturating_sub(1);
    for (i, chunk) in bytes.chunks(4).enumerate() {
        let (a, b, c, d) = match chunk {
            [a, b, c, d] => (*a, *b, *c, *d),
            _ => return None,
        };
        let pad = match (c, d) {
            (b'=', b'=') => 2,
            (_, b'=') => 1,
            _ => 0,
        };
        if pad > 0 && i != last {
            return None;
        }
        let n = (value(a)? << 18)
            | (value(b)? << 12)
            | (if pad == 2 { 0 } else { value(c)? } << 6)
            | (if pad >= 1 { 0 } else { value(d)? });
        let [_, x, y, z] = n.to_be_bytes();
        // Canonical: the bits that are not part of a byte are zero.
        match pad {
            2 if y != 0 || z != 0 => return None,
            1 if z != 0 => return None,
            _ => {}
        }
        out.push(x);
        if pad < 2 {
            out.push(y);
        }
        if pad < 1 {
            out.push(z);
        }
    }
    Some(out)
}

// ----- conversion -----

fn sorted(v: &Json) -> Json {
    match v {
        Json::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for k in keys {
                if let Some(x) = o.get(k) {
                    out.insert(k.clone(), sorted(x));
                }
            }
            Json::Object(out)
        }
        Json::Array(a) => Json::Array(a.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Compact JSON text with the keys of every object sorted: the bytes a
/// table or a mixed array is stored as.
#[must_use]
pub fn compact_json(v: &Json) -> String {
    sorted(v).to_string()
}

fn raw_form(o: &serde_json::Map<String, Json>) -> Option<(&str, &str)> {
    if o.len() != 2 {
        return None;
    }
    Some((o.get("base64")?.as_str()?, o.get("type")?.as_str()?))
}

/// Converts one entry value by the table of spec §11.1.
pub fn convert(v: &Json) -> Result<SeedValue, SeedError> {
    Ok(match v {
        Json::String(s) => SeedValue::Utf8(s.clone()),
        Json::Bool(b) => SeedValue::Utf8(b.to_string()),
        Json::Number(n) => SeedValue::Utf8(n.to_string()),
        Json::Array(items) if items.iter().all(Json::is_string) => SeedValue::Vector(
            items
                .iter()
                .filter_map(|i| i.as_str().map(str::to_owned))
                .collect(),
        ),
        Json::Object(o) => match raw_form(o) {
            Some((b64, ty)) => SeedValue::Raw {
                type_name: ty.to_owned(),
                bytes: base64_decode(b64).ok_or_else(|| SeedError::Base64(ty.to_owned()))?,
            },
            None => SeedValue::Utf8(compact_json(v)),
        },
        Json::Array(_) | Json::Null => SeedValue::Utf8(compact_json(v)),
    })
}

/// A variable value as JSON. Fails on a float JSON cannot express.
pub fn value_to_json(v: &Value) -> Result<Json, SeedError> {
    Ok(match v {
        Value::Str(s) => Json::String(s.clone()),
        Value::Int(i) => Json::from(*i),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(Json::Number)
            .ok_or(SeedError::NonFinite)?,
        Value::Bool(b) => Json::Bool(*b),
        Value::List(items) => Json::Array(
            items
                .iter()
                .map(value_to_json)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Table(t) => {
            let mut o = serde_json::Map::new();
            for (k, x) in t {
                o.insert(k.clone(), value_to_json(x)?);
            }
            Json::Object(o)
        }
    })
}

/// Converts an inline seed value (already rendered, see
/// [`crate::plan::ObjectPlan::seed`]).
pub fn convert_value(v: &Value) -> Result<SeedValue, SeedError> {
    convert(&value_to_json(v)?)
}

// ----- seed files -----

fn toml_value(v: &toml_edit::Value) -> Result<Json, SeedError> {
    use toml_edit::Value as T;
    Ok(match v {
        T::String(s) => Json::String(s.value().clone()),
        T::Integer(i) => Json::from(*i.value()),
        T::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(Json::Number)
            .ok_or(SeedError::NonFinite)?,
        T::Boolean(b) => Json::Bool(*b.value()),
        // RFC 3339, as written.
        T::Datetime(d) => Json::String(d.value().to_string()),
        T::Array(a) => Json::Array(a.iter().map(toml_value).collect::<Result<Vec<_>, _>>()?),
        T::InlineTable(t) => {
            let mut o = serde_json::Map::new();
            for (k, x) in t {
                o.insert(k.to_owned(), toml_value(x)?);
            }
            Json::Object(o)
        }
    })
}

fn toml_item(item: &toml_edit::Item) -> Result<Json, SeedError> {
    use toml_edit::Item as I;
    Ok(match item {
        I::None => Json::Null,
        I::Value(v) => toml_value(v)?,
        I::Table(t) => {
            let mut o = serde_json::Map::new();
            for (k, x) in t {
                o.insert(k.to_owned(), toml_item(x)?);
            }
            Json::Object(o)
        }
        I::ArrayOfTables(a) => {
            let mut out = Vec::new();
            for t in a {
                let mut o = serde_json::Map::new();
                for (k, x) in t {
                    o.insert(k.to_owned(), toml_item(x)?);
                }
                out.push(Json::Object(o));
            }
            Json::Array(out)
        }
    })
}

fn check_format(doc: &serde_json::Map<String, Json>) -> Result<(), SeedError> {
    match doc.get("format") {
        None => Ok(()),
        Some(f) => match f.as_u64() {
            Some(n) if n <= FORMAT && n >= 1 => Ok(()),
            Some(n) if n > FORMAT => Err(SeedError::Format(n)),
            _ => Err(SeedError::Shape(
                "`format` must be a positive integer".to_owned(),
            )),
        },
    }
}

/// The entries of a seed document already read as JSON: the shape
/// `{ format = 1, entries = [ { key, value }, … ] }`. With `plain_table`
/// (TOML only), `entries` may instead be a table of `key = value`. Other
/// top-level keys (a snapshot's header) are ignored.
pub fn entries(doc: &Json, plain_table: bool) -> Result<Vec<(SeedValue, SeedValue)>, SeedError> {
    let shape = |m: &str| SeedError::Shape(m.to_owned());
    let doc = doc
        .as_object()
        .ok_or_else(|| shape("a seed file must be a table with `entries`"))?;
    check_format(doc)?;
    let mut out = Vec::new();
    match doc.get("entries") {
        None => return Err(shape("a seed file needs `entries`")),
        Some(Json::Array(list)) => {
            for (i, e) in list.iter().enumerate() {
                let bad = || SeedError::Shape(format!("entry {i} must be {{ key, value }}"));
                let o = e.as_object().ok_or_else(bad)?;
                if o.len() != 2 {
                    return Err(bad());
                }
                let key = match convert(o.get("key").ok_or_else(bad)?)? {
                    SeedValue::Vector(_) => {
                        return Err(SeedError::Shape(format!(
                            "entry {i}: a key must be a string or the base64 form"
                        )));
                    }
                    k => k,
                };
                out.push((key, convert(o.get("value").ok_or_else(bad)?)?));
            }
        }
        Some(Json::Object(table)) if plain_table => {
            for (k, v) in table {
                out.push((SeedValue::Utf8(k.clone()), convert(v)?));
            }
        }
        Some(_) => {
            return Err(shape(if plain_table {
                "`entries` must be an array of { key, value } or a table"
            } else {
                "`entries` must be an array of { key, value }"
            }));
        }
    }
    Ok(out)
}

/// Reads a seed file: TOML if `name` ends in `.toml`, JSON if it ends in
/// `.json` (a snapshot is a JSON seed file). Entries come in file order.
pub fn parse_file(name: &str, text: &str) -> Result<Vec<(SeedValue, SeedValue)>, SeedError> {
    if name.ends_with(".json") {
        let doc: Json = serde_json::from_str(text).map_err(|e| SeedError::Syntax(e.to_string()))?;
        entries(&doc, false)
    } else if name.ends_with(".toml") {
        let doc = toml_edit::ImDocument::parse(text)
            .map_err(|e| SeedError::Syntax(e.message().to_owned()))?;
        let mut o = serde_json::Map::new();
        for (k, x) in doc.as_table() {
            o.insert(k.to_owned(), toml_item(x)?);
        }
        entries(&Json::Object(o), true)
    } else {
        Err(SeedError::Syntax(format!(
            "seed file `{name}` must end in .toml or .json"
        )))
    }
}
