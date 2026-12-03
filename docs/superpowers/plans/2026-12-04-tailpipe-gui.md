# Tailpipe GUI and Self-Install Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn the TSFT CLI into "Tailpipe": a Windows GUI app (side-by-side and explorer views over local and remote folder trees) that installs itself from one exe, with remote folder listing and ask-before-overwrite added to the protocol.

**Architecture:** The existing library (`src/`) stays the engine. Two protocol additions: `LIST` (one-level remote listing) and a conflict step (`CONFLICT` action, `CONFLICTS`/`RESOLVE` messages). Two binaries share the library: `tailpipe-cli` (the current clap CLI) and `tailpipe` (egui GUI on the Windows GUI subsystem, which also handles `service-run` and elevated `admin …` commands). GUI work runs on background threads that talk to the UI through channels; the UI never blocks.

**Tech Stack:** Rust 2024; eframe/egui 0.36 (wgpu backend, persistence), egui-phosphor 0.14, rfd 0.18, egui_kittest 0.36 (dev, wgpu + snapshot), serde_json, Windows only: mslnk, winreg, windows-sys, windows-service; build: winresource.

**Spec:** `docs/superpowers/specs/2026-12-04-tailpipe-gui-design.md` (§ numbers below refer to it). Older protocol design: `docs/design.md`.

## Global Constraints

- egui, eframe, egui_kittest pinned to `0.36` because egui-phosphor 0.14 depends on egui 0.36. Do not mix egui versions.
- Names: product `Tailpipe`; crate/lib `tailpipe`; exes `tailpipe.exe` (GUI) and `tailpipe-cli.exe`; config `tailpipe.toml`; env `TAILPIPE_CONFIG`; service `tailpipe`, display name `Tailpipe file transfer`; firewall rule `Tailpipe`; log `tailpipe.log`.
- Unchanged: protocol TSFT v1 (`PROTO_VER = 1`), magic bytes, `.tsft.part` / `.tsft.ckpt`, port 47800.
- Install paths: `C:\Program Files\Tailpipe\`, `C:\ProgramData\Tailpipe\tailpipe.toml`, Start Menu `%ProgramData%\Microsoft\Windows\Start Menu\Programs\Tailpipe.lnk`, uninstall key `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Tailpipe`.
- Firewall rule: inbound TCP 47800, `remoteip=100.64.0.0/10,fd7a:115c:a1e0::/48`, `program=<installed tailpipe.exe>`.
- Legacy cleanup: service `tsft`, firewall rule `TSFT`. Their files are never deleted.
- GUI strings are Korean. CLI and log strings stay English.
- Library and `tailpipe-cli` must keep building and testing on Linux (CI ubuntu). All GUI, install, elevate code is `#[cfg(windows)]`.
- Visual design: Malgun Gothic loaded at runtime from `C:\Windows\Fonts\malgun.ttf` (fallback: egui default fonts); body 14 px, secondary 12–13 px; tree rows 26 px; panel inner margin 12 px; one blue accent; light theme, dark when the system is dark.
- `rustfmt.toml` (`max_width = 120`) and `cargo clippy --all-targets -- -D warnings` must stay clean.
- **No git commits or pushes.** The user said not now. Each task ends with a verification gate instead of a commit.

## Review Focus

1. **Huge folders** (tens of thousands of entries remotely or locally): the tree must stay smooth and LIST must truncate cleanly. Pinned by `tree::tests::flatten_100k_rows_quickly` (Task 7) and `list_truncates_large_folders` (Task 3).
2. **Remote device unreachable or offline mid-browse:** a node shows an error row and the window never freezes. Pinned by `tree::tests::failed_load_shows_error_and_can_retry` (Task 7) and `queue_reports_unreachable_host` (Task 8).
3. **Korean, space-containing and long names** in local browsing and transfers. Pinned by `local_source_lists_korean_and_spaces` (Task 7). The existing e2e tree already covers Korean names for transfers.
4. **Thousands of conflicts at once** (re-uploading a whole folder whose mtimes changed): the dialog must stay usable and "apply to all" must work. Pinned by `queue_conflict_roundtrip_large` (Task 8). The dialog uses `show_rows`.
5. **Closing the window during a transfer:** jobs cancel, partial files stay resumable, and the process exits. Pinned by `queue_shutdown_cancels_running_jobs` (Task 8).

---

### Task 1: Rename to tailpipe, config resolution, server identity

**Files:**
- Modify: `Cargo.toml`: package `tailpipe`, version `0.2.0`, lib `tailpipe`, `[[bin]] name = "tailpipe-cli", path = "src/cli.rs"`.
- Move: `src/main.rs` → `src/cli.rs`. Clap `name = "tailpipe-cli"`. Replace every `tsft::` with `tailpipe::`.
- Modify: `src/config.rs`, `src/service.rs`, `src/server.rs`, `src/proto.rs`, `src/lib.rs`, `src/client.rs` (doc comments and messages that say tsft), `tests/e2e.rs`, `.gitignore`, `.github/workflows/ci.yml`.
- Rename: `tsft.example.toml` → `tailpipe.example.toml`.

**Interfaces:**
- Produces in `config`:
  - `pub const FILE_NAME: &str = "tailpipe.toml"`
  - `pub const ENV_VAR: &str = "TAILPIPE_CONFIG"`
  - `pub fn program_data_dir() -> PathBuf`: `%ProgramData%\Tailpipe` on Windows (fallback `C:\ProgramData\Tailpipe`); `~/.config/tailpipe` on Unix.
  - `pub fn program_data_path() -> PathBuf`: `program_data_dir().join(FILE_NAME)`.
  - `pub fn find(cli: Option<&Path>) -> Option<PathBuf>`
  - `pub fn resolve_path(cli: Option<&Path>) -> PathBuf`: `find(cli)`, else the path beside the exe. `init` writes there.
  - `fn pick(cli, env: Option<PathBuf>, beside_exe: Option<PathBuf>, program_data: PathBuf, exists: impl Fn(&Path) -> bool) -> Option<PathBuf>`: order is cli → env → beside_exe (if it exists) → program_data (if it exists).
  - `pub fn default_log_path(config_path: &Path) -> PathBuf`: `tailpipe.log` in the config file's folder. Used when `log.file` is empty, so the installed service logs to `C:\ProgramData\Tailpipe\tailpipe.log`.
- Produces in `proto`:
  - `pub const SERVER_ID_PREFIX: &str = "tailpipe/"`
  - `pub fn server_id() -> String`: returns `format!("tailpipe/{}", env!("CARGO_PKG_VERSION"))`.
- The server puts `server_id()` in the `message` of every OK `HELLO_ACK`.
- `client` keeps the ack message on `Connected { …, server: String }`.

