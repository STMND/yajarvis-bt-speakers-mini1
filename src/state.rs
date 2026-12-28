//! Persistent plugin state: paired speaker credentials (BSA link keys),
//! output mode, and auto-reconnect target.

use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

pub const STATE_FILE: &str = "state.json";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// Route all station audio exclusively to the connected BT speaker.
    #[default]
    SpeakerOnly,
    /// Play station audio simultaneously on both the BT speaker and built-in speaker.
    SpeakerAndStation,
}

impl OutputMode {
    pub const LABEL_BT_ONLY: &'static str = "Только Bluetooth-колонка";
    pub const LABEL_DUAL: &'static str = "Станция и Bluetooth-колонка";

    pub fn from_setting_label(label: &str) -> Option<Self> {
        match label.trim() {
            Self::LABEL_BT_ONLY => Some(Self::SpeakerOnly),
            Self::LABEL_DUAL => Some(Self::SpeakerAndStation),
            _ => None,
        }
    }

    pub fn from_tool_arg(arg: &str) -> Option<Self> {
        match arg.trim() {
            "speaker" | "bt_only" | "external" => Some(Self::SpeakerOnly),
            "speaker_and_station" | "dual" | "both" => Some(Self::SpeakerAndStation),
            _ => None,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::SpeakerOnly => Self::LABEL_BT_ONLY,
            Self::SpeakerAndStation => Self::LABEL_DUAL,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedDevice {
    pub mac: String,
    pub name: String,
    /// 3-byte Class of Device encoded as 6 uppercase hex digits (e.g. "240414").
    pub cod: String,
    /// 16-byte BR/EDR link key encoded as 32 uppercase hex digits (empty if unpaired).
    pub link_key: String,
    pub key_type: u8,
    pub last_connected_ms: u64,
}

impl SavedDevice {
    pub fn display_name(&self) -> &str {
        let trimmed = self.name.trim();
        if trimmed.is_empty() { &self.mac } else { trimmed }
    }

    pub fn has_link_key(&self) -> bool {
        self.link_key.len() == 32 && self.link_key.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginState {
    /// Target speaker MAC for auto-reconnect. Cleared on explicit user disconnect.
    pub target_mac: Option<String>,
    /// Current active output mode.
    pub mode: OutputMode,
    /// Last mode label applied from panel settings, so voice overrides persist
    /// until the user explicitly changes the dropdown in settings.
    pub last_setting_mode: String,
    /// Paired/known Bluetooth devices with their BSA link keys.
    pub devices: Vec<SavedDevice>,
}

impl PluginState {
    pub fn load_from(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let mut st: Self = serde_json::from_slice(&bytes).unwrap_or_default();
        st.target_mac = st.target_mac.and_then(|m| normalize_mac(&m));
        for dev in &mut st.devices {
            if let Some(norm) = normalize_mac(&dev.mac) {
                dev.mac = norm;
            }
        }
        st.devices.retain(|d| normalize_mac(&d.mac).is_some());
        st
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(&tmp, data)?;
        fs::rename(tmp, path)
    }

    pub fn upsert_device(&mut self, incoming: SavedDevice) {
        let Some(mac) = normalize_mac(&incoming.mac) else {
            return;
        };
        let has_key = incoming.has_link_key();
        if let Some(existing) = self.devices.iter_mut().find(|d| d.mac == mac) {
            if !incoming.name.trim().is_empty() {
                existing.name = incoming.name;
            }
            if incoming.cod.len() == 6 {
                existing.cod = incoming.cod;
            }
            if has_key {
                existing.link_key = incoming.link_key;
                existing.key_type = incoming.key_type;
            }
            if incoming.last_connected_ms > 0 {
                existing.last_connected_ms = incoming.last_connected_ms;
            }
        } else {
            let mut dev = incoming;
            dev.mac = mac;
            self.devices.push(dev);
        }
    }

    pub fn remove_device(&mut self, mac: &str) -> Option<SavedDevice> {
        let norm = normalize_mac(mac)?;
        if self.target_mac.as_deref() == Some(norm.as_str()) {
            self.target_mac = None;
        }
        let pos = self.devices.iter().position(|d| d.mac == norm)?;
        Some(self.devices.remove(pos))
    }

    pub fn find_device(&self, mac: &str) -> Option<&SavedDevice> {
        let norm = normalize_mac(mac)?;
        self.devices.iter().find(|d| d.mac == norm)
    }
}

/// Normalize a Bluetooth MAC address to uppercase colon-separated form (`AA:BB:CC:DD:EE:FF`).
pub fn normalize_mac(raw: &str) -> Option<String> {
    let hex: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if hex.len() != 12 {
        return None;
    }
    let b = hex.as_bytes();
    let mut out = String::with_capacity(17);
    for i in 0..6 {
        if i > 0 {
            out.push(':');
        }
        out.push(b[i * 2] as char);
        out.push(b[i * 2 + 1] as char);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_mac_formats() {
        assert_eq!(normalize_mac("aa:bb:cc:dd:ee:ff"), Some("AA:BB:CC:DD:EE:FF".into()));
        assert_eq!(normalize_mac("11-22-33-44-55-66"), Some("11:22:33:44:55:66".into()));
        assert_eq!(normalize_mac("aabbccddeeff"), Some("AA:BB:CC:DD:EE:FF".into()));
        assert_eq!(normalize_mac("invalid"), None);
        assert_eq!(normalize_mac("AA:BB:CC"), None);
    }

    #[test]
    fn upserts_and_preserves_link_key() {
        let mut st = PluginState::default();
        st.upsert_device(SavedDevice {
            mac: "aa:bb:cc:dd:ee:ff".into(),
            name: "JBL Flip 5".into(),
            cod: "240414".into(),
            link_key: "0123456789ABCDEF0123456789ABCDEF".into(),
            key_type: 4,
            last_connected_ms: 100,
        });
        st.upsert_device(SavedDevice {
            mac: "AA:BB:CC:DD:EE:FF".into(),
            name: String::new(),
            cod: String::new(),
            link_key: String::new(),
            key_type: 0,
            last_connected_ms: 200,
        });
        assert_eq!(st.devices.len(), 1);
        let dev = &st.devices[0];
        assert_eq!(dev.name, "JBL Flip 5");
        assert!(dev.has_link_key());
        assert_eq!(dev.last_connected_ms, 200);
    }
}
