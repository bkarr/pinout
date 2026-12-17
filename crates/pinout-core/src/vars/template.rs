//! Templates (spec §4.6): `${a}`, `${a.b}`, `${a[0]}`, `${a.length}`,
//! `${pinout.env.X|default}`, `$$`, and a lone `$` that passes through.

use std::fmt;

/// One step of a reference path after its root.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Step {
    /// `.key`
    Key(String),
    /// `[i]`
    Index(usize),
}

/// A reference path: `root` then steps.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefPath {
    /// First identifier.
    pub root: String,
    /// The rest.
    pub steps: Vec<Step>,
}

impl RefPath {
    /// A path of just a root name.
    #[must_use]
    pub fn name(root: &str) -> Self {
        Self {
            root: root.to_owned(),
            steps: Vec::new(),
        }
    }

    /// The key of step `i`, if it is a `.key` step.
    #[must_use]
    pub fn key(&self, i: usize) -> Option<&str> {
        match self.steps.get(i) {
            Some(Step::Key(k)) => Some(k),
            _ => None,
        }
    }

    /// True for `pinout.env.NAME`.
    #[must_use]
    pub fn is_env(&self) -> bool {
        self.root == "pinout" && self.key(0) == Some("env")
    }
}

impl fmt::Display for RefPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.root)?;
        for s in &self.steps {
            match s {
                Step::Key(k) => write!(f, ".{k}")?,
                Step::Index(i) => write!(f, "[{i}]")?,
            }
        }
        Ok(())
    }
}

/// A `${…}` reference. Equality ignores `offset`.
#[derive(Debug, Clone)]
pub struct Ref {
    /// What it names.
    pub path: RefPath,
    /// Text after `|`, if any.
    pub default: Option<String>,
    /// Byte offset of the `$` in the template text.
    pub offset: usize,
}

impl PartialEq for Ref {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.default == other.default
    }
}

impl Eq for Ref {}

/// One segment of a template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seg {
    /// Literal text (already unescaped).
    Lit(String),
    /// A reference.
    Ref(Ref),
}

/// A parsed template.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Template {
    segs: Vec<Seg>,
}

/// A template syntax error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct TemplateError {
    /// Byte offset in the template text.
    pub offset: usize,
    /// What is wrong.
    pub message: String,
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// True if `s` matches `[A-Za-z_][A-Za-z0-9_]*`.
#[must_use]
pub fn is_ident(s: &str) -> bool {
    let b = s.as_bytes();
    b.first().is_some_and(|c| is_ident_start(*c)) && b.iter().all(|c| is_ident_char(*c))
}

/// Parses a reference path starting at `pos`. Returns the path and the
/// position after it.
pub(crate) fn parse_path(text: &str, pos: usize) -> Result<(RefPath, usize), TemplateError> {
    let b = text.as_bytes();
    let err = |offset: usize, m: &str| TemplateError {
        offset,
        message: m.to_owned(),
    };
    let ident = |start: usize| -> Result<(String, usize), TemplateError> {
        let mut i = start;
        if !b.get(i).is_some_and(|c| is_ident_start(*c)) {
            return Err(err(start, "expected a name"));
        }
        while b.get(i).is_some_and(|c| is_ident_char(*c)) {
            i = i.saturating_add(1);
        }
        Ok((text.get(start..i).unwrap_or_default().to_owned(), i))
    };
    let (root, mut i) = ident(pos)?;
    let mut steps = Vec::new();
    loop {
        match b.get(i) {
            Some(b'.') => {
                let (k, n) = ident(i.saturating_add(1))?;
                steps.push(Step::Key(k));
                i = n;
            }
            Some(b'[') => {
                let start = i.saturating_add(1);
                let mut j = start;
                while b.get(j).is_some_and(u8::is_ascii_digit) {
                    j = j.saturating_add(1);
                }
                if j == start {
                    return Err(err(start, "expected an index"));
                }
                if b.get(j) != Some(&b']') {
                    return Err(err(j, "expected `]`"));
                }
                let n = text
                    .get(start..j)
                    .and_then(|d| d.parse::<usize>().ok())
                    .ok_or_else(|| err(start, "index too large"))?;
                steps.push(Step::Index(n));
                i = j.saturating_add(1);
            }
            _ => break,
        }
    }
    Ok((RefPath { root, steps }, i))
}

