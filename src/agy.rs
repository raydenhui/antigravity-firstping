use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::home_dir;
use crate::json::parse_json;
use crate::parser::{
    parse_models_output, parse_ping_output, parse_usage_output, ModelEntry, PingResult,
    UsageParseError, UsageSnapshot,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgyError {
    NotInstalled(String),
    AuthRequired(String),
    ByokOverrideActive(String),
    QuotaExhausted(String),
    InvalidModel(String),
    Timeout(String),
    ParseError(String),
    CommandFailed(String),
}

impl AgyError {
    pub fn is_auth_error(&self) -> bool {
        matches!(self, AgyError::AuthRequired(_) | AgyError::ByokOverrideActive(_))
    }

    pub fn message(&self) -> &str {
        match self {
            AgyError::NotInstalled(s)
            | AgyError::AuthRequired(s)
            | AgyError::ByokOverrideActive(s)
            | AgyError::QuotaExhausted(s)
            | AgyError::InvalidModel(s)
            | AgyError::Timeout(s)
            | AgyError::ParseError(s)
            | AgyError::CommandFailed(s) => s,
        }
    }
}

impl std::fmt::Display for AgyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthStatus {
    pub logged_in: bool,
    pub byok_active_in_settings: bool,
    pub byok_env_present: bool,
    pub detail: String,
}

pub trait AgyClient {
    fn check_auth(&self) -> Result<AuthStatus, AgyError>;
    fn run_login(&self, no_browser: bool) -> Result<(), AgyError>;
    fn agy_version(&self) -> Result<String, AgyError>;
    fn fetch_usage_raw(&self) -> Result<String, AgyError>;
    fn fetch_usage(&self, now_utc: i64) -> Result<UsageSnapshot, AgyError>;
    fn list_models(&self) -> Result<Vec<ModelEntry>, AgyError>;
    fn send_minimal_ping(
        &self,
        model: &str,
        effort: Option<&str>,
        prompt: &str,
    ) -> Result<PingResult, AgyError>;
}

pub struct RealAgyClient {
    agy_bin: String,
    timeout: Duration,
    ping_workdir: Option<PathBuf>,
}

impl RealAgyClient {
    pub fn new(agy_bin: String, command_timeout_secs: u64) -> Self {
        Self {
            agy_bin,
            timeout: Duration::from_secs(command_timeout_secs),
            ping_workdir: None,
        }
    }

    pub fn with_ping_workdir(mut self, dir: PathBuf) -> Self {
        self.ping_workdir = Some(dir);
        self
    }

    fn resolve_program(&self) -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            let bin = &self.agy_bin;
            let has_sep = bin.contains('\\') || bin.contains('/');
            let has_ext = bin
                .rsplit(['\\', '/'])
                .next()
                .map(|n| n.contains('.'))
                .unwrap_or(false);
            if !has_sep && !has_ext {
                if let Ok(path_env) = env::var("PATH") {
                    for dir in path_env.split(';').map(str::trim).filter(|d| !d.is_empty()) {
                        for ext in [".exe", ".cmd", ".bat", ".com"] {
                            let cand = Path::new(dir).join(format!("{}{}", bin, ext));
                            if cand.is_file() {
                                return cand;
                            }
                        }
                    }
                }
            }
            PathBuf::from(bin)
        }
        #[cfg(not(target_os = "windows"))]
        {
            PathBuf::from(&self.agy_bin)
        }
    }

    fn run_captured(&self, args: &[&str], strip_byok_env: bool) -> Result<(i32, String, String), AgyError> {
        self.run_captured_in(args, strip_byok_env, None)
    }

    fn run_captured_in(
        &self,
        args: &[&str],
        strip_byok_env: bool,
        cwd: Option<&Path>,
    ) -> Result<(i32, String, String), AgyError> {
        let program = self.resolve_program();
        let mut cmd = Command::new(&program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(crate::platform::CREATE_NO_WINDOW);
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }

        if strip_byok_env {
            // Ensure shell API-key overrides never hijack subscription quota triggers.
            cmd.env_remove("GEMINI_API_KEY");
            cmd.env_remove("GOOGLE_GEMINI_BASE_URL");
        }

        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AgyError::NotInstalled(format!(
                    "Antigravity CLI '{}' not found in PATH. Install official `agy` CLI (v1.5.22+).",
                    self.agy_bin
                ))
            } else {
                AgyError::CommandFailed(format!("failed to spawn '{}': {}", self.agy_bin, e))
            }
        })?;

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();

        let out_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut p) = stdout_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });

        let err_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut p) = stderr_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });

        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if start.elapsed() >= self.timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                        return Err(AgyError::Timeout(format!(
                            "`{} {}` timed out after {}s",
                            self.agy_bin,
                            args.join(" "),
                            self.timeout.as_secs()
                        )));
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(AgyError::CommandFailed(format!(
                        "error waiting for '{}': {}",
                        self.agy_bin, e
                    )));
                }
            }
        };

        let stdout = out_handle.join().unwrap_or_default();
        let stderr = err_handle.join().unwrap_or_default();
        let code = status.code().unwrap_or(-1);
        Ok((code, stdout, stderr))
    }
}

