//! Map reads and writes for the blackboard features (spec §11, DESIGN
//! §11): seeding a map, writing a snapshot of one, and the forms values
//! take on the way in and out. The conversions themselves are
//! [`pinout_core::board`]'s; this module does the libshr calls.
//!
//! ```text
//! seed file ─┐                                   ┌─► snapshot file (tmp + rename)
//! inline ────┴─► SeedValue ─► putv ─► map ─► scan ─► SeedValue ─┴─► `pinout map dump`
//! ```
//!
//! Everything here blocks, and is called from the blocking pool or from
//! the synchronous CLI.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use pinout_core::board::seed::{self, SeedValue};
use pinout_core::board::snapshot::{self, Snapshot};
use pinout_core::plan::ObjectPlan;
use shr::{ItemRef, Map, MapError, RecvBuf, Token, Type};

use crate::observe::time::Utc;

/// The bytes a key is stored as.
#[must_use]
pub fn key_bytes(key: &SeedValue) -> Option<&[u8]> {
    match key {
        SeedValue::Utf8(s) => Some(s.as_bytes()),
        SeedValue::Raw { bytes, .. } => Some(bytes),
        SeedValue::Vector(_) => None,
    }
}

/// How a value is written: with a token to compare, or without.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Write {
    /// Set the key whatever is there.
    Put,
    /// Only if the key is absent.
    Add,
    /// Only if the entry still has this token.
    Update(Token),
}

/// Why a value could not be written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    /// The base64 form names a type libshr does not have.
    #[error("unknown type `{0}`")]
    UnknownType(String),
    /// libshr refused; the outcomes a caller handles are among these.
    #[error(transparent)]
    Map(#[from] MapError),
}

/// The name a type has in seed files and snapshots: libshr's own
/// (`SH_UTF8_T`); `other(<n>)` for a tag libshr has no name for.
#[must_use]
pub fn type_name(ty: Type) -> String {
    match ty {
        Type::Other(raw) => format!("other({raw})"),
        named => format!("SH_{}_T", named.name().to_ascii_uppercase()),
    }
}

/// The type a name of [`type_name`] stands for.
#[must_use]
pub fn type_by_name(name: &str) -> Option<Type> {
    if let Some(raw) = name
        .strip_prefix("other(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return raw.parse().ok().map(Type::from_raw);
    }
    Type::from_name(name)
}

/// Writes one value in its stored form (spec §11.1): a string as one
/// UTF-8 item, an array of strings as a vector of UTF-8 fields, the
/// base64 form as raw bytes of its type.
///
/// # Errors
///
/// libshr's refusal, or an unknown type name.
pub fn write_value(
    map: &Map,
    key: &[u8],
    value: &SeedValue,
    how: Write,
) -> Result<Token, WriteError> {
    let (fields, repr): (Vec<(Type, &[u8])>, Type) = match value {
        SeedValue::Utf8(s) => (vec![(Type::Utf8, s.as_bytes())], Type::Utf8),
        SeedValue::Vector(items) => (
            items.iter().map(|s| (Type::Utf8, s.as_bytes())).collect(),
            Type::Tuple,
        ),
        SeedValue::Raw { type_name, bytes } => match type_by_name(type_name) {
            Some(ty) => (vec![(ty, bytes.as_slice())], ty),
            None => return Err(WriteError::UnknownType(type_name.clone())),
        },
    };
    Ok(match how {
        Write::Put => map.putv(key, &fields, repr),
        Write::Add => map.addv(key, &fields, repr),
        Write::Update(token) => map.updatev(key, token, &fields, repr),
    }?)
}

/// Why seeding failed.
#[derive(Debug, thiserror::Error)]
pub enum SeedFailure {
    /// The seed file could not be read.
    #[error("cannot read seed file {path}: {source}")]
    Read {
        /// The file.
        path: PathBuf,
        /// The error.
        source: std::io::Error,
    },
    /// The seed file is not a seed file.
    #[error("seed file {path}: {source}")]
    Parse {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        source: seed::SeedError,
    },
    /// An inline entry cannot be stored.
    #[error("seed entry `{key}`: {source}")]
    Inline {
        /// The key.
        key: String,
        /// Why.
        source: seed::SeedError,
    },
    /// The map could not be opened.
    #[error("cannot open the map: {0}")]
    Open(shr::ShrError),
    /// A write failed.
    #[error("seed entry `{key}`: {message}")]
    Write {
        /// The key, as text.
        key: String,
        /// Why.
        message: String,
    },
}

