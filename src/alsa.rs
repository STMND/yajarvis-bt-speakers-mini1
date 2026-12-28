//! ALSA runtime redirection for Yandex Station Mini 1 (YNDX-0004).
//!
//! Mini 1's /usr/share/alsa/alsa.conf loads /etc/asound.conf and then
//! /tmp/alsa/asoundrc (which defines pcm.dmixer, pcm.dmicarray, pcm.softvol,
//! and pcm.!default). Both YaJarvis (via mini1-pcm) and Quasar/Alice (via
//! GStreamer alsasink device=default) play to `default`, while microphones
//! capture from `dmicarray` (hw:0,2).
//!
//! We never modify flash/rootfs files. Instead, we generate a patched asoundrc
//! inside the plugin data directory and bind-mount it over /tmp/alsa/asoundrc
//! (plus bind-mount a stamped copy of alsa.conf over /usr/share/alsa/alsa.conf
//! so already-running processes re-read the ALSA config on next snd_pcm_open).
//! Unmounting restores the stock configuration atomically, and a reboot clears
//! all bind-mounts automatically.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

pub const AUDIO_SOCK: &str = "/tmp/bt-speakers-mini1-audio.sock";
pub const STATION_OUT_PCM: &str = "bt_station_out";
const ASOUNDRC_TARGET: &str = "/tmp/alsa/asoundrc";
const ALSA_CONF_TARGETS: [&str; 2] = ["/usr/share/alsa/alsa.conf", "/tmp/alsa/alsa.conf"];
const STAMP: &str = "# bt-speakers-mini1";
const ASOUNDRC_COPY: &str = "asoundrc.mounted";
const ALSA_CONF_COPY: &str = "alsa.conf.mounted";

fn is_safe_shell_path(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
}

/// Render a Station Mini 1 `/tmp/alsa/asoundrc` replacement that:
/// - Preserves `dmixer`, `dmicarray`, `device_pdm`, `mv_audio`, `softvol`, `ctl.dmixer` untouched.
/// - Exposes `pcm.bt_station_out` -> `plug -> softvol(Master) -> dmixer` for built-in speaker playback.
/// - Routes `pcm.!default` playback -> `plug -> asym(bt_speakers_pipe, hw:0,0)` where
///   `bt_speakers_pipe` feeds raw PCM into our plugin router, with an automatic shell fallback
///   to `bridge play bt_station_out %r` if the plugin binary or router is unavailable.
pub fn render_asoundrc(plugin_exe: &str, bridge_exe: &str, sock_path: &str) -> Option<String> {
    if !is_safe_shell_path(plugin_exe)
        || !is_safe_shell_path(bridge_exe)
        || !is_safe_shell_path(sock_path)
    {
        return None;
    }
    Some(format!(
        "{STAMP}: Yandex Station Mini 1 ALSA routing (no rootfs changes)
</tmp/alsa/dmixer.conf>
</tmp/alsa/dmicarray.conf>

defaults.pcm.rate_converter \"samplerate\"

pcm.device_pdm {{
    type hw
    card 0
    device 2
    rate 48000
    channels 8
    format S32_LE
}}

pcm.mv_audio {{
    type hw
    card 0
    device 0
}}

pcm_slave.mv_rate {{
    pcm mv_audio
    rate 44100
}}

pcm.rate_convert {{
    type rate
    slave mv_rate
}}

pcm.bt_station_softvol {{
    type softvol
    slave.pcm \"dmixer\"
    control {{
        name \"Master\"
        card 0
    }}
    min_dB -60.0
    max_dB 0.0
    resolution 33
}}

pcm.{STATION_OUT_PCM} {{
    type plug
    slave.pcm \"bt_station_softvol\"
}}

pcm.bt_speakers_null {{
    type null
}}

pcm.bt_speakers_pipe {{
    type file
    slave.pcm \"bt_speakers_null\"
    file \"|if [ -x {plugin_exe} ]; then exec {plugin_exe} pipe {sock_path} {bridge_exe} %r %c %f; else exec env LD_LIBRARY_PATH=/system/vendor/quasar/libs:/system/workdir/lib {bridge_exe} play {STATION_OUT_PCM} %r; fi\"
    format raw
}}

pcm.bt_speakers_fmt {{
    type plug
    slave {{
        pcm \"bt_speakers_pipe\"
        format S16_LE
        channels 2
    }}
}}

pcm.asymed {{
    type asym
    playback.pcm \"bt_speakers_fmt\"
    capture.pcm \"hw:0,0\"
}}

pcm.softvol {{
    type softvol
    slave.pcm \"dmixer\"
    control {{
        name \"Master\"
        card 0
    }}
    min_dB -60.0
    max_dB 0.0
    resolution 33
}}

pcm.!default {{
    type plug
    slave.pcm \"asymed\"
}}

ctl.dmixer {{
    type hw
    card 0
}}
"
    ))
}

