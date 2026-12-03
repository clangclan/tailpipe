# GitHub Release Updates Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Installed Tailpipe finds a newer signed GitHub release, and one click downloads, verifies and installs it, then restarts.

**Architecture:**
- `src/update.rs` (platform-neutral) owns these pieces:
  - the release manifest
  - Ed25519 signing and verification
  - fetching the manifest over HTTPS with `ureq`, with no GitHub API
  - downloading and checking the exes
  - the staging folders
- `src/gui/updater.rs` runs the checks on a background thread and drives the one-click flow from the top bar.
- Installing reuses the existing elevated path: the downloaded exe runs `admin install --plan` with `update_plan()`.
- `examples/release-sign.rs` and `tools/release.ps1` publish releases from this PC.

**Tech Stack:** Rust 2024, ureq 3 (rustls, win-system-proxy), ed25519-dalek 2, sha2, egui 0.36 / egui_kittest.

**Spec:** `docs/superpowers/specs/2026-12-04-release-updates-design.md`

## Global Constraints

- GUI strings are Korean in polite 합니다체. CLI, log and error-chain strings are English.
- Signed bytes are `SIGN_CONTEXT` (`b"Tailpipe update v1\0"`) followed by the exact bytes of `tailpipe-update.json`. The signature file holds 128 lowercase hex characters.
- Asset names: `tailpipe.exe`, `tailpipe-cli.exe`, `tailpipe-update.json`, `tailpipe-update.json.sig`. The tag is `v<version>`.
- URLs: `{base}/latest/download/tailpipe-update.json`, and `{base}/download/v{version}/{name}` for everything else. `base` = `https://github.com/clangclan/tailpipe/releases`.
- Size limits: manifest and signature 64 KiB; each exe at most 256 MiB, and exactly its manifest size.
- Check only when the GUI runs as the installed copy. Check 5 s after start, then every 6 h. A failed check only writes a log line.
- Staging folder is `%LOCALAPPDATA%\Tailpipe\update\<version>\`. Remove it after the install ends, and remove stale ones at start.
- Every test command runs under `timeout`.

## Review Focus

1. Manifest version with path characters (`../`, `\`, `/`) must be rejected before it is used in a URL or a folder name.
2. A truncated download, or one larger than its manifest size, must fail without leaving a usable `tailpipe.exe` in staging.
3. A signature made by another key, over the same bytes without the context, or over bytes with one byte changed, must be refused.
4. While a transfer is running, the update button must not start an install.
5. Declining UAC must leave the app usable, with the button available again.

---

### Task 1: Updater core (`src/update.rs`, worktree `tailpipe-wt-core`, branch `updater-core`)

**Files:**
- Modify: `src/update.rs` (bodies for the committed interface), `src/install.rs` (move `version_newer` and `version_parts` here and `pub use crate::update::version_newer;` there, keeping its tests passing)
- Create: `tests/update_http.rs`, `examples/release-sign.rs`

**Interfaces:**
- Produces: exactly the signatures already in `src/update.rs` (commit 25c6796). Do not change them.
- `verify` rejects each of the following:
  - a bad signature or a signature hex that is not 128 characters
  - JSON that fails to parse
  - a `version` that is not `[0-9]+(\.[0-9]+)*` with an optional `-`/`+` suffix of `[0-9A-Za-z.-]`
  - an unknown name, a duplicate name, or a missing `tailpipe.exe`
  - `size > MAX_EXE`
  - `sha256` that is not 64 lowercase hex characters
- `check(src, current)` does the following:
  1. GET `latest_url(MANIFEST)`, capped at MAX_MANIFEST.
  2. Parse the version without verifying, and validate it.
  3. GET `file_url(version, SIGNATURE)`.
  4. `verify(&src.key, …)`.
  5. Return `Some` only if `version_newer(m.version, current)`.
- `download` does the following:
  1. Create `dir` fresh.
  2. Write each file to `<name>.part` while hashing it, and stop past its manifest size.
  3. Rename the file only when its size and hash match.
  4. On any error, or on `cancel`, remove `dir`.
- `staging_root()` is `%LOCALAPPDATA%\Tailpipe\update` on Windows and `None` elsewhere.
- Every HTTP request sends `User-Agent: tailpipe/<CARGO_PKG_VERSION>` and uses a 30 s connect/read timeout.
- `examples/release-sign.rs` has three subcommands:
  - `keygen --out <file>`: 32 random bytes from getrandom, written as hex. It refuses to overwrite an existing file and prints the public key as a Rust `[u8; 32]` literal.
  - `sign --key <file> --version <v> --out <dir> <exe>...`: writes the manifest and signature into `<dir>`, copies the exes there, and exits non-zero unless the key's public half equals `tailpipe::update::RELEASE_KEY`. With `--allow-test-key` it skips that check, for tests.
  - `pubkey --key <file>`.

- [ ] **Step 1: Write unit tests in `src/update.rs`**
  - `sign_then_verify_round_trips`
  - `verify_refuses_other_key`
  - `verify_refuses_changed_byte`
  - `verify_refuses_signature_without_context`
  - `verify_refuses_bad_version`: inputs `"../1"`, `"1/2"`, `"1.0\\x"`, `""`
  - `verify_refuses_unknown_or_duplicate_or_missing_files`
  - `version_newer_orders_dotted_versions`: carries over the existing install.rs cases
  - `clean_staging_keeps_only_keep`

  Run `timeout 600 cargo test --lib update::`. Expected: FAIL at `todo!()`.
- [ ] **Step 2: Implement the bodies.** Run the same command. Expected: PASS.
- [ ] **Step 3: Write `tests/update_http.rs`.** It uses a std `TcpListener` HTTP/1.1 server on 127.0.0.1 that serves a path→bytes map. It returns 404 for unknown paths and can cut a body short. Tests:
  - `check_finds_newer_signed_release`
  - `check_none_when_same_or_older`
  - `check_errors_on_bad_signature`
  - `download_writes_verified_files`
  - `download_refuses_wrong_hash_and_removes_dir`
  - `download_refuses_short_body`
  - `download_stops_on_cancel`

  Run `timeout 600 cargo test --test update_http`. Expected: PASS.
- [ ] **Step 4: Write `examples/release-sign.rs`.** Check it with `timeout 600 cargo run --example release-sign -- sign --allow-test-key …` into a temp dir against a key made by `keygen`.
- [ ] **Step 5: Run `cargo fmt` and `timeout 600 cargo clippy --all-targets -- -D warnings`.** Expected: clean. Then commit on `updater-core`.

### Task 2: GUI one-click flow (worktree `tailpipe-wt-gui`, branch `updater-gui`)

**Files:**
- Create: `src/gui/updater.rs`
- Modify: `src/gui/mod.rs` (register the module and tell `App` whether this start is the installed copy), `src/gui/app.rs` (top bar button, banner errors, close-and-relaunch), `tests/gui_snapshots.rs` (+ `tests/snapshots/update_button.png`)

**Interfaces:**
- Consumes from `crate::update`: `Source::github()`, `check`, `download`, `staging_root`, `clean_staging`, `Manifest`. In this worktree their bodies are `todo!()`, so GUI tests must not call them.
- Consumes from `crate::gui`: `settings::{write_temp, run_admin}`, `setup::update_plan`, `crate::config::program_data_path()`, `crate::install::Layout::system()`.
- Produces the `Updater` state machine:
  - `Idle`
  - `Available(Manifest)`
  - `Downloading { version, done, total }`
  - `Installing(version)`

  It has these entry points:
  - `Updater::start_checks(ctx)`: thread "update-check". Sleeps 5 s, then calls `check(&Source::github(), env!("CARGO_PKG_VERSION"))`, then repeats every 6 h. It sends results over a channel and calls `request_repaint`.
  - `offer(&mut self, m: Manifest)`: also used by the snapshot test.
- When `App` starts as the installed copy (the GUI exe is `install::Layout::system().exe()` and the config is `program_data_path()`), it calls `clean_staging(root, None)` and then `start_checks`.
- Top bar, right group, left of the view switch:

  | State | Button | Hover text |
  |---|---|---|
  | `Available` | accent button `업데이트 {version}` | `새 버전 {version}을(를) 받아 설치합니다. 관리자 권한 확인 창이 한 번 뜹니다.` |
  | `Available` while `queue.busy()` | disabled | `전송이 끝나면 업데이트할 수 있습니다.` |
  | `Downloading` | disabled | (label `업데이트 받는 중 {pct}%`) |
  | `Installing` | disabled | (label `업데이트 설치 중…`) |

- Clicking the button does the following:
  1. Download into `staging_root()/<version>` on thread "update-download".
  2. Build `update_plan(&program_data_path(), &Layout::system().desktop_lnk)`.
  3. Write the plan with `write_temp("install", "json", …)`.
  4. Call `run_admin(&downloaded_exe, ["admin","install","--plan",file], &file)`.
  5. On `Ok`: remove the staging folder, spawn `Layout::system().exe()`, and close the window (bypassing the busy-close confirm).
  6. On `Err(msg)`: show the banner notice `업데이트하지 못했습니다. {msg}` and go back to `Available`.

  A failed download shows the same notice and returns to `Available`.

- [ ] **Step 1: Write unit tests in `src/gui/updater.rs`** for the state transitions that do not touch the network:
  - `offer_makes_button_available`
  - `busy_queue_blocks_start`
  - `failure_returns_to_available_with_message`
  - `progress_label_rounds_percent`

  Run `timeout 600 cargo test --lib gui::updater`. Expected: FAIL. Then implement until PASS.
- [ ] **Step 2: Add `snap_update_button`** to `tests/gui_snapshots.rs`. It uses the existing `harness(...)` with `app.offer_update(Manifest{version:"0.3.0",..})` or an equivalent public `App` method. Create the PNG with `UPDATE_SNAPSHOTS=1 timeout 600 cargo test --test gui_snapshots snap_update_button`, then check that it passes without the variable.
- [ ] **Step 3: Run `cargo fmt` and `timeout 600 cargo clippy --all-targets -- -D warnings`.** Expected: clean. Then commit on `updater-gui`.

### Task 3: Release tooling and docs (main worktree, branch `updater`; done by the controller)

**Files:**
- Create: `tools/release.ps1`
- Modify: `README.md` (rewrite: no TSFT mentions, icon header, install-from-Releases and update sections), `docs/design.md` (deviation row for updates), `Cargo.toml` (version `0.3.0`)

`tools/release.ps1` runs these steps and stops at the first failure:
1. Read the version from Cargo.toml.
2. Require branch `main`, a clean tree, and no tag `v<ver>` locally or on origin.
3. Run `cargo build --release`.
4. Run `cargo run --release --example release-sign -- sign --key $env:USERPROFILE\.tailpipe-release\signing.key --version <ver> --out target\release-assets target\release\tailpipe.exe target\release\tailpipe-cli.exe`.
5. Run `git tag -a v<ver>` and `git push origin v<ver>`.
6. Run `gh release create v<ver> <4 files> --title "Tailpipe <ver>" --generate-notes`.
7. Copy both exes to the repo root.

### Task 4: Merge, verify, key, release (controller)

- [ ] Merge `updater-core` and `updater-gui` into `updater`.
- [ ] Run `cargo fmt --check`, clippy `-D warnings` and the full `cargo test --no-fail-fast` once.
- [ ] Get a fresh Opus review of the branch, then do one fix pass.
- [ ] Run `keygen` once into `%USERPROFILE%\.tailpipe-release\signing.key` and put its public key into `RELEASE_KEY`.
- [ ] Commit, fast-forward `main`, and push.
- [ ] Run `tools/release.ps1` for v0.3.0.
- [ ] Check it against the live release: the example's `check` call against `Source::github()` must find 0.3.0 from current "0.2.9".
