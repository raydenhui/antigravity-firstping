use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use crate::json::{parse_json, to_json_pretty, JsonValue};
use crate::platform;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndTimeSource {
    Server,
    EstimatedPostPing,
    None,
}

impl EndTimeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            EndTimeSource::Server => "server",
            EndTimeSource::EstimatedPostPing => "estimated_post_ping",
            EndTimeSource::None => "none",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "server" => EndTimeSource::Server,
            "estimated_post_ping" => EndTimeSource::EstimatedPostPing,
            _ => EndTimeSource::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpec {
    pub model: String,
    pub effort: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PoolState {
    pub bucket_id: String,
    pub end_time_utc: Option<i64>,
    pub end_time_source: EndTimeSource,
    pub remaining_fraction: Option<f64>,
    pub last_ping_utc: Option<i64>,
    pub last_ping_model: Option<String>,
    pub last_ping_conversation_id: Option<String>,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub next_retry_utc: Option<i64>,
}

impl PoolState {
    pub fn new(bucket_id: String) -> Self {
        Self {
            bucket_id,
            end_time_utc: None,
            end_time_source: EndTimeSource::None,
            remaining_fraction: None,
            last_ping_utc: None,
            last_ping_model: None,
            last_ping_conversation_id: None,
            consecutive_failures: 0,
            last_error: None,
            next_retry_utc: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppState {
    pub schema_version: u32,
    pub last_usage_fetch_utc: Option<i64>,
    pub needs_usage_sync: bool,
    pub sync_consecutive_failures: u32,
    pub sync_next_retry_utc: Option<i64>,
    pub sync_last_error: Option<String>,
    pub discovered_models: BTreeMap<String, ModelSpec>,
    pub pools: BTreeMap<String, PoolState>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            last_usage_fetch_utc: None,
            needs_usage_sync: false,
            sync_consecutive_failures: 0,
            sync_next_retry_utc: None,
            sync_last_error: None,
            discovered_models: BTreeMap::new(),
            pools: BTreeMap::new(),
        }
    }
}

impl AppState {
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read state '{}': {}", path.display(), e))?;
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        Self::from_json_str(&raw)
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let root = parse_json(raw).map_err(|e| format!("invalid state JSON: {}", e))?;
        let obj = root
            .as_object()
            .ok_or_else(|| "state root must be a JSON object".to_string())?;

        let mut st = Self::default();
        if let Some(v) = obj.get("schema_version").and_then(JsonValue::as_u32) {
            st.schema_version = v;
        }
        st.last_usage_fetch_utc = obj.get("last_usage_fetch_utc").and_then(JsonValue::as_i64);
        st.needs_usage_sync = obj
            .get("needs_usage_sync")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        st.sync_consecutive_failures = obj
            .get("sync_consecutive_failures")
            .or_else(|| obj.get("init_consecutive_failures"))
            .and_then(JsonValue::as_u32)
            .unwrap_or(0);
        st.sync_next_retry_utc = obj
            .get("sync_next_retry_utc")
            .or_else(|| obj.get("init_next_retry_utc"))
            .and_then(JsonValue::as_i64);
        st.sync_last_error = obj
            .get("sync_last_error")
            .and_then(JsonValue::as_str)
            .map(|s| s.to_string());

        if let Some(dm) = obj.get("discovered_models").and_then(JsonValue::as_object) {
            for (k, v) in dm {
                if let Some(mobj) = v.as_object() {
                    if let Some(model) = mobj.get("model").and_then(JsonValue::as_str) {
                        let effort = mobj
                            .get("effort")
                            .and_then(JsonValue::as_str)
                            .map(|s| s.to_string());
                        let source = mobj
                            .get("source")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("discovered")
                            .to_string();
                        st.discovered_models.insert(
                            k.clone(),
                            ModelSpec {
                                model: model.to_string(),
                                effort,
                                source,
                            },
                        );
                    }
                }
            }
        }

        if let Some(pools_obj) = obj.get("pools").and_then(JsonValue::as_object) {
            for (k, v) in pools_obj {
                if let Some(pobj) = v.as_object() {
                    let bucket_id = pobj
                        .get("bucket_id")
                        .and_then(JsonValue::as_str)
                        .unwrap_or(k.as_str())
                        .to_string();
                    let end_time_utc = pobj.get("end_time_utc").and_then(JsonValue::as_i64);
                    let end_time_source = pobj
                        .get("end_time_source")
                        .and_then(JsonValue::as_str)
                        .map(EndTimeSource::from_str)
                        .unwrap_or(EndTimeSource::None);
                    let remaining_fraction =
                        pobj.get("remaining_fraction").and_then(JsonValue::as_f64);
                    let last_ping_utc = pobj.get("last_ping_utc").and_then(JsonValue::as_i64);
                    let last_ping_model = pobj
                        .get("last_ping_model")
                        .and_then(JsonValue::as_str)
                        .map(|s| s.to_string());
                    let last_ping_conversation_id = pobj
                        .get("last_ping_conversation_id")
                        .and_then(JsonValue::as_str)
                        .map(|s| s.to_string());
                    let consecutive_failures = pobj
                        .get("consecutive_failures")
                        .and_then(JsonValue::as_u32)
                        .unwrap_or(0);
                    let last_error = pobj
                        .get("last_error")
                        .and_then(JsonValue::as_str)
                        .map(|s| s.to_string());
                    let next_retry_utc = pobj.get("next_retry_utc").and_then(JsonValue::as_i64);

                    st.pools.insert(
                        k.clone(),
                        PoolState {
                            bucket_id,
                            end_time_utc,
                            end_time_source,
                            remaining_fraction,
                            last_ping_utc,
                            last_ping_model,
                            last_ping_conversation_id,
                            consecutive_failures,
                            last_error,
                            next_retry_utc,
                        },
                    );
                }
            }
        }

        Ok(st)
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut root = BTreeMap::new();
        root.insert(
            "schema_version".to_string(),
            JsonValue::Number(self.schema_version as f64),
        );
        root.insert(
            "last_usage_fetch_utc".to_string(),
            opt_i64_json(self.last_usage_fetch_utc),
        );
        root.insert(
            "needs_usage_sync".to_string(),
            JsonValue::Bool(self.needs_usage_sync),
        );
        root.insert(
            "sync_consecutive_failures".to_string(),
            JsonValue::Number(self.sync_consecutive_failures as f64),
        );
        root.insert(
            "sync_next_retry_utc".to_string(),
            opt_i64_json(self.sync_next_retry_utc),
        );
        root.insert(
            "sync_last_error".to_string(),
            opt_str_json(&self.sync_last_error),
        );

        let mut dm_map = BTreeMap::new();
        for (k, spec) in &self.discovered_models {
            let mut m = BTreeMap::new();
            m.insert("model".to_string(), JsonValue::String(spec.model.clone()));
            m.insert("effort".to_string(), opt_str_json(&spec.effort));
            m.insert("source".to_string(), JsonValue::String(spec.source.clone()));
            dm_map.insert(k.clone(), JsonValue::Object(m));
        }
        root.insert("discovered_models".to_string(), JsonValue::Object(dm_map));

        let mut pools_map = BTreeMap::new();
        for (k, p) in &self.pools {
            let mut m = BTreeMap::new();
            m.insert("bucket_id".to_string(), JsonValue::String(p.bucket_id.clone()));
            m.insert("end_time_utc".to_string(), opt_i64_json(p.end_time_utc));
            m.insert(
                "end_time_source".to_string(),
                JsonValue::String(p.end_time_source.as_str().to_string()),
            );
            m.insert(
                "remaining_fraction".to_string(),
                match p.remaining_fraction {
                    Some(v) => JsonValue::Number(v),
                    None => JsonValue::Null,
                },
            );
            m.insert("last_ping_utc".to_string(), opt_i64_json(p.last_ping_utc));
            m.insert("last_ping_model".to_string(), opt_str_json(&p.last_ping_model));
            m.insert(
                "last_ping_conversation_id".to_string(),
                opt_str_json(&p.last_ping_conversation_id),
            );
            m.insert(
                "consecutive_failures".to_string(),
                JsonValue::Number(p.consecutive_failures as f64),
            );
            m.insert("last_error".to_string(), opt_str_json(&p.last_error));
            m.insert("next_retry_utc".to_string(), opt_i64_json(p.next_retry_utc));
            pools_map.insert(k.clone(), JsonValue::Object(m));
        }
        root.insert("pools".to_string(), JsonValue::Object(pools_map));

        JsonValue::Object(root)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| format!("state path '{}' has no parent dir", path.display()))?;
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create state dir '{}': {}",
                parent.display(),
                e
            )
        })?;

        let pid = std::process::id();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state.json");
        let tmp_path = parent.join(format!("{}.tmp.{}", file_name, pid));

        let payload = to_json_pretty(&self.to_json_value());
        {
            let mut f = platform::create_file_0600(&tmp_path).map_err(|e| {
                format!(
                    "failed to create temp state file '{}': {}",
                    tmp_path.display(),
                    e
                )
            })?;
            if let Err(e) = f.write_all(payload.as_bytes()) {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "failed to write temp state file '{}': {}",
                    tmp_path.display(),
                    e
                ));
            }
            if let Err(e) = f.sync_all() {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "failed to fsync temp state file '{}': {}",
                    tmp_path.display(),
                    e
                ));
            }
        }

        if let Err(e) = platform::replace_file_atomic(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "failed to atomically replace state '{}': {}",
                path.display(),
                e
            ));
        }
        Ok(())
    }
}

