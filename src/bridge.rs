//! Broadcom BSA supervisor and 32-bit helper bridge client for Station Mini 1.
//!
//! Spawns (or reuses) stock `/system/workdir/bin/bsa_server` over `/dev/ttyS1`
//! and communicates with our embedded 32-bit ARMhf `mini1-bsa-bridge` helper
//! over newline-delimited JSON on stdin/stdout — no BlueZ, no D-Bus.

use crate::state::{SavedDevice, normalize_mac};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{Mutex as AsyncMutex, broadcast},
    time::{Instant, sleep, timeout},
};

pub const PCM_SOCK: &str = "/tmp/bt-speakers-mini1-pcm.sock";
const BSA_SOCKET: &str = "/tmp/bt-daemon-socket";
const BSA_UIPC_DIR: &str = "/tmp/";
const BSA_RUN_SCRIPT: &str = "/system/vendor/quasar/bsa_server_run.sh";
const BRIDGE_FILENAME: &str = "mini1-bsa-bridge";
const DUCK_MARKER: &str = "/tmp/jarvisd-duck-master";

#[cfg(bundled_bsa_bridge)]
const EMBEDDED_BRIDGE: &[u8] = include_bytes!(env!("MINI1_BSA_BRIDGE_PATH"));

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub mac: String,
    pub name: String,
    pub cod: String,
    pub rssi: i32,
    pub services: u32,
}

impl DiscoveredDevice {
    pub fn display_name(&self) -> &str {
        let t = self.name.trim();
        if t.is_empty() { &self.mac } else { t }
    }

    /// True if Bluetooth Class of Device or SDP services indicate an audio rendering/sink device.
    pub fn is_likely_audio(&self) -> bool {
        if self.services & 0x0001_0000 != 0 {
            return true; // A2DP service mask
        }
        if let Ok(cod) = u32::from_str_radix(&self.cod, 16) {
            let service_bits = (cod >> 13) & 0x7FF;
            let major_device = (cod >> 8) & 0x1F;
            // Major 0x04 = Audio/Video; service bit 0x20 = Audio, 0x04 = Rendering.
            if major_device == 0x04 || (service_bits & (0x04 | 0x20)) != 0 {
                return true;
            }
        }
        false
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub enum BsaEvent {
    Ready {
        local_mac: String,
        uipc_ok: bool,
    },
    OpenErr {
        stage: String,
        status: i32,
    },
    Disc(DiscoveredDevice),
    DiscDone,
    Auth {
        mac: String,
        name: String,
        ok: bool,
        fail_reason: u8,
        link_key: Option<(String, u8)>,
    },
    AvOpen {
        ok: bool,
        status: i32,
        mac: String,
    },
    AvClose {
        status: i32,
    },
    AvStart {
        ok: bool,
        status: i32,
        rate: u32,
    },
    AvStop {
        status: i32,
    },
    RcOpen {
        ok: bool,
        features: u16,
    },
    RcClose,
    VolRsp {
        code: u8,
        accepted: bool,
    },
    DelayReport {
        delay_ms: u32,
    },
    LinkDown {
        mac: String,
    },
    MgtDisconnect {
        reason: u8,
    },
    UipcErr,
    Exited,
}

#[derive(Clone, Debug, Default)]
pub struct LiveConnection {
    pub bsa_ready: bool,
    pub local_mac: String,
    pub connected_mac: Option<String>,
    pub connected_name: Option<String>,
    pub streaming: bool,
    pub stream_rate: u32,
    pub rc_open: bool,
    pub avrcp_volume_accepted: Option<bool>,
    pub delay_ms: Option<u32>,
}

/// Extract or locate the 32-bit ARMhf `mini1-bsa-bridge` helper binary.
pub fn ensure_bridge_binary(data_dir: &Path) -> Result<PathBuf, String> {
    if let Ok(override_path) = std::env::var("MINI1_BSA_BRIDGE_BIN") {
        let p = PathBuf::from(override_path);
        if p.is_file() {
            return Ok(p);
        }
    }
    let dest = data_dir.join(BRIDGE_FILENAME);
    #[cfg(bundled_bsa_bridge)]
    {
        let needs_write = fs::read(&dest)
            .map(|existing| existing != EMBEDDED_BRIDGE)
            .unwrap_or(true);
        if needs_write {
            let tmp = data_dir.join(format!("{BRIDGE_FILENAME}.tmp"));
            fs::write(&tmp, EMBEDDED_BRIDGE)
                .map_err(|e| format!("не удалось записать {BRIDGE_FILENAME}: {e}"))?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("chmod {BRIDGE_FILENAME}: {e}"))?;
            fs::rename(&tmp, &dest)
                .map_err(|e| format!("rename {BRIDGE_FILENAME}: {e}"))?;
        } else {
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
        }
        return Ok(dest);
    }
    #[cfg(not(bundled_bsa_bridge))]
    {
        if dest.is_file() {
            return Ok(dest);
        }
        Err(format!("хелпер {} не найден", dest.display()))
    }
}

fn bsa_server_running() -> bool {
    if !Path::new(BSA_SOCKET).exists() {
        return false;
    }
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(entry.path().join("comm")) {
            if comm.trim() == "bsa_server" {
                return true;
            }
        }
    }
    false
}

