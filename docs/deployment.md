# Alternative Deployment Guides

The [main README](../README.md#quick-start-linux--macos) covers the recommended native setup (`systemd --user` on Linux and `launchd` on macOS). Use one of the options below if you prefer containers, a daemonless `cron` job, or an always-on Mac mini configuration.

---

## Docker Compose

Best for Linux homelabs, NAS appliances (Synology, TrueNAS, Unraid), Portainer/Dockge, or non-systemd WSL.

> **Why build locally?** The [`Dockerfile`](../Dockerfile) compiles `antigravity-firstping` and installs the official `agy` CLI (`linux_amd64_musl` / `linux_arm64_musl`) at build time rather than redistributing Google's proprietary `agy` binary in a public image.

1. **Clone and build the image:**
   ```bash
   git clone https://github.com/raydenhui/antigravity-firstping.git
   cd antigravity-firstping
   docker compose build
   ```

2. **Sign in once** (persisted in the `firstping-auth` volume):
   ```bash
   docker compose run --rm -it firstping login --no-browser
   docker compose run --rm firstping doctor
   ```

3. **Start the background container:**
   ```bash
   docker compose up -d
   ```

4. **Check live status or logs:**
   ```bash
   docker compose exec firstping status
   docker compose logs -f firstping
   ```

**Named volumes in [`compose.yaml`](../compose.yaml):**
- `firstping-auth` → `/home/firstping/.gemini` (OAuth credentials)
- `firstping-config` → `/home/firstping/.config/antigravity-firstping` (`config.json`)
- `firstping-state` → `/home/firstping/.local/state/antigravity-firstping` (`state.json`, `firstping.log`)

---

## Cron (No Daemon)

Best when `systemd --user` or `launchd` is unavailable (e.g., containers, minimal VPS, non-systemd WSL) or when you want **0 MB idle RAM**.

Because `antigravity-firstping once` reads `state.json` locally and exits immediately with **0 server calls** whenever all tracked timers are still in the future, running it periodically via user `crontab` requires no background daemon.

1. **Install the managed user `crontab` entry** (defaults to every 5 minutes; pass `--every <1..60>` to customize):
   ```bash
   antigravity-firstping service install --cron
   ```
   To preview the exact line without editing your crontab:
   ```bash
   antigravity-firstping service print --cron --every 5
   ```

2. **Verify or remove later:**
   ```bash
   antigravity-firstping service status --cron --json
   antigravity-firstping service uninstall --cron
   ```

---

## Mac mini Home Server

If you run `antigravity-firstping` natively via `launchd` on an always-on Mac mini:

1. **Install, sign in, and enable LaunchAgent:**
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