- [ ] **Step 1: Do the mechanical rename.** Change Cargo.toml, move the CLI, and replace `tsft::` with `tailpipe::` in the CLI and tests. Change the user-facing names:
  - template header `# Tailpipe configuration`
  - `psk` placeholder `REPLACE-WITH-THE-OUTPUT-OF-tailpipe-cli-keygen`
  - error hints `tailpipe-cli init`
  - e2e scratch prefix `tailpipe-e2e-`
  - `.gitignore` `tailpipe.toml`
  - CI artifact `tailpipe-windows-x64` with paths `target/release/tailpipe.exe` and `target/release/tailpipe-cli.exe` (the GUI exe arrives in Task 7; until then CI uploads only the CLI)

- [ ] **Step 2: Write failing tests in `src/config.rs`**

```rust
#[test]
fn config_search_order() {
    let pd = PathBuf::from("/pd/tailpipe.toml");
    let exe = Some(PathBuf::from("/app/tailpipe.toml"));
    let all = |_: &Path| true;
    let none = |_: &Path| false;
    assert_eq!(pick(Some(Path::new("/c.toml")), Some("/e.toml".into()), exe.clone(), pd.clone(), all), Some("/c.toml".into()));
    assert_eq!(pick(None, Some("/e.toml".into()), exe.clone(), pd.clone(), all), Some("/e.toml".into()));
    assert_eq!(pick(None, None, exe.clone(), pd.clone(), all), exe.clone());
    assert_eq!(pick(None, None, exe.clone(), pd.clone(), |p: &Path| p == pd.as_path()), Some(pd.clone()));
    assert_eq!(pick(None, None, exe, pd, none), None);
}

#[test]
fn log_lives_next_to_the_config() {
    assert_eq!(default_log_path(Path::new("/pd/Tailpipe/tailpipe.toml")), PathBuf::from("/pd/Tailpipe/tailpipe.log"));
}
```

Also add a `proto` unit test, `server_id_has_prefix`, asserting `server_id().starts_with(SERVER_ID_PREFIX)`. The end-to-end check that a server sends it lives in Task 3 (`listing.server`).

- [ ] **Step 3: Run `cargo test config_search_order log_lives_next_to_the_config`.** Expected: FAIL (functions missing).
- [ ] **Step 4: Implement** `pick`, `find`, `resolve_path`, `program_data_dir`, `program_data_path`, `default_log_path`, and `server_id`. Then:
  - Make `service.rs` use `default_log_path(config_path)`.
  - Have the server send `server_id()` in OK acks.
  - Keep `Connected.server`.
- [ ] **Step 5: Verification gate.** Run `cargo fmt; cargo clippy --all-targets -- -D warnings; cargo test`. Expected: all 27+4 existing tests plus the new ones pass. Running `cargo run --bin tailpipe-cli -- --help` should show `tailpipe-cli`.

---

### Task 2: Progress and cancel hooks for embedders

**Files:**
- Modify: `src/session.rs` (`Params`), `src/sender.rs`, `src/receiver.rs`, `src/server.rs`, `src/client.rs`, `src/telemetry.rs`
- Test: `tests/e2e.rs`

**Interfaces:**
- `telemetry::Stats` gains `#[derive(Debug)]`.
- `session::Params` gains `pub stats: Arc<Stats>`. Sender and receiver use `p.stats.clone()` instead of creating their own. The server creates a fresh one per session.
- `client::Options` drops `Debug`. It gains:
  - `pub stats: Option<Arc<Stats>>`
  - `pub abort: Option<Abort>`
  - `pub on_conflict: OnConflict` (the type is defined in Task 4; add the field there)
- Client `connect` uses `opts.abort.clone().unwrap_or_default()`.
- `push`/`pull` return `Err` containing `"cancelled"` if the abort is already set before connecting. Use the abort's reason when there is one, else `"cancelled by the user"`.

- [ ] **Step 1: Write failing e2e tests**

```rust
#[test]
fn caller_sees_progress_through_shared_stats() {
    // 8 MiB file pushed with opts.stats = Some(stats.clone())
    // after push: Stats::get(&stats.data_bytes) == 8 MiB, Stats::get(&stats.files_total) == 1, Stats::get(&stats.total_data_bytes) == 8 MiB
}

#[test]
fn caller_can_cancel_a_running_push() {
    // 96 MiB file, slab 1, opts.abort = Some(ab.clone()), opts.stats = Some(stats)
    // a watcher thread triggers ab.trigger("cancelled by the user") once data_bytes >= 8 MiB
    // push returns Err whose text contains "cancelled"; the server root keeps a resumable partial (has_partial_files == true)
    // a second push with default options completes and the file matches the source
}

#[test]
fn cancel_before_connect_fails_fast() {
    // abort triggered before push -> Err contains "cancelled", returns in < 2 s
}
```

- [ ] **Step 2: Run `cargo test --test e2e caller_`.** Expected: FAIL to compile (fields missing).
- [ ] **Step 3: Implement** the fields and threading described above.
- [ ] **Step 4: Verification gate.** Run fmt, clippy, and the full `cargo test`. Expected: all pass.

---

### Task 3: LIST operation (§8)

**Files:**
- Modify: `src/proto.rs` (`op::LIST = 3`), `src/server.rs`, `src/client.rs`, `src/config.rs` (`DevConfig.list_limit`)
- Test: `tests/e2e.rs`, `src/server.rs` unit tests

**Interfaces:**
- `config::DevConfig` gains `#[serde(skip)] pub list_limit: Option<usize>`. The test hook defaults to `server::LIST_LIMIT = 100_000`.
- `server::list_dir(dir: &Path, limit: usize) -> std::io::Result<(Vec<FileEntry>, u64)>` returns entries plus the total count.
  - Sort: folders first, then by case-insensitive name.
  - Skip symlinks/junctions (`symlink_metadata().file_type().is_symlink()` and the reparse-point check already used by `manifest`) and `pathutil::is_transfer_temp(name)`.
  - `file_id` is the index. `rel_path` is the bare name.
- Server flow for `op::LIST`, after auth and path normalization:
  - Allowed only if `allow_push || allow_pull`; otherwise `DENIED` with "browsing is disabled on this server".
  - Validate the path like PULL. A missing path, or one outside the root, gives `BAD_PATH`; a non-directory gives `BAD_PATH` with "`…` is not a directory".
  - Then send `HELLO_ACK{OK, sid=[0;16], slab=0, streams=0, message=server_id()}` and the batches (`MANIFEST_BATCH_MAX` each, `seq` from 0, `is_final` on the last; an empty folder sends one empty final batch).
  - If truncated, send `FILE_RESULT{SESSION_FID, OK, "truncated:<total>"}` before the final batch.
  - Close the connection. No slot, no session registry entry, no `Control` threads: plain `write_msg` on the socket.
- `client`:
  - `pub struct RemoteEntry { pub name: String, pub is_dir: bool, pub size: u64, pub mtime_ns: i64 }`
  - `pub struct Listing { pub entries: Vec<RemoteEntry>, pub total: u64, pub server: String }` (`total > entries.len()` means truncated)
  - `pub fn list(cfg: &Config, host: &str, path: &str) -> Result<Listing>`: a 10 s connect timeout, then a 30 s read timeout per message.
