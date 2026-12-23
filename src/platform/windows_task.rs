use std::env;
use std::path::{Path, PathBuf};

use crate::config::default_state_dir;
use crate::platform::launchd_plist::xml_escape;

pub const WINDOWS_TASK_NAME: &str = "AntigravityFirstPing";
pub const WINDOWS_TASK_XML_FILENAME: &str = "antigravity-firstping-task.xml";

pub fn windows_task_xml_path() -> PathBuf {
    default_state_dir().join(WINDOWS_TASK_XML_FILENAME)
}

/// Quotes a single argument following Windows `CommandLineToArgvW` rules.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes: usize = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            c => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(c);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

pub fn build_windows_user_id(userdomain: Option<&str>, username: Option<&str>) -> String {
    let user = username
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("current-user");
    match userdomain.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dom) if !user.contains('\\') => format!("{}\\{}", dom, user),
        _ => user.to_string(),
    }
}

pub fn current_windows_user_id() -> String {
    let dom = env::var("USERDOMAIN").ok();
    let user = env::var("USERNAME")
        .ok()
        .or_else(|| env::var("USER").ok());
    build_windows_user_id(dom.as_deref(), user.as_deref())
}

pub fn render_windows_task_xml(
    exe_path: &Path,
    config_path: &Path,
    state_dir: &Path,
    user_id: &str,
) -> String {
    let arguments = format!(
        "run --config {} --state-dir {}",
        quote_windows_arg(&config_path.display().to_string()),
        quote_windows_arg(&state_dir.display().to_string()),
    );
    let working_dir = state_dir.display().to_string();
    let template = include_str!("../../packaging/windows/antigravity-firstping.task.xml.template");
    template
        .replace("{{USER_ID}}", &xml_escape(user_id))
        .replace("{{EXE_PATH}}", &xml_escape(&exe_path.display().to_string()))
        .replace("{{ARGUMENTS}}", &xml_escape(&arguments))
        .replace("{{WORKING_DIR}}", &xml_escape(&working_dir))
}

/// Encodes XML as UTF-16LE with BOM (universally accepted by Windows `schtasks.exe /Create /XML`).
pub fn encode_utf16le_bom(xml_utf8: &str) -> Vec<u8> {
    let adjusted = xml_utf8.replacen(
        "encoding=\"UTF-8\"",
        "encoding=\"UTF-16\"",
        1,
    );
    let mut bytes = Vec::with_capacity(2 + adjusted.len() * 2);
    bytes.push(0xFF);
    bytes.push(0xFE);
    for unit in adjusted.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Maps PowerShell `(Get-ScheduledTask).State.ToString()` (locale-independent .NET enum) to `(active, enabled)`.
pub fn parse_powershell_task_state(stdout: &str) -> Option<(String, String)> {
    let state = stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?
        .to_ascii_lowercase();
    match state.as_str() {
        "running" => Some(("active".to_string(), "enabled".to_string())),
        "ready" | "queued" => Some(("inactive".to_string(), "enabled".to_string())),
        "disabled" => Some(("inactive".to_string(), "disabled".to_string())),
        "unknown" => Some(("unknown".to_string(), "unknown".to_string())),
        _ => None,
    }
}

/// Fallback parser for `schtasks /Query /TN <name> /FO CSV /NH` (3rd column is Status).
pub fn parse_schtasks_csv_state(stdout: &str) -> Option<(String, String)> {
    let line = stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && l.starts_with('"'))?;
    let cols = parse_csv_row(line);
    let status = cols.get(2)?.trim().to_ascii_lowercase();
    if status == "running" {
        Some(("active".to_string(), "enabled".to_string()))
    } else if status == "ready" || status == "queued" {
        Some(("inactive".to_string(), "enabled".to_string()))
    } else if status == "disabled" {
        Some(("inactive".to_string(), "disabled".to_string()))
    } else {
        // Non-English localized status string: task exists, exact state unknown without PowerShell.
        Some(("unknown".to_string(), "unknown".to_string()))
    }
}

fn parse_csv_row(line: &str) -> Vec<String> {
    let mut cols = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            cols.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    cols.push(cur);
    cols
}