impl Template {
    /// Parses template text.
    pub fn parse(text: &str) -> Result<Self, TemplateError> {
        let b = text.as_bytes();
        let mut segs: Vec<Seg> = Vec::new();
        let mut lit = String::new();
        let mut i = 0usize;
        let mut run = 0usize; // start of the pending literal run
        while let Some(&c) = b.get(i) {
            if c != b'$' {
                i = i.saturating_add(1);
                continue;
            }
            lit.push_str(text.get(run..i).unwrap_or_default());
            match b.get(i.saturating_add(1)) {
                Some(b'$') => {
                    lit.push('$');
                    i = i.saturating_add(2);
                }
                Some(b'{') => {
                    let (path, after) = parse_path(text, i.saturating_add(2))?;
                    let (default, end) = match b.get(after) {
                        Some(b'}') => (None, after),
                        Some(b'|') => {
                            let dstart = after.saturating_add(1);
                            let rest = text.get(dstart..).unwrap_or_default();
                            let len = rest.find('}').ok_or_else(|| TemplateError {
                                offset: i,
                                message: "`${` without a closing `}`".to_owned(),
                            })?;
                            let dend = dstart.saturating_add(len);
                            (
                                Some(text.get(dstart..dend).unwrap_or_default().to_owned()),
                                dend,
                            )
                        }
                        Some(_) => {
                            return Err(TemplateError {
                                offset: after,
                                message: "expected `}`, `.`, `[` or `|` in reference".to_owned(),
                            });
                        }
                        None => {
                            return Err(TemplateError {
                                offset: i,
                                message: "`${` without a closing `}`".to_owned(),
                            });
                        }
                    };
                    if !lit.is_empty() {
                        segs.push(Seg::Lit(std::mem::take(&mut lit)));
                    }
                    segs.push(Seg::Ref(Ref {
                        path,
                        default,
                        offset: i,
                    }));
                    i = end.saturating_add(1);
                }
                _ => {
                    lit.push('$');
                    i = i.saturating_add(1);
                }
            }
            run = i;
        }
        lit.push_str(text.get(run..).unwrap_or_default());
        if !lit.is_empty() {
            segs.push(Seg::Lit(lit));
        }
        Ok(Self { segs })
    }

    /// A template of literal text only.
    #[must_use]
    pub fn literal(text: &str) -> Self {
        if text.is_empty() {
            Self::default()
        } else {
            Self {
                segs: vec![Seg::Lit(text.to_owned())],
            }
        }
    }

    /// The segments.
    #[must_use]
    pub fn segs(&self) -> &[Seg] {
        &self.segs
    }

    /// The references, in order.
    pub fn refs(&self) -> impl Iterator<Item = &Ref> {
        self.segs.iter().filter_map(|s| match s {
            Seg::Ref(r) => Some(r),
            Seg::Lit(_) => None,
        })
    }

    /// The text, if the template has no references.
    #[must_use]
    pub fn as_literal(&self) -> Option<&str> {
        match self.segs.as_slice() {
            [] => Some(""),
            [Seg::Lit(s)] => Some(s),
            _ => None,
        }
    }

    /// The reference, if the template is exactly one reference.
    #[must_use]
    pub fn as_single_ref(&self) -> Option<&Ref> {
        match self.segs.as_slice() {
            [Seg::Ref(r)] => Some(r),
            _ => None,
        }
    }
}

/// Prints the canonical text form: every literal `$` is written `$$`, so
/// `parse(print(t)) == t`.
impl fmt::Display for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for s in &self.segs {
            match s {
                Seg::Lit(l) => f.write_str(&l.replace('$', "$$"))?,
                Seg::Ref(r) => {
                    write!(f, "${{{}", r.path)?;
                    if let Some(d) = &r.default {
                        write!(f, "|{d}")?;
                    }
                    f.write_str("}")?;
                }
            }
        }
        Ok(())
    }
}
