//! Real-time 48 kHz stereo PCM audio router, mixer, resampler, and ALSA pipe feeder.
//!
//! Captures every audio stream written to Station Mini 1's ALSA `default` device
//! (music, Alice TTS, Jarvis TTS/Live, system sounds) via our `pipe` subcommand,
//! mixes concurrent streams cleanly, and routes output with zero interruption:
//! - External BT speaker only (default)
//! - External BT speaker + built-in Station speaker with configurable sync delay
//! - Instant automatic fallback to built-in Station speaker on BT disconnect

use crate::{
    alsa::{AUDIO_SOCK, STATION_OUT_PCM},
    bridge::PCM_SOCK,
    state::OutputMode,
};
use std::{
    collections::VecDeque,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const BASE_RATE: u32 = 48_000;
const TICK_MS: u64 = 20;
const TICK: Duration = Duration::from_millis(TICK_MS);
/// Stereo frames per 20 ms tick at 48 kHz: 960 stereo frames = 1920 i16 = 3840 bytes.
const FRAME_PAIRS: usize = 960;
const FRAME_SAMPLES: usize = FRAME_PAIRS * 2;
const FRAME_BYTES: usize = FRAME_SAMPLES * 2;
/// Keep built-in speaker child open briefly after last audio so short gaps don't reopen dmix.
const STATION_IDLE_CLOSE: Duration = Duration::from_secs(3);

#[derive(Clone, Debug)]
pub struct RouterConfig {
    pub bt_active: bool,
    pub bt_rate: u32,
    pub mode: OutputMode,
    pub station_delay_ms: u64,
    /// Software linear gain applied to BT PCM (1.0 when AVRCP handles volume or follow_volume=false).
    pub bt_gain: f32,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            bt_active: false,
            bt_rate: BASE_RATE,
            mode: OutputMode::SpeakerOnly,
            station_delay_ms: 200,
            bt_gain: 1.0,
        }
    }
}

/// Convert percentage 0..=100 into a smooth perceptual amplitude gain matching ALSA softvol (-60..0 dB).
pub fn pct_to_gain(pct: u8) -> f32 {
    if pct == 0 {
        return 0.0;
    }
    if pct >= 100 {
        return 1.0;
    }
    let db = -60.0 + (f32::from(pct) / 100.0) * 60.0;
    10.0_f32.powf(db / 20.0)
}

