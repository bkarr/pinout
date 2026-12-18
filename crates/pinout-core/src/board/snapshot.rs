//! The snapshot document (spec §11.2, BB-2): JSON in the seed-file shape
//! with a header.
//!
//! ```json
//! {"format":1,"app":"…","object":"board","taken":"<RFC 3339 time>",
//!  "entries":[{"key":…,"value":…},…]}
//! ```
//!
//! Values are written exactly as stored and never re-parsed, so a
//! snapshot given as `seed_file` reproduces the map byte for byte, and a
//! snapshot of that map is the same text again (apart from `taken`).

use serde_json::Value as Json;

use super::seed::{self, FORMAT, SeedError, SeedValue, UTF8_TYPE, base64_encode};

/// A snapshot of one map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Application id.
    pub app: String,
    /// Logical object name.
    pub object: String,
    /// When it was taken, RFC 3339. The runtime supplies it; the core has
    /// no clock.
    pub taken: String,
    /// The entries, in the order the key scan gave them.
    pub entries: Vec<(SeedValue, SeedValue)>,
}

/// What a stored item is written as: valid UTF-8 of the UTF-8 type as a
/// string, anything else in the base64 form.
#[must_use]
pub fn stored_item(type_name: &str, bytes: &[u8]) -> SeedValue {
    match std::str::from_utf8(bytes) {
        Ok(s) if type_name == UTF8_TYPE => SeedValue::Utf8(s.to_owned()),
        _ => SeedValue::Raw {
            type_name: type_name.to_owned(),
            bytes: bytes.to_vec(),
        },
    }
}

/// What a stored vector is written as: an array of strings if every field
/// is valid UTF-8 of the UTF-8 type. `None` otherwise: such a vector has
/// no place in the document, and the runtime logs and skips the entry.
#[must_use]
pub fn stored_vector(fields: &[(&str, &[u8])]) -> Option<SeedValue> {
    let mut out = Vec::with_capacity(fields.len());
    for (ty, bytes) in fields {
        match stored_item(ty, bytes) {
            SeedValue::Utf8(s) => out.push(s),
            _ => return None,
        }
    }
    Some(SeedValue::Vector(out))
}

fn json(v: &SeedValue) -> Json {
    match v {
        SeedValue::Utf8(s) => Json::String(s.clone()),
        SeedValue::Vector(f) => Json::Array(f.iter().cloned().map(Json::String).collect()),
        SeedValue::Raw { type_name, bytes } => {
            let mut o = serde_json::Map::new();
            o.insert("base64".to_owned(), Json::String(base64_encode(bytes)));
            o.insert("type".to_owned(), Json::String(type_name.clone()));
            Json::Object(o)
        }
    }
}

/// The document's text: one line of compact JSON, keys in the order of
/// spec §11.2.
#[must_use]
pub fn write(s: &Snapshot) -> String {
    let mut doc = serde_json::Map::new();
    doc.insert("format".to_owned(), Json::from(FORMAT));
    doc.insert("app".to_owned(), Json::String(s.app.clone()));
    doc.insert("object".to_owned(), Json::String(s.object.clone()));
    doc.insert("taken".to_owned(), Json::String(s.taken.clone()));
    let entries = s
        .entries
        .iter()
        .map(|(k, v)| {
            let mut e = serde_json::Map::new();
            e.insert("key".to_owned(), json(k));
            e.insert("value".to_owned(), json(v));
            Json::Object(e)
        })
        .collect();
    doc.insert("entries".to_owned(), Json::Array(entries));
    Json::Object(doc).to_string()
}

/// Reads a snapshot document. The entries are read exactly as a seed file
/// reads them ([`seed::parse_file`]).
pub fn read(text: &str) -> Result<Snapshot, SeedError> {
    let doc: Json = serde_json::from_str(text).map_err(|e| SeedError::Syntax(e.to_string()))?;
    let entries = seed::entries(&doc, false)?;
    let field = |name: &str| -> Result<String, SeedError> {
        doc.get(name)
            .and_then(Json::as_str)
            .map(str::to_owned)
            .ok_or_else(|| SeedError::Shape(format!("a snapshot needs a string `{name}`")))
    };
    Ok(Snapshot {
        app: field("app")?,
        object: field("object")?,
        taken: field("taken")?,
        entries,
    })
}
