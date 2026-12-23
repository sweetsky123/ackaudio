//! 发送端配置读写。保存到 `%APPDATA%\AckAudio\config.json`。

use std::fs;
use std::path::{Path, PathBuf};

use ackaudio_proto::AUDIO_PORT;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub target_ip: String,
    #[serde(default = "default_port")]
    pub target_port: u16,
    #[serde(default = "default_preset")]
    pub preset: String,
    #[serde(default)]
    pub crossfeed: bool,
    #[serde(default = "default_true")]
    pub limiter: bool,
}

fn default_port() -> u16 {
    AUDIO_PORT
}

fn default_preset() -> String {
    "flat".to_owned()
}

fn default_true() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            target_ip: String::new(),
            target_port: default_port(),
            preset: default_preset(),
            crossfeed: false,
            limiter: true,
        }
    }
}

pub fn config_path() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(dir) => PathBuf::from(dir).join("AckAudio").join("config.json"),
        None => PathBuf::from("config").join("config.json"),
    }
}

pub fn load() -> AppConfig {
    let path = config_path();
    fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save(config: &AppConfig) -> Result<(), String> {
    save_to(&config_path(), config)
}

fn save_to(path: &Path, config: &AppConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let json = serde_json::to_string_pretty(config).map_err(|e| format!("序列化配置失败: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| format!("写入配置失败: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("替换配置失败: {e}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_use_defaults() {
        let config: AppConfig = serde_json::from_str(r#"{"target_ip":"192.168.1.8"}"#).unwrap();
        assert_eq!(config.target_ip, "192.168.1.8");
        assert_eq!(config.target_port, AUDIO_PORT);
        assert_eq!(config.preset, "flat");
        assert!(config.limiter);
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = std::env::temp_dir().join(format!("ackaudio-config-test-{}", std::process::id()));
        let path = dir.join("config.json");
        let config = AppConfig {
            target_ip: "10.0.0.2".to_owned(),
            target_port: 47_800,
            preset: "vocal".to_owned(),
            crossfeed: true,
            limiter: false,
        };
        save_to(&path, &config).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let loaded: AppConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(loaded.target_ip, config.target_ip);
        assert_eq!(loaded.preset, config.preset);
        assert!(loaded.crossfeed);
        assert!(!loaded.limiter);
        let _ = fs::remove_dir_all(dir);
    }
}
