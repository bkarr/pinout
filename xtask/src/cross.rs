//! `cargo xtask cross`: the current pinout against the previous release
//! (TESTING 14).

use std::fs;
use std::path::{Path, PathBuf};

use crate::{run, run_env};

const RELEASES: &str = "https://github.com/bkarr/pinout/releases/download";

/// The tag in `tests/compat/previous-release`, and its lines
/// `<architecture> <SHA-256 sum>`.
pub fn pinned(root: &Path) -> Result<(String, Vec<(String, String)>), String> {
    let path = root.join("tests/compat/previous-release");
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    let tag = lines
        .next()
        .ok_or_else(|| format!("{}: no tag", path.display()))?;
    let sums = lines
        .filter_map(|l| l.split_once(' '))
        .map(|(arch, sum)| (arch.to_owned(), sum.trim().to_owned()))
        .collect();
    Ok((tag.to_owned(), sums))
}

/// Downloads the pinned release's archive for this architecture into
/// `target/previous`, unless it is there, checks its sum, and unpacks it.
fn fetch(root: &Path) -> Result<PathBuf, String> {
    let (tag, sums) = pinned(root)?;
    let arch = std::env::consts::ARCH;
    let sum = sums
        .iter()
        .find(|(a, _)| a == arch)
        .map(|(_, sum)| sum)
        .ok_or_else(|| format!("tests/compat/previous-release: no sum for {arch}"))?;
    let name = format!(
        "pinout-{}-{arch}-unknown-linux-musl",
        tag.trim_start_matches('v')
    );
    let archive = format!("{name}.tar.gz");
    let dir = root.join("target/previous");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // `sha256sum -c` reads the sum and the file name from a file.
    fs::write(
        dir.join(format!("{archive}.sha256")),
        format!("{sum}  {archive}\n"),
    )
    .map_err(|e| e.to_string())?;
    let check = format!("{archive}.sha256");
    if !dir.join(&archive).exists() || run(&dir, "sha256sum", &["-c", &check]).is_err() {
        let url = format!("{RELEASES}/{tag}/{archive}");
        run(
            &dir,
            "curl",
            &["-fsSL", "--retry", "3", "-o", &archive, &url],
        )?;
        run(&dir, "sha256sum", &["-c", &check])?;
    }
    let _ = fs::remove_dir_all(dir.join(&name));
    run(&dir, "tar", &["-xzf", &archive])?;
    Ok(dir.join(name))
}

pub fn cross(root: &Path, directory: Option<&str>) -> Result<(), String> {
    let previous = match directory {
        Some(d) => fs::canonicalize(d).map_err(|e| format!("{d}: {e}"))?,
        None => fetch(root)?,
    };
    run_env(
        root,
        "cargo",
        &[
            "test",
            "-p",
            "pinout",
            "--test",
            "it",
            "--",
            "--include-ignored",
            "cross::",
        ],
        &[("PINOUT_PREVIOUS", &previous.to_string_lossy())],
    )
}