- `client::Refused { pub host: String, pub status: u8, pub message: String }` implements `std::error::Error + Display`. Both `connect` and `list` return it, wrapped in anyhow, when the ack status is not OK. Methods:
  - `pub fn is_old_server(&self) -> bool`: `status == INTERNAL && message.starts_with("unknown operation")`
  - The GUI downcasts it to choose Korean text.
- `list` checks `ack.slab_size`/`streams` only for transfer ops (LIST sends zeros).

- [ ] **Step 1: Write failing tests**

```rust
#[test]
fn list_shows_direct_children() {
    // root: "사진 2026/" (dir with a file inside), "b.bin" (1234 bytes, mtime set to a known value), "A.txt" (0 bytes), ".x.tsft.part"
    // list(cfg, host, "") -> names == ["사진 2026", "A.txt", "b.bin"]; "사진 2026".is_dir; b.bin size 1234 and mtime equal to the set value
    // list(cfg, host, "사진 2026") -> exactly the one file; listing.server starts with "tailpipe/"
}

#[test]
fn list_rejects_bad_paths() {
    // "nope" -> Refused{status: BAD_PATH}; "../x" -> BAD_PATH; "b.bin" (a file) -> BAD_PATH
    // server with allow_push = allow_pull = false -> DENIED; client with a different psk -> AUTH_FAILED
}

#[test]
fn list_truncates_large_folders() {
    // server dev.list_limit = Some(5), folder with 8 files -> entries.len() == 5, total == 8
}

#[test]
fn list_does_not_take_a_session_slot() {
    // server max_sessions = 1; start a push of a 64 MiB file on another thread, wait until the server reports it active
    // (poll list(...) of "" while the push runs) -> list succeeds while the push is running; the push still completes
}
```

Unit test in `server.rs`, `list_dir_orders_folders_first`: create dirs `b/`, `A/` and files `c`, `B.txt`. Expect the order `A, b, B.txt, c`.

- [ ] **Step 2: Run `cargo test list_`.** Expected: FAIL.
- [ ] **Step 3: Implement** `op::LIST`, `list_dir`, the server branch (before slot reservation), `Refused`, `RemoteEntry`, `Listing`, and `client::list`.
- [ ] **Step 4: Verification gate.** Run fmt, clippy, and the full test suite.

---

### Task 4: Ask before overwriting (§8a)

**Files:**
- Create: `src/conflict.rs`
- Modify: `src/proto.rs`, `src/receiver.rs`, `src/sender.rs`, `src/server.rs`, `src/client.rs`, `src/cli.rs`, `src/lib.rs`
- Test: `tests/e2e.rs`, unit tests in `proto.rs` and `receiver.rs`

**Interfaces:**
- `proto`:
  - `msg::CONFLICTS = 0x0C`, `msg::RESOLVE = 0x0D`
  - `action::CONFLICT = 3`
  - `pub mod client_flag { pub const ASK_CONFLICTS: u32 = 0x1; }`
  - `pub struct ConflictInfo { pub file_id: u32, pub size: u64, pub mtime_ns: i64 }`
  - `Msg::Conflicts(Vec<ConflictInfo>)` is encoded as count u32 followed by entries of 20 bytes each. Decode rejects a count above remaining/20.
  - `Msg::Resolve(Vec<u32>)` is encoded as count u32 followed by the ids.
  - The `type_name`s are `"CONFLICTS"` and `"RESOLVE"`.
- `conflict`:
  - `pub struct Conflict { pub rel: String, pub src_size: u64, pub src_mtime_ns: i64, pub dst_size: u64, pub dst_mtime_ns: i64 }`
  - `pub type Resolver = Arc<dyn Fn(&[Conflict]) -> Result<Vec<bool>, String> + Send + Sync>`. `Ok(v)` means overwrite where `v[i]` is true; `Err(reason)` ends the session with that reason.
  - `#[derive(Clone, Default)] pub enum OnConflict { #[default] Overwrite, Skip, Ask(Resolver) }`
  - `impl OnConflict { pub fn asks(&self) -> bool; pub fn resolve(&self, c: &[Conflict]) -> Result<Vec<bool>, String> }`. `Overwrite` gives all true and `Skip` all false. `Ask` calls the resolver and checks the length.
  - `pub const CANCELLED: &str = "cancelled by the user"`.
  - `impl Debug for OnConflict` prints the variant name.
- `receiver::run(ctrl, conns, base, p, ab, mode: RecvConflicts)` with `pub enum RecvConflicts { Overwrite, Local(OnConflict), Remote }`:
  - The server uses `Remote` if `hello.client_flags & ASK_CONFLICTS` is set, else `Overwrite`.
  - The client PULL uses `Local(opts.on_conflict.clone())`.
- `sender::run(ctrl, conns, entries, warnings, p, ab, on_conflict: &OnConflict)`:
  - The server PULL passes `&OnConflict::Overwrite`.
  - The client PUSH passes `&opts.on_conflict`.
- `client::push` sets `client_flags = ASK_CONFLICTS` when `on_conflict.asks() || matches!(Skip)`, i.e. anything but `Overwrite`.
  - In that case, if `server` does not start with `SERVER_ID_PREFIX`, bail before sending the manifest with "the server runs an older version that cannot ask before overwriting; update it or use --on-conflict overwrite".
- `receiver::decide(base, e, tol_ns, names, ask: bool)`. With `ask`, an existing regular file that is not up to date and has no valid checkpoint returns action `CONFLICT`. The conflict details come from the metadata already read. Directories never conflict.

**Algorithm (receiver).** Buffer all manifest batches as `(seq, range of slot indexes)`, then by mode:

- `Overwrite`: map CONFLICT to FULL (decide was called with `ask = false`, so none occur) and send the DIFFs.
- `Local(policy)`:
  1. Collect the conflicts in slot order.
  2. If any, call `policy.resolve(&list)`. `Err(r)` → `bail!(r)`. The session close tells the peer.
  3. Set chosen to FULL and the others to SKIP.
  4. Send the DIFFs.
- `Remote`:
  1. Send the DIFFs with CONFLICT entries.
  2. If any, send `Conflicts(infos)` and wait for `Resolve(ids)`. Handle `FileResult{SESSION_FID}` → `peer_failed`. Any other message is an error.
  3. Each id must be a slot whose action is CONFLICT, else bail "RESOLVE names a file that is not in conflict".
  4. Listed ids become FULL and the rest SKIP.

Stats totals are computed after this.

**Algorithm (sender).** After all DIFF batches, if any action is CONFLICT:

1. If no `ASK_CONFLICTS` was sent (`on_conflict` is `Overwrite`), bail "unexpected CONFLICT action".
2. Receive `Conflicts`. FileResults may come before it and are handled as now.
3. Build `Conflict { rel, src_* from entries, dst_* from info }`. Every info id must be a CONFLICT action.
4. Call `on_conflict.resolve`. `Err(r)` → `bail!(r)`. `Ok(v)` → send `Resolve(chosen ids)`, set chosen to `(FULL, 0)` and the rest to `(SKIP, 0)`.

