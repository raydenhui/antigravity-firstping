use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::platform::launchd_plist::{
    build_macos_service_path_env, launchd_plist_path, parse_launchctl_disabled,
    parse_launchctl_print_active, render_launchd_plist, LAUNCHD_LABEL,
};
use crate::platform::{resolve_in_path, ServiceInfo};

extern "C" {
    fn getuid() -> u32;
}

fn current_uid() -> u32 {
    unsafe { getuid() }
}

fn detect_launchd_domain() -> Option<String> {
    let uid = current_uid();
    for domain in [format!("gui/{}", uid), format!("user/{}", uid)] {
        let ok = Command::new("launchctl")
            .args(["print", &domain])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return Some(domain);
        }
    }
    None
}

pub fn render_service_definition(
    exe_path: &Path,
    config_path: &Path,
    state_dir: &Path,
    path_env: Option<&str>,
) -> String {
    render_launchd_plist(exe_path, config_path, state_dir, path_env)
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

    let plist_path = launchd_plist_path();
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create LaunchAgents dir '{}': {}",
                parent.display(),
                e
            )
        })?;
    }

    let path_env = env::var("PATH").ok();
    let effective_path = build_macos_service_path_env(exe_path, path_env.as_deref());
    let plist_content =
        render_launchd_plist(exe_path, config_path, state_dir, path_env.as_deref());
    fs::write(&plist_path, plist_content)
        .map_err(|e| format!("failed to write '{}': {}", plist_path.display(), e))?;

    let domain = detect_launchd_domain().ok_or_else(|| {
        "no active launchd gui/<uid> or user/<uid> domain available; run inside a logged-in macOS or SSH user session".to_string()
    })?;
    let service_target = format!("{}/{}", domain, LAUNCHD_LABEL);
    let plist_str = plist_path
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 plist path '{}'", plist_path.display()))?;

    let _ = run_launchctl(&["bootout", &service_target]);
    let _ = run_launchctl(&["enable", &service_target]);
    run_launchctl(&["bootstrap", &domain, plist_str])?;

    let mut msg = format!("Installed and started {} (domain {})", plist_path.display(), domain);
    if !resolve_in_path(agy_bin, &effective_path) {
        msg.push_str(&format!(
            "\nWarning: '{}' was not found in the service PATH ({}). Ensure `agy` is installed there or set `agy_bin` in config.json.",
            agy_bin, effective_path
        ));
    }
    msg.push_str(
        "\nNote (Mac mini / headless macOS): enable Automatic Login in System Settings -> Users & Groups so this LaunchAgent starts on reboot, and consider `sudo pmset -a sleep 0 autorestart 1` to keep weekly triggers active.",
    );
    Ok(msg)
}

pub fn uninstall_service() -> Result<String, String> {
    let uid = current_uid();
    for domain in [format!("gui/{}", uid), format!("user/{}", uid)] {
        let target = format!("{}/{}", domain, LAUNCHD_LABEL);
        let _ = run_launchctl(&["bootout", &target]);
    }
    let plist_path = launchd_plist_path();
    if plist_path.exists() {
        fs::remove_file(&plist_path)
            .map_err(|e| format!("failed to remove '{}': {}", plist_path.display(), e))?;
    }
    Ok(format!("Uninstalled {}", plist_path.display()))
}

pub fn service_status() -> Result<String, String> {
    let plist_path = launchd_plist_path();
    if !plist_path.exists() {
        return Ok(format!(
            "launchd LaunchAgent not installed (expected at {})",
            plist_path.display()
        ));
    }
    let Some(domain) = detect_launchd_domain() else {
        return Ok(format!(
            "Plist: {}\nlaunchd domain unavailable in this environment",
            plist_path.display()
        ));
    };
    let target = format!("{}/{}", domain, LAUNCHD_LABEL);
    let out = Command::new("launchctl")
        .args(["print", &target])
        .output()
        .map_err(|e| format!("failed to run launchctl: {}", e))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut text = format!("Plist : {}\nDomain: {}\n", plist_path.display(), domain);
    if out.status.success() {
        text.push_str(&stdout);
    } else {
        text.push_str(&format!("Service is not currently loaded in {}\n", domain));
    }
    if !stderr.trim().is_empty() {
        text.push_str(&format!("stderr: {}\n", stderr.trim()));
    }
    Ok(text)
}

pub fn query_service_info() -> ServiceInfo {
    let plist_path = launchd_plist_path();
    let installed = plist_path.exists();
    let domain = detect_launchd_domain();
    let launchd_available = domain.is_some();

    let (active, enabled) = if installed {
        if let Some(ref dom) = domain {
            let target = format!("{}/{}", dom, LAUNCHD_LABEL);
            let act = Command::new("launchctl")
                .args(["print", &target])
                .output()
                .ok()
                .map(|o| {
                    if !o.status.success() {
                        "inactive".to_string()
                    } else {
                        let out = String::from_utf8_lossy(&o.stdout);
                        if parse_launchctl_print_active(&out) {
                            "active".to_string()
                        } else {
                            "inactive".to_string()
                        }
                    }
                })
                .unwrap_or_else(|| "unknown".to_string());

            let en = Command::new("launchctl")
                .args(["print-disabled", dom])
                .output()
                .ok()
                .map(|o| {
                    if !o.status.success() {
                        "unknown".to_string()
                    } else {
                        let out = String::from_utf8_lossy(&o.stdout);
                        match parse_launchctl_disabled(&out, LAUNCHD_LABEL) {
                            Some(true) => "disabled".to_string(),
                            Some(false) | None => "enabled".to_string(),
                        }
                    }
                })
                .unwrap_or_else(|| "unknown".to_string());
            (act, en)
        } else {
            ("unavailable".to_string(), "unavailable".to_string())
        }
    } else if !launchd_available {
        ("unavailable".to_string(), "unavailable".to_string())
    } else {
        ("inactive".to_string(), "disabled".to_string())
    };

    ServiceInfo {
        supported: true,
        manager: "launchd".to_string(),
        manager_available: launchd_available,
        systemd_available: false,
        launchd_available,
        task_scheduler_available: false,
        unit_path: Some(plist_path.display().to_string()),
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
            Some("not installed (launchd unavailable)".to_string())
        }
    } else {
        Some(format!(
            "installed (active={}, enabled={})",
            info.active, info.enabled
        ))
    }
}

fn run_launchctl(args: &[&str]) -> Result<(), String> {
    let out = Command::new("launchctl")
        .args(args)
        .output()
        .map_err(|e| format!("failed to execute launchctl {}: {}", args.join(" "), e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "launchctl {} failed (exit {:?}): {} {}",
            args.join(" "),
            out.status.code(),
            stderr.trim(),
            stdout.trim()
        ));
    }
    Ok(())
}