/// Ensure Broadcom `bsa_server` is running on `/tmp/bt-daemon-socket`.
/// Returns `Ok(true)` if WE started it, `Ok(false)` if it was already running (e.g. by Quasar).
pub async fn ensure_bsa_server() -> Result<bool, String> {
    if bsa_server_running() {
        return Ok(false);
    }

    eprintln!("bt-speakers-mini1: запускаю штатный bsa_server...");
    if Path::new(BSA_RUN_SCRIPT).is_file() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([BSA_RUN_SCRIPT, "1"])
            .env("PATH", "/system/workdir/bin:/usr/sbin:/usr/bin:/sbin:/bin")
            .env("LD_LIBRARY_PATH", "/system/workdir/lib:/system/vendor/quasar/libs:/usr/lib")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = timeout(Duration::from_secs(5), cmd.status()).await;
    } else {
        // Fallback direct launch matching stock bsa_server_run.sh
        let _ = fs::write("/sys/class/rfkill/rfkill0/state", "0\n");
        sleep(Duration::from_millis(200)).await;
        let _ = fs::write("/sys/class/rfkill/rfkill0/state", "1\n");
        sleep(Duration::from_millis(300)).await;
        let mut cmd = Command::new("/usr/bin/setsid");
        cmd.args([
            "/system/workdir/bin/bsa_server",
            "-d",
            "/dev/ttyS1",
            "-p",
            "/etc/bluetooth/BCM43430.hcd",
            "-r13",
            "-u",
            BSA_UIPC_DIR,
        ])
        .env("LD_LIBRARY_PATH", "/system/workdir/lib:/usr/lib")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        cmd.spawn()
            .map_err(|e| format!("не удалось запустить bsa_server: {e}"))?;
    }

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if bsa_server_running() {
            // Give bsa_server a brief moment after socket bind to finish HCI firmware init.
            sleep(Duration::from_millis(500)).await;
            return Ok(true);
        }
        sleep(Duration::from_millis(200)).await;
    }
    Err("bsa_server не создал /tmp/bt-daemon-socket за 8 секунд".into())
}

/// Stop `bsa_server` only if this plugin was the one that started it.
pub async fn stop_bsa_server_if_owned(owned: bool) {
    if !owned {
        return;
    }
    if Path::new(BSA_RUN_SCRIPT).is_file() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([BSA_RUN_SCRIPT, "0"])
            .env("PATH", "/system/workdir/bin:/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = timeout(Duration::from_secs(3), cmd.status()).await;
    }
}

pub struct BsaBridge {
    bridge_exe: PathBuf,
    stdin: AsyncMutex<Option<ChildStdin>>,
    child: AsyncMutex<Option<Child>>,
    events_tx: broadcast::Sender<BsaEvent>,
    pub live: Arc<Mutex<LiveConnection>>,
    pub started_bsa_server: AtomicBool,
}

