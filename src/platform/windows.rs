use std::env;
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use crate::platform::windows_task::{
    current_windows_user_id, encode_utf16le_bom, parse_powershell_task_state,
    parse_schtasks_csv_state, render_windows_task_xml, windows_task_xml_path, WINDOWS_TASK_NAME,
};
use crate::platform::{resolve_in_path, ServiceInfo};
use crate::time_util::now_unix_millis;

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
const WAIT_OBJECT_0: u32 = 0x0000_0000;
const WAIT_TIMEOUT: u32 = 0x0000_0102;
const ERROR_LOCK_VIOLATION: i32 = 33;

// Lock a 1-byte sentinel region at offset 1024 so another instance can still read the PID at byte 0.
const LOCK_REGION_OFFSET: u32 = 1024;
const LOCK_REGION_LEN: u32 = 1;

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: *mut c_void,
}

#[link(name = "kernel32")]
extern "system" {
    fn LockFileEx(
        h_file: *mut c_void,
        dw_flags: u32,
        dw_reserved: u32,
        n_number_of_bytes_to_lock_low: u32,
        n_number_of_bytes_to_lock_high: u32,
        lp_overlapped: *mut Overlapped,
    ) -> i32;
    fn UnlockFileEx(
        h_file: *mut c_void,
        dw_reserved: u32,
        n_number_of_bytes_to_unlock_low: u32,
        n_number_of_bytes_to_unlock_high: u32,
        lp_overlapped: *mut Overlapped,
    ) -> i32;
    fn CreateEventW(
        lp_event_attributes: *mut c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> *mut c_void;
    fn SetEvent(h_event: *mut c_void) -> i32;
    fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn SetConsoleCtrlHandler(
        handler_routine: Option<extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_EVENT_HANDLE: AtomicIsize = AtomicIsize::new(0);

extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    // CTRL_C_EVENT=0, CTRL_BREAK_EVENT=1, CTRL_CLOSE_EVENT=2, CTRL_LOGOFF_EVENT=5, CTRL_SHUTDOWN_EVENT=6
    if matches!(ctrl_type, 0 | 1 | 2 | 5 | 6) {
        SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
        let h = SHUTDOWN_EVENT_HANDLE.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = SetEvent(h as *mut c_void);
            }
        }
        return 1;
    }
    0
}

pub struct ProcessLock {
    file: File,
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

        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: LOCK_REGION_OFFSET,
            offset_high: 0,
            h_event: ptr::null_mut(),
        };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as *mut c_void,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                LOCK_REGION_LEN,
                0,
                &mut overlapped,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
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
            return Err(format!(
                "LockFileEx failed on '{}': {}",
                lock_path.display(),
                err
            ));
        }

        let _ = file.set_len(0);
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();

        Ok(Self {
            file,
            path: lock_path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: LOCK_REGION_OFFSET,
            offset_high: 0,
            h_event: ptr::null_mut(),
        };
        unsafe {
            let _ = UnlockFileEx(
                self.file.as_raw_handle() as *mut c_void,
                0,
                LOCK_REGION_LEN,
                0,
                &mut overlapped,
            );
        }
    }
}

/// Zero-CPU interruptible wall-clock sleeper backed by a Win32 Event + `WaitForSingleObject`.
pub struct Sleeper {
    event_handle: *mut c_void,
}

impl Sleeper {
    pub fn new() -> Result<Self, String> {
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        let handle = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
        if handle.is_null() {
            return Err(format!(
                "CreateEventW failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        SHUTDOWN_EVENT_HANDLE.store(handle as isize, Ordering::SeqCst);
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
        }
        Ok(Self {
            event_handle: handle,
        })
    }

    pub fn is_shutdown_requested(&self) -> bool {
        SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
    }

    /// Sleeps until `target_utc` (Unix seconds) at 0% CPU. Returns `false` if interrupted.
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
            let slice_ms = rem_ms.min(60_000) as u32;
            let rc = unsafe { WaitForSingleObject(self.event_handle, slice_ms) };
            match rc {
                WAIT_OBJECT_0 => return false,
                WAIT_TIMEOUT => continue,
                _ => return false,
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
        SHUTDOWN_EVENT_HANDLE.store(0, Ordering::SeqCst);
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 0);
            if !self.event_handle.is_null() {
                let _ = CloseHandle(self.event_handle);
            }
        }
    }
}

fn hidden_cmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

pub fn render_service_definition(
    exe_path: &Path,
    config_path: &Path,
    state_dir: &Path,
    _path_env: Option<&str>,
) -> String {
    let user_id = current_windows_user_id();
    render_windows_task_xml(exe_path, config_path, state_dir, &user_id)
}

