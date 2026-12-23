# Platform & Alternative Deployment Guides

The [main README](../README.md#quick-start-linux-macos--windows) covers quick setup for Linux (`systemd --user`), macOS (`launchd`), and Windows (`Task Scheduler`). Use the guides below for platform-specific always-on tuning, Docker Compose, or a daemonless `cron` setup.

---

## Windows Native (Task Scheduler)

Recommended over WSL2 for Windows desktops, laptops, and mini-PCs:

- **Zero VM overhead:** Runs as a tiny native Windows binary (~2 MB RSS, `0.0%` CPU in Win32 `WaitForSingleObject`) instead of keeping a WSL2 Hyper-V VM alive (~300–500 MB RAM).
- **Reliable auto-start:** Starts automatically at user logon without needing to launch a WSL terminal or enable WSL systemd.
- **Native Credential Manager:** Uses the exact same Windows user session and `agy` OAuth session you use interactively.

1. **Install, sign in, and register the Scheduled Task (PowerShell, no Administrator required):**
   ```powershell
   irm https://raw.githubusercontent.com/raydenhui/antigravity-firstping/main/install.ps1 | iex
   # Ensure the install directory is on PATH for this session (or open a new terminal after updating User PATH)
   $env:PATH = "$env:LOCALAPPDATA\Programs\antigravity-firstping;$env:PATH"

   antigravity-firstping login
   antigravity-firstping doctor
   antigravity-firstping service install
   antigravity-firstping status
   ```

2. **What `service install` configures:**
   - Registers a user-level task named `AntigravityFirstPing` in Windows Task Scheduler (`%LOCALAPPDATA%\antigravity-firstping\AntigravityFirstPing.task.xml`) and starts it immediately.
   - Runs hidden (`<Hidden>true</Hidden>`) with `CREATE_NO_WINDOW` on child `agy` and `curl.exe` calls so no console window ever flashes.
   - Uses `<LogonType>InteractiveToken</LogonType>` and `<RunLevel>LeastPrivilege</RunLevel>` (no UAC prompt or Admin rights needed).
   - Sets `<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>` (overrides Task Scheduler's 72-hour default timeout), `<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>`, `<StartWhenAvailable>true</StartWhenAvailable>`, and automatic restart on failure (`PT1M` × 999).

3. **Paths, logs, and management:**
   - Config: `%APPDATA%\antigravity-firstping\config.json`
   - State, lock & rotating logs: `%LOCALAPPDATA%\antigravity-firstping\` (`state.json`, `run.lock`, `firstping.log`)
   - Inspect or remove:
     ```powershell
     antigravity-firstping service status
     antigravity-firstping service uninstall
     ```
   - **Always-on PC / sleep tip:** If your Windows PC sleeps overnight, it will trigger the firstping as soon as it wakes up (or you can prevent sleep in Windows Power Settings / enable **Wake the computer to run this task** on `AntigravityFirstPing` in `taskschd.msc`).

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