pub struct AudioRouter {
    config: Arc<Mutex<RouterConfig>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl AudioRouter {
    pub fn start(bridge_exe: PathBuf) -> io::Result<Self> {
        let _ = fs::remove_file(AUDIO_SOCK);
        let listener = UnixListener::bind(AUDIO_SOCK)?;
        let _ = fs::set_permissions(AUDIO_SOCK, fs::Permissions::from_mode(0o666));
        listener.set_nonblocking(true)?;

        let config = Arc::new(Mutex::new(RouterConfig::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let cfg_cl = config.clone();
        let stop_cl = stop.clone();
        let handle = thread::Builder::new()
            .name("bt-audio-router".into())
            .spawn(move || router_loop(listener, bridge_exe, cfg_cl, stop_cl))?;

        Ok(Self {
            config,
            stop,
            handle: Some(handle),
        })
    }

    pub fn update(&self, f: impl FnOnce(&mut RouterConfig)) {
        let mut cfg = self.config.lock().unwrap();
        f(&mut cfg);
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(AUDIO_SOCK);
    }
}

impl Drop for AudioRouter {
    fn drop(&mut self) {
        self.stop();
    }
}

struct PipeClient {
    stream: UnixStream,
    src_rate: u32,
    channels: usize,
    raw_buf: Vec<u8>,
    eof: bool,
    /// Fractional sample position for resampling arbitrary `src_rate` -> 48 kHz.
    phase: f64,
    prev_frame: [i16; 2],
    curr_frame: [i16; 2],
    have_curr: bool,
    pcm_queue: VecDeque<[i16; 2]>,
}

impl PipeClient {
    fn accept(mut stream: UnixStream) -> Option<Self> {
        // Read tiny header line "<rate> <channels> <format>\n" with short blocking timeout.
        stream.set_nonblocking(false).ok()?;
        stream.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
        let mut hdr = Vec::with_capacity(64);
        let mut byte = [0u8; 1];
        while hdr.len() < 64 {
            match stream.read(&mut byte) {
                Ok(1) if byte[0] == b'\n' => break,
                Ok(1) => hdr.push(byte[0]),
                _ => return None,
            }
        }
        let text = String::from_utf8_lossy(&hdr);
        let mut parts = text.split_whitespace();
        let src_rate: u32 = parts.next()?.parse().ok()?;
        let channels: usize = parts.next()?.parse().ok()?;
        if !(8_000..=96_000).contains(&src_rate) || !(1..=2).contains(&channels) {
            return None;
        }
        stream.set_nonblocking(true).ok()?;
        Some(Self {
            stream,
            src_rate,
            channels,
            raw_buf: Vec::with_capacity(4096),
            eof: false,
            phase: 0.0,
            prev_frame: [0, 0],
            curr_frame: [0, 0],
            have_curr: false,
            pcm_queue: VecDeque::with_capacity(2048),
        })
    }

    fn pull_socket(&mut self) {
        // Bound queued input to ~80 ms so kernel pipe backpressure paces fast writers accurately.
        let max_queued_frames = ((self.src_rate as usize) * 80 / 1000).max(256);
        let frame_bytes = self.channels * 2;
        let mut tmp = [0u8; 4096];
        while !self.eof && self.pcm_queue.len() < max_queued_frames {
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    self.raw_buf.extend_from_slice(&tmp[..n]);
                    let full = (self.raw_buf.len() / frame_bytes) * frame_bytes;
                    if full > 0 {
                        for chunk in self.raw_buf[..full].chunks_exact(frame_bytes) {
                            let l = i16::from_le_bytes([chunk[0], chunk[1]]);
                            let r = if self.channels == 2 {
                                i16::from_le_bytes([chunk[2], chunk[3]])
                            } else {
                                l
                            };
                            self.pcm_queue.push_back([l, r]);
                        }
                        self.raw_buf.drain(..full);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.eof = true;
                    break;
                }
            }
        }
    }

    /// Mix one 20 ms tick (960 stereo frames @ 48 kHz) into `acc`. Returns `true` if any audio was added.
    fn mix_tick(&mut self, acc: &mut [i32; FRAME_SAMPLES]) -> bool {
        self.pull_socket();
        if self.pcm_queue.is_empty() && !self.have_curr {
            return false;
        }
        if self.src_rate == BASE_RATE {
            let count = self.pcm_queue.len().min(FRAME_PAIRS);
            for i in 0..count {
                let [l, r] = self.pcm_queue.pop_front().unwrap();
                acc[i * 2] += i32::from(l);
                acc[i * 2 + 1] += i32::from(r);
            }
            return count > 0;
        }

        let step = f64::from(self.src_rate) / f64::from(BASE_RATE);
        let mut produced = false;
        for i in 0..FRAME_PAIRS {
            if !self.have_curr {
                let Some(next) = self.pcm_queue.pop_front() else {
                    break;
                };
                self.curr_frame = next;
                self.have_curr = true;
            }
            let t = self.phase;
            let l = (f64::from(self.prev_frame[0]) * (1.0 - t)
                + f64::from(self.curr_frame[0]) * t) as i32;
            let r = (f64::from(self.prev_frame[1]) * (1.0 - t)
                + f64::from(self.curr_frame[1]) * t) as i32;
            acc[i * 2] += l;
            acc[i * 2 + 1] += r;
            produced = true;

            self.phase += step;
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                self.prev_frame = self.curr_frame;
                if let Some(next) = self.pcm_queue.pop_front() {
                    self.curr_frame = next;
                } else {
                    self.have_curr = false;
                    break;
                }
            }
        }
        produced
    }

    fn is_finished(&self) -> bool {
        self.eof && self.pcm_queue.is_empty() && !self.have_curr
    }

    fn send_done_ack(&mut self) {
        let _ = self.stream.write_all(b"E");
    }
}

struct StationSink {
    bridge_exe: PathBuf,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    last_audio: Option<Instant>,
}

impl StationSink {
    fn new(bridge_exe: PathBuf) -> Self {
        Self {
            bridge_exe,
            child: None,
            stdin: None,
            last_audio: None,
        }
    }

