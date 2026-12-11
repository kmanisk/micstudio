//! MicStudio clean microphone noise, gate, and level settings persistence.
//! Manages versioned settings at ~/.config/micstudio/settings.toml.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const SETTINGS_VERSION: u32 = 3;

fn default_schema_version() -> u32 {
    SETTINGS_VERSION
}

fn default_dpdfnet_attenuation() -> f32 {
    45.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanMicSettings {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,

    // Primary live controls
    #[serde(default = "default_dpdfnet_attenuation")]
    pub dpdfnet_attenuation_db: f32, // 0.0 to 100.0 (dB)
    #[serde(default)]
    pub output_gain_db: f32, // -24.0 to +12.0 (dB)
    #[serde(default)]
    pub quiet_voice_boost_enabled: bool,
    #[serde(default)]
    pub quiet_voice_boost_db: f32, // 0.0 to +10.0 (dB)
    #[serde(default)]
    pub hear_voice: bool, // Sidetone / live mic monitor
    #[serde(default)]
    pub meter_enabled: bool, // Live level meter in TUI

    // Legacy fields preserved for TOML compatibility
    #[serde(default)]
    pub rnnoise_enabled: bool,
    #[serde(default)]
    pub denoise_blend: f32,
    #[serde(default)]
    pub gate_enabled: bool,
    #[serde(default)]
    pub gate_aggressiveness: f32,
    #[serde(default)]
    pub silence_attenuation: f32,
    #[serde(default)]
    pub hangover_ms: u32,
    #[serde(default)]
    pub telemetry_enabled: bool,
    #[serde(default)]
    pub create_virtual_device: bool,
    #[serde(default)]
    pub virtual_device_name: String,
}

impl Default for CleanMicSettings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_VERSION,
            dpdfnet_attenuation_db: 45.0,
            output_gain_db: 4.5,
            quiet_voice_boost_enabled: true,
            quiet_voice_boost_db: 4.0,
            hear_voice: false,
            meter_enabled: false,
            rnnoise_enabled: true,
            denoise_blend: 100.0,
            gate_enabled: true,
            gate_aggressiveness: 35.0,
            silence_attenuation: -36.0,
            hangover_ms: 500,
            telemetry_enabled: false,
            create_virtual_device: false,
            virtual_device_name: "MicStudio Studio Source".to_string(),
        }
    }
}

impl CleanMicSettings {
    pub fn config_path() -> Result<PathBuf> {
        let home = std::env::var("HOME").context("HOME env var not set")?;
        Ok(PathBuf::from(home).join(".config/micstudio/settings.toml"))
    }

    pub fn load() -> Self {
        match Self::config_path().and_then(|p| fs::read_to_string(&p).context("Read failed")) {
            Ok(content) => match toml::from_str::<CleanMicSettings>(&content) {
                Ok(mut s) => {
                    s.validate_clamp();
                    s
                }
                Err(_) => {
                    let s = Self::default();
                    let _ = s.save();
                    s
                }
            },
            Err(_) => {
                let s = Self::default();
                let _ = s.save();
                s
            }
        }
    }