**CLI.** `XferArgs` gains `--on-conflict <ask|overwrite|skip>` (clap `ValueEnum`, default `ask`). The `ask` resolver:

- If stdin is not a terminal, print "N files already exist with different content; rerun with --on-conflict overwrite or --on-conflict skip" plus up to 20 names, and return `Err("conflicts need a decision (--on-conflict)")`.
- Otherwise list up to 20 entries as `rel  (source: 1.2 MiB, 2026-12-01 10:00 → existing: 1.0 MiB, 2026-11-30 09:12)`, then prompt `Overwrite all [o], skip all [s], cancel [c]? `. Answers map to `Ok(all true)`, `Ok(all false)` or `Err(CANCELLED)`.

- [ ] **Step 1: Write failing unit tests**
  - `proto`: `conflicts_and_resolve_roundtrip` encodes and decodes both messages; a truncated `Conflicts` payload errors.
  - `receiver`: `checkpoint_beats_conflict`. Write a 20 MiB file and a valid ckpt via `write_ckpt`; `decide(.., ask = true)` returns `RESUME`. A different-size file without a ckpt returns `CONFLICT`. An identical file returns `SKIP`. A missing file returns `FULL`.
- [ ] **Step 2: Write failing e2e tests.** Layout helper `conflict_layout()`:
  - The destination holds `a.txt` "old-a", `b.txt` "old-b", and `same.txt` with identical content and mtime.
  - The source holds `a.txt` "new-a!", `b.txt` "new-b!", `same.txt`, and `new.txt`.

```rust
#[test] fn push_asks_and_applies_choices() {
    // OnConflict::Ask(resolver recording the list, answering [true, false] in list order)
    // recorded rels == ["a.txt", "b.txt"]; dst_size of a == 5; server: a == "new-a!", b == "old-b", new.txt exists
    // summary.files_skipped == 2 (b by choice, same.txt up to date), files_transferred == 2
}
#[test] fn pull_skip_keeps_local_files() {
    // OnConflict::Skip on pull into the "destination" layout: local a/b unchanged, new.txt arrives
}
#[test] fn ask_cancel_ends_the_session_cleanly() {
    // resolver returns Err(CANCELLED) on push: Err text contains "cancelled"; server files unchanged;
    // the same server accepts a following Overwrite push, after which a == "new-a!"
}
#[test] fn no_question_when_nothing_conflicts() {
    // push into an empty folder, then push the same tree again with an Ask resolver that counts calls -> 0 calls both times
}
#[test] fn overwrite_policy_is_the_library_default() {
    // Options::default() push into conflict_layout -> a == "new-a!" and b == "new-b!"
}
```

- [ ] **Step 3: Run `cargo test conflict` and `cargo test --test e2e push_asks`.** Expected: FAIL.
- [ ] **Step 4: Implement** the proto, conflict, receiver, sender, client and CLI pieces exactly as described above.
- [ ] **Step 5: Verification gate.** Run fmt, clippy and the full tests. Then run a manual CLI smoke test over loopback: start `tailpipe-cli serve` with a loopback config, then `tailpipe-cli push` with an existing different file and `--on-conflict skip`, and check that it reports "1 up to date".

---

### Task 5: Tailscale device list and port probe

**Files:**
- Create: `src/devices.rs` (cross-platform, no GUI deps)
- Modify: `Cargo.toml` (add `serde_json = "1"`), `src/lib.rs`

**Interfaces:**
- `pub struct Device { pub name: String, pub dns_name: String, pub ip: Option<IpAddr>, pub os: String, pub online: bool, pub is_self: bool }`
  - `name` is `HostName`.
  - `ip` is the first entry of `TailscaleIPs`, preferring IPv4.
- `pub fn parse_status(json: &str) -> anyhow::Result<Vec<Device>>` reads `Self` and the `Peer` map values. The order is: self first, then online before offline, then case-insensitive name.
- `pub fn tailscale_exe() -> Option<PathBuf>` searches `PATH` for `tailscale(.exe)`, else `C:\Program Files\Tailscale\tailscale.exe` if it exists.
- `pub fn list() -> anyhow::Result<Vec<Device>>` runs `<exe> status --json` with `CREATE_NO_WINDOW` (`0x08000000`) on Windows via `std::os::windows::process::CommandExt::creation_flags`, with a 5 s budget.
- `pub fn probe(addr: SocketAddr, timeout: Duration) -> bool` does a plain TCP connect and close.

- [ ] **Step 1: Write failing tests in `devices.rs`**
  - `parses_status_json`: fixture with Self `DESK-PC` and Peers `HOME-NAS` (online, `["100.101.1.2","fd7a::2"]`, OS "windows") and `old-mac` (offline). Expect names `["DESK-PC","HOME-NAS","old-mac"]`, `HOME-NAS.ip == Some(100.101.1.2)`, `old-mac.online == false`, `DESK-PC.is_self`.
  - `probe_detects_listener`: a `TcpListener` on 127.0.0.1:0 gives true. Dropping it and probing the same port gives false within 1 s.
- [ ] **Step 2: Run the tests.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Verification gate.** Run fmt, clippy and test. On this PC, also run a throwaway `#[ignore]` test (`cargo test devices -- --ignored --nocapture`) that prints `devices::list()`. Its output should show the real tailnet machines (HOME-NAS etc.).

---

### Task 6: Service API, elevation and the installer engine (§11)

**Files:**
- Modify: `src/service.rs`
- Create: `src/elevate.rs`, `src/install.rs` (both `#[cfg(windows)]`)
- Modify: `Cargo.toml`:
  - `[target."cfg(windows)".dependencies]` add `mslnk = "0.1"`, `winreg = "0.56"`.
  - Extend the windows-sys features with `Win32_UI_Shell`, `Win32_System_Threading`, `Win32_Security`, `Win32_UI_WindowsAndMessaging`, `Win32_System_Registry`.
- Modify: `src/cli.rs` (service subcommands on the new API)

**Interfaces:**
- `service`:
  - Constants: `SERVICE_NAME = "tailpipe"`, `DISPLAY_NAME = "Tailpipe file transfer"`, `FIREWALL_RULE = "Tailpipe"`, `LEGACY_SERVICE = "tsft"`, `LEGACY_RULE = "TSFT"`.
  - `pub fn install_service(exe: &Path, args: Vec<OsString>) -> Result<()>`: create, or change the config of an existing service. Auto start, failure actions as today.
  - `pub fn remove_service(name: &str) -> Result<bool>`: stop with a 20 s wait, delete. `false` = was not installed.
  - `pub fn query(name: &str) -> Option<ServiceState>`
  - `pub fn start_service(name)`, `pub fn stop_service(name, wait: Duration)`
  - `pub fn service_args(name: &str) -> Option<Vec<OsString>>`: from `query_config().executable_path`/launch args, used for legacy import.
  - `pub fn firewall_add(rule: &str, exe: &Path, port: u16) -> Result<()>`, `pub fn firewall_delete(rule: &str)`
  - `run_dispatcher` is unchanged. The CLI `service install` calls `install_service(current_exe, ["--config", abs, "service", "run"])` + `firewall_add` + `start_service`.
