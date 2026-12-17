//! Item types and open modes.

use core::fmt;

use crate::sys;

/// The type tag libshr stores with an item and with each field of a vector
/// item (`sh_type_e`).
///
/// libshr does not interpret the tag; it is a convention between writers
/// and readers. A tag written by another program may be a value this crate
/// has no name for, which is kept as [`Type::Other`] so that an item can be
/// forwarded unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Type {
    /// A tuple of fields of several types (`SH_TUPLE_T`). Valid for a
    /// vector item as a whole, not for one field of it.
    Tuple,
    /// Unspecified bytes (`SH_OBJ_T`).
    Obj,
    /// An integer whose width is its length (`SH_INTEGER_T`).
    Integer,
    /// A floating-point number whose width is its length (`SH_FLOAT_T`).
    Float,
    /// An ASCII string (`SH_ASCII_T`).
    Ascii,
    /// A UTF-8 string (`SH_UTF8_T`).
    Utf8,
    /// Key/value pairs (`SH_DICT_T`).
    Dict,
    /// JSON text (`SH_JSON_T`).
    Json,
    /// XML text (`SH_XML_T`).
    Xml,
    /// A tag with no name in libshr's header.
    Other(u32),
}

impl Type {
    /// The type for a raw `sh_type_e` value.
    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            sys::SH_TUPLE_T => Self::Tuple,
            sys::SH_OBJ_T => Self::Obj,
            sys::SH_INTEGER_T => Self::Integer,
            sys::SH_FLOAT_T => Self::Float,
            sys::SH_ASCII_T => Self::Ascii,
            sys::SH_UTF8_T => Self::Utf8,
            sys::SH_DICT_T => Self::Dict,
            sys::SH_JSON_T => Self::Json,
            sys::SH_XML_T => Self::Xml,
            other => Self::Other(other),
        }
    }

    /// The raw `sh_type_e` value.
    #[must_use]
    pub const fn as_raw(self) -> u32 {
        match self {
            Self::Tuple => sys::SH_TUPLE_T,
            Self::Obj => sys::SH_OBJ_T,
            Self::Integer => sys::SH_INTEGER_T,
            Self::Float => sys::SH_FLOAT_T,
            Self::Ascii => sys::SH_ASCII_T,
            Self::Utf8 => sys::SH_UTF8_T,
            Self::Dict => sys::SH_DICT_T,
            Self::Json => sys::SH_JSON_T,
            Self::Xml => sys::SH_XML_T,
            Self::Other(raw) => raw,
        }
    }

    /// The short lower-case name: `tuple`, `obj`, `integer`, `float`,
    /// `ascii`, `utf8`, `dict`, `json`, `xml`; `other` for an unnamed tag.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Tuple => "tuple",
            Self::Obj => "obj",
            Self::Integer => "integer",
            Self::Float => "float",
            Self::Ascii => "ascii",
            Self::Utf8 => "utf8",
            Self::Dict => "dict",
            Self::Json => "json",
            Self::Xml => "xml",
            Self::Other(_) => "other",
        }
    }

    /// Parses a type name, ignoring case: the short name (`utf8`) or the C
    /// name (`SH_UTF8_T`). `Other` has no name to parse.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        let short = lower
            .strip_prefix("sh_")
            .and_then(|s| s.strip_suffix("_t"))
            .unwrap_or(lower.as_str());
        Some(match short {
            "tuple" => Self::Tuple,
            "obj" => Self::Obj,
            "integer" => Self::Integer,
            "float" => Self::Float,
            "ascii" => Self::Ascii,
            "utf8" => Self::Utf8,
            "dict" => Self::Dict,
            "json" => Self::Json,
            "xml" => Self::Xml,
            _ => return None,
        })
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Other(raw) => write!(f, "other({raw})"),
            named => f.write_str(named.name()),
        }
    }
}

/// What a queue handle may do (`sq_mode_e`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Neither add nor remove: counting, settings and metrics only.
    Immutable,
    /// Remove items.
    Read,
    /// Add items.
    Write,
    /// Add and remove items.
    ReadWrite,
}

impl Mode {
    pub(crate) const fn as_raw(self) -> sys::sq_mode_e {
        match self {
            Self::Immutable => sys::SQ_IMMUTABLE,
            Self::Read => sys::SQ_READ_ONLY,
            Self::Write => sys::SQ_WRITE_ONLY,
            Self::ReadWrite => sys::SQ_READWRITE,
        }
    }

    /// True if the handle may add items.
    #[must_use]
    pub const fn can_write(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }

    /// True if the handle may remove items.
    #[must_use]
    pub const fn can_read(self) -> bool {
        matches!(self, Self::Read | Self::ReadWrite)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_raw_round_trip() {
        for raw in 0..=20 {
            assert_eq!(Type::from_raw(raw).as_raw(), raw);
        }
        assert_eq!(Type::from_raw(5), Type::Utf8);
        assert_eq!(Type::from_raw(99), Type::Other(99));
    }

    #[test]
    fn type_names() {
        for raw in 0..=8 {
            let t = Type::from_raw(raw);
            assert_eq!(Type::from_name(t.name()), Some(t));
        }
        assert_eq!(Type::from_name("SH_UTF8_T"), Some(Type::Utf8));
        assert_eq!(Type::from_name("Json"), Some(Type::Json));
        assert_eq!(Type::from_name("other"), None);
        assert_eq!(Type::Other(42).to_string(), "other(42)");
        assert_eq!(Type::Utf8.to_string(), "utf8");
    }

    #[test]
    fn mode_bits() {
        assert!(Mode::ReadWrite.can_read() && Mode::ReadWrite.can_write());
        assert!(Mode::Read.can_read() && !Mode::Read.can_write());
        assert!(!Mode::Write.can_read() && Mode::Write.can_write());
        assert!(!Mode::Immutable.can_read() && !Mode::Immutable.can_write());
    }
}