fn shown(key: &[u8]) -> String {
    String::from_utf8_lossy(key).into_owned()
}

fn write_failure(key: &[u8], value: &SeedValue, e: &WriteError) -> SeedFailure {
    let message = match value {
        SeedValue::Utf8(s) if s.is_empty() => "an empty value cannot be stored".to_owned(),
        SeedValue::Vector(v) if v.is_empty() || v.iter().any(String::is_empty) => {
            "an empty vector or field cannot be stored".to_owned()
        }
        _ if key.is_empty() => "an empty key cannot be stored".to_owned(),
        _ => e.to_string(),
    };
    SeedFailure::Write {
        key: shown(key),
        message,
    }
}

/// The entries a plan seeds its map with: the file's first, then the
/// inline ones, so that inline entries win on a shared key (spec §11.1).
///
/// # Errors
///
/// The file cannot be read or is not a seed file; an inline value cannot
/// be converted.
pub fn seed_entries(
    plan: &ObjectPlan,
    base_dir: &Path,
) -> Result<Vec<(SeedValue, SeedValue)>, SeedFailure> {
    let mut entries = Vec::new();
    if let Some(file) = &plan.seed_file {
        let path = if Path::new(&file.text).is_absolute() {
            PathBuf::from(&file.text)
        } else {
            base_dir.join(&file.text)
        };
        let text = std::fs::read_to_string(&path).map_err(|source| SeedFailure::Read {
            path: path.clone(),
            source,
        })?;
        entries = seed::parse_file(&file.text, &text)
            .map_err(|source| SeedFailure::Parse { path, source })?;
    }
    for (key, value) in &plan.seed {
        let v = seed::convert_value(&value.value).map_err(|source| SeedFailure::Inline {
            key: key.display().to_owned(),
            source,
        })?;
        entries.push((SeedValue::Utf8(key.text.clone()), v));
    }
    Ok(entries)
}

/// Seeds a map that has just been created (BB-1). Returns the number of
/// entries written.
///
/// # Errors
///
/// The first failure; the caller destroys the map with the rest
/// (startup is aborted, exit 2).
pub fn seed_map(plan: &ObjectPlan, base_dir: &Path) -> Result<usize, SeedFailure> {
    if plan.seed.is_empty() && plan.seed_file.is_none() {
        return Ok(0);
    }
    let entries = seed_entries(plan, base_dir)?;
    let map = Map::open(&plan.physical.text).map_err(SeedFailure::Open)?;
    for (key, value) in &entries {
        let key = key_bytes(key).unwrap_or_default();
        write_value(&map, key, value, Write::Put).map_err(|e| write_failure(key, value, &e))?;
    }
    Ok(entries.len())
}

/// A stored key in the form a snapshot writes it.
#[must_use]
pub fn stored_key(key: &[u8]) -> SeedValue {
    match std::str::from_utf8(key) {
        Ok(s) => SeedValue::Utf8(s.to_owned()),
        Err(_) => SeedValue::Raw {
            type_name: type_name(Type::Obj),
            bytes: key.to_vec(),
        },
    }
}

/// A stored value in the form a snapshot writes it (spec §11.2): exactly
/// as stored, never re-parsed. `None` for a vector with a field that is
/// not UTF-8 text, which the document has no form for.
#[must_use]
pub fn stored_value(item: &ItemRef<'_>) -> Option<SeedValue> {
    if item.is_vector() {
        let names: Vec<(String, &[u8])> =
            item.fields.iter().map(|(t, b)| (type_name(t), b)).collect();
        let fields: Vec<(&str, &[u8])> = names.iter().map(|(n, b)| (n.as_str(), *b)).collect();
        snapshot::stored_vector(&fields)
    } else {
        let (ty, bytes) = item.fields.get(0)?;
        Some(snapshot::stored_item(&type_name(ty), bytes))
    }
}

