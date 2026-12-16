# antigravity-firstping

**Maximize your Google Antigravity potential — greed every weekly quota reset automatically.**

[![CI](https://github.com/raydenhui/antigravity-firstping/actions/workflows/ci.yml/badge.svg)](https://github.com/raydenhui/antigravity-firstping/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platform: Linux | macOS](https://img.shields.io/badge/platform-Linux%20%7C%20macOS-lightgrey.svg)
![Zero Dependencies](https://img.shields.io/badge/dependencies-0%20crates-brightgreen.svg)

Google Antigravity's 7-day weekly quota window doesn't run on a fixed calendar — it only starts ticking when you send your **first prompt** after the previous window expires. Every idle hour or weekend gap between resets pushes your next reset out and silently burns free weekly quota cycles.

`antigravity-firstping` is a set-and-forget user-space daemon for Linux and macOS (Mac mini, Raspberry Pi, Orange Pi, or VPS) that wakes up seconds after each weekly window expires, sends one minimal prompt (`"Reply with only: ok"`) on the cheapest model, and immediately starts your next 7-day clock — **even while you're asleep, away, or off for the weekend.**

---

## Why? Stop Leaving Free Weekly Resets on the Table

With consumer Antigravity rolling windows, any idle gap $d$ after expiry stretches your effective cycle to $7 + d$ days:

| Average idle gap after expiry | Effective cycle | Resets per month (30.44d) | Resets per year (365.25d) |
| :--- | :--- | :--- | :--- |
| **0 min (`antigravity-firstping`)** | **7.0 days** | **4.35 / month** | **52.2 / year** |
| 12 hours idle | 7.5 days | 4.06 / month | 48.7 / year |
| 1 day idle | 8.0 days | 3.81 / month | 45.7 / year |
| 2 days idle (e.g. weekend) | 9.0 days | 3.38 / month | 40.6 / year |

### Key Highlights

- **Greed every reset across all pools:** Independently tracks both `gemini` and `claude` (Paid Pro/Ultra) weekly windows — even when their reset timestamps are staggered.
- **Set-and-forget home server daemon:** Runs natively on Linux (`systemd --user`) and macOS (`launchd` LaunchAgent — ideal for always-on Mac mini, Raspberry Pi, Orange Pi, or VPS setups).
- **Zero polling, ultra-lightweight:** Pure `std` Rust (**0 external crates**), ~650 KB binary, `< 2 MB` idle RSS, `0.0%` CPU in kernel `poll(2)` sleep, **0** server fetches on restart while a timer is active, and at most **1** usage check per 24h.
- **100% official & billing-safe:** Uses only the official `agy` CLI with `--settings '{"useG1Credits":false}'`, `--disable-slash-commands`, and `GEMINI_API_KEY` stripped — never calls private endpoints or bills AI Credit overages.
- **Human- and AI-agent-ready:** One-paste deployment prompt via [`AGENTS.md`](AGENTS.md), deterministic `doctor --json` exit codes, and clean `--json` status outputs.

---

## Quick Start (Linux & macOS)

### Option A — Deploy Yourself

**1. Install** (downloads a release binary or builds from source into `~/.local/bin`, no `sudo` required):

```bash
# One-liner
curl -fsSL https://raw.githubusercontent.com/raydenhui/antigravity-firstping/main/install.sh | bash

# Or from a local clone
git clone https://github.com/raydenhui/antigravity-firstping.git
cd antigravity-firstping
./install.sh
```

Ensure `~/.local/bin` is in your `PATH` (`export PATH="$HOME/.local/bin:$PATH"`).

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

### Option B — One-Paste AI Agent Deploy

Paste this into your coding agent on the target Linux or macOS machine (only the Google sign-in step needs you):

> Deploy `https://github.com/raydenhui/antigravity-firstping` on this machine following `AGENTS.md`. Install the binary, run `doctor --json`, pause and give me the exact `login` command only if sign-in is required, then enable the user service and confirm `status --json`.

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

## How It Works

1. **Startup:** Loads persisted `state.json`.
   - If active future `end_time_utc` timers exist, resumes sleeping immediately with **0** server fetches.
   - Otherwise queries `agy usage --json` once, detects active weekly pools (`gemini`, plus `claude` on Paid Pro/Ultra), and immediately sends `"Reply with only: ok"` using the cheapest model and lowest thinking effort (e.g. `gemini-4-hydrogen-low`, `claude-sonnet-5-5-low`) for any pool with no active timer.
2. **Sleep:** Blocks in kernel `poll(2)` until `end_time_utc + 15s` (`safety_buffer_secs`) with `0.0%` CPU and instant `SIGTERM`/`SIGINT` exit.
3. **Reset trigger:** Fires the minimal prompt strictly after expiry, waits 5s, and calls `agy usage --json` once to save the new 7-day `end_time_utc`.
4. **Daily cap & circuit breaker:** Enforces at most 1 usage fetch per 24h (`min_usage_fetch_interval_secs = 86400`), defers staggered multi-pool syncs cleanly, enforces a 6h per-pool ping cooldown, and stops retrying after 3 attempts (`[30s, 120s, 300s]` → `1h` cooldown).

---

## Prerequisites

- **Linux** (`x86_64`, `aarch64`) or **macOS** (Apple Silicon `aarch64` & Intel `x86_64`, macOS 11+; Windows Task Scheduler planned)
- **Official Antigravity CLI (`agy`)** v1.5.22+ installed and on `PATH`
- **Personal Google Account** (Free, Google AI Plus, Paid Google AI Pro, or Google AI Ultra; Workspace shared-quota tiers do not use consumer rolling clocks)
- **Rust toolchain** (`cargo` / `rustc` 1.70+) only if building from source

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

- **v0.2 (Current):** Linux (`systemd --user`) and macOS (`launchd` LaunchAgent) user-space daemons
- **Next:** Windows (Task Scheduler) and macOS `pmset` wake-from-sleep integration

## License

[MIT](LICENSE)
