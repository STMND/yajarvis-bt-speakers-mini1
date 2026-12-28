//! YaJarvis Bluetooth Speakers plugin for Yandex Station Mini 1 (YNDX-0004).
//!
//! Uses stock Broadcom BSA (`bsa_server`, `libbsa.so`) via an embedded 32-bit
//! helper bridge — zero BlueZ, zero D-Bus. Routes all station audio (music,
//! Alice's voice, Jarvis's voice, and system sounds) either exclusively to the
//! connected external Bluetooth speaker (default) or simultaneously to both
//! the external speaker and the built-in Station speaker.

mod alsa;
mod bridge;
mod router;
mod state;
mod voice;

use bridge::{BsaBridge, BsaEvent, DiscoveredDevice};
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json, process};
use router::{AudioRouter, pct_to_gain};
use state::{OutputMode, PluginState, STATE_FILE, SavedDevice, normalize_mac};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::oneshot, time::timeout};
use voice::{MatchResult, VoiceIntent, normalize_phrase, parse_command, pick_best};

const SCAN_UNITS: u8 = 7; // 7 * 1.28s ≈ 9 seconds
const PANEL_TIMEOUT: Duration = Duration::from_secs(18);
const TOOL_TIMEOUT: Duration = Duration::from_secs(13);
const BUSY_MSG: &str = "Сейчас выполняется другое действие с Bluetooth. Повторите через несколько секунд.";

#[derive(Clone, Debug)]
struct AliasEntry {
    phrase: String,
    device: String,
}

#[derive(Clone, Debug)]
struct Settings {
    auto_connect: bool,
    follow_volume: bool,
    station_delay_ms: u64,
    aliases: Vec<AliasEntry>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_connect: true,
            follow_volume: true,
            station_delay_ms: 200,
            aliases: Vec::new(),
        }
    }
}

impl Settings {
    fn parse(raw: &Map<String, Value>) -> Self {
        let aliases = raw
            .get("names")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let phrase = normalize_phrase(row["phrase"].as_str().unwrap_or(""));
                let device = row["device"].as_str().unwrap_or("").trim().to_owned();
                if phrase.is_empty() || device.is_empty() {
                    None
                } else {
                    Some(AliasEntry { phrase, device })
                }
            })
            .collect();
        Self {
            auto_connect: raw
                .get("auto_connect")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            follow_volume: raw
                .get("follow_volume")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            station_delay_ms: raw
                .get("station_delay")
                .and_then(Value::as_f64)
                .map_or(200, |v| (v.clamp(0.0, 600.0)) as u64),
            aliases,
        }
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

struct App {
    host: process::HostLink,
    data_dir: PathBuf,
    settings: RwLock<Settings>,
    state: Mutex<PluginState>,
    last_scan: Mutex<Vec<DiscoveredDevice>>,
    bridge: Arc<BsaBridge>,
    router: Mutex<Option<AudioRouter>>,
    busy: Arc<tokio::sync::Mutex<()>>,
    alsa_ok: AtomicBool,
    last_vol_pct: Mutex<u8>,
}

impl App {
    fn state_path(&self) -> PathBuf {
        self.data_dir.join(STATE_FILE)
    }

    fn state_snapshot(&self) -> PluginState {
        self.state.lock().unwrap().clone()
    }

    fn update_state(&self, f: impl FnOnce(&mut PluginState)) {
        let mut st = self.state.lock().unwrap();
        f(&mut st);
        let save_res = st.save_to(&self.state_path());
        drop(st);
        if let Err(e) = save_res {
            eprintln!("bt-speakers-mini1: ошибка сохранения state.json: {e}");
        }
        self.sync_router_config();
    }

    fn sync_router_config(&self) {
        let live = self.bridge.snapshot();
        let st = self.state_snapshot();
        let cfg = self.settings.read().unwrap().clone();
        let vol_pct = *self.last_vol_pct.lock().unwrap();

        // If follow_volume is enabled and AVRCP absolute volume isn't accepted by the speaker,
        // apply smooth software perceptual gain directly in the router.
        let bt_gain = if !cfg.follow_volume {
            1.0
        } else if live.rc_open && live.avrcp_volume_accepted == Some(true) {
            1.0
        } else {
            pct_to_gain(vol_pct)
        };

        if let Some(router) = self.router.lock().unwrap().as_ref() {
            router.update(|r| {
                r.bt_active = live.streaming && live.connected_mac.is_some();
                r.bt_rate = if live.stream_rate > 0 {
                    live.stream_rate
                } else {
                    48_000
                };
                r.mode = st.mode;
                r.station_delay_ms = cfg.station_delay_ms;
                r.bt_gain = bt_gain;
            });
        }
    }

