use std::path::Path;

use crate::config::home_dir;

pub const SYSTEMD_UNIT_NAME: &str = "antigravity-firstping.service";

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::resolve_in_path;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn renders_systemd_unit_with_paths_and_safe_defaults() {
        let local_bin = home_dir().join(".local").join("bin").display().to_string();
        let escaped_local_bin = local_bin.replace('\\', "\\\\");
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
            escaped_local_bin
        )));
    }

    #[test]
    fn build_service_path_env_deduplicates_and_resolves_bins() {
        let local_bin = home_dir().join(".local").join("bin").display().to_string();
        let built = build_service_path_env(
            Path::new("/custom/bin/antigravity-firstping"),
            Some("/usr/bin:/custom/bin:/usr/bin"),
        );
        assert_eq!(built, format!("/custom/bin:{}:/usr/bin", local_bin));

        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("firstping_path_resolve_{}", uniq));
        fs::create_dir_all(&dir).unwrap();
        let fake_agy = dir.join("agy");
        fs::write(&fake_agy, "#!/bin/sh\n").unwrap();

        let path_sep = if cfg!(windows) { ';' } else { ':' };
        assert!(resolve_in_path(
            "agy",
            &format!("/usr/bin{}{}", path_sep, dir.display())
        ));
        assert!(resolve_in_path(fake_agy.to_str().unwrap(), "/usr/bin"));
        assert!(!resolve_in_path("definitely-missing-agy-bin", "/usr/bin"));
        let _ = fs::remove_dir_all(&dir);
    }
}
