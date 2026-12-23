use std::path::Path;

use crate::config::home_dir;

pub const CRON_MARKER: &str = "# antigravity-firstping";
pub const DEFAULT_CRON_INTERVAL_MINS: u32 = 5;

fn shell_single_quote(s: &str) -> String {
    let escaped = s.replace('\'', "'\\''");
    format!("'{}'", escaped)
}

fn escape_cron_percent(s: &str) -> String {
    s.replace('%', "\\%")
}

/// Builds a deduplicated `PATH` string for cron jobs, ensuring the binary dir and `~/.local/bin` are included.
pub fn build_cron_path_env(exe_path: &Path, current_path: Option<&str>) -> String {
    let mut entries: Vec<String> = Vec::new();
    let mut push_unique = |dir: String| {
        if !dir.is_empty() && !entries.iter().any(|existing| existing == &dir) {
            entries.push(dir);
        }
    };

    if let Some(parent) = exe_path.parent() {
        push_unique(parent.display().to_string());
    }
    push_unique(home_dir().join(".local").join("bin").display().to_string());
    if cfg!(target_os = "macos") {
        push_unique("/opt/homebrew/bin".to_string());
    }
    push_unique("/usr/local/bin".to_string());

    if let Some(p) = current_path {
        for part in p.split(':') {
            push_unique(part.to_string());
        }
    }

    for sys_dir in ["/usr/bin", "/bin"] {
        push_unique(sys_dir.to_string());
    }

    entries.join(":")
}

pub fn render_cron_entry(
    exe_path: &Path,
    config_path: &Path,
    state_dir: &Path,
    path_env: Option<&str>,
    interval_mins: u32,
) -> Result<String, String> {
    if !(1..=60).contains(&interval_mins) {
        return Err(format!(
            "--every must be between 1 and 60 minutes (got {})",
            interval_mins
        ));
    }
    let schedule = match interval_mins {
        1 => "* * * * *".to_string(),
        60 => "0 * * * *".to_string(),
        n => format!("*/{} * * * *", n),
    };
    let effective_path = build_cron_path_env(exe_path, path_env);
    let cmd = format!(
        "PATH={} {} --config {} --state-dir {} once >/dev/null 2>&1",
        shell_single_quote(&effective_path),
        shell_single_quote(&exe_path.display().to_string()),
        shell_single_quote(&config_path.display().to_string()),
        shell_single_quote(&state_dir.display().to_string()),
    );
    Ok(format!(
        "{} {} {}",
        schedule,
        escape_cron_percent(&cmd),
        CRON_MARKER
    ))
}

pub fn upsert_cron_entry(existing: &str, new_entry: &str) -> String {
    let mut lines: Vec<&str> = existing
        .lines()
        .filter(|line| !line.contains(CRON_MARKER))
        .collect();
    while lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        lines.pop();
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(new_entry.trim_end());
    out.push('\n');
    out
}

pub fn remove_cron_entry(existing: &str) -> (String, bool) {
    let mut removed = false;
    let mut lines: Vec<&str> = Vec::new();
    for line in existing.lines() {
        if line.contains(CRON_MARKER) {
            removed = true;
        } else {
            lines.push(line);
        }
    }
    while lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        lines.pop();
    }
    if lines.is_empty() {
        (String::new(), removed)
    } else {
        let mut out = lines.join("\n");
        out.push('\n');
        (out, removed)
    }
}

pub fn find_cron_entry(existing: &str) -> Option<String> {
    existing
        .lines()
        .map(str::trim)
        .find(|line| line.contains(CRON_MARKER))
        .map(|s| s.to_string())
}

#[cfg(unix)]
mod imp {
    use std::env;
    use std::io::{ErrorKind, Write};
    use std::path::Path;
    use std::process::{Command, Stdio};

    use crate::platform::{resolve_in_path, ServiceInfo};

    use super::{
        build_cron_path_env, find_cron_entry, remove_cron_entry, render_cron_entry,
        upsert_cron_entry,
    };

    fn is_no_crontab_msg(stdout: &[u8], stderr: &[u8]) -> bool {
        let combined = format!(
            "{} {}",
            String::from_utf8_lossy(stdout),
            String::from_utf8_lossy(stderr)
        )
        .to_ascii_lowercase();
        combined.contains("no crontab") || combined.contains("no such file")
    }