    fn apply_mode_setting(&self, raw: &Map<String, Value>) {
        let Some(label) = raw.get("mode").and_then(Value::as_str) else {
            return;
        };
        let Some(mode) = OutputMode::from_setting_label(label) else {
            return;
        };
        if self.state_snapshot().last_setting_mode == label {
            return;
        }
        self.update_state(|s| {
            s.mode = mode;
            s.last_setting_mode = label.to_owned();
        });
    }

    async fn say(&self, text: &str) {
        if let Err(e) = self
            .host
            .call("say", json!({"text": text}), Duration::from_secs(5))
            .await
        {
            eprintln!("bt-speakers-mini1: say failed: {e}");
        }
    }

    /// Run a potentially slow BT operation bounded by `wait`; if it exceeds `wait`,
    /// return `fallback_msg` immediately and announce the final result via `say`.
    async fn run_bounded<F>(
        self: &Arc<Self>,
        wait: Duration,
        fallback_msg: &str,
        fut: F,
    ) -> Result<String, String>
    where
        F: std::future::Future<Output = Result<String, String>> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let app = self.clone();
        tokio::spawn(async move {
            let res = fut.await;
            if let Err(finished) = tx.send(res) {
                let text = finished.unwrap_or_else(|e| e);
                app.say(&text).await;
            }
        });
        match timeout(wait, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("Операция прервана.".into()),
            Err(_) => Ok(fallback_msg.to_owned()),
        }
    }

    async fn ensure_ready(&self) -> Result<(), String> {
        let saved = self.state_snapshot().devices;
        self.bridge.ensure_open(&saved).await?;
        if !self.alsa_ok.load(Ordering::Relaxed) {
            match alsa::enable(&self.data_dir, self.bridge.bridge_exe()).await {
                Ok(()) => self.alsa_ok.store(true, Ordering::Relaxed),
                Err(e) => {
                    eprintln!("bt-speakers-mini1: ALSA enable error: {e}");
                    return Err(format!("Не удалось перехватить звук Станции: {e}"));
                }
            }
        }
        Ok(())
    }

    fn resolve_alias(&self, query: &str) -> String {
        let norm = normalize_phrase(query);
        if norm.is_empty() {
            return String::new();
        }
        let aliases = self.settings.read().unwrap().aliases.clone();
        for a in &aliases {
            if a.phrase == norm {
                return a.device.clone();
            }
        }
        query.to_owned()
    }

    async fn do_search(&self) -> Result<Vec<DiscoveredDevice>, String> {
        self.ensure_ready().await?;
        let found = self.bridge.scan(SCAN_UNITS).await?;
        *self.last_scan.lock().unwrap() = found.clone();
        Ok(found)
    }

    async fn search_text(self: &Arc<Self>, wait: Duration) -> Result<String, String> {
        let Ok(guard) = self.busy.clone().try_lock_owned() else {
            return Err(BUSY_MSG.into());
        };
        let app = self.clone();
        self.run_bounded(wait, "Ищу Bluetooth-колонки рядом, результат скажу голосом.", async move {
            let _guard = guard;
            let list = app.do_search().await?;
            let audio: Vec<&DiscoveredDevice> = list
                .iter()
                .filter(|d| d.is_likely_audio() || !d.name.trim().is_empty())
                .collect();
            if audio.is_empty() {
                return Ok("Рядом не нашлось Bluetooth-колонок. Включите режим сопряжения на колонке и попробуйте снова.".into());
            }
            let names: Vec<&str> = audio.iter().take(5).map(|d| d.display_name()).collect();
            Ok(format!(
                "Нашёл рядом: {}. Скажите «подключи колонку» и её название.",
                names.join(", ")
            ))
        })
        .await
    }

    async fn connect_by_mac(
        &self,
        mac: &str,
        name_hint: Option<&str>,
        cod_hint: Option<&str>,
    ) -> Result<String, String> {
        let mac = normalize_mac(mac).ok_or("Некорректный MAC-адрес колонки.")?;
        self.ensure_ready().await?;

        // Disconnect any currently connected speaker cleanly before switching.
        let current = self.bridge.snapshot().connected_mac;
        if current.as_deref() == Some(mac.as_str()) && self.bridge.snapshot().streaming {
            let title = self
                .state_snapshot()
                .find_device(&mac)
                .map(|d| d.display_name().to_owned())
                .unwrap_or_else(|| name_hint.unwrap_or(&mac).to_owned());
            return Ok(format!("{title} уже подключена."));
        }
        if current.is_some() {
            let _ = self.bridge.disconnect().await;
            self.sync_router_config();
        }

        let saved = self.state_snapshot().find_device(&mac).cloned();
        let (rate, paired) = self
            .bridge
            .connect_and_start(&mac, name_hint, saved.as_ref())
            .await?;

        let final_name = paired
            .as_ref()
            .map(|d| d.name.clone())
            .filter(|n| !n.trim().is_empty())
            .or_else(|| name_hint.map(str::to_owned).filter(|n| !n.trim().is_empty()))
            .or_else(|| saved.as_ref().map(|d| d.name.clone()).filter(|n| !n.trim().is_empty()))
            .unwrap_or_else(|| mac.clone());

        self.update_state(|st| {
            st.target_mac = Some(mac.clone());
            let mut record = SavedDevice {
                mac: mac.clone(),
                name: final_name.clone(),
                cod: cod_hint.unwrap_or("").to_owned(),
                link_key: String::new(),
                key_type: 0,
                last_connected_ms: unix_ms(),
            };
            if let Some(p) = paired {
                record.link_key = p.link_key;
                record.key_type = p.key_type;
            }
            st.upsert_device(record);
        });

        // Push initial volume sync right after connect.
        if self.settings.read().unwrap().follow_volume {
            if let Some(pct) = self.bridge.read_station_volume_pct().await {
                *self.last_vol_pct.lock().unwrap() = pct;
                if self.bridge.snapshot().rc_open {
                    let _ = self.bridge.set_avrcp_volume_pct(pct).await;
                }
            }
        }
        self.sync_router_config();

        let mode = self.state_snapshot().mode;
        eprintln!(
            "bt-speakers-mini1: подключена {final_name} ({mac}), A2DP {rate} Гц, режим: {}",
            mode.title()
        );
        Ok(match mode {
            OutputMode::SpeakerOnly => {
                format!("Подключил колонку {final_name}. Весь звук Станции теперь идёт через неё.")
            }
            OutputMode::SpeakerAndStation => {
                format!("Подключил колонку {final_name}. Звук играет одновременно на Станции и на внешней колонке.")
            }
        })
    }

    async fn connect_by_query(
        self: &Arc<Self>,
        raw_query: &str,
        wait: Duration,
    ) -> Result<String, String> {
        let Ok(guard) = self.busy.clone().try_lock_owned() else {
            return Err(BUSY_MSG.into());
        };
        let resolved = self.resolve_alias(raw_query);
        let raw_query = raw_query.to_owned();
        let app = self.clone();

        self.run_bounded(wait, "Подключаю Bluetooth-колонку, результат скажу голосом.", async move {
            let _guard = guard;
            app.ensure_ready().await?;

            // Direct MAC address?
            if let Some(mac) = normalize_mac(&resolved) {
                let scan_hit = app
                    .last_scan
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|d| d.mac == mac)
                    .cloned();
                return app
                    .connect_by_mac(
                        &mac,
                        scan_hit.as_ref().map(|d| d.name.as_str()),
                        scan_hit.as_ref().map(|d| d.cod.as_str()),
                    )
                    .await;
            }

            let st = app.state_snapshot();

            // Empty query -> reconnect last target or most recently used saved device.
            if resolved.trim().is_empty() {
                let candidate = st
                    .target_mac
                    .as_deref()
                    .and_then(|m| st.find_device(m).cloned())
                    .or_else(|| {
                        st.devices
                            .iter()
                            .max_by_key(|d| d.last_connected_ms)
                            .cloned()
                    });
                if let Some(dev) = candidate {
                    return app
                        .connect_by_mac(&dev.mac, Some(&dev.name), Some(&dev.cod))
                        .await;
                }
                return Err(
                    "Сохранённых колонок пока нет. Скажите «найди колонки рядом» или выберите колонку в панели Джарвиса."
                        .into(),
                );
            }

            // 1. Try matching against saved known devices first (instant, no inquiry needed).
            match pick_best(&resolved, &st.devices, |d| d.display_name()) {
                MatchResult::Unique(dev) => {
                    return app
                        .connect_by_mac(&dev.mac, Some(&dev.name), Some(&dev.cod))
                        .await;
                }
                MatchResult::Ambiguous(many) => {
                    let names: Vec<&str> = many.iter().map(SavedDevice::display_name).collect();
                    return Err(format!(
                        "Подходят сразу несколько колонок: {}. Уточните название.",
                        names.join(", ")
                    ));
                }
                MatchResult::None => {}
            }

            // 2. Try last scan cache, or run a fresh BSA scan.
            let mut candidates = app.last_scan.lock().unwrap().clone();
            if matches!(pick_best(&resolved, &candidates, |d| d.display_name()), MatchResult::None) {
                candidates = app.do_search().await?;
            }
            match pick_best(&resolved, &candidates, |d| d.display_name()) {
                MatchResult::Unique(dev) => {
                    app.connect_by_mac(&dev.mac, Some(&dev.name), Some(&dev.cod))
                        .await
                }
                MatchResult::Ambiguous(many) => {
                    let names: Vec<&str> = many.iter().map(DiscoveredDevice::display_name).collect();
                    Err(format!(
                        "Рядом несколько похожих колонок: {}. Назовите точнее.",
                        names.join(", ")
                    ))
                }
                MatchResult::None => Err(format!(
                    "Не нашёл колонку «{raw_query}». Проверьте, что она включена и в режиме сопряжения."
                )),
            }
        })
        .await
    }

    async fn disconnect_speaker(self: &Arc<Self>) -> Result<String, String> {
        let Ok(_guard) = self.busy.clone().try_lock_owned() else {
            return Err(BUSY_MSG.into());
        };
        let live = self.bridge.snapshot();
        // Clear target_mac so auto_connect won't re-attach a speaker disconnected by the user.
        self.update_state(|st| st.target_mac = None);
        if live.connected_mac.is_none() {
            return Ok("Внешняя Bluetooth-колонка сейчас не подключена, звук уже на Станции.".into());
        }
        let name = live
            .connected_name
            .or(live.connected_mac)
            .unwrap_or_else(|| "колонку".into());
        let _ = self.bridge.disconnect().await;
        self.sync_router_config();
        Ok(format!(
            "Отключил {name}. Звук возвращён на встроенный динамик Станции."
        ))
    }

    fn set_mode(&self, mode: OutputMode) -> String {
        self.update_state(|st| st.mode = mode);
        let live = self.bridge.snapshot();
        match (mode, live.connected_mac.is_some()) {
            (OutputMode::SpeakerOnly, true) => {
                "Переключил: теперь звук идёт только на Bluetooth-колонку, динамик Станции выключен.".into()
            }
            (OutputMode::SpeakerAndStation, true) => {
                "Переключил: звук теперь играет одновременно на Станции и на Bluetooth-колонке.".into()
            }
            (OutputMode::SpeakerOnly, false) => {
                "Режим сохранён: только Bluetooth-колонка. Включится, когда подключите колонку.".into()
            }
            (OutputMode::SpeakerAndStation, false) => {
                "Режим сохранён: Станция и Bluetooth-колонка вместе. Включится после подключения колонки.".into()
            }
        }
    }

    fn status_text(&self) -> String {
        let live = self.bridge.snapshot();
        let st = self.state_snapshot();
        let bt_state = if let Some(mac) = &live.connected_mac {
            let title = live
                .connected_name
                .as_deref()
                .filter(|n| !n.is_empty())
                .or_else(|| st.find_device(mac).map(SavedDevice::display_name))
                .unwrap_or(mac.as_str());
            let rate = if live.stream_rate > 0 {
                format!(" ({} Гц)", live.stream_rate)
            } else {
                String::new()
            };
            format!(
                "Подключена колонка {title}{rate}. Режим вывода: {}.",
                st.mode.title()
            )
        } else if live.bsa_ready {
            format!(
                "Bluetooth активен (BSA), внешняя колонка не подключена — звук играет через встроенный динамик Станции. Режим: {}.",
                st.mode.title()
            )
        } else {
            "Bluetooth в режиме ожидания, звук идёт через встроенный динамик Станции.".into()
        };

        if st.devices.is_empty() {
            bt_state
        } else {
            let names: Vec<&str> = st.devices.iter().map(SavedDevice::display_name).collect();
            format!("{bt_state} Сохранённые колонки: {}.", names.join(", "))
        }
    }

    async fn forget_device(&self, mac: &str) -> Result<String, String> {
        let mac = normalize_mac(mac).ok_or("Некорректный MAC-адрес.")?;
        if self.bridge.snapshot().connected_mac.as_deref() == Some(mac.as_str()) {
            let _ = self.bridge.disconnect().await;
            self.sync_router_config();
        }
        let _ = self.bridge.remove_device(&mac).await;
        let mut removed_name = mac.clone();
        self.update_state(|st| {
            if let Some(d) = st.remove_device(&mac) {
                removed_name = d.display_name().to_owned();
            }
        });
        Ok(format!(
            "Удалил {removed_name} из сохранённых колонок."
        ))
    }

    async fn handle_command(self: &Arc<Self>, text: &str) -> Value {
        let Some(intent) = parse_command(text) else {
            return Value::Null;
        };
        let result = match intent {
            VoiceIntent::DelegateToModel => return json!({"passthrough": true}),
            VoiceIntent::Status => Ok(self.status_text()),
            VoiceIntent::SetMode(mode) => Ok(self.set_mode(mode)),
            VoiceIntent::Search => self.search_text(Duration::from_millis(1200)).await,
            VoiceIntent::Connect {
                query,
                explicit_speaker,
            } => {
                // If user didn't say "колонку", only handle if query matches a known speaker or alias.
                if !explicit_speaker {
                    let resolved = self.resolve_alias(&query);
                    let known = self.state_snapshot().devices;
                    if matches!(
                        pick_best(&resolved, &known, |d| d.display_name()),
                        MatchResult::None
                    ) {
                        return Value::Null;
                    }
                }
                self.connect_by_query(&query, Duration::from_millis(1200)).await
            }
            VoiceIntent::Disconnect { explicit_bt, .. } => {
                if !explicit_bt && self.bridge.snapshot().connected_mac.is_none() {
                    return Value::Null;
                }
                self.disconnect_speaker().await
            }
        };
        match result {
            Ok(msg) => json!({"reply": msg}),
            Err(err) => json!({"reply": err}),
        }
    }

    async fn handle_tool(self: &Arc<Self>, args: &Value) -> Result<Value, String> {
        let action = args["action"].as_str().unwrap_or("");
        let name = args["name"].as_str().unwrap_or("").trim();
        let text = match action {
            "status" => Ok(self.status_text()),
            "search" => self.search_text(TOOL_TIMEOUT).await,
            "connect" => self.connect_by_query(name, TOOL_TIMEOUT).await,
            "disconnect" => self.disconnect_speaker().await,
            "mode" => {
                let m = args["mode"]
                    .as_str()
                    .and_then(OutputMode::from_tool_arg)
                    .ok_or("Укажите режим: speaker или speaker_and_station")?;
                Ok(self.set_mode(m))
            }
            other => Err(format!("Неизвестное действие: {other}")),
        }?;
        Ok(Value::String(text))
    }

    async fn handle_panel(self: &Arc<Self>, req: &Value) -> Result<Value, String> {
        let action = req["action"].as_str().unwrap_or("");
        let step = req["step"].as_str().unwrap_or("");
        let value = req["value"].as_str().unwrap_or("");
        let msg = |r: Result<String, String>| json!({"message": r.unwrap_or_else(|e| e)});

        match (action, step) {
            ("status", _) => Ok(json!({"message": self.status_text()})),
            ("disconnect", _) => Ok(msg(self.disconnect_speaker().await)),
            ("connect", "") => {
                let Ok(_guard) = self.busy.clone().try_lock_owned() else {
                    return Ok(json!({"message": BUSY_MSG}));
                };
                match self.do_search().await {
                    Err(e) => Ok(json!({"message": e})),
                    Ok(list) if list.is_empty() => Ok(json!({
                        "message": "Колонок рядом не нашлось. Включите режим сопряжения на колонке и повторите поиск."
                    })),
                    Ok(list) => {
                        let live_mac = self.bridge.snapshot().connected_mac;
                        let saved = self.state_snapshot().devices;
                        let opts: Vec<Value> = list
                            .iter()
                            .take(40)
                            .map(|d| {
                                let tag = if live_mac.as_deref() == Some(d.mac.as_str()) {
                                    " · подключена"
                                } else if saved.iter().any(|s| s.mac == d.mac) {
                                    " · сохранённая"
                                } else if d.is_likely_audio() {
                                    " · аудио"
                                } else {
                                    ""
                                };
                                json!({
                                    "value": d.mac,
                                    "label": format!("{}{tag} ({})", d.display_name(), d.mac)
                                })
                            })
                            .collect();
                        Ok(json!({
                            "prompt": {
                                "step": "pick",
                                "type": "select",
                                "label": "Выберите Bluetooth-колонку",
                                "options": opts
                            }
                        }))
                    }
                }
            }
            ("connect", "pick") => Ok(msg(self.connect_by_query(value, PANEL_TIMEOUT).await)),
            ("speakers", "") => {
                let saved = self.state_snapshot().devices;
                if saved.is_empty() {
                    return Ok(json!({
                        "message": "Сохранённых колонок пока нет. Нажмите «Найти и подключить колонку»."
                    }));
                }
                let live_mac = self.bridge.snapshot().connected_mac;
                let opts: Vec<Value> = saved
                    .iter()
                    .map(|d| {
                        let tag = if live_mac.as_deref() == Some(d.mac.as_str()) {
                            " · играет сейчас"
                        } else {
                            ""
                        };
                        json!({"value": d.mac, "label": format!("{}{tag}", d.display_name())})
                    })
                    .collect();
                Ok(json!({
                    "prompt": {
                        "step": "manage",
                        "type": "select",
                        "label": "Сохранённые колонки",
                        "options": opts
                    }
                }))
            }
            ("speakers", "manage") => {
                let Some(dev) = self.state_snapshot().find_device(value).cloned() else {
                    return Ok(json!({"message": "Колонка не найдена в списке."}));
                };
                let connected = self.bridge.snapshot().connected_mac.as_deref()
                    == Some(dev.mac.as_str());
                let primary = if connected {
                    ("off", "Отключить")
                } else {
                    ("on", "Подключить")
                };
                let opts = vec![
                    json!({"value": format!("{} {}", primary.0, dev.mac), "label": primary.1}),
                    json!({"value": format!("forget {}", dev.mac), "label": "Забыть колонку"}),
                ];
                Ok(json!({
                    "prompt": {
                        "step": "do",
                        "type": "select",
                        "label": dev.display_name(),
                        "options": opts
                    }
                }))
            }
            ("speakers", "do") => {
                let Some((op, mac)) = value.split_once(' ') else {
                    return Err("Действие не выбрано".into());
                };
                let res = match op {
                    "on" => self.connect_by_query(mac, PANEL_TIMEOUT).await,
                    "off" => self.disconnect_speaker().await,
                    "forget" => self.forget_device(mac).await,
                    _ => Err("Неизвестное действие".into()),
                };
                Ok(msg(res))
            }
            _ => Err("Неизвестное действие панели".into()),
        }
    }

    /// Listen to asynchronous BSA events (unexpected disconnect -> instant fallback, link keys -> persist).
    async fn event_watcher(self: Arc<Self>) {
        let mut rx = self.bridge.subscribe();
        loop {
            match rx.recv().await {
                Ok(BsaEvent::Auth {
                    mac,
                    name,
                    ok: true,
                    link_key: Some((key, key_type)),
                    ..
                }) => {
                    self.update_state(|st| {
                        st.upsert_device(SavedDevice {
                            mac,
                            name,
                            cod: String::new(),
                            link_key: key,
                            key_type,
                            last_connected_ms: unix_ms(),
                        });
                    });
                }
                Ok(
                    BsaEvent::AvOpen { .. }
                    | BsaEvent::AvStart { .. }
                    | BsaEvent::AvStop { .. }
                    | BsaEvent::AvClose { .. }
                    | BsaEvent::LinkDown { .. }
                    | BsaEvent::RcOpen { .. }
                    | BsaEvent::RcClose
                    | BsaEvent::VolRsp { .. }
                    | BsaEvent::MgtDisconnect { .. }
                    | BsaEvent::Exited,
                ) => {
                    self.sync_router_config();
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    self.sync_router_config();
                }
                Err(_) => break,
            }
        }
    }

    /// Background auto-reconnect task with exponential backoff (15s -> 300s).
    async fn auto_reconnect_loop(self: Arc<Self>) {
        let mut delay_s = 10u64;
        loop {
            tokio::time::sleep(Duration::from_secs(delay_s)).await;
            let cfg = self.settings.read().unwrap().clone();
            let st = self.state_snapshot();
            let Some(target) = st.target_mac.clone() else {
                delay_s = 15;
                continue;
            };
            if !cfg.auto_connect {
                delay_s = 20;
                continue;
            }
            if self.bridge.snapshot().connected_mac.as_deref() == Some(target.as_str())
                && self.bridge.snapshot().streaming
            {
                delay_s = 15;
                continue;
            }
            let Ok(_guard) = self.busy.clone().try_lock_owned() else {
                continue;
            };
            let saved = st.find_device(&target).cloned();
            let name_hint = saved.as_ref().map(|d| d.name.as_str());
            let cod_hint = saved.as_ref().map(|d| d.cod.as_str());
            eprintln!("bt-speakers-mini1: автоподключение к {target}...");
            match self.connect_by_mac(&target, name_hint, cod_hint).await {
                Ok(_) => delay_s = 15,
                Err(e) => {
                    eprintln!("bt-speakers-mini1: автоподключение не удалось ({e})");
                    delay_s = (delay_s * 2).min(300);
                }
            }
        }
    }

    /// Poll Station Mini 1 ALSA `Master` volume and mirror changes to the BT speaker.
    async fn volume_sync_loop(self: Arc<Self>) {
        let mut last_sent: Option<(String, u8, bool)> = None;
        loop {
            tokio::time::sleep(Duration::from_millis(450)).await;
            let live = self.bridge.snapshot();
            let Some(mac) = live.connected_mac else {
                last_sent = None;
                continue;
            };
            let follow = self.settings.read().unwrap().follow_volume;
            let pct = if follow {
                match self.bridge.read_station_volume_pct().await {
                    Some(v) => v,
                    None => continue,
                }
            } else {
                100
            };
            *self.last_vol_pct.lock().unwrap() = pct;
            let key = (mac, pct, follow);
            if last_sent.as_ref() != Some(&key) {
                if live.rc_open {
                    let _ = self.bridge.set_avrcp_volume_pct(pct).await;
                }
                self.sync_router_config();
                last_sent = Some(key);
            }
        }
    }

    /// Cleanly restore stock Station ALSA config and tear down BSA bridge on uninstall/shutdown.
    async fn release(&self) {
        alsa::disable().await;
        self.alsa_ok.store(false, Ordering::Relaxed);
        if let Some(mut router) = self.router.lock().unwrap().take() {
            router.stop();
        }
        let _ = timeout(Duration::from_millis(400), self.bridge.disconnect()).await;
        let _ = timeout(Duration::from_millis(300), self.bridge.shutdown_child()).await;
        bridge::stop_bsa_server_if_owned(self.bridge.started_bsa_server.load(Ordering::Relaxed))
            .await;
    }
}

