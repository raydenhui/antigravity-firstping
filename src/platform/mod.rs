use std::collections::BTreeMap;
use std::path::Path;

use crate::json::JsonValue;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "linux"))]
mod fallback;

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(not(target_os = "linux"))]
pub use fallback::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInfo {
    pub supported: bool,
    pub systemd_available: bool,
    pub unit_path: Option<String>,
    pub installed: bool,
    pub active: String,
    pub enabled: String,
    pub linger: Option<String>,
}

impl ServiceInfo {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = BTreeMap::new();
        obj.insert("supported".to_string(), JsonValue::Bool(self.supported));
        obj.insert(
            "systemd_available".to_string(),
            JsonValue::Bool(self.systemd_available),
        );
        obj.insert(
            "unit_path".to_string(),
            match &self.unit_path {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        obj.insert("installed".to_string(), JsonValue::Bool(self.installed));
        obj.insert("active".to_string(), JsonValue::String(self.active.clone()));
        obj.insert(
            "enabled".to_string(),
            JsonValue::String(self.enabled.clone()),
        );
        obj.insert(
            "linger".to_string(),
            match &self.linger {
                Some(l) => JsonValue::String(l.clone()),
                None => JsonValue::Null,
            },
        );
        JsonValue::Object(obj)
    }
}

pub fn set_mode_0600(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(path, perms)
            .map_err(|e| format!("failed to chmod 0600 '{}': {}", path.display(), e))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}
