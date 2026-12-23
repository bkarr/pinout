# Releasing pinout

A release is a git tag `v<version>` and a GitHub release with one archive
per architecture: a static (musl) build for x86_64 and one for aarch64,
each with its SHA-256 sum. `.github/workflows/release.yml` makes it from
the tag; nothing is uploaded by hand.

## What a release archive holds

`pinout-<version>-<target>.tar.gz`, where the target is
`x86_64-unknown-linux-musl` or `aarch64-unknown-linux-musl`, unpacks to a
directory of the same name:

| File | |
|---|---|
| `pinout` | the binary: static, libshr linked in (NF-1a, NF-2a) |
| `README.md`, `CHANGELOG.md`, `docs/GUIDE.md`, `docs/CONFIG.md` | |
| `LICENSE-MIT`, `LICENSE-APACHE` | pinout's licence, either at your option |
| `LICENSE-libshr` | libshr's licence (MIT); libshr is linked into the binary |
| `THIRD-PARTY-LICENSES.md` | every Rust package compiled into the binary, its SPDX licence and its licence files |
| `schemas/config.schema.json`, `schemas/status.schema.json`, `schemas/describe.schema.json` | what `pinout schema config`, `status` and `describe` print |
| `examples/systemd/` | the example units (H-8a) |

`cargo xtask dist` makes it, here or in CI. It builds the release binary
with `--locked`, and refuses to package it when:

- the binary names a program interpreter (it is not static);
- `pinout --version` does not report the workspace version;
- a package compiled into the binary has a licence outside the allowed
  list in `xtask/src/dist.rs`. They are all permissive, except MPL-2.0,
  which is copyleft per file only. A new licence is a decision for a
  person: add it to the list, or drop the package.

The archive's entries are in name order and owned by root, so its contents
do not depend on who built it.

The build must run on musl. On a glibc host, use the Alpine image as CI
does; `CARGO_TARGET_DIR` keeps the musl build (and the libshr built for it)
apart from the host's:

```sh
podman run --rm --shm-size=1g -v "$PWD":/w:Z -w /w \
  -e CARGO_TARGET_DIR=/w/target/alpine rust:alpine sh -euc '
    apk add --no-cache bash file gcc git linux-headers make musl-dev tar
    cargo xtask libshr
    LIBSHR_DIR=/w/target/alpine/libshr LIBATOMIC_DIR=/usr/lib cargo xtask dist
  '
ls target/alpine/dist/
```

The `musl` job of CI runs `cargo xtask dist` on every push, so a change
that breaks the packaging fails there, not on the day of a release.

## Making a release

1. **Choose the version.** Until 1.0, interfaces may still change
   (CHANGELOG.md says which); a version with a suffix, such as
   `0.2.0-rc.1`, is published as a pre-release.
2. **Set it** in `[workspace.package]` of `Cargo.toml`. The crates depend
   on each other with `version = "0.1.0"` requirements; a new minor
   version before 1.0 (0.2.0) needs them raised too, or the build fails.
   Build once so that `Cargo.lock` follows.
3. **Write the changelog.** Rename `## Unreleased` in CHANGELOG.md to
   `## <version> (<date>)`, for example `## 0.1.0 (2027-01-15)`, and start
   a new `## Unreleased` above it. The section becomes the text of the
   GitHub release, so it is written for people who use pinout.
4. **Commit and push** to `master`, and wait for CI to pass.
5. **Rehearse** (optional): run the `release` workflow by hand (Actions,
   release, Run workflow) on `master`, with **tag** left empty. It runs
   the gate and builds both archives, and publishes nothing.
6. **Tag and push the tag:**

   ```sh
   git tag -a v0.1.0 -m "pinout 0.1.0"
   git push origin v0.1.0
   ```

   Or, from the browser, for a client that does not push tags (GitHub
   Desktop pushes only the tags it made itself): Actions, release, Run
   workflow, on `master`, with **tag** `v0.1.0`. The run checks the tag
   as below, creates it on the commit it runs on, and goes on as if the
   tag had been pushed. Do not make the tag on the "Draft a new release"
   page instead: that release would be in the workflow's way.

The workflow then (by hand, with a tag, it creates the tag after step 2):

1. runs the gate on the tagged commit (all of `ci.yml`);
2. checks the tag (`cargo xtask release-check <tag>`): it must be
   `v` and the workspace version, and CHANGELOG.md must have a non-empty
   section for that version, and
   `tests/compat/previous-release` must name the release before it;
3. creates a draft GitHub release, with the changelog section as its text
   (`cargo xtask release-notes <version>`);
4. builds the archive natively on an x86_64 and an aarch64 runner, in the
   `rust:alpine` image, and attaches each archive and its `.sha256`;
5. publishes the release.

If a step fails, nothing is published: fix the cause, delete the draft
release and the tag (`git push --delete origin v0.1.0`, `git tag -d
v0.1.0`), and tag again.

After the release, name it in `tests/compat/previous-release`, with the
sums from its two `.sha256` files, and run `cargo xtask cross`: the next
version is tested against it (TESTING §14). `release-check` refuses the
next release until that is done.

## Using a release

```sh
sha256sum -c pinout-0.1.0-x86_64-unknown-linux-musl.tar.gz.sha256
tar -xzf pinout-0.1.0-x86_64-unknown-linux-musl.tar.gz
pinout-0.1.0-x86_64-unknown-linux-musl/pinout --version
```

The binary needs Linux 5.3 or later (NF-1) and nothing else from the
system: no particular glibc, and no libshr installed.

## Not done yet

- The archives are not signed, and have no build provenance attestation;
  the SHA-256 sums guard against a damaged download, not a forged one.
- The release pipeline of TESTING §13.1 is not built: no 24-hour soak,
  kernel matrix (5.4, current LTS, latest) or distribution matrix runs
  before a release. A release is gated by the same checks as a push.
- There are no glibc builds, distribution packages, or crates on
  crates.io. The static build runs on any distribution.