- `elevate`:
  - `pub fn is_elevated() -> bool` uses `TokenElevation`.
  - `pub fn run_as_admin(exe: &Path, args: &[OsString]) -> Result<u32>` calls `ShellExecuteExW` with verb `runas`, `SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC`, `SW_HIDE`, then waits on the process and returns its exit code. A declined UAC (`ERROR_CANCELLED`, 1223) maps to `Err` with the text "UAC was declined".
  - `pub fn quote_args(args: &[OsString]) -> String` follows the Windows argv quoting rules.
- `install`:
  - `#[derive(Serialize, Deserialize)] pub struct Plan { pub psk: String, pub share: Option<Share>, pub desktop_shortcut: bool, pub update: bool, pub transfer: Option<TransferConfig> }` with `pub struct Share { pub root: String, pub allow_push: bool, pub allow_pull: bool }`.
  - `pub struct Layout { pub program_dir, pub data_dir, pub start_menu_lnk, pub desktop_lnk, pub source_dir }` (all `PathBuf`), plus:
    - `Layout::system() -> Layout`: from `ProgramFiles`, `ProgramData`, `PUBLIC` and the current exe's folder.
    - `Layout::under(root: &Path, source_dir: &Path) -> Layout`: for tests.
  - `pub trait System { fn remove_service(&mut self, name: &str) -> Result<bool>; fn stop_service(&mut self, name: &str) -> Result<()>; fn install_service(&mut self, exe: &Path, config: &Path) -> Result<()>; fn start_service(&mut self, name: &str) -> Result<()>; fn firewall_add(&mut self, exe: &Path, port: u16) -> Result<()>; fn firewall_delete(&mut self, rule: &str); fn register_uninstall(&mut self, info: &UninstallInfo) -> Result<()>; fn unregister_uninstall(&mut self) -> Result<()>; }`
  - `pub struct WinSystem` implements it with `service` and winreg on `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Tailpipe`. Values:
    - `DisplayName = "Tailpipe"`
    - `DisplayVersion`
    - `Publisher = "Tailpipe"`
    - `DisplayIcon = <exe>,0`
    - `InstallLocation`
    - `EstimatedSize` (KB, DWORD)
    - `UninstallString = "\"<exe>\" admin uninstall"`
    - `NoModify = 1`, `NoRepair = 1`
  - `pub struct UninstallInfo { pub exe: PathBuf, pub version: String, pub size_kb: u32 }`
  - `pub fn render_config(plan: &Plan) -> String`: `config::template` with the plan's psk/root/allows/transfer applied (serialize via `toml::to_string_pretty` of a `Config` built from the template).
  - `pub fn run_install(plan: &Plan, layout: &Layout, sys: &mut dyn System) -> Result<Report>`. Steps:
    1. `remove_service(LEGACY_SERVICE)` and `firewall_delete(LEGACY_RULE)`.
    2. `stop_service(SERVICE_NAME)` (ignore not-installed).
    3. Copy `tailpipe.exe` (and `tailpipe-cli.exe` if present) from `source_dir` to `program_dir`, skipping files that are the same path.
    4. Write the config unless `plan.update && config exists`.
    5. Write the shortcuts: start menu always, desktop if chosen, removing the desktop shortcut if not.
    6. `register_uninstall`.
    7. If share: `install_service(program exe, data config)`, `firewall_add`, `start_service`. Else: `remove_service(SERVICE_NAME)` and `firewall_delete(FIREWALL_RULE)`.
  - `pub struct Report { pub legacy_removed: bool, pub notes: Vec<String> }`
  - `pub fn run_uninstall(layout: &Layout, sys: &mut dyn System, delete_config: bool) -> Result<()>` removes the service, firewall rule, shortcuts, registry key, and optionally the config. The program dir is removed by `schedule_self_delete(program_dir)`, which spawns detached `cmd /c timeout /t 2 /nobreak >nul & rmdir /s /q "<dir>"` with `CREATE_NO_WINDOW`.
  - `pub fn apply_config(text: &str, share: bool, layout: &Layout, sys: &mut dyn System) -> Result<()>` writes the config, then:
    - share → install or update the service and restart it, plus the firewall rule;
    - otherwise remove both.
  - `pub fn legacy_import() -> Option<Config>`: `service_args("tsft")` → `config_arg(&args)` → `Config::load`.
  - `pub fn config_arg(args: &[OsString]) -> Option<PathBuf>`: the value after `--config`.
  - `pub fn installed() -> Option<Installed>`, with `pub struct Installed { pub exe: PathBuf, pub version: String }`, read from the uninstall key.
  - `pub fn version_newer(a: &str, b: &str) -> bool` compares semver-ish dotted numbers.
  - `pub fn admin_main(args: &[String]) -> i32` handles `install --plan <json>`, `uninstall` (self-elevates if needed; asks to delete the config through a `MessageBoxW` yes/no), and `apply-config --file <toml> --share <0|1>`. It writes `<plan>.result.json` `{ ok, error, notes }` for the GUI.

- [ ] **Step 1: Write failing tests in `install.rs`** (`FakeSystem` records calls as strings):
  - `fresh_install_with_share`: Layout under a temp dir, source dir with a dummy `tailpipe.exe`. Expect:
    - the calls in order: `remove_service(tsft)`, `firewall_delete(TSFT)`, `stop_service(tailpipe)`, `register_uninstall`, `install_service`, `firewall_add`, `start_service(tailpipe)`
    - `program_dir/tailpipe.exe` exists
    - the config parses with the plan psk and root, and `allow_pull` matches
    - the start menu .lnk exists, and the desktop .lnk exists when chosen
  - `install_without_share_removes_service`: the calls contain `remove_service(tailpipe)` and `firewall_delete(Tailpipe)`, and no `install_service`.
  - `update_keeps_existing_config`: write a config with psk X, then run an update plan with psk Y. The config still has X.
  - `config_arg_finds_path`: `["--config", "D:\\a b\\tsft.toml", "service", "run"]` gives that path, and no flag gives `None`.
  - `versions_compare`: `version_newer("0.2.1","0.2.0")` and `version_newer("0.10.0","0.9.9")`, but not `version_newer("0.2.0","0.2.0")`.
  - `elevate::tests::quotes_like_windows`: `["admin","install","--plan","C:\\x y\\p.json"]` gives `admin install --plan "C:\x y\p.json"`, and an arg ending with a backslash inside quotes is doubled.
- [ ] **Step 2: Run `cargo test install elevate`.** Expected: FAIL.
- [ ] **Step 3: Implement** `service`, `elevate`, `install` and the CLI service subcommands on the new API.
- [ ] **Step 4: Verification gate.** Run fmt, clippy and test. The real `WinSystem`, UAC and HKLM paths are not run automatically; the user verifies them with one manual install (see Task 10).

