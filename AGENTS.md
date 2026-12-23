# AGENTS.md

Operational guide and contributor conventions for `antigravity-firstping`.

## Deploying for a User (Agent Runbook)

When a user asks you to deploy `antigravity-firstping` on a Linux, macOS, or Windows machine, run everything autonomously and pause **only** if human OAuth sign-in is required.

1. **Install the binary (no `sudo` or Administrator required):**
   - **Linux / macOS:**
     - From a local clone: `./install.sh` (or `./install.sh --from-source` if no release binary exists yet).
     - Remote one-liner: `curl -fsSL https://raw.githubusercontent.com/raydenhui/antigravity-firstping/main/install.sh | bash`
     - In non-interactive shells, prepend `~/.local/bin` before running any commands (`export PATH="$HOME/.local/bin:$PATH"`) so both `antigravity-firstping` and `agy` resolve, and so `service install` bakes `~/.local/bin` into the unit `PATH`.
   - **Windows (PowerShell):**
     - From a local clone: `.\install.ps1` (or `.\install.ps1 -FromSource` if no Windows release zip exists yet).
     - Remote one-liner: `irm https://raw.githubusercontent.com/raydenhui/antigravity-firstping/main/install.ps1 | iex`
     - Prepend `$env:LOCALAPPDATA\Programs\antigravity-firstping` to `$env:PATH` in the current shell (`$env:PATH = "$env:LOCALAPPDATA\Programs\antigravity-firstping;$env:PATH"`) if not already present.

2. **Check readiness with `doctor --json`:**
   ```bash
   antigravity-firstping doctor --json
   ```
   Follow `exit_code` and `next_action` strictly:
   - `3` (`install_agy`): Official `agy` CLI (v1.5.22+) is missing from `PATH`. Help install it or report the exact missing binary error.
   - `4` (`remove_byok`): `~/.gemini/antigravity-cli/settings.json` (`%USERPROFILE%\.gemini\antigravity-cli\settings.json` on Windows) sets `"modelProvider": "gemini"`, which routes local runs to an API key instead of subscription quota. Confirm with the user before removing `modelProvider`.
   - `2` (`human_login`, `human_interaction_required: true`): **STOP and ask the user to log in.** Never run `agy login` or `antigravity-firstping login` inside a non-TTY background shell (OAuth requires browser or interactive code entry). Hand the user the exact command in `human_hint`:
     - Desktop: `antigravity-firstping login`
     - Headless SSH: `antigravity-firstping login --no-browser`
   - `0` (`install_service` or `ready`): Continue to Step 3.

3. **Dry-run and enable auto-start:**
   ```bash
   antigravity-firstping once --dry-run --json
   ```
   - Check `checks.service.manager_available` (`systemd_available` on Linux, `launchd_available` on macOS, `task_scheduler_available` on Windows) in `doctor --json` (or `antigravity-firstping service status --json`):
     - If `true`: run `antigravity-firstping service install`.
       - On headless Linux where `checks.service.linger` is not `"yes"`, advise the user to run `loginctl enable-linger "$USER"` so the service runs across reboots without an active SSH login.
       - On Mac mini / headless macOS (`checks.service.manager == "launchd"`), advise enabling Automatic Login in System Settings → Users & Groups and running `sudo pmset -a sleep 0 autorestart 1` so the LaunchAgent starts on boot and stays awake.
       - On Windows (`checks.service.manager == "task_scheduler"`), `service install` registers and immediately starts the silent `AntigravityFirstPing` scheduled task (`LogonTrigger`, `LeastPrivilege`, no Admin required). If the machine is an unattended mini-PC, mention keeping it awake or enabling Wake-to-Run in Task Scheduler.
     - If `false` (container or non-systemd WSL): run `antigravity-firstping service install --cron` (if `crontab` is available), or run `antigravity-firstping run` under Docker Compose / the environment's process supervisor.

4. **Verify live status and report back:**
   ```bash
   antigravity-firstping status --json
   antigravity-firstping service status --json
   ```
   Background daemon logs are written to `~/.local/state/antigravity-firstping/firstping.log` on Linux/macOS and `%LOCALAPPDATA%\antigravity-firstping\firstping.log` on Windows. Report the active tracked pools, next scheduled UTC reset (`end_time_utc`), and service health.

---

## Architecture & Hard Invariants

Pure `std`-only Rust (`edition = "2021"`, **zero external crates** in `Cargo.toml`).

