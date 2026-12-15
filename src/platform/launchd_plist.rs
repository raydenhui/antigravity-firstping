use std::path::{Path, PathBuf};

use crate::config::home_dir;

pub const LAUNCHD_LABEL: &str = "io.github.raydenhui.antigravity-firstping";
pub const LAUNCHD_PLIST_FILENAME: &str = "io.github.raydenhui.antigravity-firstping.plist";

pub fn launchd_plist_path() -> PathBuf {
    home_dir()
        .join("Library")
        .join("LaunchAgents")
        .join(LAUNCHD_PLIST_FILENAME)
}

pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Builds a deduplicated macOS `PATH` ensuring the binary dir, `~/.local/bin`, Homebrew, and standard dirs are included.
pub fn build_macos_service_path_env(exe_path: &Path, current_path: Option<&str>) -> String {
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
    push_unique("/opt/homebrew/bin".to_string());
    push_unique("/usr/local/bin".to_string());

    if let Some(p) = current_path {
        for part in p.split(':') {
            push_unique(part.to_string());
        }
    }

    for sys_dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        push_unique(sys_dir.to_string());
    }

    entries.join(":")
}

pub fn render_launchd_plist(
    exe_path: &Path,
    config_path: &Path,
    state_dir: &Path,
    path_env: Option<&str>,
) -> String {
    let effective_path = build_macos_service_path_env(exe_path, path_env);
    let launchd_log = state_dir.join("launchd.log").display().to_string();
    let template =
        include_str!("../../packaging/launchd/io.github.raydenhui.antigravity-firstping.plist.template");
    template
        .replace("{{LABEL}}", &xml_escape(LAUNCHD_LABEL))
        .replace("{{EXE_PATH}}", &xml_escape(&exe_path.display().to_string()))
        .replace(
            "{{CONFIG_PATH}}",
            &xml_escape(&config_path.display().to_string()),
        )
        .replace(
            "{{STATE_DIR}}",
            &xml_escape(&state_dir.display().to_string()),
        )
        .replace("{{PATH_ENV}}", &xml_escape(&effective_path))
        .replace("{{STDOUT_LOG_PATH}}", &xml_escape(&launchd_log))
        .replace("{{STDERR_LOG_PATH}}", &xml_escape(&launchd_log))
}

/// Parses `launchctl print <domain>/<label>` output to determine whether the job is currently running.
pub fn parse_launchctl_print_active(stdout: &str) -> bool {
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line == "state = running" {
            return true;
        }
        if let Some(rest) = line.strip_prefix("pid = ") {
            if let Ok(pid) = rest.trim().parse::<u64>() {
                if pid > 0 {
                    return true;
                }
            }
        }
    }
    false
}

/// Parses `launchctl print-disabled <domain>` output for whether `label` is disabled (`Some(true)`) or enabled (`Some(false)`).
pub fn parse_launchctl_disabled(stdout: &str, label: &str) -> Option<bool> {
    let quoted = format!("\"{}\"", label);
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if !line.contains(&quoted) && !line.starts_with(label) {
            continue;
        }
        if let Some((_, rhs)) = line.split_once("=>") {
            let val = rhs.trim().trim_end_matches(';').to_ascii_lowercase();
            return match val.as_str() {
                "disabled" | "true" => Some(true),
                "enabled" | "false" => Some(false),
                _ => None,
            };
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_launchd_plist_with_xml_escaping_and_macos_path() {
        let local_bin = home_dir().join(".local").join("bin").display().to_string();
        let rendered = render_launchd_plist(
            Path::new("/opt/firstping/antigravity-firstping"),
            Path::new("/Users/alice/Config & State/<cfg>.json"),
            Path::new("/Users/alice/.local/state/antigravity-firstping"),
            Some("/usr/bin"),
        );

        assert!(rendered.contains("<string>io.github.raydenhui.antigravity-firstping</string>"));
        assert!(rendered.contains("<string>/opt/firstping/antigravity-firstping</string>"));
        assert!(rendered.contains("<string>/Users/alice/Config &amp; State/&lt;cfg&gt;.json</string>"));
        assert!(rendered.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(rendered.contains("<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>"));
        assert!(rendered.contains("<key>ThrottleInterval</key>\n    <integer>10</integer>"));
        assert!(!rendered.contains("ProcessType"));
        assert!(rendered.contains(
            "<key>StandardOutPath</key>\n    <string>/Users/alice/.local/state/antigravity-firstping/launchd.log</string>"
        ));
        assert!(rendered.contains(&format!(
            "<string>/opt/firstping:{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>",
            local_bin
        )));
    }

    #[test]
    fn build_macos_service_path_env_includes_local_bin_and_homebrew() {
        let local_bin = home_dir().join(".local").join("bin").display().to_string();
        let built = build_macos_service_path_env(
            Path::new("/Users/bob/bin/antigravity-firstping"),
            Some(&format!("/opt/homebrew/bin:/usr/bin:{}:/usr/bin", local_bin)),
        );
        let parts: Vec<&str> = built.split(':').collect();
        assert_eq!(
            parts,
            vec![
                "/Users/bob/bin",
                local_bin.as_str(),
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/usr/bin",
                "/bin",
                "/usr/sbin",
                "/sbin",
            ]
        );
    }

    #[test]
    fn parses_launchctl_print_active_and_disabled_states() {
        let running = "gui/501/io.github.raydenhui.antigravity-firstping = {\n\tactive count = 1\n\tstate = running\n\tpid = 4321\n}\n";
        assert!(parse_launchctl_print_active(running));

        let stopped = "gui/501/io.github.raydenhui.antigravity-firstping = {\n\tstate = not running\n\tpid = 0\n}\n";
        assert!(!parse_launchctl_print_active(stopped));

        let pid_only = "\tpid = 9182\n";
        assert!(parse_launchctl_print_active(pid_only));

        let disabled_v13 = "disabled services = {\n\t\"io.github.raydenhui.antigravity-firstping\" => disabled\n\t\"com.example.other\" => enabled\n}\n";
        assert_eq!(
            parse_launchctl_disabled(disabled_v13, LAUNCHD_LABEL),
            Some(true)
        );
        assert_eq!(
            parse_launchctl_disabled(disabled_v13, "com.example.other"),
            Some(false)
        );

        let disabled_v12 = "disabled services = {\n\t\"io.github.raydenhui.antigravity-firstping\" => false\n}\n";
        assert_eq!(
            parse_launchctl_disabled(disabled_v12, LAUNCHD_LABEL),
            Some(false)
        );
        assert_eq!(
            parse_launchctl_disabled(disabled_v12, "missing.label"),
            None
        );
    }
}