impl AgyClient for RealAgyClient {
    fn check_auth(&self) -> Result<AuthStatus, AgyError> {
        let byok_active_in_settings = check_cli_settings_byok();
        let byok_env_present = env::var_os("GEMINI_API_KEY")
            .map(|v| !v.is_empty())
            .unwrap_or(false);

        let (code, stdout, stderr) = self.run_captured(&["login", "--status"], true)?;
        let out_trimmed = stdout.trim();
        let err_clean = sanitize_agy_stderr(&stderr);
        let combined = if code == 0 && !out_trimmed.is_empty() {
            out_trimmed.to_string()
        } else {
            format!("{} {}", out_trimmed, err_clean).trim().to_string()
        };

        if byok_active_in_settings {
            return Ok(AuthStatus {
                logged_in: code == 0,
                byok_active_in_settings: true,
                byok_env_present,
                detail: "modelProvider=\"gemini\" in ~/.gemini/antigravity-cli/settings.json bypasses subscription quota".to_string(),
            });
        }

        Ok(AuthStatus {
            logged_in: code == 0,
            byok_active_in_settings: false,
            byok_env_present,
            detail: if combined.is_empty() {
                if code == 0 {
                    "authenticated".to_string()
                } else {
                    "not logged in (run `antigravity-firstping login`)".to_string()
                }
            } else {
                combined
            },
        })
    }

    fn run_login(&self, no_browser: bool) -> Result<(), AgyError> {
        let program = self.resolve_program();
        let mut cmd = Command::new(&program);
        cmd.arg("login");
        if no_browser {
            cmd.arg("--no-browser");
        }
        let status = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    AgyError::NotInstalled(format!(
                        "Antigravity CLI '{}' not found in PATH.",
                        self.agy_bin
                    ))
                } else {
                    AgyError::CommandFailed(format!("failed to run `agy login`: {}", e))
                }
            })?;

        if status.success() {
            Ok(())
        } else {
            Err(AgyError::AuthRequired(format!(
                "`{} login` exited with status {:?}",
                self.agy_bin,
                status.code()
            )))
        }
    }

    fn agy_version(&self) -> Result<String, AgyError> {
        let (code, stdout, stderr) = self.run_captured(&["--version"], true)?;
        if code != 0 {
            let err_clean = sanitize_agy_stderr(&stderr);
            return Err(AgyError::CommandFailed(format!(
                "`{} --version` exited {}: {}",
                self.agy_bin,
                code,
                err_clean
            )));
        }
        Ok(stdout.trim().to_string())
    }

    fn fetch_usage_raw(&self) -> Result<String, AgyError> {
        let (code, stdout, stderr) = self.run_captured(&["usage", "--json"], true)?;
        let err_clean = sanitize_agy_stderr(&stderr);
        if code != 0 && stdout.trim().is_empty() {
            return Err(classify_cli_failure(&format!(
                "`agy usage --json` exited {}: {}",
                code,
                err_clean
            )));
        }
        Ok(if stdout.trim().is_empty() {
            err_clean
        } else {
            stdout
        })
    }

    fn fetch_usage(&self, now_utc: i64) -> Result<UsageSnapshot, AgyError> {
        let raw = self.fetch_usage_raw()?;
        parse_usage_output(&raw, now_utc).map_err(|e| match e {
            UsageParseError::AuthRequired(m) => AgyError::AuthRequired(m),
            UsageParseError::ApiKeyModeActive(m) => AgyError::ByokOverrideActive(m),
            UsageParseError::Malformed(m) => AgyError::ParseError(m),
        })
    }

    fn list_models(&self) -> Result<Vec<ModelEntry>, AgyError> {
        let (code, stdout, stderr) = self.run_captured(&["models"], true)?;
        if code != 0 {
            let err_clean = sanitize_agy_stderr(&stderr);
            return Err(classify_cli_failure(&format!(
                "`agy models` exited {}: {}",
                code,
                err_clean
            )));
        }
        Ok(parse_models_output(&stdout))
    }

    fn send_minimal_ping(
        &self,
        model: &str,
        effort: Option<&str>,
        prompt: &str,
    ) -> Result<PingResult, AgyError> {
        let first = self.exec_ping_once(model, effort, prompt);
        match first {
            Ok(res) => Ok(res),
            Err(err) if effort.is_some() && err.message().to_ascii_lowercase().contains("effort") => {
                // Retry once without --effort if the model slug encodes or disallows standalone effort.
                self.exec_ping_once(model, None, prompt)
            }
            Err(err) => Err(err),
        }
    }
}

