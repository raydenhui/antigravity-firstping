use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::json::{parse_json, to_json_pretty, JsonValue};
use crate::platform;

pub const APP_DIR_NAME: &str = "antigravity-firstping";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolModelOverride {
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub agy_bin: String,
    pub pools: Vec<String>,
    pub pool_models: BTreeMap<String, PoolModelOverride>,
    pub prompt: String,
    pub safety_buffer_secs: i64,
    pub post_ping_sync_delay_secs: u64,
    pub min_usage_fetch_interval_secs: i64,
    pub min_ping_interval_secs: i64,
    pub command_timeout_secs: u64,
    pub max_retries: u32,
    pub retry_backoff_secs: Vec<u64>,
    pub error_cooldown_secs: i64,
    pub log_file: Option<String>,
    pub webhook_url: Option<String>,
    pub webhook_events: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            agy_bin: "agy".to_string(),
            pools: Vec::new(),
            pool_models: BTreeMap::new(),
            prompt: "Reply with only: ok".to_string(),
            safety_buffer_secs: 15,
            post_ping_sync_delay_secs: 5,
            min_usage_fetch_interval_secs: 86_400,
            min_ping_interval_secs: 21_600,
            command_timeout_secs: 60,
            max_retries: 3,
            retry_backoff_secs: vec![30, 120, 300],
            error_cooldown_secs: 3_600,
            log_file: None,
            webhook_url: None,
            webhook_events: vec![
                "ping_success".to_string(),
                "error".to_string(),
                "auth_required".to_string(),
            ],
        }
    }
}