    fn is_crontab_available() -> bool {
        match Command::new("crontab").arg("-l").output() {
            Ok(_) => true,
            Err(e) => e.kind() != ErrorKind::NotFound,
        }
    }

    fn read_user_crontab() -> Result<String, String> {
        let out = Command::new("crontab").arg("-l").output().map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                "crontab command not found in PATH".to_string()
            } else {
                format!("failed to run `crontab -l`: {}", e)
            }
        })?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        if is_no_crontab_msg(&out.stdout, &out.stderr) {
            return Ok(String::new());
        }
        Err(format!(
            "`crontab -l` failed (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }

    fn write_user_crontab(content: &str) -> Result<(), String> {
        if content.trim().is_empty() {
            let out = Command::new("crontab")
                .arg("-r")
                .output()
                .map_err(|e| format!("failed to run `crontab -r`: {}", e))?;
            if out.status.success() || is_no_crontab_msg(&out.stdout, &out.stderr) {
                return Ok(());
            }
            return Err(format!(
                "`crontab -r` failed (exit {:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }

        let mut child = Command::new("crontab")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn `crontab -`: {}", e))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(content.as_bytes())
                .map_err(|e| format!("failed writing to `crontab -`: {}", e))?;
        }

        let out = child
            .wait_with_output()
            .map_err(|e| format!("failed waiting for `crontab -`: {}", e))?;
        if !out.status.success() {
            return Err(format!(
                "`crontab -` failed (exit {:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    }

    pub fn install_cron_service(
        exe_path: &Path,
        config_path: &Path,
        state_dir: &Path,
        agy_bin: &str,
        interval_mins: u32,
    ) -> Result<String, String> {
        let path_env = env::var("PATH").ok();
        let effective_path = build_cron_path_env(exe_path, path_env.as_deref());
        let entry = render_cron_entry(
            exe_path,
            config_path,
            state_dir,
            path_env.as_deref(),
            interval_mins,
        )?;
        let existing = read_user_crontab()?;
        let updated = upsert_cron_entry(&existing, &entry);
        write_user_crontab(&updated)?;

        let mut msg = format!("Installed user crontab entry (every {}m):\n  {}", interval_mins, entry);
        if !resolve_in_path(agy_bin, &effective_path) {
            msg.push_str(&format!(
                "\nWarning: '{}' was not found in the cron PATH ({}). Ensure `agy` is installed there or set `agy_bin` in config.json.",
                agy_bin, effective_path
            ));
        }
        Ok(msg)
    }

    pub fn uninstall_cron_service() -> Result<String, String> {
        let existing = read_user_crontab()?;
        let (updated, removed) = remove_cron_entry(&existing);
        if !removed {
            return Ok("No managed antigravity-firstping cron entry found.".to_string());
        }
        write_user_crontab(&updated)?;
        Ok("Removed antigravity-firstping entry from user crontab.".to_string())
    }

    pub fn cron_service_status() -> Result<String, String> {
        let existing = read_user_crontab()?;
        match find_cron_entry(&existing) {
            Some(entry) => Ok(format!("User crontab entry installed:\n  {}", entry)),
            None => Ok("User crontab entry not installed.".to_string()),
        }
    }

    pub fn query_cron_info() -> ServiceInfo {
        let available = is_crontab_available();
        let installed = if available {
            read_user_crontab()
                .ok()
                .and_then(|c| find_cron_entry(&c))
                .is_some()
        } else {
            false
        };
        let (active, enabled) = if !available {
            ("unavailable".to_string(), "unavailable".to_string())
        } else if installed {
            ("active".to_string(), "enabled".to_string())
        } else {
            ("inactive".to_string(), "disabled".to_string())
        };

        ServiceInfo {
            supported: true,
            manager: "cron".to_string(),
            manager_available: available,
            systemd_available: false,
            launchd_available: false,
            task_scheduler_available: false,
            unit_path: None,
            installed,
            active,
            enabled,
            linger: None,
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use std::path::Path;

    use crate::platform::ServiceInfo;

    pub fn install_cron_service(
        _exe_path: &Path,
        _config_path: &Path,
        _state_dir: &Path,
        _agy_bin: &str,
        _interval_mins: u32,
    ) -> Result<String, String> {
        Err("user crontab management is only supported on Unix systems (on Windows, use `antigravity-firstping service install` for Task Scheduler).".to_string())
    }

    pub fn uninstall_cron_service() -> Result<String, String> {
        Err("user crontab management is only supported on Unix systems.".to_string())
    }

    pub fn cron_service_status() -> Result<String, String> {
        Err("user crontab management is only supported on Unix systems.".to_string())
    }

    pub fn query_cron_info() -> ServiceInfo {
        ServiceInfo {
            supported: false,
            manager: "cron".to_string(),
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
}

pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_cron_entry_with_escaping_and_intervals() {
        let local_bin = home_dir().join(".local").join("bin").display().to_string();
        assert!(render_cron_entry(
            Path::new("/usr/local/bin/antigravity-firstping"),
            Path::new("/tmp/cfg.json"),
            Path::new("/tmp/state"),
            None,
            0,
        )
        .is_err());
        assert!(render_cron_entry(
            Path::new("/usr/local/bin/antigravity-firstping"),
            Path::new("/tmp/cfg.json"),
            Path::new("/tmp/state"),
            None,
            61,
        )
        .is_err());

        let every_1 = render_cron_entry(
            Path::new("/usr/local/bin/antigravity-firstping"),
            Path::new("/tmp/cfg.json"),
            Path::new("/tmp/state"),
            Some("/usr/bin"),
            1,
        )
        .unwrap();
        assert!(every_1.starts_with("* * * * * PATH="));

        let every_60 = render_cron_entry(
            Path::new("/usr/local/bin/antigravity-firstping"),
            Path::new("/tmp/cfg.json"),
            Path::new("/tmp/state"),
            Some("/usr/bin"),
            60,
        )
        .unwrap();
        assert!(every_60.starts_with("0 * * * * PATH="));

        let escaped = render_cron_entry(
            Path::new("/opt/firstping/antigravity-firstping"),
            Path::new("/tmp/o'hara/100%cfg.json"),
            Path::new("/tmp/state"),
            Some("/usr/bin"),
            5,
        )
        .unwrap();
        assert!(escaped.starts_with("*/5 * * * * PATH="));
        assert!(escaped.contains(&local_bin));
        assert!(escaped.contains("'\\''hara/100\\%cfg.json'"));
        assert!(escaped.contains(" once >/dev/null 2>&1 "));
        assert!(escaped.ends_with(CRON_MARKER));
    }

    #[test]
    fn upserts_and_removes_managed_cron_entry_preserving_other_jobs() {
        let e1 = "*/5 * * * * PATH='/usr/bin' '/bin/fp' once >/dev/null 2>&1 # antigravity-firstping";
        let added = upsert_cron_entry("", e1);
        assert_eq!(added, format!("{}\n", e1));
        assert_eq!(find_cron_entry(&added).as_deref(), Some(e1));

        let with_other = format!("0 3 * * * /usr/local/bin/backup.sh\n{}\n", e1);
        let e2 = "*/15 * * * * PATH='/usr/bin' '/bin/fp' once >/dev/null 2>&1 # antigravity-firstping";
        let updated = upsert_cron_entry(&with_other, e2);
        assert_eq!(
            updated,
            format!("0 3 * * * /usr/local/bin/backup.sh\n{}\n", e2)
        );
        assert_eq!(updated.matches(CRON_MARKER).count(), 1);

        let (removed_text, removed) = remove_cron_entry(&updated);
        assert!(removed);
        assert_eq!(removed_text, "0 3 * * * /usr/local/bin/backup.sh\n");
        assert!(find_cron_entry(&removed_text).is_none());

        let (empty_after, removed_only) = remove_cron_entry(&added);
        assert!(removed_only);
        assert_eq!(empty_after, "");

        let (unchanged, removed_none) = remove_cron_entry("0 3 * * * /usr/local/bin/backup.sh\n");
        assert!(!removed_none);
        assert_eq!(unchanged, "0 3 * * * /usr/local/bin/backup.sh\n");
    }
}
