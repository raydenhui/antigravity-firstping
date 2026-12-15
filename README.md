# antigravity-firstping

Lightweight Linux and macOS user-space daemon that triggers your first minimal Google Antigravity prompt right after each weekly quota window expires—maximizing monthly reset cycles without polling or root privileges.

- **Minimal footprint:** Pure `std` Rust (zero external crates), ~600 KB binary, ~1 MB idle RSS, `0.0%` CPU while sleeping.
- **Minimal server traffic:** Stores `end_time_utc` locally; makes **0** server fetches on restart while a timer is active and at most **1** usage check per day (except bounded retries).
- **ToS & billing safe:** Uses only the official `agy` CLI (`--settings '{"useG1Credits":false}'`, `--disable-slash-commands`, `GEMINI_API_KEY` stripped).
- **Ready for humans and AI agents:** Clean CLI prompts for humans; structured `--json` outputs and deterministic `doctor` exit codes for agents.

---

## Quick Start (Linux & macOS)

### Option A — Deploy Yourself

**1. Install** (downloads a release binary or builds from source into `~/.local/bin`, no `sudo` required):

```bash
git clone https://github.com/raydenhui/antigravity-firstping.git
cd antigravity-firstping
./install.sh
```

Ensure `~/.local/bin` is in your `PATH`.

**2. Sign in to Antigravity** (uses the official `agy login` OAuth flow):

```bash
# Desktop (opens browser)
antigravity-firstping login

# Headless server / VPS over SSH
antigravity-firstping login --no-browser
```

**3. Verify and enable auto-start** (Linux `systemd --user` / macOS `launchd` LaunchAgent):

```bash
antigravity-firstping doctor
antigravity-firstping service install
antigravity-firstping status
```

- **Linux headless servers:** Enable lingering once so your `systemd --user` service runs across reboots without an active SSH login:
  ```bash
  loginctl enable-linger "$USER"
  ```