impl Config {
    pub fn load_or_default(path: &Path) -> Result<(Self, bool), String> {
        if !path.exists() {
            let cfg = Self::default();
            cfg.validate()?;
            return Ok((cfg, false));
        }
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config '{}': {}", path.display(), e))?;
        let cfg = Self::from_json_str(&raw)?;
        Ok((cfg, true))
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let root = parse_json(raw).map_err(|e| format!("invalid config JSON: {}", e))?;
        let obj = root
            .as_object()
            .ok_or_else(|| "config root must be a JSON object".to_string())?;

        let mut cfg = Self::default();

        if let Some(v) = obj.get("agy_bin") {
            cfg.agy_bin = expect_string(v, "agy_bin")?;
        }
        if let Some(v) = obj.get("pools") {
            let arr = v
                .as_array()
                .ok_or_else(|| "config 'pools' must be an array of strings".to_string())?;
            let mut list = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("config 'pools[{}]' must be a string", idx))?;
                list.push(s.trim().to_ascii_lowercase());
            }
            cfg.pools = list;
        }
        if let Some(v) = obj.get("pool_models") {
            let map = v
                .as_object()
                .ok_or_else(|| "config 'pool_models' must be an object".to_string())?;
            let mut overrides = BTreeMap::new();
            for (k, val) in map {
                let key = k.trim().to_ascii_lowercase();
                if let Some(slug) = val.as_str() {
                    overrides.insert(
                        key,
                        PoolModelOverride {
                            model: slug.trim().to_string(),
                            effort: None,
                        },
                    );
                } else if let Some(mobj) = val.as_object() {
                    let model = mobj
                        .get("model")
                        .and_then(JsonValue::as_str)
                        .ok_or_else(|| {
                            format!("config 'pool_models.{}.model' must be a string", k)
                        })?
                        .trim()
                        .to_string();
                    let effort = match mobj.get("effort") {
                        None | Some(JsonValue::Null) => None,
                        Some(ev) => Some(expect_string(ev, &format!("pool_models.{}.effort", k))?),
                    };
                    overrides.insert(key, PoolModelOverride { model, effort });
                } else {
                    return Err(format!(
                        "config 'pool_models.{}' must be a string or object",
                        k
                    ));
                }
            }
            cfg.pool_models = overrides;
        }
        if let Some(v) = obj.get("prompt") {
            cfg.prompt = expect_string(v, "prompt")?;
        }
        if let Some(v) = obj.get("safety_buffer_secs") {
            cfg.safety_buffer_secs = expect_i64(v, "safety_buffer_secs")?;
        }
        if let Some(v) = obj.get("post_ping_sync_delay_secs") {
            cfg.post_ping_sync_delay_secs = expect_u64(v, "post_ping_sync_delay_secs")?;
        }
        if let Some(v) = obj.get("min_usage_fetch_interval_secs") {
            cfg.min_usage_fetch_interval_secs = expect_i64(v, "min_usage_fetch_interval_secs")?;
        }
        if let Some(v) = obj.get("min_ping_interval_secs") {
            cfg.min_ping_interval_secs = expect_i64(v, "min_ping_interval_secs")?;
        }
        if let Some(v) = obj.get("command_timeout_secs") {
            cfg.command_timeout_secs = expect_u64(v, "command_timeout_secs")?;
        }
        if let Some(v) = obj.get("max_retries") {
            cfg.max_retries = expect_u32(v, "max_retries")?;
        }
        if let Some(v) = obj.get("retry_backoff_secs") {
            let arr = v
                .as_array()
                .ok_or_else(|| "config 'retry_backoff_secs' must be an array".to_string())?;
            let mut list = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                list.push(expect_u64(item, &format!("retry_backoff_secs[{}]", idx))?);
            }
            cfg.retry_backoff_secs = list;
        }
        if let Some(v) = obj.get("error_cooldown_secs") {
            cfg.error_cooldown_secs = expect_i64(v, "error_cooldown_secs")?;
        }
        if let Some(v) = obj.get("log_file") {
            cfg.log_file = if v.is_null() {
                None
            } else {
                Some(expect_string(v, "log_file")?)
            };
        }
        if let Some(v) = obj.get("webhook_url") {
            cfg.webhook_url = if v.is_null() {
                None
            } else {
                Some(expect_string(v, "webhook_url")?)
            };
        }
        if let Some(v) = obj.get("webhook_events") {
            let arr = v
                .as_array()
                .ok_or_else(|| "config 'webhook_events' must be an array of strings".to_string())?;
            let mut list = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                list.push(expect_string(item, &format!("webhook_events[{}]", idx))?);
            }
            cfg.webhook_events = list;
        }

        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.agy_bin.trim().is_empty() {
            return Err("config 'agy_bin' cannot be empty".to_string());
        }
        if self.prompt.trim().is_empty() {
            return Err("config 'prompt' cannot be empty".to_string());
        }
        if self.safety_buffer_secs < 1 {
            return Err("config 'safety_buffer_secs' must be >= 1".to_string());
        }
        if self.post_ping_sync_delay_secs < 1 {
            return Err("config 'post_ping_sync_delay_secs' must be >= 1".to_string());
        }
        if self.min_usage_fetch_interval_secs < 60 {
            return Err("config 'min_usage_fetch_interval_secs' must be >= 60".to_string());
        }
        if self.min_ping_interval_secs < 60 {
            return Err("config 'min_ping_interval_secs' must be >= 60".to_string());
        }
        if self.command_timeout_secs < 5 {
            return Err("config 'command_timeout_secs' must be >= 5".to_string());
        }
        if self.error_cooldown_secs < 60 {
            return Err("config 'error_cooldown_secs' must be >= 60".to_string());
        }
        if self.max_retries > 0 && self.retry_backoff_secs.is_empty() {
            return Err(
                "config 'retry_backoff_secs' cannot be empty when 'max_retries' > 0".to_string(),
            );
        }
        if self.retry_backoff_secs.iter().any(|&v| v == 0) {
            return Err("config 'retry_backoff_secs' values must be >= 1".to_string());
        }
        for pool in &self.pools {
            if pool.is_empty() {
                return Err("config 'pools' cannot contain empty strings".to_string());
            }
        }
        for (k, v) in &self.pool_models {
            if k.is_empty() {
                return Err("config 'pool_models' cannot have an empty pool key".to_string());
            }
            if v.model.is_empty() {
                return Err(format!("config 'pool_models.{}.model' cannot be empty", k));
            }
        }
        if let Some(ref url) = self.webhook_url {
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err("config 'webhook_url' must start with http:// or https://".to_string());
            }
            if url.chars().any(|c| c.is_control()) {
                return Err("config 'webhook_url' cannot contain control characters".to_string());
            }
        }
        Ok(())
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut root = BTreeMap::new();
        root.insert("agy_bin".to_string(), JsonValue::String(self.agy_bin.clone()));
        root.insert(
            "pools".to_string(),
            JsonValue::Array(self.pools.iter().cloned().map(JsonValue::String).collect()),
        );

        let mut pm = BTreeMap::new();
        for (k, v) in &self.pool_models {
            let mut mobj = BTreeMap::new();
            mobj.insert("model".to_string(), JsonValue::String(v.model.clone()));
            match &v.effort {
                Some(eff) => mobj.insert("effort".to_string(), JsonValue::String(eff.clone())),
                None => mobj.insert("effort".to_string(), JsonValue::Null),
            };
            pm.insert(k.clone(), JsonValue::Object(mobj));
        }
        root.insert("pool_models".to_string(), JsonValue::Object(pm));
        root.insert("prompt".to_string(), JsonValue::String(self.prompt.clone()));
        root.insert(
            "safety_buffer_secs".to_string(),
            JsonValue::Number(self.safety_buffer_secs as f64),
        );
        root.insert(
            "post_ping_sync_delay_secs".to_string(),
            JsonValue::Number(self.post_ping_sync_delay_secs as f64),
        );
        root.insert(
            "min_usage_fetch_interval_secs".to_string(),
            JsonValue::Number(self.min_usage_fetch_interval_secs as f64),
        );
        root.insert(
            "min_ping_interval_secs".to_string(),
            JsonValue::Number(self.min_ping_interval_secs as f64),
        );
        root.insert(
            "command_timeout_secs".to_string(),
            JsonValue::Number(self.command_timeout_secs as f64),
        );
        root.insert(
            "max_retries".to_string(),
            JsonValue::Number(self.max_retries as f64),
        );
        root.insert(
            "retry_backoff_secs".to_string(),
            JsonValue::Array(
                self.retry_backoff_secs
                    .iter()
                    .map(|&n| JsonValue::Number(n as f64))
                    .collect(),
            ),
        );
        root.insert(
            "error_cooldown_secs".to_string(),
            JsonValue::Number(self.error_cooldown_secs as f64),
        );
        root.insert(
            "log_file".to_string(),
            match &self.log_file {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        root.insert(
            "webhook_url".to_string(),
            match &self.webhook_url {
                Some(u) => JsonValue::String(u.clone()),
                None => JsonValue::Null,
            },
        );
        root.insert(
            "webhook_events".to_string(),
            JsonValue::Array(
                self.webhook_events
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        JsonValue::Object(root)
    }

    pub fn save_pretty(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create config directory '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }
        let content = to_json_pretty(&self.to_json_value());
        let mut f = platform::create_file_0600(path)
            .map_err(|e| format!("failed to write config '{}': {}", path.display(), e))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("failed to write config '{}': {}", path.display(), e))?;
        f.sync_all()
            .map_err(|e| format!("failed to fsync config '{}': {}", path.display(), e))?;
        Ok(())
    }

    pub fn should_track_pool(&self, pool: &str) -> bool {
        if self.pools.is_empty() {
            return true;
        }
        let norm = pool.trim().to_ascii_lowercase();
        self.pools.iter().any(|p| p == &norm)
    }

    pub fn resolved_log_file(&self) -> Option<PathBuf> {
        self.log_file.as_ref().map(|p| expand_tilde(p))
    }
}

pub fn default_config_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let base = env::var_os("APPDATA")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"));
        base.join(APP_DIR_NAME).join("config.json")
    }
    #[cfg(not(target_os = "windows"))]
    {
        let base = env::var_os("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".config"));
        base.join(APP_DIR_NAME).join("config.json")
    }
}

