use std::path::Path;

#[cfg(not(unix))]
mod non_unix {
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
}

#[cfg(not(unix))]
pub use non_unix::{ProcessLock, Sleeper};

pub fn render_service_definition(
    _exe_path: &Path,
    _config_path: &Path,
    _state_dir: &Path,
    _path_env: Option<&str>,
) -> String {
    "Background service auto-start is supported on Linux (systemd --user), macOS (launchd), and Windows (Task Scheduler). On this platform, run `antigravity-firstping run` under your task scheduler or process supervisor."
        .to_string()
}

pub fn install_service(
    _exe_path: &Path,
    _config_path: &Path,
    _state_dir: &Path,
    _agy_bin: &str,
) -> Result<String, String> {
    Err("service management is supported on Linux (systemd --user), macOS (launchd), and Windows (Task Scheduler) only.".to_string())
}

pub fn uninstall_service() -> Result<String, String> {
    Err("service management is supported on Linux (systemd --user), macOS (launchd), and Windows (Task Scheduler) only.".to_string())
}

pub fn service_status() -> Result<String, String> {
    Err("service management is supported on Linux (systemd --user), macOS (launchd), and Windows (Task Scheduler) only.".to_string())
}

pub fn query_service_summary() -> Option<String> {
    None
}

pub fn query_service_info() -> crate::platform::ServiceInfo {
    crate::platform::ServiceInfo {
        supported: false,
        manager: "none".to_string(),
        manager_available: false,
        systemd_available: false,
        launchd_available: false,
        task_scheduler_available: false,
        unit_path: None,
        installed: false,
        active: "unsupported".to_string(),
        enabled: "unsupported".to_string(),
        linger: None,
    }
}
