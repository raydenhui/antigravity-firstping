# antigravity-firstping

Ultra-lightweight user-space daemon that triggers your first minimal Google Antigravity prompt right after each weekly quota window expires—maximizing monthly reset cycles without polling or elevated privileges.

Built in pure Rust (`std`-only, zero external dependencies) for minimal memory (~1–3 MB RSS), `0.0%` CPU while pending, and straightforward portability from Linux to macOS and Windows.

---

## How It Works

Google Antigravity's consumer weekly quota window lasts 7 days from your **first prompt** after the previous window expires. Any idle delay $d$ between expiry and your next prompt pushes future resets forward ($7 + d$ days), shrinking your resets per month ($\frac{30.44}{7 + d}$).

`antigravity-firstping` avoids polling and guarantees minimal server traffic:

1. **Startup check:** Reads persisted `state.json`.
   - If valid future `end_time_utc` timers are already stored, it resumes sleeping locally with **zero** server calls.
   - If no timer exists yet (cold start or inactive pool), it queries `agy usage --json` once, detects active weekly pools (`gemini`, and `claude` on Paid Pro/Ultra), and immediately sends a minimal prompt (`"Reply with only: ok"`) using the cheapest model and lowest thinking effort (e.g. `gemini-4-hydrogen-low`).
2. **Zero-CPU wait:** Sleeps on a kernel `poll(2)` pipe up to `end_time_utc + 15s` (`safety_buffer_secs`), consuming ~0% CPU and waking instantly on `SIGTERM`/`SIGINT`.
3. **Expiry trigger & single sync:** Fires the minimal prompt right after the stored timer expires, waits 5s, and calls `agy usage --json` **once** to record the exact new 7-day `end_time_utc`.
4. **Hard 1-fetch/day cap:** Enforces `min_usage_fetch_interval_secs = 86400` in persisted `state.json` (except bounded error retries). If multiple weekly pools expire within 24 hours of each other, the second pool pings immediately on schedule, records a provisional `now + 7d` timestamp, and waits until 24h have elapsed before syncing once.
5. **ToS & Billing Safety:**
   - Calls **only** the unmodified official `agy` CLI (`agy login`, `agy usage --json`, `agy models`, `agy -p`). Never extracts OAuth tokens or calls private endpoints.
   - Always passes `--settings '{"useG1Credits":false}'` and `--disable-slash-commands`, and strips `GEMINI_API_KEY` from child runs so pings never burn Google One AI Credits or bypass your subscription quota.
   - Enforces a 6-hour per-pool ping cooldown (`min_ping_interval_secs`) and a 3-retry circuit breaker (`[30s, 120s, 300s]` → `1h` cooldown).

---

## Prerequisites

- **Linux** (macOS `launchd` and Windows Task Scheduler support planned)
- **Official Antigravity CLI (`agy`)** v1.5.22+ installed and on `PATH`
- **Personal Google Account** (Free, Google AI Plus, Paid Google AI Pro, or Google AI Ultra)
  - *Note:* Google Workspace Team, Workspace PAYG, and Gemini Enterprise shared-quota accounts do not use consumer 5-hour/weekly rolling clocks.
- **Rust toolchain** (`cargo` / `rustc` 1.70+) to build from source

---

## Quick Start (Linux)

### 1. Build & Install

```bash
git clone https://github.com/raydenhui/antigravity-firstping.git
cd antigravity-firstping
cargo build --release

mkdir -p ~/.local/bin
install -m 755 target/release/antigravity-firstping ~/.local/bin/antigravity-firstping
```

Ensure `~/.local/bin` is in your `PATH`.

### 2. Sign In to Antigravity

Desktop with browser:

```bash
antigravity-firstping login
```

Headless Linux server over SSH:

```bash
antigravity-firstping login --no-browser
```

> **Linux Keyring Note (Headless Servers):** `agy` stores encrypted OAuth session credentials using Linux Secret Service (`D-Bus` + `gnome-keyring` or `kwallet`). Make sure your user session keyring is unlocked (e.g., via `dbus-run-session` / PAM keyring unlock) so background runs can access cached tokens silently.

### 3. Verify Your Environment

```bash
antigravity-firstping doctor --dump-usage
```

This checks `agy --version`, login status, BYOK override absence, cheapest model resolution per pool, live `agy usage --json` parsing, and `systemd --user` status.

### 4. Test a Single Pass (Dry Run)

```bash
antigravity-firstping once --dry-run
```

### 5. Run Standalone or Enable Auto-Start (`systemd --user`)

Run directly in the foreground:

```bash
antigravity-firstping run
```

Or install as a regular user-space service (no `sudo` required, restarts automatically on reboot or failure):

```bash
antigravity-firstping service install
antigravity-firstping service status
```

On headless Linux servers/VPS where you are not logged in continuously, enable lingering once so your user service starts at boot:

```bash
loginctl enable-linger "$USER"
```

---

## CLI Commands

| Command | Description |
| :--- | :--- |
| `antigravity-firstping login [--no-browser]` | Authenticate via official `agy login` |
| `antigravity-firstping run` | Run the daemon in foreground until `SIGTERM`/`SIGINT` |
| `antigravity-firstping once [--dry-run] [--force-sync]` | Run a single check/trigger pass and exit |
| `antigravity-firstping status [--refresh] [--json]` | Inspect stored timers (**zero** server calls unless `--refresh`) |
| `antigravity-firstping doctor [--dump-usage]` | Run diagnostics on `agy`, auth, models, and parser |
| `antigravity-firstping config init [--force] \| show` | Generate or print `~/.config/antigravity-firstping/config.json` |
| `antigravity-firstping service install \| uninstall \| status \| print` | Manage Linux `systemd --user` auto-start |

---

## Configuration

Default location: `~/.config/antigravity-firstping/config.json` (override with `--config` or `XDG_CONFIG_HOME`).  
State & lock directory: `~/.local/state/antigravity-firstping/` (override with `--state-dir` or `XDG_STATE_HOME`).

See [`config.example.json`](config.example.json):

```json
{
  "agy_bin": "agy",
  "pools": [],
  "pool_models": {},
  "prompt": "Reply with only: ok",
  "safety_buffer_secs": 15,
  "post_ping_sync_delay_secs": 5,
  "min_usage_fetch_interval_secs": 86400,
  "min_ping_interval_secs": 21600,
  "command_timeout_secs": 60,
  "max_retries": 3,
  "retry_backoff_secs": [30, 120, 300],
  "error_cooldown_secs": 3600,
  "log_file": null,
  "webhook_url": null,
  "webhook_events": ["ping_success", "error", "auth_required"]
}
```

Key options:
- **`pools`**: Leave `[]` to auto-detect and track every weekly pool your account exposes (e.g., `gemini` + `claude` on Paid Pro/Ultra). Set `["gemini"]` to restrict to Gemini only.
- **`pool_models`**: Optional explicit overrides, e.g. `{"gemini": {"model": "gemini-4-hydrogen-low", "effort": null}}`.
- **`safety_buffer_secs`**: Seconds to wait past the stored UTC expiry before firing (default `15s`) so clock skew never hits the expiring week.
- **`webhook_url`**: Optional HTTP/HTTPS endpoint for JSON alerts (`curl -K -` passes URL and payload via stdin so tokens never appear in process `argv`).

---

## Roadmap

- **v0.1 (Current):** Linux user-space daemon + `systemd --user` auto-start
- **Next:** macOS (`launchd` LaunchAgent + `pmset` wake-from-sleep support)
- **Next:** Windows (native Task Scheduler integration + `WakeToRun`)

---

## License

[MIT](LICENSE)