    pub fn validate_clamp(&mut self) {
        self.schema_version = SETTINGS_VERSION;
        self.dpdfnet_attenuation_db = self.dpdfnet_attenuation_db.clamp(0.0, 100.0);
        self.output_gain_db = self.output_gain_db.clamp(-24.0, 12.0);
        self.quiet_voice_boost_db = self.quiet_voice_boost_db.clamp(0.0, 10.0);
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context("Failed to create micstudio config dir")?;
        }
        let serialized = toml::to_string_pretty(self).context("Failed to serialize settings")?;
        let tmp_path = path.with_extension("toml.tmp");
        fs::write(&tmp_path, serialized).context("Failed to write temporary settings")?;
        fs::rename(&tmp_path, &path).context("Failed to atomically commit settings")?;
        Ok(())
    }

    /// Live apply: update DPDFNet attenuation, quiet speech leveling, and output gain directly via PipeWire pw-cli Props
    pub fn apply_dsp_params(&self) -> Result<()> {
        let manager = crate::presets::PresetManager::new()?;
        let preset = manager
            .find_preset(manager.active_preset_name())
            .context("Saved active preset missing")?;
        apply_live_preset(&preset, self)
    }

    /// Reset capture.ghelper-audio compressor to factory baseline (-12 dBFS threshold, +3 dB makeup).
    /// Used when applying creative FX presets to guarantee creative FX never inherit extra quiet boost or compression.
    pub fn reset_clean_compressor_baseline() -> Result<()> {
        let capture_id = match get_node_id("capture.ghelper-audio")? {
            Some(id) => id,
            None => anyhow::bail!("MicStudio capture node missing"),
        };
        let cfg = Self::load();
        let atten = cfg.dpdfnet_attenuation_db.clamp(0.0, 100.0);
        let linear_gain = 10.0f32.powf(cfg.output_gain_db / 20.0);

        let props_payload = format!(
            "{{ params = [ \"dpdfnet:Attenuation Limit (dB)\" {:.1}, \"limiter:Input gain (G)\" {:.4}, \"limiter:Output gain (G)\" 1.0000, \"compressor:Attack threshold (G)\" 0.251189, \"compressor:Makeup gain (G)\" 1.000000, \"compressor:Attack time (ms)\" 5.0, \"compressor:Hold time (ms)\" 120.0, \"compressor:Release time (ms)\" 500.0, \"compressor:Ratio\" 2.5 ] }}",
            atten, linear_gain
        );

        let output = Command::new("pw-cli")
            .args(["s", &capture_id, "Props", &props_payload])
            .output()
            .context("Failed to invoke pw-cli")?;
        if !output.status.success() || !output.stderr.is_empty() {
            anyhow::bail!(
                "MicStudio DSP update failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        Ok(())
    }

    /// Full apply: DSP parameters + sidetone routing state
    pub fn apply_to_pipewire(&self) -> Result<()> {
        self.apply_dsp_params()?;
        Self::sync_hear_voice(self.hear_voice)
    }

    fn is_physically_speaker(default_sink: &str) -> bool {
        if default_sink.is_empty() {
            return false;
        }
        let lower_sink = default_sink.to_lowercase();
        let mut is_headphone = lower_sink.contains("headphone")
            || lower_sink.contains("headset")
            || lower_sink.contains("bluez");

        // If it's an ALSA sink (e.g. analog-stereo), query its active port to distinguish 3.5mm wired headphones from built-in speakers
        if !is_headphone {
            if let Ok(pactl_sinks) = Command::new("pactl").args(["list", "sinks"]).output() {
                let stdout_str = String::from_utf8_lossy(&pactl_sinks.stdout);
                let mut current_sink_matches = false;
                for line in stdout_str.lines() {
                    let trimmed = line.trim();
                    if trimmed.starts_with("Name: ") {
                        let name = trimmed.trim_start_matches("Name: ").trim();
                        current_sink_matches = name == default_sink;
                    } else if current_sink_matches && trimmed.starts_with("Active Port: ") {
                        let port = trimmed
                            .trim_start_matches("Active Port: ")
                            .trim()
                            .to_lowercase();
                        if port.contains("headphone") || port.contains("headset") {
                            is_headphone = true;
                        }
                        break;
                    }
                }
            }
        }

        let is_speaker = lower_sink.contains("speaker")
            || lower_sink.contains("peace_gaming")
            || (lower_sink.contains("analog-stereo") && !is_headphone);

        is_speaker && !is_headphone
    }

    pub fn sync_hear_voice(enable: bool) -> Result<()> {
        // Serialize concurrent TUI and CLI reconciliation. The session lock
        // contains no data and is released automatically when the caller exits.
        let _lock = if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let file = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(PathBuf::from(runtime).join("micstudio-sidetone.lock"))?;
            file.lock()
                .context("Could not acquire sidetone route lock")?;
            Some(file)
        } else {
            None
        };
        // All outputs use exactly one owned, clock-adapted stream. Remove
        // historical direct links without touching application capture links.
        let existing = sidetone_modules();
        if !enable {
            disconnect_monitor_links("ghelper-audio:capture_MONO");
            disconnect_monitor_links("ghelper-audio-fx:capture_MONO");
            if let Ok(modules) = existing {
                for (id, _) in modules {
                    pulse_command(&["unload-module", &id])?;
                }
            }
            return Ok(());
        }
        let target = pulse_command(&["get-default-sink"])?;
        let target = target.trim();
        anyhow::ensure!(!target.is_empty(), "No monitoring output available");
        let speaker = Self::is_physically_speaker(target);
        // Clock-adapted buffering measured on the native ALSA and A2DP routes.
        let latency = monitor_latency_arg(target);
        let modules = existing?;
        let level = if speaker { "46396" } else { "65536" };
        if modules.len() == 1
            && loopback_targets(&modules[0].1, target)
            && modules[0].1.split_whitespace().any(|arg| arg == latency)
        {
            let inputs = pulse_command(&["list", "sink-inputs"])?;
            let streams = tagged_monitor_inputs(&inputs);
            if streams.len() == 1 {
                // pactl treats a leading minus sign as a *relative* change.
                // Numeric PulseAudio volume is absolute. Never accumulate attenuation.
                let marker = format!("Sink Input #{}\n", streams[0]);
                let block = inputs
                    .split(&marker)
                    .nth(1)
                    .unwrap_or("")
                    .split("Sink Input #")
                    .next()
                    .unwrap_or("");
                let current = block
                    .lines()
                    .find(|line| line.trim_start().starts_with("Volume:"))
                    .and_then(|line| line.split(':').nth(2))
                    .and_then(|part| part.split_whitespace().next());
                if current != Some(level) {
                    pulse_command(&["set-sink-input-volume", &streams[0], level])?;
                }
                return Ok(());
            }
        }
        disconnect_monitor_links("ghelper-audio:capture_MONO");
        disconnect_monitor_links("ghelper-audio-fx:capture_MONO");
        for (id, _) in modules {
            pulse_command(&["unload-module", &id])?;
        }
        let sink = format!("sink={target}");
        let id = pulse_command(&[
            "load-module",
            "module-loopback",
            "source=ghelper-audio",
            &sink,
            latency,
            "rate=48000",
            "channels=1",
            "channel_map=mono",
            "source_dont_move=true",
            "sink_dont_move=true",
            "sink_input_properties=application.name=MicStudio-Sidetone",
            "source_output_properties=application.name=MicStudio-Sidetone",
        ])?;
        // Set playback gain only, never the public recording source or system
        // speaker volume. Acoustic feedback remains possible on open speakers.
        let result = (|| -> Result<()> {
            for _ in 0..10 {
                let inputs = pulse_command(&["list", "sink-inputs"])?;
                let streams = tagged_monitor_inputs(&inputs);
                if !streams.is_empty() {
                    for stream in streams {
                        pulse_command(&["--", "set-sink-input-volume", &stream, level])?;
                    }
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            anyhow::bail!("Monitor stream did not appear")
        })();
        if result.is_err() {
            let _ = pulse_command(&["unload-module", id.trim()]);
        }
        result
    }
}

const SIDETONE_TAG: &str = "application.name=MicStudio-Sidetone";

fn pulse_command(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl")
        .args(args)
        .output()
        .context("Failed to invoke pactl")?;
    anyhow::ensure!(
        out.status.success(),
        "pactl {} failed: {}",
        args.first().unwrap_or(&""),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout).context("Invalid pactl output")?)
}

fn monitor_latency_arg(target: &str) -> &'static str {
    if target.starts_with("bluez_output.") {
        "latency_msec=40"
    } else {
        "latency_msec=20"
    }
}