async fn run_cmd(bin: &str, args: &[&str]) -> Result<(), String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .kill_on_drop(true);
    match timeout(Duration::from_secs(4), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => Err(format!(
            "{bin} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Ok(Err(e)) => Err(format!("{bin}: {e}")),
        Err(_) => Err(format!("{bin}: timeout")),
    }
}

async fn probe_device(bridge_exe: &Path, dev: &str) -> Result<(), String> {
    let mut cmd = Command::new(bridge_exe);
    cmd.args(["probe", dev])
        .env(
            "LD_LIBRARY_PATH",
            "/system/vendor/quasar/libs:/system/workdir/lib:/usr/lib",
        )
        .kill_on_drop(true);
    match timeout(Duration::from_secs(4), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => Err(format!(
            "probe {dev}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Ok(Err(e)) => Err(format!("probe {dev}: {e}")),
        Err(_) => Err(format!("probe {dev}: timeout")),
    }
}

fn is_stamped(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|t| t.contains(STAMP))
}

fn is_mountpoint(target: &str) -> bool {
    let canon = fs::canonicalize(target)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| target.to_owned());
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    mounts.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|mp| mp == target || mp == canon)
    })
}

/// Bind-mount our patched ALSA config over `/tmp/alsa/asoundrc` and validate
/// both `bt_station_out` and `default` before returning `Ok`.
pub async fn enable(data_dir: &Path, bridge_exe: &Path) -> Result<(), String> {
    let plugin_exe = std::env::current_exe()
        .map_err(|e| format!("current_exe: {e}"))?
        .to_string_lossy()
        .into_owned();
    let bridge_str = bridge_exe.to_string_lossy().into_owned();
    let rendered = render_asoundrc(&plugin_exe, &bridge_str, AUDIO_SOCK)
        .ok_or_else(|| "небезопасные символы в пути плагина для ALSA".to_owned())?;

    let target_asoundrc = Path::new(ASOUNDRC_TARGET);
    if !target_asoundrc.exists() {
        return Err(format!("файл {ASOUNDRC_TARGET} не найден (это не Станция Мини 1?)"));
    }

    if is_stamped(target_asoundrc)
        && fs::read_to_string(target_asoundrc).is_ok_and(|t| t == rendered)
    {
        // Already mounted with the exact same paths.
        return Ok(());
    }

    disable().await;

    let asoundrc_copy = data_dir.join(ASOUNDRC_COPY);
    fs::write(&asoundrc_copy, &rendered).map_err(|e| format!("write {ASOUNDRC_COPY}: {e}"))?;

    run_cmd(
        "/bin/mount",
        &[
            "-o",
            "bind",
            &asoundrc_copy.to_string_lossy(),
            ASOUNDRC_TARGET,
        ],
    )
    .await?;

    // Bind-mount a stamped copy of alsa.conf so long-lived processes (e.g. Quasar maind)
    // notice the config file change and reload /tmp/alsa/asoundrc on next snd_pcm_open.
    let alsa_conf_copy = data_dir.join(ALSA_CONF_COPY);
    let mut wrote_conf = false;
    for target in ALSA_CONF_TARGETS {
        let p = Path::new(target);
        if !p.exists() || is_mountpoint(target) {
            continue;
        }
        if !wrote_conf {
            if let Ok(orig) = fs::read_to_string(p) {
                let stamped = format!("{orig}\n{STAMP}\n");
                if fs::write(&alsa_conf_copy, stamped).is_ok() {
                    wrote_conf = true;
                }
            }
        }
        if wrote_conf {
            let _ = run_cmd(
                "/bin/mount",
                &["-o", "bind", &alsa_conf_copy.to_string_lossy(), target],
            )
            .await;
        }
    }

    // Validate both built-in speaker bypass and redirected default PCM.
    if let Err(e) = probe_device(bridge_exe, STATION_OUT_PCM).await {
        disable().await;
        return Err(e);
    }
    if let Err(e) = probe_device(bridge_exe, "default").await {
        disable().await;
        return Err(e);
    }
    Ok(())
}