struct BtMini1Plugin(Arc<App>);

impl Plugin for BtMini1Plugin {
    fn stop(&self) {
        // Restore stock ALSA immediately inside jarvisd's 600ms shutdown RPC window.
        alsa::disable_sync();
        self.0.alsa_ok.store(false, Ordering::Relaxed);
    }

    fn tools(&self) -> Vec<Value> {
        vec![json!({
            "type": "function",
            "name": "bluetooth_speaker",
            "description": "Управление внешними Bluetooth-колонками на Яндекс Станции Мини 1 (Broadcom BSA): поиск колонок рядом, подключение, отключение с возвратом звука на Станцию, статус и переключение режима вывода (только внешняя колонка или одновременно Станция и внешняя колонка).",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["status", "search", "connect", "disconnect", "mode"],
                        "description": "status — состояние Bluetooth и список сохранённых колонок; search — найти Bluetooth-колонки рядом; connect — подключить колонку по названию (или последнюю использованную); disconnect — отключить колонку и вернуть звук на Станцию; mode — переключить режим вывода звука"
                    },
                    "name": {
                        "type": "string",
                        "description": "Название колонки (или MAC-адрес) для connect. Если пусто — подключается последняя использованная."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["speaker", "speaker_and_station"],
                        "description": "Для mode: speaker — весь звук только на внешней Bluetooth-колонке; speaker_and_station — звук одновременно на встроенном динамике Станции и на Bluetooth-колонке"
                    }
                },
                "required": ["action"]
            }
        })]
    }

    fn configure(&self, settings: Map<String, Value>) {
        *self.0.settings.write().unwrap() = Settings::parse(&settings);
        self.0.apply_mode_setting(&settings);
        self.0.sync_router_config();
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_owned();
        let app = self.0.clone();
        Box::pin(async move {
            match method.as_str() {
                "command" => Ok(app.handle_command(params.as_str().unwrap_or("")).await),
                "tool" if params["name"] == "bluetooth_speaker" => {
                    app.handle_tool(&params["arguments"]).await
                }
                "tool" => Err("Неизвестный инструмент".into()),
                "panel.action" => app.handle_panel(&params).await,
                "uninstall" => {
                    app.release().await;
                    Ok(Value::Null)
                }
                _ => Ok(Value::Null),
            }
        })
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(rest) = args.strip_prefix(&["pipe".to_owned()][..]) {
        router::run_pipe_client(rest);
        return Ok(());
    }
    serve()
}