/// What a scan found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Scanned {
    /// The entries, sorted by key so that two snapshots of the same
    /// content are the same text.
    pub entries: Vec<(SeedValue, SeedValue)>,
    /// Keys whose values have no form in the document (logged, skipped).
    pub skipped: Vec<String>,
}

/// Reads every entry whose key begins with `prefix`.
///
/// # Errors
///
/// libshr's status.
pub fn scan(map: &Map, prefix: &[u8]) -> Result<Scanned, shr::ShrError> {
    let mut buf = RecvBuf::new();
    let mut found: std::collections::BTreeMap<Vec<u8>, Option<SeedValue>> =
        std::collections::BTreeMap::new();
    let mut scan = map.scan(prefix);
    while let Some(entry) = scan.next(&mut buf)? {
        // A key seen twice (the index grew during the scan): the later
        // reading wins.
        let value = entry.value.as_ref().and_then(stored_value);
        found.insert(entry.key.to_vec(), value);
    }
    let mut out = Scanned::default();
    for (key, value) in found {
        match value {
            Some(v) => out.entries.push((stored_key(&key), v)),
            None => out.skipped.push(shown(&key)),
        }
    }
    Ok(out)
}

/// The snapshot document of a map, as text (spec §11.2).
///
/// # Errors
///
/// libshr's status.
pub fn snapshot_text(
    app: &str,
    object: &str,
    map: &Map,
    prefix: &[u8],
) -> Result<(String, Scanned), shr::ShrError> {
    let scanned = scan(map, prefix)?;
    let text = snapshot::write(&Snapshot {
        app: app.to_owned(),
        object: object.to_owned(),
        taken: Utc::now().rfc3339(),
        entries: scanned.entries.clone(),
    });
    Ok((text, scanned))
}