pub fn default_state_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let base = env::var_os("LOCALAPPDATA")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("AppData").join("Local"));
        base.join(APP_DIR_NAME)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let base = env::var_os("XDG_STATE_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".local").join("state"));
        base.join(APP_DIR_NAME)
    }
}

pub fn home_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(p) = env::var_os("USERPROFILE").filter(|s| !s.is_empty()) {
            return PathBuf::from(p);
        }
        if let Some(p) = env::var_os("HOME").filter(|s| !s.is_empty()) {
            return PathBuf::from(p);
        }
        if let (Some(drive), Some(path)) = (
            env::var_os("HOMEDRIVE").filter(|s| !s.is_empty()),
            env::var_os("HOMEPATH").filter(|s| !s.is_empty()),
        ) {
            let mut full = drive;
            full.push(path);
            return PathBuf::from(full);
        }
        env::temp_dir()
    }
    #[cfg(not(target_os = "windows"))]
    {
        env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
    }
}

pub fn expand_tilde(path_str: &str) -> PathBuf {
    if let Some(rest) = path_str
        .strip_prefix("~/")
        .or_else(|| path_str.strip_prefix("~\\"))
    {
        home_dir().join(rest)
    } else if path_str == "~" {
        home_dir()
    } else {
        PathBuf::from(path_str)
    }
}