/// Synchronous unmount for `Plugin::stop()`, guaranteed to finish well inside jarvisd's shutdown window.
pub fn disable_sync() {
    let mut targets: Vec<PathBuf> = vec![PathBuf::from(ASOUNDRC_TARGET)];
    for t in ALSA_CONF_TARGETS {
        targets.push(PathBuf::from(t));
    }
    for target in targets {
        let t_str = target.to_string_lossy().into_owned();
        for _ in 0..3 {
            if !is_stamped(&target) && !is_mountpoint(&t_str) {
                break;
            }
            let status = std::process::Command::new("/bin/umount")
                .arg(&t_str)
                .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
                .status();
            if !matches!(status, Ok(s) if s.success()) {
                break;
            }
        }
    }
}

/// Remove all ALSA bind-mounts and restore the stock Station Mini 1 audio setup.
pub async fn disable() {
    let mut targets: Vec<PathBuf> = vec![PathBuf::from(ASOUNDRC_TARGET)];
    for t in ALSA_CONF_TARGETS {
        targets.push(PathBuf::from(t));
    }
    for target in targets {
        let t_str = target.to_string_lossy().into_owned();
        for _ in 0..3 {
            if !is_stamped(&target) && !is_mountpoint(&t_str) {
                break;
            }
            if let Err(e) = run_cmd("/bin/umount", &[&t_str]).await {
                eprintln!("bt-speakers-mini1: umount {t_str}: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_mini1_asoundrc() {
        let cfg = render_asoundrc(
            "/data/opt/jarvisd/plugins/bt-speakers-mini1/bt-speakers-mini1",
            "/data/opt/jarvisd/plugins-data/bt-speakers-mini1/mini1-bsa-bridge",
            AUDIO_SOCK,
        )
        .expect("should render");
        assert!(cfg.contains("</tmp/alsa/dmixer.conf>"));
        assert!(cfg.contains("</tmp/alsa/dmicarray.conf>"));
        assert!(cfg.contains("pcm.device_pdm"));
        assert!(cfg.contains("pcm.bt_station_out"));
        assert!(cfg.contains("pcm.!default"));
        assert!(cfg.contains("type file"));
        assert!(cfg.contains("bt_speakers_pipe"));
        assert!(cfg.contains("format S16_LE"));
        let open = cfg.matches('{').count();
        let close = cfg.matches('}').count();
        assert_eq!(open, close, "unbalanced braces");
    }

    #[test]
    fn rejects_shell_metacharacters_in_paths() {
        assert!(render_asoundrc("/tmp/a b", "/tmp/b", AUDIO_SOCK).is_none());
        assert!(render_asoundrc("/tmp/$(id)", "/tmp/b", AUDIO_SOCK).is_none());
        assert!(render_asoundrc("/tmp/a;rm", "/tmp/b", AUDIO_SOCK).is_none());
    }
}
