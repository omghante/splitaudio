use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Persistent user preferences stored in `~/.config/splitaudio/config.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Config {
    /// The user's selected output device, preserved across reboots.
    #[serde(default)]
    pub selected_device: Option<SavedDevice>,
}

/// Saved output device identifier.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedDevice {
    /// PipeWire `node.name` (stable across reboots for most ALSA/BlueZ devices).
    pub node_name: String,
    /// Human-readable description (e.g. "JBL TUNE520BT").
    pub description: String,
}

/// Audio channel target for routing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Left,
    Right,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Left => "left",
            Channel::Right => "right",
        }
    }
}

impl std::fmt::Display for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Returns the user's configuration directory (`$XDG_CONFIG_HOME/splitaudio` or `~/.config/splitaudio`).
pub fn config_dir() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return Ok(PathBuf::from(xdg).join("splitaudio"));
        }
    }
    let home = std::env::var("HOME").map_err(|_| "HOME environment variable is not set".to_string())?;
    Ok(PathBuf::from(home).join(".config").join("splitaudio"))
}

/// Returns the path to `config.toml`.
pub fn config_file_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("config.toml"))
}

/// Returns the runtime directory for sockets, PID files, and logs.
pub fn runtime_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("splitaudio");
        }
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    PathBuf::from("/tmp").join(format!("splitaudio-{user}"))
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("splitaudio.sock")
}

pub fn pid_path() -> PathBuf {
    runtime_dir().join("splitaudio.pid")
}

pub fn log_path() -> PathBuf {
    runtime_dir().join("splitaudio.log")
}

impl Config {
    pub fn load() -> Result<Self, String> {
        let path = config_file_path()?;
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = fs::read_to_string(path)
            .map_err(|e| format!("Failed to read config file {}: {e}", path.display()))?;
        toml::from_str(&content)
            .map_err(|e| format!("Failed to parse config file {}: {e}", path.display()))
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_file_path()?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!("Failed to create config directory {}: {e}", parent.display())
            })?;
        }
        let content = toml::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize config: {e}"))?;
        fs::write(path, content)
            .map_err(|e| format!("Failed to write config file {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_config() {
        let dir = std::env::temp_dir().join(format!("splitaudio-test-{}", std::process::id()));
        let path = dir.join("config.toml");

        let cfg = Config {
            selected_device: Some(SavedDevice {
                node_name: "bluez_output.11_22_33_44_55_66.1".to_string(),
                description: "JBL TUNE520BT".to_string(),
            }),
        };

        cfg.save_to(&path).expect("save config");
        let loaded = Config::load_from(&path).expect("load config");
        assert_eq!(cfg, loaded);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_config_returns_default() {
        let path = std::env::temp_dir().join("splitaudio-nonexistent-config.toml");
        let loaded = Config::load_from(&path).expect("load missing config");
        assert_eq!(loaded, Config::default());
    }
}