impl BsaBridge {
    pub fn new(bridge_exe: PathBuf) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(128);
        Arc::new(Self {
            bridge_exe,
            stdin: AsyncMutex::new(None),
            child: AsyncMutex::new(None),
            events_tx,
            live: Arc::new(Mutex::new(LiveConnection::default())),
            started_bsa_server: AtomicBool::new(false),
        })
    }

    pub fn bridge_exe(&self) -> &Path {
        &self.bridge_exe
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BsaEvent> {
        self.events_tx.subscribe()
    }

    pub fn snapshot(&self) -> LiveConnection {
        self.live.lock().unwrap().clone()
    }

    /// Ensure `bsa_server` is up and our 32-bit BSA bridge process is open & registered.
    pub async fn ensure_open(self: &Arc<Self>, saved: &[SavedDevice]) -> Result<(), String> {
        if self.live.lock().unwrap().bsa_ready && self.stdin.lock().await.is_some() {
            return Ok(());
        }

        let we_started = ensure_bsa_server().await?;
        if we_started {
            self.started_bsa_server.store(true, Ordering::Relaxed);
        }

        // Tear down any stale child process first.
        self.shutdown_child().await;

        let mut cmd = Command::new(&self.bridge_exe);
        cmd.args(["bsa", PCM_SOCK])
            .env(
                "LD_LIBRARY_PATH",
                "/system/workdir/lib:/system/vendor/quasar/libs:/usr/lib",
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("не удалось запустить mini1-bsa-bridge: {e}"))?;
        let stdin = child.stdin.take().ok_or("нет stdin у mini1-bsa-bridge")?;
        let stdout = child.stdout.take().ok_or("нет stdout у mini1-bsa-bridge")?;

        *self.stdin.lock().await = Some(stdin);
        *self.child.lock().await = Some(child);

        let mut rx = self.subscribe();

        // Spawn reader task for bridge JSON events.
        let events_tx = self.events_tx.clone();
        let live = self.live.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(ev) = parse_bridge_event(&line) {
                    apply_event_to_live(&live, &ev);
                    let _ = events_tx.send(ev);
                }
            }
            {
                let mut st = live.lock().unwrap();
                st.bsa_ready = false;
                st.connected_mac = None;
                st.connected_name = None;
                st.streaming = false;
                st.rc_open = false;
                st.avrcp_volume_accepted = None;
            }
            let _ = events_tx.send(BsaEvent::Exited);
        });

        // Open BSA management connection, register AV source & UIPC channel.
        self.send_json(&json!({"cmd": "open", "uipc_path": BSA_UIPC_DIR}))
            .await?;

        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.shutdown_child().await;
                return Err("таймаут подключения к bsa_server".into());
            }
            match timeout(left, rx.recv()).await {
                Ok(Ok(BsaEvent::Ready { uipc_ok, .. })) => {
                    if !uipc_ok {
                        eprintln!("bt-speakers-mini1: предупреждение — UIPC_Open вернул ошибку");
                    }
                    break;
                }
                Ok(Ok(BsaEvent::OpenErr { stage, status })) => {
                    self.shutdown_child().await;
                    return Err(format!("ошибка BSA ({stage}): код {status}"));
                }
                Ok(Ok(BsaEvent::Exited)) => {
                    return Err("mini1-bsa-bridge завершился при открытии BSA".into());
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) | Err(_) => {
                    self.shutdown_child().await;
                    return Err("таймаут ожидания готовности BSA".into());
                }
            }
        }

        // Restore saved device link keys into bsa_server so reconnect needs no re-pairing.
        for dev in saved {
            if dev.has_link_key() {
                let _ = self.add_saved_device(dev).await;
            }
        }
        Ok(())
    }

    async fn send_json(&self, v: &Value) -> Result<(), String> {
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err("BSA-мост не запущен".into());
        };
        let mut line = v.to_string();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("запись в BSA-мост: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("flush BSA-моста: {e}"))
    }

    pub async fn add_saved_device(&self, dev: &SavedDevice) -> Result<(), String> {
        self.send_json(&json!({
            "cmd": "add_dev",
            "mac": dev.mac,
            "name": dev.name,
            "cod": dev.cod,
            "link_key": dev.link_key,
            "key_type": dev.key_type,
        }))
        .await
    }

    pub async fn remove_device(&self, mac: &str) -> Result<(), String> {
        self.send_json(&json!({"cmd": "remove_dev", "mac": mac})).await
    }

    /// Discover nearby Bluetooth devices via BSA inquiry (`duration_units` * 1.28s).
    pub async fn scan(&self, duration_units: u8) -> Result<Vec<DiscoveredDevice>, String> {
        let mut rx = self.subscribe();
        self.send_json(&json!({"cmd": "scan", "duration": duration_units}))
            .await?;

        let mut found: HashMap<String, DiscoveredDevice> = HashMap::new();
        let wait = Duration::from_secs(u64::from(duration_units) * 2 + 4);
        let deadline = Instant::now() + wait;

        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let _ = self.send_json(&json!({"cmd": "scan_abort"})).await;
                break;
            }
            match timeout(left, rx.recv()).await {
                Ok(Ok(BsaEvent::Disc(d))) => {
                    found
                        .entry(d.mac.clone())
                        .and_modify(|e| {
                            if !d.name.trim().is_empty() {
                                e.name = d.name.clone();
                            }
                            if d.cod != "000000" && !d.cod.is_empty() {
                                e.cod = d.cod.clone();
                            }
                            if d.rssi != 0 {
                                e.rssi = d.rssi;
                            }
                            e.services |= d.services;
                        })
                        .or_insert(d);
                }
                Ok(Ok(BsaEvent::DiscDone)) => break,
                Ok(Ok(BsaEvent::MgtDisconnect { .. } | BsaEvent::Exited)) => {
                    return Err("связь с bsa_server прервалась во время поиска".into());
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }

        let mut list: Vec<DiscoveredDevice> = found.into_values().collect();
        // Prefer audio devices first, then named devices, then strongest signal.
        list.sort_by(|a, b| {
            b.is_likely_audio()
                .cmp(&a.is_likely_audio())
                .then_with(|| (!b.name.trim().is_empty()).cmp(&(!a.name.trim().is_empty())))
                .then_with(|| b.rssi.cmp(&a.rssi))
        });
        Ok(list)
    }

    /// Pair (if needed), open A2DP Source stream, and start PCM feeding (48kHz or 44.1kHz fallback).
    pub async fn connect_and_start(
        &self,
        mac: &str,
        name_hint: Option<&str>,
        saved: Option<&SavedDevice>,
    ) -> Result<(u32, Option<SavedDevice>), String> {
        let mac = normalize_mac(mac).ok_or("некорректный MAC-адрес")?;
        if let Some(dev) = saved {
            if dev.has_link_key() {
                let _ = self.add_saved_device(dev).await;
            }
        }

        let mut newly_paired: Option<SavedDevice> = None;

        // If we have no stored link key yet, bond first (SSP Just Works / PIN 0000).
        if !saved.is_some_and(SavedDevice::has_link_key) {
            if let Ok(Some(bonded)) = self.bond(&mac).await {
                newly_paired = Some(bonded);
            }
        }

        // Attempt BSA_AvOpen; if it fails with auth error, try bonding once and retry.
        if let Err(first_err) = self.open_av(&mac).await {
            if newly_paired.is_none() {
                eprintln!("bt-speakers-mini1: AV open failed ({first_err}), пробую сопряжение...");
                match self.bond(&mac).await {
                    Ok(bonded) => {
                        newly_paired = bonded;
                        self.open_av(&mac).await?;
                    }
                    Err(_) => return Err(first_err),
                }
            } else {
                return Err(first_err);
            }
        }

        // Update display name in live state.
        {
            let mut st = self.live.lock().unwrap();
            st.connected_mac = Some(mac.clone());
            let best_name = newly_paired
                .as_ref()
                .map(|d| d.name.clone())
                .filter(|n| !n.is_empty())
                .or_else(|| name_hint.map(str::to_owned).filter(|n| !n.is_empty()))
                .or_else(|| saved.map(|d| d.name.clone()).filter(|n| !n.is_empty()));
            st.connected_name = best_name;
        }

        // Start A2DP audio streaming at 48 kHz; fall back to 44.1 kHz for older sinks.
        let rate = match self.start_stream(48_000).await {
            Ok(r) => r,
            Err(e48) => {
                eprintln!("bt-speakers-mini1: 48 kHz не принят ({e48}), пробую 44.1 kHz");
                match self.start_stream(44_100).await {
                    Ok(r) => r,
                    Err(e44) => {
                        let _ = self.disconnect().await;
                        return Err(format!("не удалось запустить поток A2DP: {e44}"));
                    }
                }
            }
        };

        Ok((rate, newly_paired))
    }

    async fn bond(&self, mac: &str) -> Result<Option<SavedDevice>, String> {
        let mut rx = self.subscribe();
        self.send_json(&json!({"cmd": "bond", "mac": mac})).await?;
        let deadline = Instant::now() + Duration::from_secs(14);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("таймаут сопряжения Bluetooth".into());
            }
            match timeout(left, rx.recv()).await {
                Ok(Ok(BsaEvent::Auth {
                    mac: ev_mac,
                    name,
                    ok,
                    fail_reason,
                    link_key,
                })) if ev_mac == mac => {
                    if !ok {
                        return Err(format!("сопряжение отклонено (код {fail_reason})"));
                    }
                    let (key_hex, key_type) = link_key.unwrap_or_default();
                    return Ok(Some(SavedDevice {
                        mac: ev_mac,
                        name,
                        cod: String::new(),
                        link_key: key_hex,
                        key_type,
                        last_connected_ms: 0,
                    }));
                }
                Ok(Ok(BsaEvent::MgtDisconnect { .. } | BsaEvent::Exited)) => {
                    return Err("bsa_server отключился при сопряжении".into());
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) | Err(_) => return Err("таймаут сопряжения".into()),
            }
        }
    }

    async fn open_av(&self, mac: &str) -> Result<(), String> {
        let mut rx = self.subscribe();
        self.send_json(&json!({
            "cmd": "connect",
            "mac": mac,
            "use_rc": true,
            "sec_mask": 0,
        }))
        .await?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("колонка не ответила на подключение A2DP".into());
            }
            match timeout(left, rx.recv()).await {
                Ok(Ok(BsaEvent::AvOpen { ok, status, .. })) => {
                    return if ok {
                        Ok(())
                    } else {
                        Err(format!("ошибка A2DP подключения (код {status})"))
                    };
                }
                Ok(Ok(BsaEvent::MgtDisconnect { .. } | BsaEvent::Exited)) => {
                    return Err("bsa_server отключился".into());
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) | Err(_) => return Err("таймаут подключения A2DP".into()),
            }
        }
    }

    async fn start_stream(&self, rate: u32) -> Result<u32, String> {
        let mut rx = self.subscribe();
        self.send_json(&json!({
            "cmd": "start",
            "rate": rate,
            "channels": 2,
            "bits": 16,
        }))
        .await?;
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("таймаут старта A2DP-потока".into());
            }
            match timeout(left, rx.recv()).await {
                Ok(Ok(BsaEvent::AvStart {
                    ok,
                    status,
                    rate: negotiated,
                })) => {
                    return if ok {
                        Ok(if negotiated > 0 { negotiated } else { rate })
                    } else {
                        Err(format!("BSA_AV_START_EVT status={status}"))
                    };
                }
                Ok(Ok(BsaEvent::AvClose { .. })) => {
                    return Err("колонка разорвала соединение при старте потока".into());
                }
                Ok(Ok(BsaEvent::MgtDisconnect { .. } | BsaEvent::Exited)) => {
                    return Err("bsa_server отключился".into());
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) | Err(_) => return Err("таймаут старта A2DP".into()),
            }
        }
    }

    pub async fn disconnect(&self) -> Result<(), String> {
        let mut rx = self.subscribe();
        let st = self.snapshot();
        if st.streaming {
            let _ = self.send_json(&json!({"cmd": "stop", "pause": false})).await;
            sleep(Duration::from_millis(120)).await;
        }
        if st.connected_mac.is_some() {
            let _ = self.send_json(&json!({"cmd": "disconnect"})).await;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                match timeout(left, rx.recv()).await {
                    Ok(Ok(BsaEvent::AvClose { .. } | BsaEvent::MgtDisconnect { .. } | BsaEvent::Exited)) => break,
                    Ok(Ok(_)) => {}
                    _ => break,
                }
            }
        }
        let mut live = self.live.lock().unwrap();
        live.connected_mac = None;
        live.connected_name = None;
        live.streaming = false;
        live.rc_open = false;
        live.avrcp_volume_accepted = None;
        Ok(())
    }

    pub async fn set_avrcp_volume_pct(&self, pct: u8) -> Result<(), String> {
        let level = ((u32::from(pct.min(100)) * 127 + 50) / 100) as u8;
        self.send_json(&json!({"cmd": "volume", "level": level}))
            .await
    }

    pub async fn shutdown_child(&self) {
        if self.stdin.lock().await.is_some() {
            let _ = self.send_json(&json!({"cmd": "close"})).await;
        }
        *self.stdin.lock().await = None;
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = timeout(Duration::from_secs(2), child.wait()).await;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        let mut live = self.live.lock().unwrap();
        live.bsa_ready = false;
        live.connected_mac = None;
        live.connected_name = None;
        live.streaming = false;
        live.rc_open = false;
        live.avrcp_volume_accepted = None;
    }

    /// Read current Station Mini 1 ALSA Master volume (0..=100%), ignoring temporary ducking.
    pub async fn read_station_volume_pct(&self) -> Option<u8> {
        let mut cmd = Command::new(&self.bridge_exe);
        cmd.arg("master")
            .env(
                "LD_LIBRARY_PATH",
                "/system/vendor/quasar/libs:/system/workdir/lib:/usr/lib",
            )
            .kill_on_drop(true);
        let out = timeout(Duration::from_secs(2), cmd.output()).await.ok()?.ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let step: u32 = text
            .lines()
            .rev()
            .find_map(|l| l.trim().parse::<u32>().ok())
            .filter(|&s| s <= 32)?;
        let pct = ((step * 100 + 16) / 32).min(100) as u8;
        Some(unduck_volume(pct, &fs::read_to_string(DUCK_MARKER).unwrap_or_default()))
    }
}

