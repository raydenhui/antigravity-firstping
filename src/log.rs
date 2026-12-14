use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::platform;
use crate::time_util::{format_rfc3339_utc, now_unix_secs};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB simple size rotation

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    fn tag(self) -> &'static str {
        match self {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        }
    }
}

pub struct Logger {
    min_level: LogLevel,
    log_file: Option<PathBuf>,
    guard: Mutex<()>,
}

impl Logger {
    pub fn new(log_file: Option<PathBuf>, min_level: LogLevel) -> Self {
        Self {
            min_level,
            log_file,
            guard: Mutex::new(()),
        }
    }

    pub fn debug(&self, msg: &str) {
        self.log(LogLevel::Debug, msg);
    }

    pub fn info(&self, msg: &str) {
        self.log(LogLevel::Info, msg);
    }

    pub fn warn(&self, msg: &str) {
        self.log(LogLevel::Warn, msg);
    }

    pub fn error(&self, msg: &str) {
        self.log(LogLevel::Error, msg);
    }

    pub fn log(&self, level: LogLevel, msg: &str) {
        if level < self.min_level {
            return;
        }
        let ts = format_rfc3339_utc(now_unix_secs());
        let line = format!("{} [{}] {}\n", ts, level.tag(), msg);
        let _lock = self.guard.lock();
        let _ = std::io::stderr().write_all(line.as_bytes());
        if let Some(ref path) = self.log_file {
            self.write_to_file(path, line.as_bytes());
        }
    }

    fn write_to_file(&self, path: &PathBuf, data: &[u8]) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(path) {
            if meta.len() >= MAX_LOG_BYTES {
                let mut rotated = path.as_os_str().to_os_string();
                rotated.push(".1");
                let _ = fs::rename(path, PathBuf::from(rotated));
            }
        }
        let is_new = !path.exists();
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            if is_new {
                let _ = platform::set_mode_0600(path);
            }
            let _ = file.write_all(data);
        }
    }
}
