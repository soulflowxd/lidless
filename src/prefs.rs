//! settings.json, same shape as the C# Preferences class (System.Text.Json default
//! PascalCase property names).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Preferences {
    pub auto_off_minutes: u32,
    pub battery_cutoff: u32,
    pub battery_guard: bool,
    pub thermal_guard: bool,
    pub thermal_cutoff_c: i32,
    pub auto_agent_mode: bool,
    pub agent_stop_delay_minutes: u32,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            auto_off_minutes: 0,
            battery_cutoff: 20,
            battery_guard: true,
            thermal_guard: true,
            thermal_cutoff_c: 90,
            auto_agent_mode: false,
            agent_stop_delay_minutes: 5,
        }
    }
}

pub fn path() -> PathBuf {
    crate::win::data_dir().join("settings.json")
}

impl Preferences {
    /// Defaults when the file is missing or unreadable, like the C# app.
    pub fn load() -> Self {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        crate::recovery::write_durable(&path(), &text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_csharp_settings() {
        let text = r#"{"AutoOffMinutes":30,"BatteryCutoff":20,"BatteryGuard":false,"ThermalGuard":true,"ThermalCutoffC":90,"AutoAgentMode":true,"AgentStopDelayMinutes":10,"GuardPasswordSalt":"c2FsdA==","GuardPasswordHash":null}"#;
        let p: Preferences = serde_json::from_str(text).unwrap();
        assert_eq!(p.auto_off_minutes, 30);
        assert!(!p.battery_guard);
        assert!(p.auto_agent_mode);
        assert_eq!(p.agent_stop_delay_minutes, 10);
    }

    #[test]
    fn missing_fields_use_csharp_defaults() {
        let p: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(p, Preferences::default());
    }

    #[test]
    fn writes_pascal_case() {
        let text = serde_json::to_string(&Preferences::default()).unwrap();
        assert!(text.contains("\"AgentStopDelayMinutes\":5"));
        assert!(text.contains("\"ThermalCutoffC\":90"));
    }
}