fn unduck_volume(now_pct: u8, marker: &str) -> u8 {
    let mut nums = marker
        .split_whitespace()
        .filter_map(|tok| tok.parse::<u8>().ok());
    match (nums.next(), nums.next()) {
        (Some(before), Some(ducked)) if now_pct.abs_diff(ducked) <= 2 => before.min(100),
        _ => now_pct,
    }
}

fn apply_event_to_live(live: &Arc<Mutex<LiveConnection>>, ev: &BsaEvent) {
    let mut st = live.lock().unwrap();
    match ev {
        BsaEvent::Ready { local_mac, .. } => {
            st.bsa_ready = true;
            st.local_mac = local_mac.clone();
        }
        BsaEvent::AvOpen { ok: true, mac, .. } => {
            st.connected_mac = Some(mac.clone());
            st.avrcp_volume_accepted = None;
        }
        BsaEvent::AvStart { ok: true, rate, .. } => {
            st.streaming = true;
            st.stream_rate = if *rate > 0 { *rate } else { 48_000 };
        }
        BsaEvent::AvStop { .. } => {
            st.streaming = false;
        }
        BsaEvent::AvClose { .. } => {
            st.connected_mac = None;
            st.connected_name = None;
            st.streaming = false;
            st.rc_open = false;
            st.avrcp_volume_accepted = None;
            st.delay_ms = None;
        }
        BsaEvent::LinkDown { mac } => {
            if st.connected_mac.as_deref() == Some(mac.as_str()) {
                st.connected_mac = None;
                st.connected_name = None;
                st.streaming = false;
                st.rc_open = false;
                st.avrcp_volume_accepted = None;
                st.delay_ms = None;
            }
        }
        BsaEvent::RcOpen { ok: true, .. } => {
            st.rc_open = true;
        }
        BsaEvent::RcClose => {
            st.rc_open = false;
            st.avrcp_volume_accepted = None;
        }
        BsaEvent::VolRsp { accepted, .. } => {
            st.avrcp_volume_accepted = Some(*accepted);
        }
        BsaEvent::DelayReport { delay_ms } => {
            st.delay_ms = Some(*delay_ms);
        }
        BsaEvent::MgtDisconnect { .. } | BsaEvent::Exited => {
            st.bsa_ready = false;
            st.connected_mac = None;
            st.connected_name = None;
            st.streaming = false;
            st.rc_open = false;
            st.avrcp_volume_accepted = None;
            st.delay_ms = None;
        }
        _ => {}
    }
}

