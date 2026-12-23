use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::home_dir;
use crate::platform::systemd_unit::{
    build_service_path_env, render_systemd_unit, SYSTEMD_UNIT_NAME,
};
use crate::platform::{resolve_in_path, ServiceInfo};

pub fn systemd_unit_path() -> PathBuf {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join("systemd").join("user").join(SYSTEMD_UNIT_NAME)
}

pub fn render_service_definition(
    exe_path: &Path,
    config_path: &Path,
    state_dir: &Path,
    path_env: Option<&str>,
) -> String {
    render_systemd_unit(exe_path, config_path, state_dir, path_env)
}

pub fn install_service(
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

pub fn uninstall_service() -> Result<String, String> {
    let unit_path = systemd_unit_path();
    let _ = run_systemctl(&["--user", "disable", "--now", SYSTEMD_UNIT_NAME]);
    if unit_path.exists() {
        fs::remove_file(&unit_path)
            .map_err(|e| format!("failed to remove '{}': {}", unit_path.display(), e))?;
    }
    let _ = run_systemctl(&["--user", "daemon-reload"]);
    Ok(format!("Uninstalled {}", unit_path.display()))
}

pub fn service_status() -> Result<String, String> {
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
        manager: "systemd".to_string(),
        manager_available: systemd_available,
        systemd_available,
        launchd_available: false,
        task_scheduler_available: false,
        unit_path: Some(unit_path.display().to_string()),
        installed,
        active,
        enabled,
        linger: check_linger_status(),
    }
}

pub fn query_service_summary() -> Option<String> {
    let info = query_service_info();
    if !info.installed {
        if info.manager_available {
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
