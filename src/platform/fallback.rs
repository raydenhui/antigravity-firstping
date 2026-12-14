use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::time_util::now_unix_secs;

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
            .create_new(true)
            .write(true)
            .open(lock_path)
            .map_err(|e| format!("failed to acquire lock '{}': {}", lock_path.display(), e))?;
        let _ = writeln!(file, "{}", std::process::id());
        Ok(Self {
            _file: file,
            path: lock_path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub struct Sleeper;

impl Sleeper {
    pub fn new() -> Result<Self, String> {
        Ok(Self)
    }

    pub fn is_shutdown_requested(&self) -> bool {
        false
    }

    pub fn sleep_until_utc(&self, target_utc: i64) -> bool {
        loop {
            let now = now_unix_secs();
            let rem = target_utc - now;
            if rem <= 0 {
                return true;
            }
            let slice = rem.min(60) as u64;
            std::thread::sleep(Duration::from_secs(slice));
        }
    }

    pub fn sleep_secs(&self, secs: u64) -> bool {
        std::thread::sleep(Duration::from_secs(secs));
        true
    }
}

pub fn build_service_path_env(exe_path: &Path, current_path: Option<&str>) -> String {
    let _ = exe_path;
    current_path.unwrap_or("").to_string()
}

pub fn resolve_in_path(bin: &str, path_env: &str) -> bool {
    let _ = (bin, path_env);
    false
}

pub fn render_systemd_unit(
    _exe_path: &Path,
    _config_path: &Path,
    _state_dir: &Path,
    _path_env: Option<&str>,
) -> String {
    "systemd --user units are Linux-only (macOS launchd and Windows Task Scheduler planned)."
        .to_string()
}

pub fn install_systemd_service(
    _exe_path: &Path,
    _config_path: &Path,
    _state_dir: &Path,
    _agy_bin: &str,
) -> Result<String, String> {
    Err("systemd --user service management is supported on Linux only (macOS launchd and Windows Task Scheduler coming next).".to_string())
}

pub fn uninstall_systemd_service() -> Result<String, String> {
    Err("systemd --user service management is supported on Linux only.".to_string())
}

pub fn systemd_service_status() -> Result<String, String> {
    Err("systemd --user service management is supported on Linux only.".to_string())
}

pub fn query_systemd_summary() -> Option<String> {
    None
}

pub fn query_service_info() -> crate::platform::ServiceInfo {
    crate::platform::ServiceInfo {
        supported: false,
        systemd_available: false,
        unit_path: None,
        installed: false,
        active: "unsupported".to_string(),
        enabled: "unsupported".to_string(),
        linger: None,
    }
}

pub fn check_linger_status() -> Option<String> {
    None
}