pub fn install_service(
    exe_path: &Path,
    config_path: &Path,
    state_dir: &Path,
    agy_bin: &str,
) -> Result<String, String> {
    fs::create_dir_all(state_dir).map_err(|e| {
        format!(
            "failed to create state directory '{}': {}",
            state_dir.display(),
            e
        )
    })?;

    let xml_path = windows_task_xml_path();
    if let Some(parent) = xml_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create task XML dir '{}': {}",
                parent.display(),
                e
            )
        })?;
    }

    let user_id = current_windows_user_id();
    let xml_utf8 = render_windows_task_xml(exe_path, config_path, state_dir, &user_id);
    let xml_utf16 = encode_utf16le_bom(&xml_utf8);
    fs::write(&xml_path, xml_utf16)
        .map_err(|e| format!("failed to write '{}': {}", xml_path.display(), e))?;

    let xml_str = xml_path
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 task XML path '{}'", xml_path.display()))?;

    run_schtasks(&["/Create", "/TN", WINDOWS_TASK_NAME, "/XML", xml_str, "/F"])?;
    // Start immediately so the user doesn't have to log out and back in.
    run_schtasks(&["/Run", "/TN", WINDOWS_TASK_NAME])?;

    let mut msg = format!(
        "Installed and started Windows Scheduled Task '{}' ({})",
        WINDOWS_TASK_NAME,
        xml_path.display()
    );
    if let Ok(path_env) = env::var("PATH") {
        if !resolve_in_path(agy_bin, &path_env) {
            msg.push_str(&format!(
                "\nWarning: '{}' was not found in PATH. Ensure `agy` is on your user PATH or set `agy_bin` in config.json.",
                agy_bin
            ));
        }
    }
    msg.push_str(
        "\nNote: The task runs silently at user logon without Admin privileges (LeastPrivilege) and auto-restarts on failure.",
    );
    Ok(msg)
}

pub fn uninstall_service() -> Result<String, String> {
    let _ = run_schtasks(&["/End", "/TN", WINDOWS_TASK_NAME]);
    let _ = run_schtasks(&["/Delete", "/TN", WINDOWS_TASK_NAME, "/F"]);
    let xml_path = windows_task_xml_path();
    if xml_path.exists() {
        fs::remove_file(&xml_path)
            .map_err(|e| format!("failed to remove '{}': {}", xml_path.display(), e))?;
    }
    Ok(format!(
        "Uninstalled Windows Scheduled Task '{}'",
        WINDOWS_TASK_NAME
    ))
}

pub fn service_status() -> Result<String, String> {
    let xml_path = windows_task_xml_path();
    let out = hidden_cmd("schtasks.exe")
        .args(["/Query", "/TN", WINDOWS_TASK_NAME, "/FO", "LIST", "/V"])
        .output()
        .map_err(|e| format!("failed to execute schtasks.exe: {}", e))?;

    if !out.status.success() {
        return Ok(format!(
            "Windows Scheduled Task '{}' is not installed (XML path: {})",
            WINDOWS_TASK_NAME,
            xml_path.display()
        ));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut text = format!(
        "Task Name: {}\nTask XML : {}\n",
        WINDOWS_TASK_NAME,
        xml_path.display()
    );
    if let Some((active, enabled)) = query_task_state_via_powershell() {
        text.push_str(&format!("State    : active={}, enabled={}\n", active, enabled));
    }
    text.push_str(&stdout);
    Ok(text)
}

pub fn query_service_info() -> ServiceInfo {
    let xml_path = windows_task_xml_path();
    let task_scheduler_available = hidden_cmd("schtasks.exe")
        .args(["/Query", "/TN", "\\"])
        .output()
        .map(|o| o.status.success() || !o.stdout.is_empty() || !o.stderr.is_empty())
        .unwrap_or(false);

    let (installed, active, enabled) = if !task_scheduler_available {
        (false, "unavailable".to_string(), "unavailable".to_string())
    } else if let Some((act, en)) = query_task_state_via_powershell() {
        (true, act, en)
    } else {
        match hidden_cmd("schtasks.exe")
            .args(["/Query", "/TN", WINDOWS_TASK_NAME, "/FO", "CSV", "/NH"])
            .output()
        {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let (act, en) = parse_schtasks_csv_state(&stdout)
                    .unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string()));
                (true, act, en)
            }
            _ => (false, "inactive".to_string(), "disabled".to_string()),
        }
    };

    ServiceInfo {
        supported: true,
        manager: "task_scheduler".to_string(),
        manager_available: task_scheduler_available,
        systemd_available: false,
        launchd_available: false,
        task_scheduler_available,
        unit_path: Some(xml_path.display().to_string()),
        installed,
        active,
        enabled,
        linger: None,
    }
}

pub fn query_service_summary() -> Option<String> {
    let info = query_service_info();
    if !info.installed {
        if info.manager_available {
            Some("not installed".to_string())
        } else {
            Some("not installed (Task Scheduler unavailable)".to_string())
        }
    } else {
        Some(format!(
            "installed (active={}, enabled={})",
            info.active, info.enabled
        ))
    }
}

fn query_task_state_via_powershell() -> Option<(String, String)> {
    let cmd = format!(
        "(Get-ScheduledTask -TaskName '{}' -ErrorAction Stop).State.ToString()",
        WINDOWS_TASK_NAME
    );
    let out = hidden_cmd("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &cmd])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_powershell_task_state(&stdout)
}

fn run_schtasks(args: &[&str]) -> Result<(), String> {
    let out = hidden_cmd("schtasks.exe")
        .args(args)
        .output()
        .map_err(|e| format!("failed to execute schtasks.exe {}: {}", args.join(" "), e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "schtasks.exe {} failed (exit {:?}): {} {}",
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
    fn windows_process_lock_blocks_second_holder_and_releases_on_drop() {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let lock_path = std::env::temp_dir().join(format!("firstping_win_lock_{}.lock", uniq));

        let lock1 = ProcessLock::acquire(&lock_path).expect("first lock succeeds");
        let lock2 = ProcessLock::acquire(&lock_path);
        assert!(lock2.is_err(), "second lock must fail while held");
        let err = lock2.err().unwrap();
        assert!(err.contains("already holding"));
        drop(lock1);

        let lock3 = ProcessLock::acquire(&lock_path).expect("re-acquire after drop");
        drop(lock3);
        let _ = fs::remove_file(&lock_path);
    }
}
