//! Per-instance bridge settings: `~/.iphone-use/hid/<instance>.json`.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Bridge {
    /// An Android phone running apps/android-hid, reached by `adb forward`
    /// from `local_port` on this Mac to the app's port 7777.
    Android {
        serial: Option<String>,
        local_port: u16,
    },
    /// Any bridge listening on TCP (the ESP32 firmware on Wi-Fi). A bridge on
    /// the network answers only after `auth <token>`.
    Tcp {
        addr: String,
        #[serde(default)]
        token: Option<String>,
    },
    /// The ESP32 on a serial port of this Mac (its USB-to-serial port).
    Serial { path: String },
}

/// The pointer calibration: mouse units to cross the full screen width and
/// height, plus where recent taps really landed for where they aimed (per
/// axis, as fractions), which corrects later moves.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Calibration {
    pub w: i64,
    pub h: i64,
    #[serde(default)]
    pub seen_x: Vec<[f64; 2]>,
    #[serde(default)]
    pub seen_y: Vec<[f64; 2]>,
    /// Pointer error at the last check, fraction of the screen.
    #[serde(default)]
    pub quality: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HidConfig {
    pub bridge: Bridge,
    /// The iPhone's Bluetooth address, for pairing and reconnecting.
    #[serde(default)]
    pub iphone_bluetooth: Option<String>,
    #[serde(default)]
    pub calibration: Option<Calibration>,
}

pub fn path(instance: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        !instance.is_empty()
            && instance
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "invalid instance name {instance:?}"
    );
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join(".iphone-use/hid")
        .join(format!("{instance}.json")))
}

pub fn load(instance: &str) -> Result<Option<HidConfig>> {
    let path = path(instance)?;
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

pub fn save(instance: &str, config: &HidConfig) -> Result<()> {
    let path = path(instance)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    // Owner-only: a network bridge's token is in here.
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(config)?)?;
    }
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_names_the_bridge_kind() {
        let c = HidConfig {
            bridge: Bridge::Android {
                serial: Some("RF8X".into()),
                local_port: 7777,
            },
            iphone_bluetooth: Some("64:6d:2f:cc:be:e4".into()),
            calibration: Some(Calibration {
                w: 1200,
                h: 2400,
                seen_x: vec![[0.1, 0.11]],
                seen_y: vec![],
                quality: None,
            }),
        };
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains(r#""kind":"android""#), "{json}");
        assert_eq!(serde_json::from_str::<HidConfig>(&json).unwrap(), c);
        assert!(path("../x").is_err());
    }
}
