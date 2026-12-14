use std::env;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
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
}

impl RealAgyClient {
    pub fn new(agy_bin: String, command_timeout_secs: u64) -> Self {
        Self {
            agy_bin,
            timeout: Duration::from_secs(command_timeout_secs),
        }
    }

    fn run_captured(&self, args: &[&str], strip_byok_env: bool) -> Result<(i32, String, String), AgyError> {
        let mut cmd = Command::new(&self.agy_bin);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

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
        let combined = format!("{} {}", stdout.trim(), stderr.trim()).trim().to_string();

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
        let mut cmd = Command::new(&self.agy_bin);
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
            return Err(AgyError::CommandFailed(format!(
                "`{} --version` exited {}: {}",
                self.agy_bin,
                code,
                stderr.trim()
            )));
        }
        Ok(stdout.trim().to_string())
    }

    fn fetch_usage_raw(&self) -> Result<String, AgyError> {
        let (code, stdout, stderr) = self.run_captured(&["usage", "--json"], true)?;
        if code != 0 && stdout.trim().is_empty() {
            return Err(classify_cli_failure(&format!(
                "`agy usage --json` exited {}: {}",
                code,
                stderr.trim()
            )));
        }
        Ok(if stdout.trim().is_empty() {
            stderr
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
            return Err(classify_cli_failure(&format!(
                "`agy models` exited {}: {}",
                code,
                stderr.trim()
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

        let (code, stdout, stderr) = self.run_captured(&args, true)?;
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
                    let combined = if stderr.trim().is_empty() {
                        msg
                    } else {
                        format!("{} ({})", msg, stderr.trim())
                    };
                    return Err(classify_cli_failure(&combined));
                }
            }
        }

        Err(classify_cli_failure(&format!(
            "`agy -p` exited {}: {}",
            code,
            stderr.trim()
        )))
    }
}

fn classify_cli_failure(msg: &str) -> AgyError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("not logged in")
        || lower.contains("authentication required")
        || lower.contains("sign in")
        || lower.contains("keyring")
        || lower.contains("secret service")
        || lower.contains("token expired")
        || lower.contains("unauthorized")
    {
        AgyError::AuthRequired(msg.to_string())
    } else if lower.contains("invalid model") || lower.contains("not recognized as a known model") {
        AgyError::InvalidModel(msg.to_string())
    } else if lower.contains("quota")
        || lower.contains("rate limit")
        || lower.contains("exhausted")
        || lower.contains("limit reached")
    {
        AgyError::QuotaExhausted(msg.to_string())
    } else {
        AgyError::CommandFailed(msg.to_string())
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