fn loopback_targets(args: &str, target: &str) -> bool {
    args.split_whitespace()
        .any(|arg| arg == format!("sink={target}"))
}

fn tagged_monitor_inputs(raw: &str) -> Vec<String> {
    raw.split("Sink Input #")
        .skip(1)
        .filter_map(|block| {
            let id = block.lines().next()?.trim();
            if id.parse::<u32>().is_ok()
                && block
                    .lines()
                    .any(|line| line.trim() == "application.name = \"MicStudio-Sidetone\"")
            {
                Some(id.to_owned())
            } else {
                None
            }
        })
        .collect()
}

fn sidetone_modules() -> Result<Vec<(String, String)>> {
    // PipeWire 1.6 pactl JSON module listings omit numeric IDs. The
    // tab-separated short listing contains the actual unloadable module ID.
    let raw = pulse_command(&["list", "short", "modules"])?;
    Ok(parse_sidetone_modules(&raw))
}

fn parse_sidetone_modules(raw: &str) -> Vec<(String, String)> {
    raw.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(4, '\t');
            let id = fields.next()?;
            if fields.next()? != "module-loopback" || id.parse::<u32>().is_err() {
                return None;
            }
            let args = fields.next()?;
            if !args
                .split_whitespace()
                .any(|a| a == format!("sink_input_properties={SIDETONE_TAG}"))
                || !args.split_whitespace().any(|a| a == "source=ghelper-audio")
            {
                return None;
            }
            Some((id.to_owned(), args.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod sidetone_tests {
    use super::*;
    #[test]
    fn only_tagged_monitor_playback_is_selected() {
        let raw = "Sink Input #10\n\tProperties:\n\t\tapplication.name = \"MicStudio-Sidetone\"\nSink Input #11\n\t\tapplication.name = \"Brave\"\n";
        assert_eq!(tagged_monitor_inputs(raw), vec!["10".to_owned()]);
    }

    #[test]
    fn only_owned_loopbacks_are_selected() {
        let listing = "536870917\tmodule-loopback\tsource=ghelper-audio sink=bluez_output.test sink_input_properties=application.name=MicStudio-Sidetone\t\n536870918\tmodule-loopback\tsource=other sink=bluez_output.test sink_input_properties=application.name=MicStudio-Sidetone\t\n2\tmodule-loopback\tsource=ghelper-audio sink=other\t";
        let modules = parse_sidetone_modules(listing);
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].0, "536870917");
    }

    #[test]
    fn loopback_target_matches_exact_sink() {
        let args = "source=ghelper-audio sink=bluez_output.test.1 latency_msec=100";
        assert!(loopback_targets(args, "bluez_output.test.1"));
        assert!(!loopback_targets(args, "bluez_output.test"));
        assert!(!loopback_targets(args, "bluez_output.test.10"));
    }
}

pub fn is_voice_fx_active() -> bool {
    if let Ok(mgr) = crate::presets::PresetManager::new() {
        return !mgr
            .active_preset_name()
            .eq_ignore_ascii_case("Natural Clean");
    }
    false
}

pub fn disconnect_monitor_links(source_port: &str) {
    if let Ok(out) = Command::new("pw-link").arg("-l").output() {
        let text = String::from_utf8_lossy(&out.stdout);
        let mut cur_port = String::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if line.starts_with(' ') && line.contains("|->") {
                if cur_port == source_port {
                    if let Some(target) = line.split("|->").nth(1) {
                        let target_clean = target.trim();
                        // Only disconnect sidetone playback destinations (sinks/headphones), NEVER recording/meter streams
                        if target_clean.contains("playback_") {
                            let _ = Command::new("pw-link")
                                .args(["-d", source_port, target_clean])
                                .output();
                        }
                    }
                }
            } else if line.starts_with(' ') && line.contains("|<-") {
                if let Some(src) = line.split("|<-").nth(1) {
                    if src.trim() == source_port {
                        // Only disconnect if destination port is a playback sink, NEVER meter/recording inputs
                        if cur_port.contains("playback_") {
                            let _ = Command::new("pw-link")
                                .args(["-d", source_port, &cur_port])
                                .output();
                        }
                    }
                }
            } else if !line.starts_with(' ') {
                // Header line: port name (unindented)
                cur_port = trimmed.to_string();
            }
        }
    }
}