---

### Task 7: GUI foundation: binary, theme, trees

**Files:**
- Modify: `Cargo.toml`. `[[bin]] name = "tailpipe", path = "src/main.rs"`. Windows deps:
  - `eframe = { version = "0.36", default-features = false, features = ["wgpu", "persistence", "default_fonts", "accesskit"] }`
  - `egui-phosphor = "0.14"`
  - `rfd = "0.18"`

  Windows dev-dep: `egui_kittest = { version = "0.36", features = ["wgpu", "snapshot", "eframe"] }`.
- Create: `src/main.rs`, `src/gui/mod.rs`, `src/gui/theme.rs`, `src/gui/tree.rs`, `src/gui/source.rs`, `src/gui/loader.rs`

**Interfaces:**
- `src/main.rs`:
  - `#![cfg_attr(windows, windows_subsystem = "windows")]`
  - `service-run [--config X]` → `service::run_dispatcher(resolved)`
  - `admin …` → `std::process::exit(install::admin_main(&args))`
  - otherwise `gui::run(config_override)`
  - Non-Windows: print "The Tailpipe GUI is Windows-only for now; use tailpipe-cli." and exit 1.
- `gui::run(config: Option<PathBuf>) -> anyhow::Result<()>` uses `eframe::run_native("Tailpipe", NativeOptions { renderer: Wgpu, viewport: 1180×760, min 900×560, icon, … })`.
- `theme`:
  - `pub struct Palette { pub accent: Color32, pub accent_soft: Color32, pub folder: Color32, pub file: Color32, pub muted: Color32, pub guide: Color32, pub danger: Color32, pub ok: Color32, pub panel: Color32, pub border: Color32 }`
  - `pub fn palette(dark: bool) -> Palette`
  - `pub fn install(ctx: &egui::Context)`: fonts (Malgun Gothic first, then phosphor, then default), text styles (Body 14, Small 12.5, Button 14, Heading 17, Monospace 13), spacing, `visuals` from `ctx.system_theme()`.
  - `pub const ROW_H: f32 = 26.0`
- `source`:
  - `pub struct Entry { pub name: String, pub is_dir: bool, pub size: u64, pub mtime_ns: i64 }`
  - `pub trait Source: Send + Sync { fn list(&self, path: &str) -> anyhow::Result<Vec<Entry>>; fn label(&self) -> String; }`
  - `pub struct LocalSource` (`path` is an absolute Windows path; `""` = roots) and `pub fn local_roots() -> Vec<(String, PathBuf, RootKind)>`:
    - quick access: Desktop, Documents, Downloads, Pictures from `SHGetKnownFolderPath`, or `USERPROFILE` subfolders
    - drives from `GetLogicalDrives`
  - `pub enum RootKind { Quick, Drive }`
  - `pub struct RemoteSource { pub cfg: Config, pub host: String }` uses `client::list`. Remote paths are POSIX (`a/b`).
  - Local sort: folders first, then case-insensitive name. Skip symlinks and transfer temp files, the same rules as LIST.
- `loader`:
  - `pub struct Loader` holds 4 worker threads.
  - `pub fn request(&self, key: LoadKey, src: Arc<dyn Source>, path: String)`
  - `pub fn poll(&self) -> Vec<(LoadKey, anyhow::Result<Vec<Entry>>)>`
  - It calls `ctx.request_repaint()` when a result lands.
  - `pub struct LoadKey { pub tree: TreeId, pub node: NodeId, pub generation: u64 }`. Stale generations are dropped.