pub fn parse_bridge_event(line: &str) -> Option<BsaEvent> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    let ev = v["ev"].as_str()?;
    match ev {
        "ready" => Some(BsaEvent::Ready {
            local_mac: v["local_mac"].as_str().unwrap_or("").to_owned(),
            uipc_ok: v["uipc_ok"].as_bool().unwrap_or(false),
        }),
        "open_err" => Some(BsaEvent::OpenErr {
            stage: v["stage"].as_str().unwrap_or("unknown").to_owned(),
            status: v["status"].as_i64().unwrap_or(-1) as i32,
        }),
        "disc" => Some(BsaEvent::Disc(DiscoveredDevice {
            mac: normalize_mac(v["mac"].as_str()?)?,
            name: v["name"].as_str().unwrap_or("").trim().to_owned(),
            cod: v["cod"].as_str().unwrap_or("000000").to_owned(),
            rssi: v["rssi"].as_i64().unwrap_or(0) as i32,
            services: v["services"].as_u64().unwrap_or(0) as u32,
        })),
        "disc_done" => Some(BsaEvent::DiscDone),
        "auth" => {
            let mac = normalize_mac(v["mac"].as_str()?)?;
            let link_key = if v["key_present"].as_bool().unwrap_or(false) {
                let k = v["link_key"].as_str().unwrap_or("");
                if k.len() == 32 {
                    Some((k.to_owned(), v["key_type"].as_u64().unwrap_or(0) as u8))
                } else {
                    None
                }
            } else {
                None
            };
            Some(BsaEvent::Auth {
                mac,
                name: v["name"].as_str().unwrap_or("").trim().to_owned(),
                ok: v["ok"].as_bool().unwrap_or(false),
                fail_reason: v["fail_reason"].as_u64().unwrap_or(0) as u8,
                link_key,
            })
        }
        "av_open" => Some(BsaEvent::AvOpen {
            ok: v["ok"].as_bool().unwrap_or(false),
            status: v["status"].as_i64().unwrap_or(-1) as i32,
            mac: normalize_mac(v["mac"].as_str().unwrap_or("")).unwrap_or_default(),
        }),
        "av_close" => Some(BsaEvent::AvClose {
            status: v["status"].as_i64().unwrap_or(0) as i32,
        }),
        "av_start" => Some(BsaEvent::AvStart {
            ok: v["ok"].as_bool().unwrap_or(false),
            status: v["status"].as_i64().unwrap_or(-1) as i32,
            rate: v["rate"].as_u64().unwrap_or(48_000) as u32,
        }),
        "av_stop" => Some(BsaEvent::AvStop {
            status: v["status"].as_i64().unwrap_or(0) as i32,
        }),
        "rc_open" => Some(BsaEvent::RcOpen {
            ok: v["ok"].as_bool().unwrap_or(false),
            features: v["features"].as_u64().unwrap_or(0) as u16,
        }),
        "rc_close" => Some(BsaEvent::RcClose),
        "vol_rsp" => Some(BsaEvent::VolRsp {
            code: v["code"].as_u64().unwrap_or(0) as u8,
            accepted: v["accepted"].as_bool().unwrap_or(false),
        }),
        "delay_rpt" => Some(BsaEvent::DelayReport {
            delay_ms: v["delay_ms"].as_u64().unwrap_or(0) as u32,
        }),
        "link_down" => Some(BsaEvent::LinkDown {
            mac: normalize_mac(v["mac"].as_str()?)?,
        }),
        "mgt_disconnect" => Some(BsaEvent::MgtDisconnect {
            reason: v["reason"].as_u64().unwrap_or(0) as u8,
        }),
        "uipc_err" => Some(BsaEvent::UipcErr),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_audio_cod() {
        let speaker = DiscoveredDevice {
            mac: "11:22:33:44:55:66".into(),
            name: "JBL Flip 5".into(),
            cod: "240414".into(),
            rssi: -45,
            services: 0,
        };
        assert!(speaker.is_likely_audio());

        let phone = DiscoveredDevice {
            mac: "AA:BB:CC:DD:EE:FF".into(),
            name: "Pixel".into(),
            cod: "5A020C".into(),
            rssi: -50,
            services: 0,
        };
        assert!(!phone.is_likely_audio());
    }

    #[test]
    fn parses_bridge_json_events() {
        let ev = parse_bridge_event(
            r#"{"ev":"auth","mac":"aa:bb:cc:dd:ee:ff","name":"JBL","ok":true,"fail_reason":0,"key_present":true,"link_key":"0123456789ABCDEF0123456789ABCDEF","key_type":4}"#,
        );
        match ev {
            Some(BsaEvent::Auth { mac, name, ok, link_key, .. }) => {
                assert_eq!(mac, "AA:BB:CC:DD:EE:FF");
                assert_eq!(name, "JBL");
                assert!(ok);
                assert_eq!(link_key, Some(("0123456789ABCDEF0123456789ABCDEF".into(), 4)));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn ignores_ducked_master_volume() {
        assert_eq!(unduck_volume(25, "80 25"), 80);
        assert_eq!(unduck_volume(60, "80 25"), 60);
        assert_eq!(unduck_volume(50, ""), 50);
    }
}