fn opt_i64_json(v: Option<i64>) -> JsonValue {
    match v {
        Some(n) => JsonValue::Number(n as f64),
        None => JsonValue::Null,
    }
}

fn opt_str_json(v: &Option<String>) -> JsonValue {
    match v {
        Some(s) => JsonValue::String(s.clone()),
        None => JsonValue::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn atomic_save_and_reload_preserves_state() {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("firstping_state_test_{}", uniq));
        let path = dir.join("state.json");

        let mut st = AppState::default();
        st.last_usage_fetch_utc = Some(1_797_000_000);
        st.needs_usage_sync = true;
        st.discovered_models.insert(
            "gemini".to_string(),
            ModelSpec {
                model: "gemini-4-hydrogen-low".to_string(),
                effort: Some("low".to_string()),
                source: "discovered".to_string(),
            },
        );
        let mut pool = PoolState::new("gemini-weekly".to_string());
        pool.end_time_utc = Some(1_797_604_800);
        pool.end_time_source = EndTimeSource::Server;
        pool.remaining_fraction = Some(0.95);
        pool.last_ping_utc = Some(1_797_000_005);
        pool.last_ping_model = Some("gemini-4-hydrogen-low".to_string());
        pool.last_ping_conversation_id = Some("conv-123".to_string());
        st.pools.insert("gemini".to_string(), pool);

        st.save_atomic(&path).expect("save atomic");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let reloaded = AppState::load(&path).expect("reload");
        assert_eq!(st, reloaded);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_legacy_init_retry_fields_into_sync_fields() {
        let legacy = r#"{
            "schema_version": 1,
            "init_consecutive_failures": 2,
            "init_next_retry_utc": 1797000120,
            "pools": {}
        }"#;
        let parsed = AppState::from_json_str(legacy).expect("parse legacy state");
        assert_eq!(parsed.sync_consecutive_failures, 2);
        assert_eq!(parsed.sync_next_retry_utc, Some(1_797_000_120));
        assert_eq!(parsed.sync_last_error, None);
    }
}
