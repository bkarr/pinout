//! Release packaging (docs/RELEASING.md).
//!
//! - `dist` builds the release binary, checks that it is static (NF-1a)
//!   and reports the workspace version, and writes
//!   `target/dist/pinout-<version>-<target>.tar.gz` and its `.sha256`.
//!   The archive holds the binary, the licences (pinout's, libshr's, and
//!   every crate compiled into the binary), the JSON Schemas the binary
//!   prints, the guide, the example systemd units, the README and the
//!   changelog.
//! - `release-check <tag>`: the tag is `v<version>` of the workspace,
//!   CHANGELOG.md has a section for that version, and
//!   `tests/compat/previous-release` names the release before it.
//! - `release-notes <version>` prints that section.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// Licences a crate compiled into the binary may carry. Each is
/// permissive, or (MPL-2.0) copyleft at the level of the file only;
/// anything else stops the release until someone decides.
const ALLOWED_LICENCES: &[&str] = &[
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "CC0-1.0",
    "ISC",
    "LLVM-exception",
    "MIT",
    "MPL-2.0",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "Unlicense",
    "Zlib",
];

fn output(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.output().map_err(|e| format!("{cmd:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{cmd:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

fn metadata(root: &Path, args: &[&str]) -> Result<Value, String> {
    let text = output(
        Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--locked"])
            .args(args)
            .current_dir(root),
    )?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// The version of the `pinout` package.
fn version(root: &Path) -> Result<String, String> {
    let meta = metadata(root, &["--no-deps"])?;
    meta["packages"]
        .as_array()
        .and_then(|p| p.iter().find(|p| p["name"] == "pinout"))
        .and_then(|p| p["version"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| "no `pinout` package".to_owned())
}

/// The target the release build is for: the host's.
fn host_target() -> Result<String, String> {
    let text = output(Command::new("rustc").arg("-vV"))?;
    text.lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(str::to_owned)
        .ok_or_else(|| "rustc -vV: no host line".to_owned())
}

/// An ELF file has no program interpreter, so the kernel runs it without
/// a dynamic loader: a static or static-pie executable.
fn check_static(bin: &Path) -> Result<(), String> {
    let bytes = fs::read(bin).map_err(|e| format!("{}: {e}", bin.display()))?;
    let u16_at = |at: usize| {
        bytes
            .get(at..at + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_at = |at: usize| {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let u64_at = |at: usize| {
        bytes.get(at..at + 8).map(|b| {
            let mut a = [0u8; 8];
            a.copy_from_slice(b);
            u64::from_le_bytes(a)
        })
    };
    // ELF64, little-endian: x86_64 and aarch64.
    if bytes.get(0..6) != Some(&[0x7f, b'E', b'L', b'F', 2, 1][..]) {
        return Err(format!("{}: not a little-endian ELF64 file", bin.display()));
    }
    let bad = || format!("{}: truncated ELF header", bin.display());
    let phoff = usize::try_from(u64_at(0x20).ok_or_else(bad)?).map_err(|e| e.to_string())?;
    let phentsize = usize::from(u16_at(0x36).ok_or_else(bad)?);
    let phnum = usize::from(u16_at(0x38).ok_or_else(bad)?);
    const PT_INTERP: u32 = 3;
    for i in 0..phnum {
        let ty = u32_at(phoff + i * phentsize).ok_or_else(bad)?;
        if ty == PT_INTERP {
            return Err(format!(
                "{} is dynamically linked (it names a program interpreter); \
                 build the release on musl (docs/RELEASING.md)",
                bin.display()
            ));
        }
    }
    Ok(())
}

/// The directory libshr was built in, for its licence.
fn libshr_dir(root: &Path) -> PathBuf {
    std::env::var_os("LIBSHR_DIR").map_or_else(|| root.join("target/libshr"), PathBuf::from)
}

fn is_licence_file(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "LICENSE",
        "LICENCE",
        "COPYING",
        "NOTICE",
        "UNLICENSE",
        "COPYRIGHT",
    ]
    .iter()
    .any(|p| upper.starts_with(p))
}

/// The SPDX identifiers of a licence expression.
fn licence_ids(expr: &str) -> Vec<&str> {
    expr.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == '/')
        .filter(|t| !t.is_empty() && !matches!(*t, "OR" | "AND" | "WITH"))
        .collect()
}

/// The text of THIRD-PARTY-LICENSES.md: every package outside the
/// workspace that the `pinout` binary is compiled from (normal
/// dependencies, followed from `pinout`; build and dev dependencies do
/// not end up in the binary), with its licence files.
pub fn third_party(root: &Path, target: &str) -> Result<String, String> {
    let meta = metadata(root, &["--filter-platform", target])?;
    let packages: BTreeMap<&str, &Value> = meta["packages"]
        .as_array()
        .ok_or("cargo metadata: no packages")?
        .iter()
        .filter_map(|p| Some((p["id"].as_str()?, p)))
        .collect();
    let nodes: BTreeMap<&str, &Value> = meta["resolve"]["nodes"]
        .as_array()
        .ok_or("cargo metadata: no resolve graph")?
        .iter()
        .filter_map(|n| Some((n["id"].as_str()?, n)))
        .collect();
    let start = packages
        .iter()
        .find(|(_, p)| p["name"] == "pinout" && p["source"].is_null())
        .map(|(id, _)| *id)
        .ok_or("no `pinout` package")?;
    let mut seen = BTreeSet::from([start]);
    let mut queue = VecDeque::from([start]);
    while let Some(id) = queue.pop_front() {
        let Some(node) = nodes.get(id) else { continue };
        for dep in node["deps"].as_array().into_iter().flatten() {
            let normal = dep["dep_kinds"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|k| k["kind"].is_null());
            if let (true, Some(pkg)) = (normal, dep["pkg"].as_str()) {
                if seen.insert(pkg) {
                    queue.push_back(pkg);
                }
            }
        }
    }
    let mut out = String::from(
        "# Third-party licences\n\n\
         The `pinout` binary is compiled from the Rust packages below, and is\n\
         statically linked with libshr (`LICENSE-libshr`). Each package's licence\n\
         is given as its SPDX expression, followed by the licence files it ships.\n",
    );
    let mut refused = Vec::new();
    let mut rows: Vec<(&str, &str, &Value)> = seen
        .iter()
        .filter_map(|id| packages.get(id).copied())
        .filter(|p| !p["source"].is_null())
        .filter_map(|p| Some((p["name"].as_str()?, p["version"].as_str()?, p)))
        .collect();
    rows.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    for (name, version, p) in rows {
        let expr = p["license"].as_str().unwrap_or("");
        if expr.is_empty()
            || licence_ids(expr)
                .iter()
                .any(|id| !ALLOWED_LICENCES.contains(id))
        {
            refused.push(format!("{name} {version}: `{expr}`"));
        }
        out.push_str(&format!("\n## {name} {version}\n\nLicence: `{expr}`\n"));
        if let Some(repo) = p["repository"].as_str() {
            out.push_str(&format!("Source: {repo}\n"));
        }
        let dir = Path::new(p["manifest_path"].as_str().unwrap_or("")).parent();
        let mut files: Vec<PathBuf> = dir
            .and_then(|d| fs::read_dir(d).ok())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|f| {
                f.is_file()
                    && f.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(is_licence_file)
            })
            .collect();
        files.sort();
        if files.is_empty() {
            out.push_str(
                "\nThe package ships no licence file; its licence is the expression above.\n",
            );
        }
        for f in files {
            let text = fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))?;
            let file = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            out.push_str(&format!(
                "\n### {file}\n\n```text\n{}\n```\n",
                text.trim_end()
            ));
        }
    }
    if !refused.is_empty() {
        return Err(format!(
            "licences not on the allowed list (xtask/src/dist.rs):\n  {}",
            refused.join("\n  ")
        ));
    }
    Ok(out)
}

fn copy(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    fs::copy(from, to)
        .map(|_| ())
        .map_err(|e| format!("{} -> {}: {e}", from.display(), to.display()))
}

pub fn dist(root: &Path) -> Result<(), String> {
    let version = version(root)?;
    let target = host_target()?;
    crate::run(
        root,
        "cargo",
        &["build", "--release", "--locked", "-p", "pinout"],
    )?;
    let target_dir =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let bin = target_dir.join("release/pinout");
    check_static(&bin)?;
    let shown = output(Command::new(&bin).arg("--version"))?;
    let expected = format!("pinout {version} (libshr ");
    if !shown.starts_with(&expected) {
        return Err(format!(
            "`pinout --version` says `{}`, not `{expected}…`",
            shown.trim()
        ));
    }
    let name = format!("pinout-{version}-{target}");
    let dist = target_dir.join("dist");
    let stage = dist.join(&name);
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage).map_err(|e| e.to_string())?;

    copy(&bin, &stage.join("pinout"))?;
    for file in ["README.md", "CHANGELOG.md", "LICENSE-MIT", "LICENSE-APACHE"] {
        copy(&root.join(file), &stage.join(file))?;
    }
    copy(&root.join("docs/GUIDE.md"), &stage.join("docs/GUIDE.md"))?;
    copy(&root.join("docs/CONFIG.md"), &stage.join("docs/CONFIG.md"))?;
    let libshr = libshr_dir(root).join("LICENSE");
    copy(&libshr, &stage.join("LICENSE-libshr"))?;
    let units = root.join("examples/systemd");
    for entry in fs::read_dir(&units).map_err(|e| format!("{}: {e}", units.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if let (true, Some(file)) = (path.is_file(), path.file_name()) {
            copy(&path, &stage.join("examples/systemd").join(file))?;
        }
    }
    for kind in ["config", "status", "describe", "list"] {
        let schema = output(Command::new(&bin).args(["schema", kind]))?;
        let file = stage.join(format!("schemas/{kind}.schema.json"));
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        fs::write(&file, schema).map_err(|e| format!("{}: {e}", file.display()))?;
    }
    fs::write(
        stage.join("THIRD-PARTY-LICENSES.md"),
        third_party(root, &target)?,
    )
    .map_err(|e| e.to_string())?;

    // GNU tar: entries in name order, owned by root, so the archive does
    // not depend on who built it.
    let archive = format!("{name}.tar.gz");
    crate::run(
        &dist,
        "tar",
        &[
            "--sort=name",
            "--owner=0",
            "--group=0",
            "--numeric-owner",
            "-czf",
            &archive,
            &name,
        ],
    )?;
    let sum = output(Command::new("sha256sum").arg(&archive).current_dir(&dist))?;
    fs::write(dist.join(format!("{archive}.sha256")), sum).map_err(|e| e.to_string())?;
    eprintln!("==> {}", dist.join(&archive).display());
    Ok(())
}

/// The section of CHANGELOG.md for `version`: from its `## <version>`
/// heading to the next `## ` heading.
fn changelog_section(root: &Path, version: &str) -> Result<String, String> {
    let text =
        fs::read_to_string(root.join("CHANGELOG.md")).map_err(|e| format!("CHANGELOG.md: {e}"))?;
    let is_heading = |l: &str| {
        l.strip_prefix("## ")
            .is_some_and(|rest| rest == version || rest.starts_with(&format!("{version} ")))
    };
    let mut lines = text.lines().skip_while(|l| !is_heading(l));
    if lines.next().is_none() {
        return Err(format!(
            "CHANGELOG.md has no `## {version}` section (docs/RELEASING.md)"
        ));
    }
    let body: Vec<&str> = lines.take_while(|l| !l.starts_with("## ")).collect();
    Ok(body.join("\n").trim().to_owned())
}

/// The version whose section follows that of `version` in CHANGELOG.md:
/// the release before it.
fn previous_version(root: &Path, version: &str) -> Result<String, String> {
    let text =
        fs::read_to_string(root.join("CHANGELOG.md")).map_err(|e| format!("CHANGELOG.md: {e}"))?;
    text.lines()
        .filter_map(|l| l.strip_prefix("## ")?.split_whitespace().next())
        .skip_while(|v| *v != version)
        .nth(1)
        .map(str::to_owned)
        .ok_or_else(|| format!("CHANGELOG.md: no release before {version}"))
}

pub fn release_check(root: &Path, tag: &str) -> Result<(), String> {
    let version = version(root)?;
    if tag != format!("v{version}") {
        return Err(format!(
            "the tag `{tag}` is not `v{version}`, the workspace version"
        ));
    }
    if changelog_section(root, &version)?.is_empty() {
        return Err(format!("CHANGELOG.md: the `## {version}` section is empty"));
    }
    let (previous, _) = crate::cross::pinned(root)?;
    let before = previous_version(root, &version)?;
    if previous != format!("v{before}") {
        return Err(format!(
            "tests/compat/previous-release names {previous}, but CHANGELOG.md has {before} \
             before {version}: update it, and run `cargo xtask cross`"
        ));
    }
    eprintln!("==> {tag}: the workspace version, with a changelog section");
    Ok(())
}

pub fn release_notes(root: &Path, version: &str) -> Result<(), String> {
    println!("{}", changelog_section(root, version)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn licence_expressions_split_into_ids() {
        assert_eq!(licence_ids("MIT OR Apache-2.0"), ["MIT", "Apache-2.0"]);
        assert_eq!(
            licence_ids("(MIT OR Apache-2.0) AND Unicode-3.0"),
            ["MIT", "Apache-2.0", "Unicode-3.0"]
        );
        assert_eq!(
            licence_ids("Apache-2.0 WITH LLVM-exception"),
            ["Apache-2.0", "LLVM-exception"]
        );
        assert_eq!(licence_ids("MIT/Apache-2.0"), ["MIT", "Apache-2.0"]);
    }
}