    fn ensure_open(&mut self) -> bool {
        if self.stdin.is_some() {
            return true;
        }
        let mut cmd = Command::new(&self.bridge_exe);
        cmd.args(["play", STATION_OUT_PCM, "48000"])
            .env(
                "LD_LIBRARY_PATH",
                "/system/vendor/quasar/libs:/system/workdir/lib:/usr/lib",
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        match cmd.spawn() {
            Ok(mut c) => {
                self.stdin = c.stdin.take();
                self.child = Some(c);
                true
            }
            Err(e) => {
                eprintln!("bt-speakers-mini1: ошибка запуска встроенного динамика: {e}");
                false
            }
        }
    }

    fn write_frame(&mut self, samples: &[i16; FRAME_SAMPLES], has_audio: bool) {
        if has_audio {
            self.last_audio = Some(Instant::now());
        } else if self
            .last_audio
            .is_none_or(|t| t.elapsed() > STATION_IDLE_CLOSE)
        {
            self.close();
            return;
        }

        if !self.ensure_open() {
            return;
        }
        let mut bytes = [0u8; FRAME_BYTES];
        for (i, &s) in samples.iter().enumerate() {
            let le = s.to_le_bytes();
            bytes[i * 2] = le[0];
            bytes[i * 2 + 1] = le[1];
        }
        if let Some(stdin) = self.stdin.as_mut() {
            if stdin.write_all(&bytes).is_err() {
                self.close();
            }
        }
    }

    fn close(&mut self) {
        // Closing stdin lets `mini1-bsa-bridge play` drain/close ALSA dmix cleanly without SIGKILL.
        self.stdin = None;
        if let Some(mut c) = self.child.take() {
            let pid = c.id() as libc::pid_t;
            unsafe {
                libc::kill(pid, libc::SIGINT);
            }
            for _ in 0..20 {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    self.last_audio = None;
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        self.last_audio = None;
    }
}

impl Drop for StationSink {
    fn drop(&mut self) {
        self.close();
    }
}

struct BtPcmSink {
    sock: Option<UnixStream>,
    last_connect_try: Option<Instant>,
    current_gain: f32,
    /// Resampler state when BT peer negotiates 44100 Hz instead of 48000 Hz.
    rs_phase: f64,
    rs_prev: [i16; 2],
    out_bytes: Vec<u8>,
}

impl BtPcmSink {
    fn new() -> Self {
        Self {
            sock: None,
            last_connect_try: None,
            current_gain: 1.0,
            rs_phase: 0.0,
            rs_prev: [0, 0],
            out_bytes: Vec::with_capacity(FRAME_BYTES),
        }
    }

    fn close(&mut self) {
        self.sock = None;
        self.out_bytes.clear();
        self.rs_phase = 0.0;
        self.rs_prev = [0, 0];
    }

    fn ensure_connected(&mut self) -> bool {
        if self.sock.is_some() {
            return true;
        }
        if self
            .last_connect_try
            .is_some_and(|t| t.elapsed() < Duration::from_millis(200))
        {
            return false;
        }
        self.last_connect_try = Some(Instant::now());
        if let Ok(s) = UnixStream::connect(PCM_SOCK) {
            let _ = s.set_write_timeout(Some(Duration::from_millis(50)));
            self.sock = Some(s);
            return true;
        }
        false
    }

    fn write_frame(&mut self, samples: &[i16; FRAME_SAMPLES], target_rate: u32, target_gain: f32) {
        if !self.ensure_connected() {
            return;
        }
        let mut scaled = [0i16; FRAME_SAMPLES];
        let g0 = self.current_gain;
        let g1 = target_gain.clamp(0.0, 1.0);
        if (g0 - 1.0).abs() < 1e-4 && (g1 - 1.0).abs() < 1e-4 {
            scaled.copy_from_slice(samples);
        } else {
            let step = (g1 - g0) / FRAME_PAIRS as f32;
            for i in 0..FRAME_PAIRS {
                let g = g0 + step * i as f32;
                scaled[i * 2] = (f32::from(samples[i * 2]) * g)
                    .round()
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                scaled[i * 2 + 1] = (f32::from(samples[i * 2 + 1]) * g)
                    .round()
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            }
        }
        self.current_gain = g1;

        if target_rate == BASE_RATE || target_rate == 0 {
            self.out_bytes.clear();
            for &s in &scaled {
                self.out_bytes.extend_from_slice(&s.to_le_bytes());
            }
        } else {
            // Linear resample 48000 Hz -> target_rate (e.g. 44100 Hz)
            let ratio = f64::from(BASE_RATE) / f64::from(target_rate);
            for i in 0..FRAME_PAIRS {
                let cur = [scaled[i * 2], scaled[i * 2 + 1]];
                while self.rs_phase < 1.0 {
                    let t = self.rs_phase;
                    let l = (f64::from(self.rs_prev[0]) * (1.0 - t) + f64::from(cur[0]) * t) as i16;
                    let r = (f64::from(self.rs_prev[1]) * (1.0 - t) + f64::from(cur[1]) * t) as i16;
                    self.out_bytes.extend_from_slice(&l.to_le_bytes());
                    self.out_bytes.extend_from_slice(&r.to_le_bytes());
                    self.rs_phase += ratio;
                }
                self.rs_phase -= 1.0;
                self.rs_prev = cur;
            }
        }

        // Send in exact 3840-byte chunks matching mini1-bsa-bridge's read buffer.
        while self.out_bytes.len() >= FRAME_BYTES {
            let chunk = &self.out_bytes[..FRAME_BYTES];
            let ok = self
                .sock
                .as_mut()
                .is_some_and(|s| s.write_all(chunk).is_ok());
            if !ok {
                self.close();
                return;
            }
            self.out_bytes.drain(..FRAME_BYTES);
        }
    }
}

fn router_loop(
    listener: UnixListener,
    bridge_exe: PathBuf,
    config: Arc<Mutex<RouterConfig>>,
    stop: Arc<AtomicBool>,
) {
    let mut clients: Vec<PipeClient> = Vec::new();
    let mut station = StationSink::new(bridge_exe);
    let mut bt = BtPcmSink::new();
    let mut delay_ring: VecDeque<([i16; FRAME_SAMPLES], bool)> = VecDeque::new();
    let mut next_tick = Instant::now() + TICK;

    while !stop.load(Ordering::Relaxed) {
        // 1. Accept any newly arriving ALSA pipe writers.
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if let Some(client) = PipeClient::accept(stream) {
                        clients.push(client);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        // 2. Pull and mix 20 ms of stereo 48 kHz audio from all active clients.
        let mut acc = [0i32; FRAME_SAMPLES];
        let mut any_audio = false;
        for c in &mut clients {
            if c.mix_tick(&mut acc) {
                any_audio = true;
            }
        }
        // Reap finished clients cleanly (sending 1-byte ack).
        let mut i = 0;
        while i < clients.len() {
            if clients[i].is_finished() {
                let mut done = clients.swap_remove(i);
                done.send_done_ack();
            } else {
                i += 1;
            }
        }

        let mut mixed = [0i16; FRAME_SAMPLES];
        if any_audio {
            for (dst, &sum) in mixed.iter_mut().zip(acc.iter()) {
                *dst = sum.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            }
        }

        // 3. Dispatch according to current routing mode.
        let cfg = config.lock().unwrap().clone();
        if cfg.bt_active {
            // Keep A2DP stream continuously warm (silence when idle) so first syllables never clip.
            bt.write_frame(&mixed, cfg.bt_rate, cfg.bt_gain);

            match cfg.mode {
                OutputMode::SpeakerOnly => {
                    delay_ring.clear();
                    station.close();
                }
                OutputMode::SpeakerAndStation => {
                    let target_ticks = ((cfg.station_delay_ms + TICK_MS / 2) / TICK_MS) as usize;
                    delay_ring.push_back((mixed, any_audio));
                    while delay_ring.len() > target_ticks + 1 {
                        delay_ring.pop_front();
                    }
                    if delay_ring.len() > target_ticks {
                        let (frame, had) = delay_ring.pop_front().unwrap();
                        station.write_frame(&frame, had);
                    } else if any_audio {
                        station.write_frame(&[0i16; FRAME_SAMPLES], true);
                    }
                }
            }
        } else {
            // No BT speaker active: immediate fallback to built-in Station speaker.
            bt.close();
            delay_ring.clear();
            station.write_frame(&mixed, any_audio);
        }

        // 4. Drift-free 20 ms pacing.
        let now = Instant::now();
        if next_tick > now {
            thread::sleep(next_tick - now);
            next_tick += TICK;
        } else if now.duration_since(next_tick) > Duration::from_millis(120) {
            next_tick = now + TICK;
        } else {
            next_tick += TICK;
        }
    }

    bt.close();
    station.close();
    for mut c in clients {
        c.send_done_ack();
    }
}

/// Entrypoint invoked by ALSA `type file` pipe:
/// `bt-speakers-mini1 pipe <sock_path> <bridge_exe> <rate> <channels> <format>`
pub fn run_pipe_client(args: &[String]) {
    let Some((sock_path, rest)) = args.split_first() else {
        return;
    };
    let Some((bridge_exe, rest)) = rest.split_first() else {
        return;
    };
    let rate = rest.first().map(String::as_str).unwrap_or("48000");
    let channels = rest.get(1).map(String::as_str).unwrap_or("2");
    let format = rest.get(2).map(String::as_str).unwrap_or("S16_LE");

    // If audio router is unavailable or format isn't S16_LE, fall back directly to built-in speaker.
    if format != "S16_LE" || !Path::new(sock_path).exists() {
        exec_station_fallback(bridge_exe, rate);
        return;
    }

    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        exec_station_fallback(bridge_exe, rate);
        return;
    };

    // Keep Unix socket buffer modest (~16 KB = ~85 ms) for responsive real-time pacing & interrupts.
    unsafe {
        let sndbuf: libc::c_int = 16384;
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&sndbuf as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }

    let header = format!("{rate} {channels} {format}\n");
    if stream.write_all(header.as_bytes()).is_err() {
        exec_station_fallback(bridge_exe, rate);
        return;
    }

    let stdin = io::stdin();
    let mut reader = BufReader::with_capacity(4096, stdin.lock());
    loop {
        let Ok(buf) = reader.fill_buf() else { break };
        if buf.is_empty() {
            break;
        }
        let n = buf.len();
        if stream.write_all(buf).is_err() {
            return;
        }
        reader.consume(n);
    }

    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(350)));
    let mut ack = [0u8; 1];
    let _ = stream.read(&mut ack);
}

fn exec_station_fallback(bridge_exe: &str, rate: &str) {
    let err = Command::new(bridge_exe)
        .args(["play", STATION_OUT_PCM, rate])
        .env(
            "LD_LIBRARY_PATH",
            "/system/vendor/quasar/libs:/system/workdir/lib:/usr/lib",
        )
        .exec();
    eprintln!("bt-speakers-mini1: fallback exec failed: {err}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perceptual_gain_curve_is_monotonic() {
        assert_eq!(pct_to_gain(0), 0.0);
        assert_eq!(pct_to_gain(100), 1.0);
        let g25 = pct_to_gain(25);
        let g50 = pct_to_gain(50);
        let g75 = pct_to_gain(75);
        assert!(0.0 < g25 && g25 < g50 && g50 < g75 && g75 < 1.0);
    }
}
