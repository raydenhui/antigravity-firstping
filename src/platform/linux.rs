use std::env;
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::config::home_dir;
use crate::platform::ServiceInfo;
use crate::time_util::now_unix_millis;

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const POLLIN: i16 = 0x0001;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SIGNAL_NOTIFIED: AtomicBool = AtomicBool::new(false);
static SIGNAL_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_shutdown_signal(_sig: i32) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    if !SIGNAL_NOTIFIED.swap(true, Ordering::SeqCst) {
        let fd = SIGNAL_PIPE_WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte: u8 = b'x';
            unsafe {
                let _ = write(fd, (&byte as *const u8).cast::<c_void>(), 1);
            }
        }
    }
}

pub struct ProcessLock {
    _file: File,
    path: PathBuf,
}

impl ProcessLock {
    pub fn acquire(lock_path: &Path) -> Result<Self, String> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create lock directory '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(lock_path)
            .map_err(|e| format!("failed to open lock file '{}': {}", lock_path.display(), e))?;

        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::WouldBlock {
                let existing = fs::read_to_string(lock_path).unwrap_or_default();
                let pid_info = existing.trim();
                return Err(if pid_info.is_empty() {
                    format!("another instance is already holding '{}'", lock_path.display())
                } else {
                    format!(
                        "another instance (PID {}) is already holding '{}'",
                        pid_info,
                        lock_path.display()
                    )
                });
            }
            return Err(format!("flock failed on '{}': {}", lock_path.display(), err));
        }

        let _ = file.set_len(0);
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();

        Ok(Self {
            _file: file,
            path: lock_path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Interruptible, zero-CPU sleeper backed by POSIX pipe + poll(2) + SIGTERM/SIGINT handlers.
pub struct Sleeper {
    read_fd: i32,
    write_fd: i32,
}

impl Sleeper {
    pub fn new() -> Result<Self, String> {
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        SIGNAL_NOTIFIED.store(false, Ordering::SeqCst);

        let mut fds = [-1i32; 2];
        let rc = unsafe { pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(format!(
                "pipe() failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        SIGNAL_PIPE_WRITE_FD.store(fds[1], Ordering::SeqCst);
        unsafe {
            signal(SIGINT, handle_shutdown_signal);
            signal(SIGTERM, handle_shutdown_signal);
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    pub fn is_shutdown_requested(&self) -> bool {
        SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
    }

    /// Sleeps until `target_utc` (Unix seconds) using kernel poll(2) with 0% CPU.
    /// Returns `true` if target reached, `false` if interrupted by SIGINT/SIGTERM.
    pub fn sleep_until_utc(&self, target_utc: i64) -> bool {
        loop {
            if self.is_shutdown_requested() {
                return false;
            }
            let target_ms = (target_utc as i128) * 1000;
            let now_ms = now_unix_millis();
            let rem_ms = target_ms - now_ms;
            if rem_ms <= 0 {
                return true;
            }

            // Cap poll slice at 60s so suspend/resume or NTP clock jumps are detected promptly
            // while remaining at 0.0% CPU while blocked in the kernel.
            let slice_ms = rem_ms.min(60_000) as i32;
            let mut pfd = PollFd {
                fd: self.read_fd,
                events: POLLIN,
                revents: 0,
            };
            let rc = unsafe { poll(&mut pfd as *mut PollFd, 1, slice_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    if self.is_shutdown_requested() {
                        return false;
                    }
                    continue;
                }
                return false;
            }
            if rc > 0 && (pfd.revents & POLLIN) != 0 {
                return false;
            }
        }
    }

    pub fn sleep_secs(&self, secs: u64) -> bool {
        if secs == 0 {
            return !self.is_shutdown_requested();
        }
        let now_s = (now_unix_millis() / 1000) as i64;
        self.sleep_until_utc(now_s + secs as i64)
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        SIGNAL_PIPE_WRITE_FD.store(-1, Ordering::SeqCst);
        unsafe {
            if self.read_fd >= 0 {
                close(self.read_fd);
            }
            if self.write_fd >= 0 {
                close(self.write_fd);
            }
        }
    }
}

pub const SYSTEMD_UNIT_NAME: &str = "antigravity-firstping.service";

pub fn systemd_unit_path() -> PathBuf {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join("systemd").join("user").join(SYSTEMD_UNIT_NAME)
}

fn quote_systemd_arg(arg: &str) -> String {
    if arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '\\' || c == '%')
    {
        let escaped = arg
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%");
        format!("\"{}\"", escaped)
    } else {
        arg.to_string()
    }
}

/// Builds a deduplicated `PATH` string ensuring `exe_path`'s directory and `~/.local/bin` are included.
pub fn build_service_path_env(exe_path: &Path, current_path: Option<&str>) -> String {
    let mut entries: Vec<String> = Vec::new();
    let mut push_unique = |dir: String| {
        if !dir.is_empty() && !entries.iter().any(|existing| existing == &dir) {
            entries.push(dir);
        }
    };

    if let Some(parent) = exe_path.parent() {
        let s = parent.display().to_string();
        push_unique(s);
    }
    push_unique(home_dir().join(".local").join("bin").display().to_string());

    let has_current = current_path.map(|s| !s.trim().is_empty()).unwrap_or(false);
    if let Some(p) = current_path {
        for part in p.split(':') {
            push_unique(part.to_string());
        }
    }
    if !has_current {
        for fallback in ["/usr/local/bin", "/usr/bin", "/bin"] {
            push_unique(fallback.to_string());
        }
    }

    entries.join(":")
}

/// Checks whether `bin` resolves to an existing regular file under `path_env`.
pub fn resolve_in_path(bin: &str, path_env: &str) -> bool {
    if bin.is_empty() {
        return false;
    }
    if bin.contains('/') {
        return Path::new(bin).is_file();
    }
    path_env
        .split(':')
        .filter(|d| !d.is_empty())
        .any(|d| Path::new(d).join(bin).is_file())
}

pub fn render_systemd_unit(
    exe_path: &Path,
    config_path: &Path,
    state_dir: &Path,
    path_env: Option<&str>,
) -> String {
    let exec_start = format!(
        "{} run --config {} --state-dir {}",
        quote_systemd_arg(&exe_path.display().to_string()),
        quote_systemd_arg(&config_path.display().to_string()),
        quote_systemd_arg(&state_dir.display().to_string())
    );

    let effective_path = build_service_path_env(exe_path, path_env);
    let mut env_lines = Vec::new();
    if !effective_path.is_empty() {
        let escaped = effective_path.replace('\\', "\\\\").replace('"', "\\\"");
        env_lines.push(format!("Environment=\"PATH={}\"", escaped));
    }
    env_lines.push("PassEnvironment=DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR DISPLAY".to_string());

    let template = include_str!("../../packaging/systemd/antigravity-firstping.service.template");
    template
        .replace("{{EXEC_START}}", &exec_start)
        .replace("{{ENVIRONMENT_LINES}}", &env_lines.join("\n"))
}

pub fn install_systemd_service(
    exe_path: &Path,
    config_path: &Path,
    state_dir: &Path,
    agy_bin: &str,
) -> Result<String, String> {
    let unit_path = systemd_unit_path();
    if let Some(parent) = unit_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create systemd user dir '{}': {}",
                parent.display(),
                e
            )
        })?;
    }
    let path_env = env::var("PATH").ok();
    let effective_path = build_service_path_env(exe_path, path_env.as_deref());
    let unit_content =
        render_systemd_unit(exe_path, config_path, state_dir, path_env.as_deref());
    fs::write(&unit_path, unit_content)
        .map_err(|e| format!("failed to write '{}': {}", unit_path.display(), e))?;

    run_systemctl(&["--user", "daemon-reload"])?;
    run_systemctl(&["--user", "enable", SYSTEMD_UNIT_NAME])?;
    run_systemctl(&["--user", "restart", SYSTEMD_UNIT_NAME])?;

    let mut msg = format!("Installed and started {}", unit_path.display());
    if !resolve_in_path(agy_bin, &effective_path) {
        msg.push_str(&format!(
            "\nWarning: '{}' was not found in the service PATH ({}). Ensure `agy` is installed there or set `agy_bin` in config.json.",
            agy_bin, effective_path
        ));
    }
    if let Some(linger) = check_linger_status() {
        if linger != "yes" {
            let user = env::var("USER").unwrap_or_else(|_| "<user>".to_string());
            msg.push_str(&format!(
                "\nNote: loginctl Linger is '{}'. For headless servers to auto-start on boot without an active login, run:\n  loginctl enable-linger {}",
                linger, user
            ));
        }
    }
    Ok(msg)
}

pub fn uninstall_systemd_service() -> Result<String, String> {
    let unit_path = systemd_unit_path();
    let _ = run_systemctl(&["--user", "disable", "--now", SYSTEMD_UNIT_NAME]);
    if unit_path.exists() {
        fs::remove_file(&unit_path)
            .map_err(|e| format!("failed to remove '{}': {}", unit_path.display(), e))?;
    }
    let _ = run_systemctl(&["--user", "daemon-reload"]);
    Ok(format!("Uninstalled {}", unit_path.display()))
}

pub fn systemd_service_status() -> Result<String, String> {
    let unit_path = systemd_unit_path();
    if !unit_path.exists() {
        return Ok(format!(
            "systemd --user unit not installed (expected at {})",
            unit_path.display()
        ));
    }
    let out = Command::new("systemctl")
        .args(["--user", "status", SYSTEMD_UNIT_NAME, "--no-pager"])
        .output()
        .map_err(|e| format!("failed to run systemctl: {}", e))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut text = format!("Unit file: {}\n{}", unit_path.display(), stdout);
    if !stderr.trim().is_empty() {
        text.push_str(&format!("stderr: {}", stderr));
    }
    if let Some(linger) = check_linger_status() {
        text.push_str(&format!("Linger: {}\n", linger));
    }
    Ok(text)
}

pub fn query_service_info() -> ServiceInfo {
    let unit_path = systemd_unit_path();
    let installed = unit_path.exists();
    let systemd_available = Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    let (active, enabled) = if installed && systemd_available {
        let act = Command::new("systemctl")
            .args(["--user", "is-active", SYSTEMD_UNIT_NAME])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let en = Command::new("systemctl")
            .args(["--user", "is-enabled", SYSTEMD_UNIT_NAME])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        (act, en)
    } else if !systemd_available {
        ("unavailable".to_string(), "unavailable".to_string())
    } else {
        ("inactive".to_string(), "disabled".to_string())
    };

    ServiceInfo {
        supported: true,
        systemd_available,
        unit_path: Some(unit_path.display().to_string()),
        installed,
        active,
        enabled,
        linger: check_linger_status(),
    }
}

pub fn query_systemd_summary() -> Option<String> {
    let info = query_service_info();
    if !info.installed {
        if info.systemd_available {
            Some("not installed".to_string())
        } else {
            Some("not installed (systemd --user unavailable)".to_string())
        }
    } else {
        Some(format!(
            "installed (active={}, enabled={})",
            info.active, info.enabled
        ))
    }
}

pub fn check_linger_status() -> Option<String> {
    let user = env::var("USER").ok()?;
    let out = Command::new("loginctl")
        .args(["show-user", &user, "-p", "Linger", "--value"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

fn run_systemctl(args: &[&str]) -> Result<(), String> {
    let out = Command::new("systemctl")
        .args(args)
        .output()
        .map_err(|e| format!("failed to execute systemctl {}: {}", args.join(" "), e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "systemctl {} failed (exit {:?}): {} {}",
            args.join(" "),
            out.status.code(),
            stderr.trim(),
            stdout.trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn process_lock_blocks_second_holder_and_releases_on_drop() {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let lock_path = std::env::temp_dir().join(format!("firstping_lock_{}.lock", uniq));

        let lock1 = ProcessLock::acquire(&lock_path).expect("first lock succeeds");
        let lock2 = ProcessLock::acquire(&lock_path);
        assert!(lock2.is_err(), "second lock must fail while held");
        drop(lock1);

        let lock3 = ProcessLock::acquire(&lock_path).expect("re-acquire after drop");
        drop(lock3);
        let _ = fs::remove_file(&lock_path);
    }

    #[test]
    fn renders_systemd_unit_with_paths_and_safe_defaults() {
        let local_bin = home_dir().join(".local").join("bin").display().to_string();
        let rendered = render_systemd_unit(
            Path::new("/opt/firstping/antigravity-firstping"),
            Path::new("/home/user/.config/antigravity-firstping/config.json"),
            Path::new("/home/user/.local/state/antigravity-firstping"),
            Some("/usr/bin"),
        );
        assert!(rendered.contains("ExecStart=/opt/firstping/antigravity-firstping run"));
        assert!(rendered.contains("Restart=on-failure"));
        assert!(rendered.contains("WantedBy=default.target"));
        assert!(!rendered.contains("MemoryHigh=16M"));
        assert!(!rendered.contains("CPUQuota=5%"));
        assert!(rendered.contains(&format!(
            "Environment=\"PATH=/opt/firstping:{}:/usr/bin\"",
            local_bin
        )));
    }

    #[test]
    fn build_service_path_env_deduplicates_and_resolves_bins() {
        let local_bin = home_dir().join(".local").join("bin").display().to_string();
        let built = build_service_path_env(
            Path::new("/custom/bin/antigravity-firstping"),
            Some(&format!("/usr/bin:/custom/bin:{}:/usr/bin", local_bin)),
        );
        let parts: Vec<&str> = built.split(':').collect();
        assert_eq!(parts, vec!["/custom/bin", local_bin.as_str(), "/usr/bin"]);

        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("firstping_path_resolve_{}", uniq));
        fs::create_dir_all(&dir).unwrap();
        let fake_agy = dir.join("agy");
        fs::write(&fake_agy, "#!/bin/sh\n").unwrap();

        assert!(resolve_in_path("agy", &format!("/usr/bin:{}", dir.display())));
        assert!(resolve_in_path(fake_agy.to_str().unwrap(), "/usr/bin"));
        assert!(!resolve_in_path("definitely-missing-agy-bin", "/usr/bin"));
        let _ = fs::remove_dir_all(&dir);
    }
}