### File Map
- `src/main.rs` / `src/lib.rs`: thin binary entrypoint and module exports
- `src/cli.rs`: CLI command router (`login`, `run`, `once`, `status`, `doctor`, `config`, `service`)
- `src/scheduler.rs`: closed-loop timer state machine, daily fetch cap, cooldowns, circuit breaker
- `src/agy.rs`: subprocess wrapper around the official `agy` CLI with bounded timeouts and Windows `.exe`/`.cmd` resolution
- `src/parser.rs`: weekly quota bucket parser, model selector, and ping JSON envelope parser
- `src/state.rs`: atomic `state.json` persistence (`tmp.<pid>` + `0600` on Unix + `fsync` + cross-platform atomic replace)
- `src/config.rs`: XDG (Linux/macOS) and `%APPDATA%`/`%LOCALAPPDATA%` (Windows) config loader and validator
- `src/platform/{mod,unix,linux,macos,windows,cron,systemd_unit,launchd_plist,windows_task,fallback}.rs`: `flock` / `LockFileEx` lockfile, `pipe`+`poll(2)` / Win32 `WaitForSingleObject` sleeper, Linux `systemd --user`, macOS `launchd`, Windows Task Scheduler, and user `crontab` helpers
- `packaging/{systemd,launchd,windows}/`: reference service unit / plist / Task Scheduler XML templates
- `install.sh`, `install.ps1`: user-space installers for Linux/macOS and Windows
- `Dockerfile`, `compose.yaml`, `docs/deployment.md`: optional Docker Compose build/setup and platform/alternative deployment guides
- `src/webhook.rs`: optional zero-idle-cost `curl -K -` (`curl.exe` on Windows) JSON alert sender
- `src/json.rs`, `src/time_util.rs`, `src/log.rs`: pure-`std` RFC 8259 JSON, UTC RFC 3339 math, 2 MiB rotating logger
- `tests/integration_tests.rs`: end-to-end binary tests driven by mock `agy` scripts (`.sh` on Unix, `.cmd` on Windows)

### Non-Negotiable Rules
1. **Official `agy` CLI only:** Never extract OAuth tokens from system keyrings or call undocumented private endpoints. Always strip `GEMINI_API_KEY` from `agy` child runs and pass `--settings '{"useG1Credits":false}'` + `--disable-slash-commands` on pings so AI Credit overages are never billed.
2. **No external Cargo dependencies:** Keep `[dependencies]` empty so builds stay fast, small (~560 KB binary, ~1.4 MB idle RSS), and offline-friendly.
3. **Zero-polling stored-timer design:** Persist `end_time_utc` in `state.json`. If active future timers exist on startup/restart, resume kernel wait (`poll(2)` / `WaitForSingleObject`) with **0** server fetches.
4. **Max 1 usage fetch per 24h (`min_usage_fetch_interval_secs = 86400`):** Except for bounded error retries (`max_retries = 3`, `[30s, 120s, 300s]` backoff → `3600s` circuit breaker cooldown), never query `agy usage --json` more than once within 24 hours.
5. **Never fire early:** Only trigger `agy -p` when `end_time_utc` is missing (unstarted pool) or `now >= end_time_utc + safety_buffer_secs`.

---

## Commands

```bash
# Run all unit and integration tests
cargo test --all-targets --locked

# Build strict warning-free release binary
RUSTFLAGS="-D warnings" cargo build --release --locked

# Lint Unix installer script
bash -n install.sh && ./install.sh --dry-run
```

On Windows PowerShell:
```powershell
$env:RUSTFLAGS = "-D warnings"
cargo test --all-targets --locked
cargo build --release --locked
.\install.ps1 -DryRun
```

---

## Git Workflow

`main` is the only long-lived branch and must always build and pass tests.

1. **Branch per feature:** Create a branch from up-to-date `main` before the first edit (`feat/`, `fix/`, `docs/`, `chore/`, `test/`, `refactor/`).
2. **Commit at milestones:** One commit per working stage, not per file and not one giant commit at the end. A stage is something you can describe in one sentence.
3. **Push when a stage is done:** Do not sit on unpushed work across sessions.
4. **Open one pull request when the feature is complete:** Not per stage. The PR body explains what changed, why, and how it was tested.
5. **Squash merge, then delete the branch:** Keep the squash commit message aligned with Conventional Commits.

Commit messages use **Conventional Commits**:

```text
<type>(<scope>): <short summary>
```

Types: `feat`, `fix`, `docs`, `test`, `refactor`, `chore`, `perf`, `ci`.  
Scopes: `cli`, `scheduler`, `parser`, `agy`, `platform`, `state`, `config`, `workflows`, `docs`.

Never force-push to `main`. Never commit directly to `main`.

### Releases

Push a `vX.Y.Z` tag to trigger `.github/workflows/release.yml`, which compiles static Linux musl binaries (`x86_64` and `aarch64`), macOS binaries (`aarch64` and `x86_64`), and Windows binaries (`x86_64` and `aarch64` `.zip`), generates `SHA256SUMS.txt`, and publishes the GitHub Release.

Before tagging a release, review every change since the previous tag:

```bash
git log --oneline "$(git describe --tags --abbrev=0)..main"
```

---

## Testing

Run `cargo test --all-targets --locked` before opening a pull request.

- **Unit tests:** Every pure function (`json`, `time_util`, `parser`, `config`, `state`, `scheduler` state machine, `systemd_unit`, `launchd_plist`, `windows_task`, `cron`) gets direct unit tests in its module. Do not mock what can be tested directly.
- **Integration tests:** Put end-to-end binary tests in `tests/integration_tests.rs` using mock `agy` scripts (`.sh` on Unix, `.cmd` on Windows) to exercise real CLI arguments, JSON outputs, exit codes, and `flock`/`LockFileEx` lock contention offline.
- **Assert specific values:** Check exact counts, error codes, and timestamps—not just exit success or non-null fields. When a test fails, confirm whether the test or the code is wrong before changing either.
- **CI test floor:** `.github/workflows/ci.yml` enforces `MINIMUM_VALIDATION_TESTS` across Linux, macOS, and Windows so dropped or skipped tests fail CI. Always raise `MINIMUM_VALIDATION_TESTS` when adding new tests.
