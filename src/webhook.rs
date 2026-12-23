use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};

use crate::config::Config;
use crate::json::{to_json_compact, JsonValue};
use crate::log::Logger;
use crate::time_util::{format_rfc3339_utc, now_unix_secs};

pub trait Notifier {
    fn notify(
        &self,
        event: &str,
        pool: Option<&str>,
        message: &str,
        next_end_time_utc: Option<i64>,
    );
}

pub struct WebhookNotifier<'a> {
    config: &'a Config,
    logger: &'a Logger,
}

impl<'a> WebhookNotifier<'a> {
    pub fn new(config: &'a Config, logger: &'a Logger) -> Self {
        Self { config, logger }
    }
}

impl<'a> Notifier for WebhookNotifier<'a> {
    fn notify(
        &self,
        event: &str,
        pool: Option<&str>,
        message: &str,
        next_end_time_utc: Option<i64>,
    ) {
        let Some(ref url) = self.config.webhook_url else {
            return;
        };
        if !self.config.webhook_events.iter().any(|e| e == event) {
            return;
        }

        let payload = build_webhook_payload(event, pool, message, next_end_time_utc, now_unix_secs());
        if let Err(err) = post_json_via_curl(url, &payload) {
            self.logger
                .warn(&format!("webhook notification failed for event '{}': {}", event, err));
        }
    }
}

pub fn build_webhook_payload(
    event: &str,
    pool: Option<&str>,
    message: &str,
    next_end_time_utc: Option<i64>,
    now_utc: i64,
) -> String {
    let mut obj = BTreeMap::new();
    obj.insert(
        "app".to_string(),
        JsonValue::String("antigravity-firstping".to_string()),
    );
    obj.insert("event".to_string(), JsonValue::String(event.to_string()));
    obj.insert(
        "timestamp_utc".to_string(),
        JsonValue::String(format_rfc3339_utc(now_utc)),
    );
    obj.insert(
        "pool".to_string(),
        match pool {
            Some(p) => JsonValue::String(p.to_string()),
            None => JsonValue::Null,
        },
    );
    obj.insert("message".to_string(), JsonValue::String(message.to_string()));
    obj.insert(
        "next_end_time_utc".to_string(),
        match next_end_time_utc {
            Some(ts) => JsonValue::String(format_rfc3339_utc(ts)),
            None => JsonValue::Null,
        },
    );
    to_json_compact(&JsonValue::Object(obj))
}

fn escape_curl_config_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn post_json_via_curl(url: &str, json_payload: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    const CURL_BIN: &str = "curl.exe";
    #[cfg(not(target_os = "windows"))]
    const CURL_BIN: &str = "curl";

    let mut cmd = Command::new(CURL_BIN);
    cmd.args([
        "-fsS",
        "--max-time",
        "15",
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "-K",
        "-",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::platform::CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {}", CURL_BIN, e))?;

    if let Some(mut stdin) = child.stdin.take() {
        // Pass both URL and payload via stdin config so secrets never appear in process argv.
        let cfg = format!(
            "url = \"{}\"\ndata = \"{}\"\n",
            escape_curl_config_value(url),
            escape_curl_config_value(json_payload)
        );
        stdin
            .write_all(cfg.as_bytes())
            .map_err(|e| format!("failed writing curl config to stdin: {}", e))?;
    }

    let out = child
        .wait_with_output()
        .map_err(|e| format!("curl wait failed: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "curl exited {:?}: {}",
            out.status.code(),
            stderr.trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse_json;

    #[test]
    fn builds_valid_webhook_json_payload() {
        let raw = build_webhook_payload(
            "ping_success",
            Some("gemini"),
            "Triggered weekly window",
            Some(1_797_604_800),
            1_797_000_000,
        );
        let parsed = parse_json(&raw).expect("valid json");
        assert_eq!(parsed.get("event").and_then(JsonValue::as_str), Some("ping_success"));
        assert_eq!(parsed.get("pool").and_then(JsonValue::as_str), Some("gemini"));
    }

    #[test]
    fn escapes_curl_config_values_safely() {
        let escaped = escape_curl_config_value(r#"{"msg":"a\nb"}"#);
        assert_eq!(escaped, r#"{\"msg\":\"a\\nb\"}"#);
    }
}
