//! Low-overhead audio monitor for live clean mic level telemetry and sidetone routing.
//! Reads audio directly from ghelper-audio via PipeWire without creating virtual devices.

use crate::dsp::pipeline::AudioTelemetry;
use crate::dsp::spectrum::{FFT_SIZE, LiveSpectrumData, NUM_BANDS, SpectrumAnalyzer};
use anyhow::{Context, Result};
use libspa::sys as spa_sys;
use pipewire as pw;
use pw::properties::properties;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};

/// Detects physical hardware ADC clipping (>= 3 consecutive samples >= 0.999 or <= -0.999)
/// and digital limiting (peak >= 0.794 / -2.0 dBFS without hardware ADC clipping).
pub fn analyze_clipping(samples: &[f32]) -> (bool, bool) {
    let mut consecutive = 0;
    let mut hw_clip = false;
    let mut max_abs = 0.0f32;

    for &s in samples {
        let abs = s.abs();
        if abs > max_abs {
            max_abs = abs;
        }
        if s >= 0.999 || s <= -0.999 {
            consecutive += 1;
            if consecutive >= 3 {
                hw_clip = true;
            }
        } else {
            consecutive = 0;
        }
    }

    let digital_limit = !hw_clip && max_abs >= 0.794;
    (hw_clip, digital_limit)
}

// Match the 20 Hz TUI update rate. Keep the most recent FFT window in a
// fixed-size circular buffer rather than allocating/draining per audio block.
pub const TELEMETRY_HZ: u64 = 20;
const METER_HOP: usize = 48_000 / TELEMETRY_HZ as usize;

struct MonitorWindow {
    samples: [f32; FFT_SIZE],
    next: usize,
    elapsed: usize,
}

impl MonitorWindow {
    fn new() -> Self {
        Self {
            samples: [0.0; FFT_SIZE],
            next: 0,
            elapsed: 0,
        }
    }

    fn push(&mut self, sample: f32) -> bool {
        self.samples[self.next] = sample;
        self.next = (self.next + 1) % FFT_SIZE;
        self.elapsed += 1;
        if self.elapsed == METER_HOP {
            self.elapsed = 0;
            true
        } else {
            false
        }
    }

    fn copy_window(&self, dst: &mut [f32; FFT_SIZE]) {
        let tail = FFT_SIZE - self.next;
        dst[..tail].copy_from_slice(&self.samples[self.next..]);
        dst[tail..].copy_from_slice(&self.samples[..self.next]);
    }
}

pub struct MicMonitor {
    running: Arc<AtomicBool>,
    telemetry: Arc<RwLock<AudioTelemetry>>,
    spectrum: Arc<RwLock<LiveSpectrumData>>,
    worker: Option<JoinHandle<()>>,
}