fn expect_string(v: &JsonValue, field: &str) -> Result<String, String> {
    v.as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| format!("config '{}' must be a string", field))
}

fn expect_i64(v: &JsonValue, field: &str) -> Result<i64, String> {
    v.as_i64()
        .ok_or_else(|| format!("config '{}' must be an integer", field))
}

fn expect_u64(v: &JsonValue, field: &str) -> Result<u64, String> {
    v.as_u64()
        .ok_or_else(|| format!("config '{}' must be a non-negative integer", field))
}

fn expect_u32(v: &JsonValue, field: &str) -> Result<u32, String> {
    v.as_u32()
        .ok_or_else(|| format!("config '{}' must be a non-negative 32-bit integer", field))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_and_custom_config() {
        let raw = r#"{
            "agy_bin": "/usr/local/bin/agy",
            "pools": ["Gemini", "Claude"],
            "pool_models": {
                "gemini": "gemini-4-hydrogen-low",
                "claude": { "model": "claude-sonnet-5-5-low", "effort": "low" }
            },
            "safety_buffer_secs": 20,
            "webhook_url": "https://example.com/hook"
        }"#;
        let cfg = Config::from_json_str(raw).expect("valid config");
        assert_eq!(cfg.agy_bin, "/usr/local/bin/agy");
        assert_eq!(cfg.pools, vec!["gemini", "claude"]);
        assert_eq!(
            cfg.pool_models.get("gemini").unwrap().model,
            "gemini-4-hydrogen-low"
        );
        assert_eq!(
            cfg.pool_models.get("claude").unwrap().effort.as_deref(),
            Some("low")
        );
        assert_eq!(cfg.safety_buffer_secs, 20);
        assert_eq!(cfg.min_usage_fetch_interval_secs, 86_400);
        assert!(cfg.should_track_pool("GEMINI"));
        assert!(!cfg.should_track_pool("openai"));
    }

    #[test]
    fn rejects_invalid_config_values() {
        assert!(Config::from_json_str(r#"{"safety_buffer_secs": 0}"#).is_err());
        assert!(Config::from_json_str(r#"{"min_usage_fetch_interval_secs": 10}"#).is_err());
        assert!(Config::from_json_str(r#"{"webhook_url": "ftp://bad"}"#).is_err());
        assert!(Config::from_json_str(r#"{"max_retries": 2, "retry_backoff_secs": []}"#).is_err());
    }

    #[test]
    fn round_trips_default_config() {
        let cfg = Config::default();
        let raw = to_json_pretty(&cfg.to_json_value());
        let parsed = Config::from_json_str(&raw).expect("round-trip default");
        assert_eq!(parsed, cfg);
    }
}
