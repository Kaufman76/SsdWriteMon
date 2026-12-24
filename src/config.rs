//! Configuration: load/save `%APPDATA%\SsdWriteMon\config.toml`
//! (or the file given with `--config`).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Config file path given with `--config`, overriding the default location.
static PATH_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

pub const GIB: u64 = 1024 * 1024 * 1024;

/// Comment block written above the settings, since TOML serialization drops
/// doc comments. Changes are picked up automatically while the app runs.
const HEADER: &str = "\
# SsdWriteMon settings. Saved changes apply within a few seconds.
#
# [alert]
#   enabled          = true/false: master switch for notifications
#   amount_gib       = write volume (GiB) that triggers an alert ...
#   interval_minutes = ... when written within this many minutes
#   cooldown_minutes = minimum gap between alerts for the same app
#   sender           = \"app\": notifications come from \"SSD Write Monitor\"
#                      (needs the Start-menu shortcut the app creates);
#                      \"powershell\": sent as Windows PowerShell, use this if
#                      alerts do not show up with \"app\"
# [monitor]
#   sample_seconds   = how often the totals are updated
# whitelist          = executable names never alerted on,
#                      e.g. [\"backup.exe\", \"steam.exe\"] (case-insensitive)

";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub alert: AlertConfig,
    pub monitor: MonitorConfig,
    /// Process base names (lower-cased) that never trigger alerts,
    /// e.g. ["chrome.exe", "msedgewebview2.exe"].
    pub whitelist: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertConfig {
    /// Master switch for threshold alerts.
    pub enabled: bool,
    /// Write volume that triggers an alert, in GiB.
    pub amount_gib: f64,
    /// Time window over which volume is measured, in minutes.
    pub interval_minutes: u64,
    /// Minimum gap between repeated alerts for the same app, in minutes.
    pub cooldown_minutes: u64,
    /// Identity notifications are sent under.
    pub sender: Sender,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Sender {
    /// Our own AppUserModelID, declared by a Start-menu shortcut.
    #[default]
    App,
    /// Windows PowerShell's AppUserModelID, which is always registered.
    Powershell,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorConfig {
    /// How often the totals are updated, in seconds.
    pub sample_seconds: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            alert: AlertConfig::default(),
            monitor: MonitorConfig::default(),
            whitelist: Vec::new(),
        }
    }
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            amount_gib: 50.0,
            interval_minutes: 60,
            cooldown_minutes: 15,
            sender: Sender::App,
        }
    }
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self { sample_seconds: 2 }
    }
}

impl Config {
    /// Use `path` instead of `%APPDATA%\\SsdWriteMon\\config.toml`. Call once,
    /// before anything reads the config.
    pub fn set_path_override(path: PathBuf) {
        // Absolute, as an elevated copy starts in another folder.
        let _ = PATH_OVERRIDE.set(std::path::absolute(&path).unwrap_or(path));
    }

    /// The file given with `--config`, if any.
    pub fn path_override() -> Option<&'static PathBuf> {
        PATH_OVERRIDE.get()
    }

    /// Folder holding the config file and the alert log.
    pub fn dir() -> Result<PathBuf> {
        if let Some(p) = PATH_OVERRIDE.get() {
            return Ok(p
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".")));
        }
        let base: PathBuf = std::env::var_os("APPDATA")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .filter(|s| !s.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .context("APPDATA/USERPROFILE not set")?;
        Ok(base.join("SsdWriteMon"))
    }

    pub fn path() -> Result<PathBuf> {
        if let Some(p) = PATH_OVERRIDE.get() {
            return Ok(p.clone());
        }
        Ok(Self::dir()?.join("config.toml"))
    }

    /// Append-only log of every alert raised.
    pub fn log_path() -> Result<PathBuf> {
        Ok(Self::dir()?.join("alerts.log"))
    }

    /// Load config, writing a commented default file on first run.
    pub fn load() -> Result<Config> {
        let path = Self::path()?;
        if path.exists() {
            let text = fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            let cfg: Config = toml::from_str(&text)
                .with_context(|| format!("parsing {}", path.display()))?;
            Ok(cfg)
        } else {
            let cfg = Config::default();
            cfg.save().context("writing default config")?;
            Ok(cfg)
        }
    }

    pub fn save(&self) -> Result<()> {
        let dir = Self::dir()?;
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = Self::path()?;
        let text = format!("{HEADER}{}", toml::to_string_pretty(self).context("serializing config")?);
        fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// Threshold in bytes for the configured amount.
    pub fn threshold_bytes(&self) -> u64 {
        (self.alert.amount_gib.max(0.0) * GIB as f64) as u64
    }

    /// Measurement window in seconds.
    pub fn interval_secs(&self) -> u64 {
        self.alert.interval_minutes.max(1) * 60
    }

    /// Cooldown in seconds.
    pub fn cooldown_secs(&self) -> u64 {
        self.alert.cooldown_minutes.max(1) * 60
    }

    /// Sample period in seconds (clamped to a sane range).
    pub fn sample_secs(&self) -> u64 {
        self.monitor.sample_seconds.clamp(1, 3600)
    }

    pub fn is_whitelisted(&self, name: &str) -> bool {
        let n = name.to_lowercase();
        self.whitelist.iter().any(|w| w.to_lowercase() == n)
    }
}