impl MicMonitor {
    pub fn new(enabled: bool) -> Self {
        let running = Arc::new(AtomicBool::new(enabled));
        let telemetry = Arc::new(RwLock::new(AudioTelemetry::default()));
        let spectrum = Arc::new(RwLock::new(LiveSpectrumData::default()));

        let worker = if enabled {
            let run_clone = running.clone();
            let tele_clone = telemetry.clone();
            let spec_clone = spectrum.clone();
            thread::Builder::new()
                .name("micstudio-telemetry".into())
                .spawn(move || {
                    if let Err(e) = Self::run_stream(run_clone, tele_clone, spec_clone) {
                        eprintln!("[MicMonitor] run_stream error: {:#}", e);
                    }
                })
                .ok()
        } else {
            None
        };

        Self {
            running,
            telemetry,
            spectrum,
            worker,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if enabled {
            let needs_start = match &self.worker {
                None => true,
                Some(w) => w.is_finished(),
            };
            if needs_start {
                if let Some(w) = self.worker.take() {
                    let _ = w.join();
                }
                self.running.store(true, Ordering::SeqCst);
                let run_clone = self.running.clone();
                let tele_clone = self.telemetry.clone();
                let spec_clone = self.spectrum.clone();
                self.worker = thread::Builder::new()
                    .name("micstudio-telemetry".into())
                    .spawn(move || {
                        if let Err(e) = Self::run_stream(run_clone, tele_clone, spec_clone) {
                            eprintln!("[MicMonitor] run_stream error: {:#}", e);
                        }
                    })
                    .ok();
            }
        } else if !enabled && self.worker.is_some() {
            self.running.store(false, Ordering::SeqCst);
            if let Some(w) = self.worker.take() {
                let _ = w.join();
            }
            if let Ok(mut telemetry) = self.telemetry.write() {
                *telemetry = AudioTelemetry::default();
            }
            if let Ok(mut spectrum) = self.spectrum.write() {
                *spectrum = LiveSpectrumData::default();
            }
        }
    }

    pub fn restart(&mut self) {
        if self.worker.is_some() {
            self.set_enabled(false);
            self.set_enabled(true);
        }
    }

    pub fn get_telemetry(&self) -> AudioTelemetry {
        self.telemetry.read().map(|t| *t).unwrap_or_default()
    }

    pub fn get_spectrum(&self) -> LiveSpectrumData {
        self.spectrum.read().map(|s| s.clone()).unwrap_or_default()
    }

    fn run_stream(
        running: Arc<AtomicBool>,
        telemetry: Arc<RwLock<AudioTelemetry>>,
        spectrum: Arc<RwLock<LiveSpectrumData>>,
    ) -> Result<()> {
        pw::init();

        let mainloop =
            pw::main_loop::MainLoopRc::new(None).context("Failed to create PipeWire mainloop")?;
        let context = pw::context::ContextRc::new(&mainloop, None)
            .context("Failed to create PipeWire context")?;
        let core = context
            .connect_rc(None)
            .context("Failed to connect to PipeWire core")?;

        let capture_props = properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Communication",
            *pw::keys::TARGET_OBJECT => "ghelper-audio",
            *pw::keys::NODE_NAME => "micstudio-meter-capture",
            *pw::keys::NODE_DESCRIPTION => "MicStudio Audio Spectrum & Meter",
            *pw::keys::AUDIO_CHANNELS => "1",
            "audio.rate" => "48000",
            *pw::keys::NODE_AUTOCONNECT => "true",
            // Never capture a different microphone if the DSP source is absent.
            "node.dont-fallback" => "true",
            // Ignore stale stream-move metadata and wait for the named source
            // instead of having WirePlumber destroy the meter during a rescan.
            "node.dont-move" => "true",
            "node.linger" => "true",
        };

        let stream = pw::stream::StreamBox::new(&core, "micstudio-meter", capture_props)
            .context("Failed to create PipeWire meter stream")?;

        // Non-RT process and timer callbacks run serially on this same worker.
        // One preallocated latest-window mailbox coalesces delayed UI work.
        let mailbox = std::rc::Rc::new(std::cell::RefCell::new(
            None::<([f32; FFT_SIZE], bool, bool)>,
        ));
        let capture_mailbox = mailbox.clone();
        let analyzer = SpectrumAnalyzer::new(48000.0, NUM_BANDS);
        let mut window = MonitorWindow::new();
        let mut fft_input = [0.0; FFT_SIZE];
        let mut consecutive_clip = 0usize;
        let mut hw_clip_hold = 0usize;
        let mut digital_limit_hold = 0usize;

        let _listener = stream
            .add_local_listener::<()>()
            .process(move |stream, _| {
                if let Some(mut buffer) = stream.dequeue_buffer() {
                    let datas = buffer.datas_mut();
                    if datas.is_empty() {
                        return;
                    }
                    let chunk = datas[0].chunk();
                    let chunk_size = chunk.size() as usize;
                    let chunk_offset = chunk.offset() as usize;
                    if let Some(slice) = datas[0].data() {
                        let stride = std::mem::size_of::<f32>();
                        let Some(remaining) = slice.get(chunk_offset..) else {
                            return;
                        };
                        let valid_len = chunk_size.min(remaining.len());
                        let valid_slice = &remaining[..valid_len];
                        for bytes in valid_slice.chunks_exact(stride) {
                            let s = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                            let publish = window.push(s);

                            // Detect true physical ADC flat-topped clipping (>= 3 consecutive samples saturated at rails)
                            if s >= 0.999 || s <= -0.999 {
                                consecutive_clip += 1;
                                if consecutive_clip >= 3 {
                                    // 1.5s visual hold (72,000 samples @ 48kHz)
                                    hw_clip_hold = 72_000;
                                }
                            } else {
                                consecutive_clip = 0;
                            }

                            if hw_clip_hold > 0 {
                                hw_clip_hold -= 1;
                            }

                            // Detect digital peak limiting (-2.0 dBFS / 0.794 ceiling) without hardware saturation
                            if s.abs() >= 0.794 && hw_clip_hold == 0 {
                                // 0.8s visual hold (38,400 samples @ 48kHz)
                                digital_limit_hold = 38_400;
                            } else if digital_limit_hold > 0 {
                                digital_limit_hold -= 1;
                            }
                            if !publish {
                                continue;
                            }
                            window.copy_window(&mut fft_input);
                            *capture_mailbox.borrow_mut() =
                                Some((fft_input, hw_clip_hold > 0, digital_limit_hold > 0));
                        }
                    }
                }
            })
            .register()?;

        let mut audio_info = libspa::param::audio::AudioInfoRaw::new();
        audio_info.set_format(libspa::param::audio::AudioFormat::F32LE);
        audio_info.set_rate(48000);
        audio_info.set_channels(1);
        let mut position = [0; libspa::param::audio::MAX_CHANNELS];
        position[0] = spa_sys::SPA_AUDIO_CHANNEL_MONO;
        audio_info.set_position(position);

        let format_pod: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &pw::spa::pod::Value::Object(pw::spa::pod::Object {
                type_: spa_sys::SPA_TYPE_OBJECT_Format,
                id: spa_sys::SPA_PARAM_EnumFormat,
                properties: audio_info.into(),
            }),
        )
        .context("Failed to serialize format pod")?
        .0
        .into_inner();

