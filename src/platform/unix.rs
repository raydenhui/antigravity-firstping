use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::time_util::now_unix_millis;

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const POLLIN: i16 = 0x0001;

#[cfg(target_os = "macos")]
type Nfds = u32;
#[cfg(not(target_os = "macos"))]
type Nfds = usize;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn poll(fds: *mut PollFd, nfds: Nfds, timeout: i32) -> i32;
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
}