/// Ensures the live meter and spectrograph input is linked to ghelper-audio
pub fn ensure_meter_linked() {
    let _ = Command::new("pw-link")
        .args([
            "ghelper-audio:capture_MONO",
            "micstudio-meter-capture:input_MONO",
        ])
        .output();
}

/// Query only the requested node; do not parse every object's DSP properties.
pub fn get_node_id(node_name: &str) -> Result<Option<String>> {
    let output = Command::new("pw-dump")
        .arg(node_name)
        .output()
        .context("Failed to run pw-dump")?;
    if !output.status.success() {
        anyhow::bail!(
            "pw-dump failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // PipeWire returns successful, empty output for an unmatched object name.
    if output.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let nodes: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("Invalid pw-dump JSON")?;
    let nodes = nodes.as_array().context("Expected PipeWire object array")?;
    Ok(nodes.iter().find_map(|item| {
        let props = item.get("info")?.get("props")?;
        if props.get("node.name")?.as_str()? != node_name {
            return None;
        }
        Some(item.get("id")?.as_u64()?.to_string())
    }))
}

// pw-cli can exit successfully even when a remote node rejected or ignored a
// control. Verify the named DSP properties, not just subprocess creation.
fn read_props(
    raw: &[u8],
    id: &str,
) -> Result<std::collections::HashMap<String, serde_json::Value>> {
    let objects: serde_json::Value = serde_json::from_slice(raw).context("Invalid DSP readback")?;
    let node = objects
        .as_array()
        .context("Expected DSP object array")?
        .iter()
        .find(|n| {
            n["id"].as_u64().map(|v| v.to_string()).as_deref() == Some(id)
                && n["info"]["props"]["node.name"].as_str() == Some("capture.ghelper-audio")
        })
        .context("MicStudio capture node disappeared during update")?;
    let props = node["info"]["params"]["Props"]
        .as_array()
        .context("Missing DSP properties")?;
    let mut values = std::collections::HashMap::new();
    for prop in props {
        if let Some(params) = prop["params"].as_array() {
            for pair in params.chunks_exact(2) {
                if let Some(key) = pair[0].as_str() {
                    values.insert(key.to_owned(), pair[1].clone());
                }
            }
        }
    }
    Ok(values)
}

fn verify_props(payload: &str, raw: &[u8], id: &str) -> Result<()> {
    let values = read_props(raw, id)?;
    // The internally generated payload consists solely of quoted control names
    // and scalar numeric/boolean values.
    let mut parts = payload.split('"');
    let _ = parts.next();
    let mut count = 0;
    while let Some(key) = parts.next() {
        let value = parts.next().context("Malformed DSP payload")?;
        let expected = value
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == ',' || c == ']')
            .next()
            .context("Missing DSP control value")?;
        let actual = values
            .get(key)
            .with_context(|| format!("DSP control missing: {key}"))?;
        let matches = if let Ok(v) = expected.parse::<bool>() {
            actual.as_bool() == Some(v)
        } else {
            let v = expected
                .parse::<f64>()
                .context("Invalid DSP control value")?;
            actual
                .as_f64()
                .is_some_and(|a| (a - v).abs() <= 0.00001_f64.max(v.abs() * 0.000002))
        };
        anyhow::ensure!(
            matches,
            "DSP rejected {key}: expected {expected}, read back {actual}"
        );
        count += 1;
    }
    anyhow::ensure!(count > 0, "Empty DSP update");
    Ok(())
}

pub fn apply_live_preset(preset: &crate::presets::Preset, cfg: &CleanMicSettings) -> Result<()> {
    apply_live_preset_then(preset, cfg, || Ok(()))
}

/// Capture the exact current controls (including unsaved live tweaks).
/// Restore them if any subsequent step in the live transaction fails.
pub(crate) fn apply_live_preset_then(
    preset: &crate::presets::Preset,
    cfg: &CleanMicSettings,
    after: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let id = get_node_id("capture.ghelper-audio")?
        .context("MicStudio capture node missing; check PipeWire filter-chain and journal")?;
    let payload = preset.build_props_payload_with_clean(cfg);
    let raw = Command::new("pw-dump")
        .arg("capture.ghelper-audio")
        .output()?;
    anyhow::ensure!(raw.status.success(), "Cannot snapshot current DSP controls");
    let values = read_props(&raw.stdout, &id)?;
    let mut rollback = String::from("{ params = [ ");
    for key in payload.split('"').skip(1).step_by(2) {
        let value = values
            .get(key)
            .with_context(|| format!("Cannot snapshot DSP control: {key}"))?;
        anyhow::ensure!(
            value.is_number() || value.is_boolean(),
            "Invalid DSP snapshot: {key}"
        );
        rollback.push_str(&format!("\"{key}\" {value}, "));
    }
    rollback.push_str("] }");
    if let Err(error) = write_verified_props(&id, &payload).and_then(|_| after()) {
        // Avoid issuing a redundant write if the failed update never took effect.
        let already_restored = Command::new("pw-dump")
            .arg("capture.ghelper-audio")
            .output()
            .ok()
            .is_some_and(|r| r.status.success() && verify_props(&rollback, &r.stdout, &id).is_ok());
        if !already_restored {
            // Do not write to an ID that may have been reused after a graph restart.
            let current = get_node_id("capture.ghelper-audio");
            if !matches!(current, Ok(Some(ref current_id)) if current_id == &id) {
                anyhow::bail!("{error:#}; DSP rollback unavailable: capture node changed");
            }
            if let Err(restore) = write_verified_props(&id, &rollback) {
                anyhow::bail!("{error:#}; DSP rollback failed: {restore:#}");
            }
        }
        return Err(error.context("DSP transaction failed; previous controls restored"));
    }
    Ok(())
}

fn write_verified_props(id: &str, payload: &str) -> Result<()> {
    let output = Command::new("pw-cli")
        .args(["s", id, "Props", payload])
        .output()
        .context("Failed to invoke pw-cli")?;
    if !output.status.success() || !output.stderr.is_empty() {
        anyhow::bail!(
            "MicStudio DSP update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // Readback is asynchronous on some PipeWire graphs. Bound retry work and
    // never publish success if the observed properties do not match.
    let mut last = anyhow::anyhow!("No DSP readback");
    for attempt in 0..3 {
        let read = Command::new("pw-dump")
            .arg("capture.ghelper-audio")
            .output()
            .context("Failed to invoke pw-dump for verification")?;
        anyhow::ensure!(
            read.status.success(),
            "DSP readback failed: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        match verify_props(payload, &read.stdout, id) {
            Ok(()) => return Ok(()),
            Err(err) => last = err,
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    Err(last).context("MicStudio DSP update not verified")
}

/// Dynamically parse 40-mic.conf to list the ordered filter graph stages
pub fn parse_dynamic_stages() -> Vec<String> {
    let home = match std::env::var("HOME") {
        Ok(h) => h,
        Err(_) => return fallback_stages(),
    };
    let conf_path = PathBuf::from(home).join(".config/pipewire/pipewire.conf.d/40-mic.conf");
    let content = match fs::read_to_string(&conf_path) {
        Ok(c) => c,
        Err(_) => return fallback_stages(),
    };

    let mut stages = Vec::new();
    let mut saw_eq = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if let Some(pos) = trimmed.find("name") {
            let rest = &trimmed[pos + 4..];
            if let Some(eq_pos) = rest.find('=') {
                let val_part = rest[eq_pos + 1..].trim();
                let name = val_part
                    .trim_matches(|c| c == '"' || c == '\'' || c == ' ' || c == '\t' || c == '{')
                    .split_whitespace()
                    .next()
                    .unwrap_or("");

                if name.starts_with("capture") || name.starts_with("ghelper") || name.is_empty() {
                    continue;
                }

                if name.starts_with("eq_") {
                    if !saw_eq {
                        stages.push("9-Band EQ".to_string());
                        saw_eq = true;
                    }
                } else if name == "hpf_70" {
                    stages.push("70Hz HPF".to_string());
                } else if name == "dpdfnet" {
                    stages.push("DPDFNet Denoise".to_string());
                } else if name == "dpdfnet_latency" {
                    // skip latency compensation node for display brevity
                } else if name == "compressor" {
                    stages.push("LSP Compressor".to_string());
                } else if name == "limiter" {
                    stages.push("Peak Limiter".to_string());
                } else {
                    stages.push(name.to_string());
                }
            }
        }
    }

    if stages.is_empty() {
        fallback_stages()
    } else {
        stages
    }
}

fn fallback_stages() -> Vec<String> {
    vec![
        "70Hz HPF".into(),
        "DPDFNet Denoise".into(),
        "9-Band EQ".into(),
        "LSP Compressor".into(),
        "Peak Limiter".into(),
    ]
}

#[cfg(test)]
mod dsp_readback_tests {
    use super::*;

    #[test]
    fn rejects_missing_node_and_ignored_control() {
        let payload = r#"{ params = [ "gain" 1.5, "bypass" true ] }"#;
        let raw = |gain| {
            format!(
                r#"[{{"id":42,"info":{{"props":{{"node.name":"capture.ghelper-audio"}},"params":{{"Props":[{{"params":["gain",{},"bypass",true]}}]}}}}}}]"#,
                gain
            )
        };
        assert!(verify_props(payload, b"[]", "42").is_err());
        assert!(verify_props(payload, raw(1.0).as_bytes(), "42").is_err());
        assert!(verify_props(payload, raw(1.5).as_bytes(), "43").is_err());
        assert!(verify_props(payload, raw(1.5).as_bytes(), "42").is_ok());
    }
}