- `tree`:
  - `pub struct TreeModel { … }`
  - `pub fn new(roots: Vec<RootSpec>) -> Self`
  - `pub fn rows(&self) -> &[Row]`: flattened, cached, rebuilt when dirty.
  - `pub fn toggle(&mut self, id) -> Option<(NodeId, String)>`: returns the load request when a dir is first expanded.
  - `pub fn apply(&mut self, id, Result<Vec<Entry>, String>)`
  - `pub fn refresh(&mut self, path: &str) -> Vec<(NodeId, String)>`
  - `pub fn select(&mut self, id, mods: Modifiers)`: plain / ctrl toggle / shift range over visible rows.
  - `pub fn selected_paths(&self) -> Vec<NodePath>`
  - `pub fn folders_only: bool` (the explorer view's middle tree)
  - `Node.load: Load { NotLoaded, Loading, Loaded, Failed(String) }`
  - `pub fn show(ui, model, palette, loader_cb) -> TreeResponse { pub activated: Option<NodeId>, pub drag_started: Option<Vec<NodePath>>, pub dropped_on: Option<NodeId> }`
  - Drawing uses `ScrollArea::vertical().show_rows(ROW_H, rows.len(), …)`. Each row has:
    - indent guides: 1 px lines at `depth × 18 px`
    - a chevron (`CARET_RIGHT`/`CARET_DOWN`)
    - an icon (`FOLDER`/`FOLDER_OPEN`/`FILE`/`HARD_DRIVE`/`STAR`)
    - the name
    - the size, right-aligned and muted
    - the date, muted
    - a spinner while Loading
    - an error row (`WARNING` + message + [다시 시도]) on Failed

- [ ] **Step 1: Write failing tests** (`src/gui/tree.rs` and `src/gui/source.rs`, `cfg(windows)`):
  - `flatten_orders_and_indents`: rows depth and order after expanding two levels.
  - `collapse_hides_descendants`
  - `shift_selects_a_visible_range`, `ctrl_toggles`
  - `apply_sorts_and_marks_loaded`
  - `failed_load_shows_error_and_can_retry`: apply Err; `toggle` again re-requests the load.
  - `stale_generation_is_ignored`: after `refresh`, an old-generation result is dropped.
  - `flatten_100k_rows_quickly`: a root with 100,000 children, expanded. `rows().len() == 100_001` and the rebuild takes under 300 ms.
  - `local_source_lists_korean_and_spaces`: temp dir with `"새 폴더"`, `"보고서 최종.txt"`, `".a.tsft.part"`. The result is `["새 폴더", "보고서 최종.txt"]` with is_dir true/false.
- [ ] **Step 2: Run `cargo test --bin tailpipe` (or `--lib` if gui lives in the lib).** Expected: FAIL. **Decision:** `gui` lives in the library as `#[cfg(windows)] pub mod gui` so `tests/` can drive it.
- [ ] **Step 3: Implement** theme, source, loader, tree and a minimal `App` that shows the local tree. The window opens on `cargo run --bin tailpipe`.
- [ ] **Step 4: Verification gate.** Run fmt, clippy and test. Also take one kittest snapshot `tests/snapshots/local_tree.png` of the minimal app with a fake `Source`, and inspect it visually: fonts render Korean, icons show, guides are visible.

---

### Task 8: Views, devices, transfer queue, conflict dialog

**Files:**
- Create:
  - `src/gui/app.rs` (state + top bar + view switch)
  - `src/gui/side_by_side.rs`
  - `src/gui/explorer.rs`
  - `src/gui/devices_panel.rs` (device picker model)
  - `src/gui/queue.rs`
  - `src/gui/conflict_dialog.rs`
- Create: `tests/common/mod.rs` (move `TestServer`, `scratch`, `PSK` here from `tests/e2e.rs`), `tests/gui_queue.rs` (`cfg(windows)`), `tests/gui_snapshots.rs` (`cfg(windows)`)

**Interfaces:**
- `queue`:
  - `pub enum Direction { Push, Pull }`
  - `pub struct JobSpec { pub dir: Direction, pub host: String, pub host_label: String, pub local: PathBuf, pub remote: String }`
    - Push: `local` is the source file/folder and `remote` the destination dir.
    - Pull: `remote` is the source and `local` the destination dir.
  - `pub enum JobState { Waiting, Connecting, NeedsAnswer, Running, Done, PartlyFailed, Failed(String), Cancelled }`
  - `pub struct Job { pub id: u64, pub spec: JobSpec, pub state: JobState, pub stats: Arc<Stats>, pub summary: Option<Summary>, pub started: Option<Instant> }`
  - `pub struct ConflictAsk { pub job: u64, pub conflicts: Vec<Conflict>, pub reply: crossbeam_channel::Sender<Result<Vec<bool>, String>> }`
  - `pub struct Queue`:
    - `pub fn new(cfg: impl Fn() -> Config + Send + Sync + 'static, wake: impl Fn() + Send + Sync + 'static) -> Queue`
    - `pub fn add(&self, spec: JobSpec) -> u64`
    - `pub fn cancel(&self, id: u64)`
    - `pub fn clear_finished(&self)`
    - `pub fn jobs(&self) -> Vec<JobView>` (a snapshot for drawing)
    - `pub fn take_question(&self) -> Option<ConflictAsk>`
    - `pub fn finished_since(&self, mark: u64) -> Vec<(u64, JobSpec)>` (drives tree refresh)
    - `pub fn shutdown(&self, wait: Duration) -> bool`
  - Workers: one thread per host, created on demand, running that host's jobs in FIFO order. Each job uses `Options { stats, abort, ui: Some(Ui::Quiet), on_conflict: Ask(resolver) }`. The resolver posts a `ConflictAsk` and blocks on its reply, also selecting on the job's abort (abort → `Err(CANCELLED)`).
  - The state is `Cancelled` when the error text contains `CANCELLED` or the job's abort was triggered by `cancel`.
- `JobView` exposes: progress fraction (`data_bytes/total_data_bytes`), speed (EMA over 1 s), ETA, the failures list.
- `conflict_dialog`:
  - `pub struct ConflictDialog { ask: ConflictAsk, overwrite: Vec<bool> }`
  - `pub fn show(&mut self, ctx, palette) -> Option<Result<Vec<bool>, String>>`
  - A modal (`egui::Modal`) titled `같은 이름의 파일이 있습니다 (N개)` with a `show_rows` table and these columns:
    - checkbox
    - 이름
    - 보내는 파일 (size · `YYYY-MM-DD HH:MM`)
    - 받는 쪽 파일 (the same, with the newer side in accent)
  - Buttons: `모두 덮어쓰기`, `모두 건너뛰기`, `선택한 대로 진행`, `전송 취소`.
  - `Esc` = 전송 취소.
- `devices_panel`:
  - `pub struct DeviceList { pub devices: Vec<DeviceView>, pub selected: Option<String /*name*/>, pub manual: String }`
  - `pub struct DeviceView { pub dev: Device, pub has_tailpipe: Option<bool> }`
  - Refresh runs in the background (`devices::list` + `probe(ip:port, 1 s)` for online peers). Self is hidden.
  - "직접 입력" accepts a host name or IP.
- `app`:
  - `pub struct App` with `impl eframe::App`, holding:
    - `view: View { SideBySide, Explorer }`, persisted in eframe storage together with the last device, last remote path and last download folder
    - config path
    - Loader, Queue
    - the trees: local tree, remote tree for side-by-side, explorer folder tree, explorer file table state
    - the settings panel open flag
  - Top bar: device combo (`● HOME-NAS ▾`, a green dot = online with Tailpipe, a gray dot = no Tailpipe/offline), segmented `나란히 | 탐색기`, right-aligned `⚙`.
  - Bottom panel: the queue (resizable, default 150 px). Rows show direction icon, `src → dst`, progress bar, `910 MB/s`, `남은 시간 1분 20초`, status text, `[취소]`; failures expand. Header `[완료 지우기]`.
  - Remote errors are mapped to Korean through `client::Refused`:
    - AUTH_FAILED → "연결 키가 다릅니다. 설정에서 같은 키를 넣으세요."
    - old server → "상대 PC의 Tailpipe가 오래된 버전입니다."
    - DENIED → "상대 PC에서 이 작업을 허용하지 않았습니다."
    - BAD_PATH → "폴더를 찾을 수 없습니다."
    - Connect failure → "연결할 수 없습니다 (상대 PC가 꺼져 있거나 Tailpipe가 실행 중이 아님)."
- `side_by_side`: left `내 PC` tree, right `<device> 공유 폴더` tree. The centre column has `→ 보내기` and `← 받기`, enabled only when sources and a destination are selected. The destination is the selected folder, or the folder that contains the selected file. Dragging rows onto the other tree's folder enqueues jobs.
- `explorer`:
  - Left: device list.
  - Centre: remote folders-only tree.
  - Right: a file table for the selected folder (`egui_extras::TableBuilder`? Avoid new deps: custom `show_rows` grid with header buttons for sort by 이름/크기/수정 시각, folders first).
  - Toolbar: breadcrumb path, `↑ 올리기` (rfd pick files or folder), `↓ 내려받기` (rfd pick folder, remembering the last one), `새로 고침`.
  - Files dropped from Windows Explorer (`ctx.input(|i| i.raw.dropped_files)`) upload to the current folder.

- [ ] **Step 1: Write failing queue tests** in `tests/gui_queue.rs` (real loopback server via `tests/common`):
  - `queue_runs_a_push_and_reports_done`: the state reaches `Done`; `finished_since(0)` contains the job.
  - `queue_runs_jobs_for_one_host_in_order`: two pushes into the same remote dir; the second starts after the first is Done.
  - `queue_conflict_roundtrip_large`: 3,000 small conflicting files. `take_question()` delivers 3,000 conflicts; replying `Ok(vec![false; 3000])` gives `Done` with nothing overwritten.
  - `queue_cancel_while_waiting_for_answer`: `cancel(id)` while NeedsAnswer → `Cancelled` within 2 s.
  - `queue_reports_unreachable_host`: host `127.0.0.1` on a closed port → `Failed(msg)` within 15 s and the UI thread is never blocked (the test only polls `jobs()`).
  - `queue_shutdown_cancels_running_jobs`: a 200 MiB push, `shutdown(5 s)` returns true; the server keeps resumable partials.
- [ ] **Step 2: Run `cargo test --test gui_queue`.** Expected: FAIL.
- [ ] **Step 3: Implement** queue, then app/top bar, side-by-side, explorer, devices panel, conflict dialog.
- [ ] **Step 4: Write snapshot tests** in `tests/gui_snapshots.rs`. They build `App` with a fake `Source` (a fixed tree: `backup/2026/사진…`, sizes, dates), a fake device list and preset queue jobs, at size 1180×760:
  - `snap_side_by_side`
  - `snap_explorer`
  - `snap_conflict_dialog`
  - `snap_queue_running`
  - `snap_dark_side_by_side`

  Use `Harness::builder().with_size(..).build_eframe(..)` and `harness.snapshot("name")`. Commit-ready PNGs go in `tests/snapshots/`.
- [ ] **Step 5: Verification gate.** Run fmt, clippy and test. Then open each PNG and check alignment, Korean text, icons, guide lines, the accent use and the dialog layout. Fix the look and re-snapshot (`UPDATE_SNAPSHOTS=1 cargo test --test gui_snapshots`) until it is neat.

---

### Task 9: Settings panel and setup screen

**Files:**
- Create: `src/gui/settings.rs`, `src/gui/setup.rs`
- Modify: `src/gui/app.rs`, `src/gui/mod.rs`
- Test: unit tests in `setup.rs`, snapshots in `tests/gui_snapshots.rs`

**Interfaces:**
- `setup`:
  - `pub enum Startup { Setup { prefill: Prefill }, Portable(PathBuf), Installed(PathBuf), OfferUpdate { installed: Installed }, LaunchInstalled(PathBuf) }`
  - `pub fn decide_startup(exe: &Path, cli_config: Option<&Path>, beside_exe_config_exists: bool, installed: Option<&Installed>, my_version: &str) -> Startup`, a pure function. Rules:
    1. A cli/env config → `Installed(path)`. Treat it as a normal run with that config.
    2. A config beside the exe → `Portable`.
    3. Running from the installed exe (same canonical path) → `Installed(program_data_path())`.
    4. Installed and this exe is newer → `OfferUpdate`.
    5. Installed and same or older → `LaunchInstalled(installed.exe)`. The caller spawns it and exits.
    6. Otherwise → `Setup` (prefill from `install::legacy_import()`).
  - `pub struct Prefill { pub psk: Option<String>, pub share: Option<install::Share>, pub transfer: Option<TransferConfig> }`
  - Setup screen (centered card, 560 px wide):
    - Heading `Tailpipe 설치`.
    - Section `연결 키`: radio `새로 만들기` / `다른 PC의 키 붙여넣기` (the text field is masked with a show toggle and validates as 64 hex chars), with the help line `같은 키를 쓰는 PC끼리만 파일을 주고받을 수 있습니다.`
    - Checkbox `이 PC의 폴더를 다른 PC와 공유`, which shows a folder picker plus `올리기 허용`/`내려받기 허용`.
    - Checkbox `바탕 화면 바로 가기`.
    - Buttons `설치` (primary) and `설치하지 않고 실행`.
    - While installing: spinner `설치하는 중… (관리자 권한 확인 창이 뜹니다)`. Failure: an error card with the message from `<plan>.result.json`. Success: launch the installed exe, then close.
    - If legacy files were found: the note `예전 TSFT 파일은 그대로 두었습니다: <path>`.
- `settings` (right side panel, 360 px):
  - `연결 키`: masked value, `복사`, `새로 만들기` (confirm: other PCs must get the new key too), `붙여넣기`.
  - `이 PC 공유`:
    - toggle, folder, allow flags
    - service state from `service::query` (`실행 중`/`중지됨`/`설치 안 됨`)
    - `로그 열기` (opens `default_log_path` with `explorer`)
    - `적용`. Installed mode → `elevate::run_as_admin(exe, ["admin","apply-config","--file",tmp,"--share",0|1])`. Portable → write the beside-exe file directly; sharing is disabled with the note `공유는 설치한 뒤에 켤 수 있습니다.`
  - `전송 고급` (collapsed): streams 1–8, zstd level 1–19, slab 1–16 MiB.
  - `정보`: version, config path, log path, and `제거…` (runs the installed uninstall string).

- [ ] **Step 1: Write failing tests** for `decide_startup`, one per rule (6 cases), plus:
  - `psk_field_validates_hex`: 64 hex accepted; 63 chars or non-hex rejected.
  - `snap_setup_screen` and `snap_settings_panel` snapshots.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement** setup and settings, and wire `gui::run` through `decide_startup`.
- [ ] **Step 4: Verification gate.**
  - Run fmt, clippy and test, and review the snapshots.
  - Manual: run `target\debug\tailpipe.exe` from the project folder → the setup screen shows. `설치하지 않고 실행` writes `tailpipe.toml` beside the exe and opens the main window. Delete the test config afterwards.

---

### Task 10: Icon, packaging, CI, docs, release

**Files:**
- Create: `assets/tailpipe.ico` (16/32/48/256) and `assets/tailpipe-256.png`. Generate them once with `tools/make_icon.ps1` (System.Drawing). The drawing is a rounded-square blue (#2563EB) tile with a white pipe/elbow glyph. Commit the script and its outputs.
- Create: `build.rs`. On a Windows target, `winresource` sets the icon, `ProductName = Tailpipe`, `FileDescription = Tailpipe file transfer`, and the version from `CARGO_PKG_VERSION`. Add `[build-dependencies] winresource = "0.1"`.
- Modify: `src/gui/mod.rs` (window icon from the PNG), `.github/workflows/ci.yml` (upload both exes), `README.md` (Korean rewrite), `docs/design.md`, the memory file `tsft-project.md`.

**README must cover:**
- install by double-click
- what the setup screen asks
- the SmartScreen/unsigned note
- using both views
- conflict prompts
- uninstall via Windows Settings → Apps
- the `tailpipe-cli` usage, carrying over the current content with the `--on-conflict` flag
- the config search order (§11)
- building

**docs/design.md:** add deviations for LIST (`op 3`), the conflict step (`action 3`, `0x0C`/`0x0D`, `client_flags` bit), and the server identity in HELLO_ACK.

- [ ] **Step 1: Generate the icon** and add `build.rs`. Running `cargo build --release` gives `tailpipe.exe` with the icon in Explorer.
- [ ] **Step 2: Final verification gate.**
  - `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` (all pass)
  - `cargo build --release`
  - copy `target\release\tailpipe.exe` and `tailpipe-cli.exe` to the project root and delete the old root `tsft.exe`
  - smoke test on loopback with the release CLI (push/pull/list via GUI-less paths)
- [ ] **Step 3: Update the README, `docs/design.md` and memory.** In memory, note that the repo name is `tailpipe` and that the exe pair sits in the project root. Tell the user which parts need their one manual install check: UAC, service, HKLM uninstall entry, firewall rule, shortcuts.