impl RealAgyClient {
    fn exec_ping_once(
        &self,
        model: &str,
        effort: Option<&str>,
        prompt: &str,
    ) -> Result<PingResult, AgyError> {
        let timeout_arg = format!("{}s", self.timeout.as_secs().max(10));
        let mut args: Vec<&str> = vec!["-p", prompt, "--model", model];
        if let Some(eff) = effort {
            args.push("--effort");
            args.push(eff);
        }
        args.extend([
            "--disable-slash-commands",
            "--settings",
            "{\"useG1Credits\":false}",
            "--output-format",
            "json",
            "--print-timeout",
            &timeout_arg,
        ]);

        if let Some(ref dir) = self.ping_workdir {
            let _ = fs::create_dir_all(dir);
        }
        let (code, stdout, stderr) =
            self.run_captured_in(&args, true, self.ping_workdir.as_deref())?;
        let err_clean = sanitize_agy_stderr(&stderr);
        if !stdout.trim().is_empty() {
            match parse_ping_output(&stdout) {
                Ok(res) if code == 0 => return Ok(res),
                Ok(_) => {
                    return Err(AgyError::CommandFailed(format!(
                        "agy -p exited {} despite SUCCESS payload",
                        code
                    )));
                }
                Err(msg) => {
                    let combined = if err_clean.is_empty() {
                        msg
                    } else {
                        format!("{} ({})", msg, err_clean)
                    };
                    return Err(classify_cli_failure(&combined));
                }
            }
        }

        Err(classify_cli_failure(&format!(
            "`agy -p` exited {}: {}",
            code,
            err_clean
        )))
    }
}

/// Strips benign headless keyring-fallback warnings emitted by `agy` when no Secret Service daemon exists.
pub(crate) fn sanitize_agy_stderr(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            !(lower.contains("falling back to file")
                && (lower.contains("keyring")
                    || lower.contains("org.freedesktop.secrets")
                    || lower.contains("composite_token_storage")))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn classify_cli_failure(msg: &str) -> AgyError {
    let clean = sanitize_agy_stderr(msg);
    let lower = clean.to_ascii_lowercase();
    let display = if clean.is_empty() {
        msg.trim().to_string()
    } else {
        clean
    };
    if lower.contains("not logged in")
        || lower.contains("authentication required")
        || lower.contains("sign in")
        || lower.contains("keyring")
        || lower.contains("secret service")
        || lower.contains("token expired")
        || lower.contains("unauthorized")
    {
        AgyError::AuthRequired(display)
    } else if lower.contains("invalid model") || lower.contains("not recognized as a known model") {
        AgyError::InvalidModel(display)
    } else if lower.contains("quota")
        || lower.contains("rate limit")
        || lower.contains("exhausted")
        || lower.contains("limit reached")
    {
        AgyError::QuotaExhausted(display)
    } else {
        AgyError::CommandFailed(display)
    }
}

pub fn agy_cli_settings_path() -> PathBuf {
    home_dir().join(".gemini").join("antigravity-cli").join("settings.json")
}

pub fn check_cli_settings_byok() -> bool {
    let path = agy_cli_settings_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return false;
    };
    let Ok(val) = parse_json(&raw) else {
        return false;
    };
    val.get("modelProvider")
        .and_then(|v| v.as_str())
        .map(|s| s.eq_ignore_ascii_case("gemini"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_headless_keyring_fallback_warning() {
        let raw = "W1215 01:25:51.043173       1 composite_token_storage.go:699] Failed to load stored token from keyring, falling back to file: The name org.freedesktop.secrets was not provided by any .service files\nactual error line\n";
        assert_eq!(sanitize_agy_stderr(raw), "actual error line");

        let only_warn = "W1215 01:25:51.043173 1 composite_token_storage.go:699] Failed to load stored token from keyring, falling back to file: The name org.freedesktop.secrets was not provided by any .service files";
        assert_eq!(sanitize_agy_stderr(only_warn), "");
    }

    #[test]
    fn classify_cli_failure_ignores_keyring_fallback_noise() {
        let warn = "W1215 01:25:51.043173 1 composite_token_storage.go:699] Failed to load stored token from keyring, falling back to file: The name org.freedesktop.secrets was not provided by any .service files";

        assert!(matches!(
            classify_cli_failure(&format!("{}\nconnection reset by peer", warn)),
            AgyError::CommandFailed(_)
        ));
        assert!(matches!(
            classify_cli_failure(&format!("{}\ninvalid model: bad-slug", warn)),
            AgyError::InvalidModel(_)
        ));
        assert!(matches!(
            classify_cli_failure(&format!("{}\nquota exceeded", warn)),
            AgyError::QuotaExhausted(_)
        ));
        assert!(matches!(
            classify_cli_failure("not logged in"),
            AgyError::AuthRequired(_)
        ));
        assert!(matches!(
            classify_cli_failure("keyring locked"),
            AgyError::AuthRequired(_)
        ));
    }
}