- **Mac mini home servers (macOS):** `service install` creates `~/Library/LaunchAgents/io.github.raydenhui.antigravity-firstping.plist` and starts it immediately. See [Mac mini Home Server Setup](#mac-mini-home-server-setup) below to ensure it starts automatically on reboot and stays awake.

### Option B — Deploy with an AI Agent

Paste this into your coding agent on the target Linux or macOS machine (only the Google sign-in step needs you):

> Deploy `https://github.com/raydenhui/antigravity-firstping` on this machine following `AGENTS.md`. Install the binary, run `doctor --json`, pause and give me the exact `login` command only if sign-in is required, then enable the user service and confirm `status --json`.

---

## How It Works

Google Antigravity's consumer weekly quota window runs for 7 days starting on your **first prompt** after the previous window expires. Any idle gap $d$ pushes your next reset out ($7 + d$ days), reducing resets per month ($\frac{30.44}{7 + d}$).

1. **Startup:** Loads persisted `state.json`.
   - If active future `end_time_utc` timers exist, resumes sleeping immediately with **0** server fetches.
   - Otherwise queries `agy usage --json` once, detects active weekly pools (`gemini`, plus `claude` on Paid Pro/Ultra), and immediately sends `"Reply with only: ok"` using the cheapest model and lowest thinking effort (e.g. `gemini-4-hydrogen-low`) for any pool with no active timer.
2. **Sleep:** Blocks in kernel `poll(2)` until `end_time_utc + 15s` (`safety_buffer_secs`) with `0.0%` CPU and instant `SIGTERM`/`SIGINT` exit.
3. **Reset trigger:** Fires the minimal prompt strictly after expiry, waits 5s, and calls `agy usage --json` once to save the new 7-day `end_time_utc`.
4. **Daily cap & circuit breaker:** Enforces at most 1 usage fetch per 24h (`min_usage_fetch_interval_secs = 86400`), defers staggered multi-pool syncs cleanly, enforces a 6h per-pool ping cooldown, and stops retrying after 3 attempts (`[30s, 120s, 300s]` → `1h` cooldown).

---

## Mac mini Home Server Setup

If you run `antigravity-firstping` on an always-on Mac mini:

1. **Install and sign in:**
   ```bash
   curl -fsSL https://raw.githubusercontent.com/raydenhui/antigravity-firstping/main/install.sh | bash
   export PATH="$HOME/.local/bin:$PATH"
   antigravity-firstping login   # or `login --no-browser` over SSH
   antigravity-firstping doctor
   antigravity-firstping service install
   ```
2. **Start automatically after reboot / power loss:**
   - Enable **Automatic Login** for your user in **System Settings → Users & Groups** (LaunchAgents in `~/Library/LaunchAgents` load in your `gui/<uid>` session after login).
   - Keep the Mac mini awake and enable auto-boot after power loss:
     ```bash
     sudo pmset -a sleep 0 autorestart 1
     ```
3. **Logs & Keychain:**
   - Rotating daemon logs: `~/.local/state/antigravity-firstping/firstping.log`
   - `launchd` stdout/stderr: `~/.local/state/antigravity-firstping/launchd.log`
   - Running as a user LaunchAgent gives `agy` normal access to your login Keychain when signed in.

---

## Prerequisites

- **Linux** (`x86_64`, `aarch64`) or **macOS** (Apple Silicon `aarch64` & Intel `x86_64`, macOS 11+; Windows Task Scheduler planned)
- **Official Antigravity CLI (`agy`)** v1.5.22+ installed and on `PATH`
- **Personal Google Account** (Free, Google AI Plus, Paid Google AI Pro, or Google AI Ultra; Workspace shared-quota tiers do not use consumer rolling clocks)
- **Rust toolchain** (`cargo` / `rustc` 1.70+) if building from source

---

## CLI Commands

| Command | Description |
| :--- | :--- |
| `antigravity-firstping login [--no-browser]` | Sign in via official `agy login` |
| `antigravity-firstping run` | Run the zero-CPU sleep daemon in foreground |
| `antigravity-firstping once [--dry-run] [--force-sync] [--json]` | Run a single check/trigger pass and exit |
| `antigravity-firstping status [--refresh] [--json]` | Show stored timers (**0** server calls unless `--refresh`) |
| `antigravity-firstping doctor [--dump-usage] [--json]` | Check `agy`, auth, models, parser, and service manager |
| `antigravity-firstping config init [--force] \| show` | Create or inspect `~/.config/antigravity-firstping/config.json` |
| `antigravity-firstping service install \| uninstall \| status [--json] \| print` | Manage Linux `systemd --user` or macOS `launchd` auto-start |

`doctor` exit codes: `0` = ready, `1` = unexpected error, `2` = human login required, `3` = `agy` missing, `4` = BYOK `modelProvider` conflict.

---

## Configuration

Config file: `~/.config/antigravity-firstping/config.json` (override with `--config` or `XDG_CONFIG_HOME`).  
State & lock: `~/.local/state/antigravity-firstping/` (override with `--state-dir` or `XDG_STATE_HOME`).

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

- **`pools`**: Leave `[]` to auto-detect all weekly pools (`gemini`, `claude`), or set `["gemini"]` to restrict to Gemini only.
- **`pool_models`**: Optional explicit per-pool overrides, e.g. `{"gemini": {"model": "gemini-4-hydrogen-low", "effort": null}}`.
- **`webhook_url`**: Optional HTTP/HTTPS webhook endpoint for JSON alerts (`curl -K -` keeps tokens out of `ps`).

---

## Troubleshooting

- **Headless Linux keyring:** On `agy` v1.5.22+, when Secret Service (`org.freedesktop.secrets`) is unavailable on a headless server, `agy` automatically falls back to file-based OAuth credential storage (no `gnome-keyring` daemon required).
- **Daemon logs:** Background runs log to `~/.local/state/antigravity-firstping/firstping.log` (2 MiB rotating) by default, in addition to `systemd` journal output on Linux (`journalctl --user -u antigravity-firstping.service`) or `~/.local/state/antigravity-firstping/launchd.log` on macOS.
- **BYOK conflict (`exit 4`):** If `~/.gemini/antigravity-cli/settings.json` sets `"modelProvider": "gemini"`, `agy` bills an API key instead of your subscription. Remove `modelProvider` to track subscription quotas.
- **Inspect raw usage:** Run `antigravity-firstping doctor --dump-usage` to inspect the raw `agy usage --json` payload and parsed weekly buckets.

---

## Roadmap

- **v0.1 (Current):** Linux (`systemd --user`) and macOS (`launchd` LaunchAgent) user-space daemons
- **Next:** Windows (Task Scheduler) and macOS `pmset` wake-from-sleep integration

## License

[MIT](LICENSE)