        let pod =
            pw::spa::pod::Pod::from_bytes(&format_pod).context("Failed to parse format pod")?;

        let worker_state = std::cell::RefCell::new(analyzer);
        let loop_handle = mainloop.clone();
        let run_timer = running.clone();
        let timer = mainloop.loop_().add_timer(move |_| {
            if !run_timer.load(Ordering::Relaxed) {
                loop_handle.quit();
                return;
            }
            let Some((samples, clipped, limited)) = mailbox.borrow_mut().take() else {
                return;
            };
            let mut analyzer = worker_state.borrow_mut();
            let mut spec_data = analyzer.process(&samples);
            spec_data.hw_adc_clipped = clipped;
            spec_data.digital_limiting = limited;

            if let Ok(mut t) = telemetry.write() {
                t.input_rms_db = spec_data.rms_db;
                t.output_rms_db = spec_data.rms_db;
                t.peak_level = spec_data.peak_level;
                t.hw_adc_clipped = spec_data.hw_adc_clipped;
                t.digital_limiting = spec_data.digital_limiting;
                t.vad_probability = if spec_data.rms_db > -35.0 {
                    0.95
                } else if spec_data.rms_db > -50.0 {
                    0.50
                } else {
                    0.0
                };
            }

            if let Ok(mut sp) = spectrum.write() {
                *sp = spec_data;
            }
        });
        let period = std::time::Duration::from_millis(1000 / TELEMETRY_HZ);
        timer
            .update_timer(Some(period), Some(period))
            .into_result()?;

        let mut params = [pod];
        stream.connect(
            pw::spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )?;

        mainloop.run();
        running.store(false, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for MicMonitor {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_window_has_bounded_cadence_and_latest_samples() {
        let mut window = MonitorWindow::new();
        let mut output = [0.0; FFT_SIZE];
        let mut frames = 0;
        for i in 0..48_000 {
            if window.push(i as f32) {
                frames += 1;
                window.copy_window(&mut output);
                assert_eq!(output[FFT_SIZE - 1], i as f32);
                assert_eq!(output[0], (i + 1 - FFT_SIZE) as f32);
            }
        }
        assert_eq!(frames, TELEMETRY_HZ as usize);
    }
}