/// Checks whether `bin` resolves in a Windows `;`-separated `PATH` (handling `.exe`/`.cmd`/`.bat`/`.com`).
pub fn resolve_in_windows_path<F>(bin: &str, path_env: &str, mut is_file: F) -> bool
where
    F: FnMut(&str) -> bool,
{
    if bin.is_empty() {
        return false;
    }
    let has_ext = bin
        .rsplit(['\\', '/'])
        .next()
        .map(|name| name.contains('.'))
        .unwrap_or(false);
    let exts: &[&str] = if has_ext {
        &[""]
    } else {
        &["", ".exe", ".cmd", ".bat", ".com"]
    };

    if bin.contains('\\') || bin.contains('/') {
        return exts.iter().any(|ext| is_file(&format!("{}{}", bin, ext)));
    }

    for dir in path_env.split(';').map(str::trim).filter(|d| !d.is_empty()) {
        let base = dir.trim_end_matches(['\\', '/']);
        for ext in exts {
            let candidate = format!("{}\\{}{}", base, bin, ext);
            if is_file(&candidate) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_windows_arguments_with_spaces_quotes_and_backslashes() {
        assert_eq!(quote_windows_arg("simple"), "simple");
        assert_eq!(
            quote_windows_arg(r"C:\Users\Alice Smith\config.json"),
            r#""C:\Users\Alice Smith\config.json""#
        );
        assert_eq!(
            quote_windows_arg(r#"C:\dir with space\"#),
            r#""C:\dir with space\\""#
        );
        assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
    }

    #[test]
    fn renders_windows_task_xml_with_escaping_and_indefinite_runtime() {
        let xml = render_windows_task_xml(
            Path::new(r"C:\Users\Alice & Bob\AppData\Local\Programs\antigravity-firstping\antigravity-firstping.exe"),
            Path::new(r"C:\Users\Alice & Bob\AppData\Roaming\antigravity-firstping\config.json"),
            Path::new(r"C:\Users\Alice & Bob\AppData\Local\antigravity-firstping"),
            r"WORKSTATION\Alice & Bob",
        );
        assert!(xml.contains("<UserId>WORKSTATION\\Alice &amp; Bob</UserId>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StartWhenAvailable>true</StartWhenAvailable>"));
        assert!(xml.contains("<Hidden>true</Hidden>"));
        assert!(xml.contains("<Interval>PT1M</Interval>"));
        assert!(xml.contains("&quot;C:\\Users\\Alice &amp; Bob\\AppData\\Roaming\\antigravity-firstping\\config.json&quot;"));

        let utf16 = encode_utf16le_bom(&xml);
        assert_eq!(&utf16[0..2], &[0xFF, 0xFE]);
        // Must contain UTF-16 encoding declaration
        let decoded: String = utf16[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect::<Vec<u16>>()
            .pipe_utf16();
        assert!(decoded.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>"));
    }

    trait DecodeUtf16Ext {
        fn pipe_utf16(&self) -> String;
    }
    impl DecodeUtf16Ext for [u16] {
        fn pipe_utf16(&self) -> String {
            String::from_utf16(self).expect("valid utf16")
        }
    }

    #[test]
    fn parses_powershell_and_schtasks_csv_states() {
        assert_eq!(
            parse_powershell_task_state("Running\r\n"),
            Some(("active".into(), "enabled".into()))
        );
        assert_eq!(
            parse_powershell_task_state("Ready\r\n"),
            Some(("inactive".into(), "enabled".into()))
        );
        assert_eq!(
            parse_powershell_task_state("Disabled\r\n"),
            Some(("inactive".into(), "disabled".into()))
        );
        assert_eq!(parse_powershell_task_state(""), None);

        assert_eq!(
            parse_schtasks_csv_state("\"\\AntigravityFirstPing\",\"N/A\",\"Running\"\r\n"),
            Some(("active".into(), "enabled".into()))
        );
        assert_eq!(
            parse_schtasks_csv_state("\"\\AntigravityFirstPing\",\"N/A\",\"Ready\"\r\n"),
            Some(("inactive".into(), "enabled".into()))
        );
        assert_eq!(
            parse_schtasks_csv_state("\"\\AntigravityFirstPing\",\"N/A\",\"正在运行\"\r\n"),
            Some(("unknown".into(), "unknown".into()))
        );
    }

    #[test]
    fn resolves_windows_path_with_pathext_and_semicolon_separators() {
        let path_env = r"C:\Windows\System32;C:\Users\alice\.local\bin;C:\Tools\";
        assert!(resolve_in_windows_path("agy", path_env, |p| {
            p == r"C:\Users\alice\.local\bin\agy.exe"
        }));
        assert!(resolve_in_windows_path("agy", path_env, |p| {
            p == r"C:\Tools\agy.cmd"
        }));
        assert!(!resolve_in_windows_path("agy", path_env, |_| false));
        assert!(resolve_in_windows_path(
            r"C:\Custom\agy.exe",
            path_env,
            |p| p == r"C:\Custom\agy.exe"
        ));
    }

    #[test]
    fn builds_windows_user_id_from_domain_and_username() {
        assert_eq!(
            build_windows_user_id(Some("PC01"), Some("alice")),
            r"PC01\alice"
        );
        assert_eq!(build_windows_user_id(None, Some("alice")), "alice");
        assert_eq!(
            build_windows_user_id(Some("PC01"), Some(r"CORP\alice")),
            r"CORP\alice"
        );
    }
}