/// Writes `text` to `path` so that a reader never sees part of it: a
/// temporary file in the same directory, synced, then renamed.
///
/// # Errors
///
/// Any I/O error; the temporary file is removed.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Takes a snapshot of a map and writes it to `path` (BB-2). Returns the
/// number of entries written and the keys that were skipped.
///
/// # Errors
///
/// A message: the map cannot be opened or scanned, or the file cannot be
/// written.
pub fn snapshot_to(
    app: &str,
    object: &str,
    physical: &str,
    path: &Path,
) -> Result<(u64, Vec<String>), String> {
    let map = Map::open(physical).map_err(|e| format!("cannot open the map: {e}"))?;
    let (text, scanned) =
        snapshot_text(app, object, &map, b"").map_err(|e| format!("cannot scan the map: {e}"))?;
    write_atomic(path, &text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok((
        u64::try_from(scanned.entries.len()).unwrap_or(u64::MAX),
        scanned.skipped,
    ))
}

#[cfg(test)]
mod tests {
    use pinout_core::model::{ObjectId, Ownership};
    use pinout_core::objects::{MapOptions, ObjectKind, ObjectOptions};
    use pinout_core::vars::value::{Rendered, Tagged, Value};
    use shr::testing::ShmGuard;

    use super::*;

    fn plan(physical: &str) -> ObjectPlan {
        ObjectPlan {
            id: ObjectId(0),
            name: "board".to_owned(),
            kind: ObjectKind::Map,
            ownership: Ownership::Owned,
            physical: Rendered::plain(physical),
            persist: false,
            options: ObjectOptions::Map(MapOptions::default()),
            seed: Vec::new(),
            seed_file: None,
            snapshot: None,
        }
    }

    fn tagged(value: Value) -> Tagged {
        Tagged {
            value,
            secret: false,
            unknown: false,
        }
    }

    /// verifies: BB-1, BB-2; spec: §11.1, §11.2
    ///
    /// A map seeded from a file and inline entries holds every form of
    /// value; its snapshot, used as a seed file, gives a map whose
    /// snapshot has the same entries byte for byte.
    #[test]
    fn seed_snapshot_reseed_is_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let g = ShmGuard::new();
        let _m = Map::create(g.name(), 0).unwrap();
        std::fs::write(
            dir.path().join("seed.toml"),
            "format = 1\n[entries]\nproblem = \"old\"\nroster = [\"planner\", \"critic\"]\n\
             count = 3\nraw = { base64 = \"AAEC/w==\", type = \"SH_OBJ_T\" }\n",
        )
        .unwrap();
        let mut p = plan(g.name());
        p.seed_file = Some(Rendered::plain("seed.toml"));
        p.seed = vec![
            (
                Rendered::plain("problem"),
                tagged(Value::Str("sort the logs".to_owned())),
            ),
            (
                Rendered::plain("task/1"),
                tagged(Value::Table(
                    [
                        ("status".to_owned(), Value::Str("open".to_owned())),
                        ("budget".to_owned(), Value::Int(20)),
                    ]
                    .into_iter()
                    .collect(),
                )),
            ),
        ];
        assert_eq!(seed_map(&p, dir.path()).unwrap(), 6);

        let map = Map::open(g.name()).unwrap();
        let mut buf = RecvBuf::new();
        let got = map.get(b"problem", &mut buf).unwrap().unwrap();
        assert_eq!(got.value.bytes(), b"sort the logs", "inline wins");
        assert_eq!(got.value.ty, Type::Utf8);
        let got = map.get(b"task/1", &mut buf).unwrap().unwrap();
        assert_eq!(got.value.bytes(), br#"{"budget":20,"status":"open"}"#);
        let got = map.get(b"roster", &mut buf).unwrap().unwrap();
        assert!(got.value.is_vector());

        let first = dir.path().join("runs/one.json");
        let (n, skipped) = snapshot_to("app", "board", g.name(), &first).unwrap();
        assert_eq!((n, skipped.len()), (5, 0));
        let text = std::fs::read_to_string(&first).unwrap();
        let doc = snapshot::read(text.trim_end()).unwrap();
        assert_eq!((doc.app.as_str(), doc.object.as_str()), ("app", "board"));
        assert!(text.contains(r#"{"key":"raw","value":{"base64":"AAEC/w==","type":"SH_OBJ_T"}}"#));

        // Reseed a second map from the snapshot, and snapshot that.
        let g2 = ShmGuard::new();
        let _m2 = Map::create(g2.name(), 0).unwrap();
        let mut p2 = plan(g2.name());
        p2.seed_file = Some(Rendered::plain(first.to_str().unwrap()));
        assert_eq!(seed_map(&p2, dir.path()).unwrap(), 5);
        let second = dir.path().join("runs/two.json");
        snapshot_to("app", "board", g2.name(), &second).unwrap();
        let again = snapshot::read(std::fs::read_to_string(&second).unwrap().trim_end()).unwrap();
        assert_eq!(again.entries, doc.entries);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("runs"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 2, "no temporary file stays: {leftovers:?}");
    }

    /// verifies: BB-1; spec: §11.1
    #[test]
    fn a_seed_that_cannot_be_written_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let g = ShmGuard::new();
        let _m = Map::create(g.name(), 0).unwrap();
        let mut p = plan(g.name());
        p.seed = vec![(Rendered::plain("k"), tagged(Value::Str(String::new())))];
        let e = seed_map(&p, dir.path()).unwrap_err().to_string();
        assert!(e.contains("empty value"), "{e}");

        p.seed.clear();
        p.seed_file = Some(Rendered::plain("missing.toml"));
        let e = seed_map(&p, dir.path()).unwrap_err().to_string();
        assert!(e.contains("cannot read seed file"), "{e}");

        std::fs::write(dir.path().join("bad.json"), r#"{"format":2,"entries":[]}"#).unwrap();
        p.seed_file = Some(Rendered::plain("bad.json"));
        let e = seed_map(&p, dir.path()).unwrap_err().to_string();
        assert!(e.contains("newer"), "{e}");

        std::fs::write(
            dir.path().join("ty.json"),
            r#"{"entries":[{"key":"a","value":{"base64":"AA==","type":"SH_NOPE_T"}}]}"#,
        )
        .unwrap();
        p.seed_file = Some(Rendered::plain("ty.json"));
        let e = seed_map(&p, dir.path()).unwrap_err().to_string();
        assert!(e.contains("unknown type"), "{e}");
    }
}