#[tokio::main(flavor = "current_thread")]
async fn serve() -> std::io::Result<()> {
    let app_holder: Arc<Mutex<Option<Arc<App>>>> = Arc::new(Mutex::new(None));
    let holder_for_init = app_holder.clone();

    let res = process::serve_rpc(move |init, host| {
        let data_dir = std::env::current_dir().map_err(|e| e.to_string())?;
        let bridge_exe = bridge::ensure_bridge_binary(&data_dir)?;
        let audio_router = AudioRouter::start(bridge_exe.clone()).map_err(|e| e.to_string())?;
        let bsa = BsaBridge::new(bridge_exe);
        let state = PluginState::load_from(&data_dir.join(STATE_FILE));
        let settings = Settings::parse(&init.settings);

        let app = Arc::new(App {
            host,
            data_dir,
            settings: RwLock::new(settings),
            state: Mutex::new(state),
            last_scan: Mutex::new(Vec::new()),
            bridge: bsa,
            router: Mutex::new(Some(audio_router)),
            busy: Arc::new(tokio::sync::Mutex::new(())),
            alsa_ok: AtomicBool::new(false),
            last_vol_pct: Mutex::new(80),
        });
        app.apply_mode_setting(&init.settings);
        app.sync_router_config();

        // Mount ALSA redirection asynchronously (init RPC has a strict 5s timeout).
        let init_app = app.clone();
        tokio::spawn(async move {
            match alsa::enable(&init_app.data_dir, init_app.bridge.bridge_exe()).await {
                Ok(()) => {
                    init_app.alsa_ok.store(true, Ordering::Relaxed);
                    eprintln!("bt-speakers-mini1: ALSA-маршрутизация активирована");
                }
                Err(e) => {
                    eprintln!("bt-speakers-mini1: ALSA-маршрутизация не активирована при старте: {e}");
                }
            }
        });

        tokio::spawn(app.clone().event_watcher());
        tokio::spawn(app.clone().auto_reconnect_loop());
        tokio::spawn(app.clone().volume_sync_loop());

        *holder_for_init.lock().unwrap() = Some(app.clone());
        Ok(Box::new(BtMini1Plugin(app)))
    })
    .await;

    // Cleanly restore ALSA and disconnect on graceful plugin exit (e.g., disable/restart).
    let maybe_app = app_holder.lock().unwrap().take();
    if let Some(app) = maybe_app {
        app.release().await;
    }
    res
}
