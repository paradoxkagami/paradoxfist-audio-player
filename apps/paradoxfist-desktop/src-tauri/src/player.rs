use ringbuf::traits::{Observer, Producer, Split};
use ringbuf::HeapRb;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use paradoxfist_decode::pcm::PcmInfo;
use paradoxfist_decode::{DsdReader, PcmDecoder};
use paradoxfist_dsp::dsd_to_pcm::DsdToPcm;
use paradoxfist_dsp::{DspChain, DspSettings};
use paradoxfist_library::scanner::{extract_cover_data_uri, parse_track_metadata};
use paradoxfist_library::TrackRecord;
use paradoxfist_output::asio_out::AsioStream;
use paradoxfist_output::resampler::StereoResampler;
use paradoxfist_output::wasapi_out::WasapiStream;
use paradoxfist_output::{ActiveStreamInfo, DsdOutputMode, OutputBackend};
use paradoxfist_tube::{PreparedTubeBank, TubeSettings, TubeStage, TubeStatus};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputConfig {
    pub backend: OutputBackend,
    pub device_id: Option<String>,
    pub device_name: String,
    pub dsd_mode: DsdOutputMode,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            backend: OutputBackend::WasapiShared,
            device_id: None,
            device_name: "Default Audio Device".into(),
            dsd_mode: DsdOutputMode::DoP,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlayState {
    Stopped,
    Playing,
    Paused,
}

/// Lightweight telemetry snapshot polled by the UI (20 Hz).
/// Cover artwork bytes are intentionally stored separately and fetched via `get_cover`
/// only when `cover_rev` increments.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackSnapshot {
    pub state: PlayState,
    pub track: Option<TrackRecord>,
    pub cover_rev: u64,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub peak_l: f32,
    pub peak_r: f32,
    pub active_stream: Option<ActiveStreamInfo>,
    pub signal_path: String,
    pub dsp: DspSettings,
    pub tube: TubeSettings,
    pub tube_status: TubeStatus,
    pub output_cfg: OutputConfig,
    pub last_error: Option<String>,
    pub track_ended_seq: u64,
}

struct PlayRequest {
    path: PathBuf,
    start_ms: u64,
    start_paused: bool,
}

enum EngineCmd {
    Play(PlayRequest),
    Pause,
    Resume,
    Stop,
    Wake,
    Shutdown,
}

struct SharedState {
    snapshot: Mutex<PlaybackSnapshot>,
    cover_data_uri: Mutex<Option<String>>,
    dsp_settings: Mutex<DspSettings>,
    tube_settings: Mutex<TubeSettings>,
    pending_tube_bank: Mutex<Option<Option<PreparedTubeBank>>>,
    tube_has_model: AtomicBool,
    tube_loading: AtomicBool,
    tube_last_error: Mutex<Option<String>>,
    output_cfg: Mutex<OutputConfig>,
    stop_flag: AtomicBool,
    pause_flag: AtomicBool,
    shutdown_flag: AtomicBool,
    worker_exited: AtomicBool,
    seek_target_ms: AtomicU64, // u64::MAX = none
}

pub struct PlayerEngine {
    tx: Sender<EngineCmd>,
    shared: Arc<SharedState>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}

impl PlayerEngine {
    pub fn new() -> Self {
        let initial_out = Self::detect_preferred_output();
        let initial_dsp = DspSettings::default();
        let initial_tube = TubeSettings::default();
        let initial_tube_status = TubeStatus::default();
        let shared = Arc::new(SharedState {
            snapshot: Mutex::new(PlaybackSnapshot {
                state: PlayState::Stopped,
                track: None,
                cover_rev: 0,
                position_ms: 0,
                duration_ms: 0,
                peak_l: 0.0,
                peak_r: 0.0,
                active_stream: None,
                signal_path: "Idle".into(),
                dsp: initial_dsp,
                tube: initial_tube,
                tube_status: initial_tube_status,
                output_cfg: initial_out.clone(),
                last_error: None,
                track_ended_seq: 0,
            }),
            cover_data_uri: Mutex::new(None),
            dsp_settings: Mutex::new(initial_dsp),
            tube_settings: Mutex::new(initial_tube),
            pending_tube_bank: Mutex::new(None),
            tube_has_model: AtomicBool::new(false),
            tube_loading: AtomicBool::new(false),
            tube_last_error: Mutex::new(None),
            output_cfg: Mutex::new(initial_out),
            stop_flag: AtomicBool::new(false),
            pause_flag: AtomicBool::new(false),
            shutdown_flag: AtomicBool::new(false),
            worker_exited: AtomicBool::new(false),
            seek_target_ms: AtomicU64::new(u64::MAX),
        });

        let (tx, rx) = mpsc::channel::<EngineCmd>();
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("paradoxfist-audio-engine".into())
            .spawn(move || engine_loop(rx, worker_shared))
            .expect("failed to spawn audio engine thread");

        Self {
            tx,
            shared,
            worker: Mutex::new(Some(handle)),
        }
    }

    fn detect_preferred_output() -> OutputConfig {
        let devices = paradoxfist_output::list_all_devices();
        if let Some(d) = devices.iter().find(|d| {
            d.backend != OutputBackend::Asio
                && d.name.to_ascii_uppercase().contains("USB DAC")
        }) {
            return OutputConfig {
                backend: OutputBackend::WasapiExclusive,
                device_id: Some(d.id.clone()),
                device_name: d.name.clone(),
                dsd_mode: DsdOutputMode::DoP,
            };
        }
        if let Some(d) = devices
            .iter()
            .find(|d| d.backend != OutputBackend::Asio && d.is_default)
        {
            return OutputConfig {
                backend: OutputBackend::WasapiShared,
                device_id: Some(d.id.clone()),
                device_name: d.name.clone(),
                dsd_mode: DsdOutputMode::Pcm,
            };
        }
        OutputConfig::default()
    }

    pub fn play(&self, path: PathBuf, start_ms: u64, start_paused: bool) {
        self.shared.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.tx.send(EngineCmd::Play(PlayRequest {
            path,
            start_ms,
            start_paused,
        }));
    }

    pub fn pause(&self) {
        self.shared.pause_flag.store(true, Ordering::SeqCst);
        let _ = self.tx.send(EngineCmd::Pause);
        if let Ok(mut s) = self.shared.snapshot.lock() {
            if s.state == PlayState::Playing {
                s.state = PlayState::Paused;
            }
        }
    }

    pub fn resume(&self) {
        self.shared.pause_flag.store(false, Ordering::SeqCst);
        let _ = self.tx.send(EngineCmd::Resume);
        if let Ok(mut s) = self.shared.snapshot.lock() {
            if s.state == PlayState::Paused {
                s.state = PlayState::Playing;
            }
        }
    }

    pub fn stop(&self) {
        self.shared.stop_flag.store(true, Ordering::SeqCst);
        self.shared.pause_flag.store(false, Ordering::SeqCst);
        let _ = self.tx.send(EngineCmd::Stop);
    }

    /// Gracefully stops the audio engine thread and waits (up to `timeout`) so active
    /// ASIO / WASAPI streams run their `Drop` cleanup before process exit.
    pub fn shutdown(&self, timeout: Duration) {
        self.shared.shutdown_flag.store(true, Ordering::SeqCst);
        self.shared.stop_flag.store(true, Ordering::SeqCst);
        self.shared.pause_flag.store(false, Ordering::SeqCst);
        let _ = self.tx.send(EngineCmd::Shutdown);

        let deadline = std::time::Instant::now() + timeout;
        while !self.shared.worker_exited.load(Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        if self.shared.worker_exited.load(Ordering::Acquire) {
            if let Ok(mut guard) = self.worker.lock() {
                if let Some(h) = guard.take() {
                    let _ = h.join();
                }
            }
        }
    }

    pub fn seek(&self, ms: u64) {
        self.shared.seek_target_ms.store(ms, Ordering::SeqCst);
        let _ = self.tx.send(EngineCmd::Wake);
    }

    pub fn update_dsp(&self, settings: DspSettings) {
        if let Ok(mut d) = self.shared.dsp_settings.lock() {
            *d = settings;
        }
        if let Ok(mut s) = self.shared.snapshot.lock() {
            s.dsp = settings;
        }
        let _ = self.tx.send(EngineCmd::Wake);
    }

    pub fn update_tube_settings(&self, settings: TubeSettings) {
        let clean = settings.sanitized();
        if let Ok(mut t) = self.shared.tube_settings.lock() {
            *t = clean;
        }
        if let Ok(mut s) = self.shared.snapshot.lock() {
            s.tube = clean;
        }
        let _ = self.tx.send(EngineCmd::Wake);
    }

    pub fn clear_tube_model(&self) {
        self.shared.tube_has_model.store(false, Ordering::SeqCst);
        self.shared.tube_loading.store(false, Ordering::SeqCst);
        if let Ok(mut err) = self.shared.tube_last_error.lock() {
            *err = None;
        }
        if let Ok(mut slot) = self.shared.pending_tube_bank.lock() {
            *slot = Some(None);
        }
        if let Ok(mut s) = self.shared.snapshot.lock() {
            s.tube_status = TubeStatus::default();
        }
        let _ = self.tx.send(EngineCmd::Wake);
    }

    /// Returns a clone of the shared handle so background model-loader threads can publish banks.
    pub fn tube_loader_handle(&self) -> TubeLoaderHandle {
        TubeLoaderHandle {
            shared: Arc::clone(&self.shared),
            tx: self.tx.clone(),
        }
    }

    pub fn update_output(&self, cfg: OutputConfig) {
        if let Ok(mut o) = self.shared.output_cfg.lock() {
            *o = cfg.clone();
        }
        if let Ok(mut s) = self.shared.snapshot.lock() {
            s.output_cfg = cfg;
        }
        let _ = self.tx.send(EngineCmd::Wake);
    }

    pub fn current_cover(&self) -> Option<String> {
        self.shared
            .cover_data_uri
            .lock()
            .ok()
            .and_then(|c| c.clone())
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.shared
            .snapshot
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| PlaybackSnapshot {
                state: PlayState::Stopped,
                track: None,
                cover_rev: 0,
                position_ms: 0,
                duration_ms: 0,
                peak_l: 0.0,
                peak_r: 0.0,
                active_stream: None,
                signal_path: "Idle".into(),
                dsp: DspSettings::default(),
                tube: TubeSettings::default(),
                tube_status: TubeStatus::default(),
                output_cfg: OutputConfig::default(),
                last_error: None,
                track_ended_seq: 0,
            })
    }
}

#[derive(Clone)]
pub struct TubeLoaderHandle {
    shared: Arc<SharedState>,
    tx: Sender<EngineCmd>,
}

impl TubeLoaderHandle {
    pub fn begin(&self) {
        self.shared.tube_loading.store(true, Ordering::SeqCst);
        if let Ok(mut err) = self.shared.tube_last_error.lock() {
            *err = None;
        }
        if let Ok(mut s) = self.shared.snapshot.lock() {
            s.tube_status.loading = true;
            s.tube_status.state = "loading".into();
            s.tube_status.message = "正在后台加载并预热 .nam 模型...".into();
            s.tube_status.last_error = None;
        }
    }

    pub fn finish_ok(&self, bank: PreparedTubeBank) {
        self.shared.tube_has_model.store(true, Ordering::SeqCst);
        self.shared.tube_loading.store(false, Ordering::SeqCst);
        if let Ok(mut err) = self.shared.tube_last_error.lock() {
            *err = None;
        }
        let info = bank.info().clone();
        if let Ok(mut slot) = self.shared.pending_tube_bank.lock() {
            *slot = Some(Some(bank));
        }
        if let Ok(mut s) = self.shared.snapshot.lock() {
            s.tube_status.active_model = Some(info.clone());
            s.tube_status.loading = false;
            s.tube_status.state = "ready".into();
            s.tube_status.message = format!(
                "已加载：{} ({:.1} kHz · {})",
                info.display_name,
                info.expected_sample_rate as f64 / 1000.0,
                info.architecture
            );
            s.tube_status.last_error = None;
        }
        let _ = self.tx.send(EngineCmd::Wake);
    }

    pub fn finish_err(&self, msg: String) {
        self.shared.tube_loading.store(false, Ordering::SeqCst);
        if let Ok(mut err) = self.shared.tube_last_error.lock() {
            *err = Some(msg.clone());
        }
        if let Ok(mut s) = self.shared.snapshot.lock() {
            s.tube_status.loading = false;
            s.tube_status.state = "error".into();
            s.tube_status.message = "模型加载失败".into();
            s.tube_status.last_error = Some(msg);
        }
        let _ = self.tx.send(EngineCmd::Wake);
    }

    pub fn initial_slim(&self) -> f32 {
        self.shared
            .tube_settings
            .lock()
            .map(|t| t.slim)
            .unwrap_or(1.0)
    }
}

/// Non-blocking poll on the audio thread to pick up newly loaded `.nam` banks and settings.
/// Returns `true` if either the active bank or tube settings changed.
fn poll_tube_stage(shared: &Arc<SharedState>, tube: &mut TubeStage) -> bool {
    let mut changed = false;
    if let Ok(mut slot) = shared.pending_tube_bank.try_lock() {
        if let Some(next_bank) = slot.take() {
            let prev = tube.swap_bank(next_bank);
            if let Some(old_bank) = prev {
                // Drop old model bank off the audio loop to avoid real-time deallocation jitter.
                thread::spawn(move || drop(old_bank));
            }
            changed = true;
        }
    }
    if let Ok(ts) = shared.tube_settings.try_lock() {
        let next = *ts;
        if next != tube.settings() {
            tube.apply_settings(next);
            changed = true;
        }
    }
    changed
}

fn sync_tube_status_snapshot(
    shared: &Arc<SharedState>,
    tube: &TubeStage,
    direct_source: bool,
    sample_rate: u32,
) {
    let loading = shared.tube_loading.load(Ordering::Acquire);
    if loading {
        return;
    }
    let last_error = shared.tube_last_error.lock().ok().and_then(|e| e.clone());
    let (state, message) = if let Some(ref err) = last_error {
        ("error".to_string(), format!("加载失败：{err}"))
    } else if let Some(info) = tube.active_model() {
        if direct_source && tube.settings().enabled {
            (
                "bypass_direct".to_string(),
                format!("源码直通已旁路（模型 {}）", info.display_name),
            )
        } else if tube.non_finite_tripped() {
            (
                "error".to_string(),
                "模型输出出现非有限值，已自动旁路保护".to_string(),
            )
        } else if info.expected_sample_rate != sample_rate {
            (
                "bypass_rate".to_string(),
                format!(
                    "采样率不匹配已旁路：源 {:.1} kHz ≠ 模型 {:.1} kHz",
                    sample_rate as f64 / 1000.0,
                    info.expected_sample_rate as f64 / 1000.0
                ),
            )
        } else if tube.settings().enabled {
            let mode = if tube.settings().loudness_normalize && info.loudness_dbfs.is_some() {
                format!("Norm {:+.1} dB", info.norm_compensation_db)
            } else {
                "Raw".to_string()
            };
            (
                "ready".to_string(),
                format!(
                    "运行中：{} · {:.1} kHz · {}",
                    info.display_name,
                    info.expected_sample_rate as f64 / 1000.0,
                    mode
                ),
            )
        } else {
            (
                "ready".to_string(),
                format!(
                    "已就绪（未开启）：{} · {:.1} kHz · {}",
                    info.display_name,
                    info.expected_sample_rate as f64 / 1000.0,
                    info.architecture
                ),
            )
        }
    } else {
        ("no_model".to_string(), "未加载 .nam 模型".to_string())
    };

    if let Ok(mut s) = shared.snapshot.lock() {
        s.tube_status.active_model = tube.active_model().cloned();
        s.tube_status.loading = false;
        s.tube_status.state = state;
        s.tube_status.message = message;
        s.tube_status.last_error = last_error;
    }
}

#[inline]
fn process_dsp_and_tube(
    dsp: &mut DspChain,
    tube: &mut TubeStage,
    buf: &mut [f32],
) -> (f32, f32) {
    if dsp.settings().direct_source {
        return dsp.process_f32(buf);
    }
    dsp.process_pre_eq_f32(buf);
    tube.process_f32(buf);
    dsp.process_post_eq_f32(buf)
}

#[inline]
fn clamp_pos(pos_ms: u64, duration_ms: u64) -> u64 {
    if duration_ms > 0 {
        pos_ms.min(duration_ms)
    } else {
        pos_ms
    }
}

fn mark_stopped(shared: &Arc<SharedState>) {
    if let Ok(mut s) = shared.snapshot.lock() {
        s.state = PlayState::Stopped;
        s.position_ms = 0;
        s.peak_l = 0.0;
        s.peak_r = 0.0;
        s.active_stream = None;
        s.signal_path = "Stopped".into();
    }
}

fn engine_loop(rx: Receiver<EngineCmd>, shared: Arc<SharedState>) {
    let mut pending_play: Option<PlayRequest> = None;
    let mut tube = TubeStage::new(48_000);

    loop {
        if poll_tube_stage(&shared, &mut tube) {
            let cur_direct = shared.dsp_settings.lock().map(|d| d.direct_source).unwrap_or(false);
            sync_tube_status_snapshot(&shared, &tube, cur_direct, 48_000);
        }
        if shared.shutdown_flag.load(Ordering::Acquire) {
            break;
        }
        let mut next_play = if let Some(p) = pending_play.take() {
            Some(p)
        } else {
            match rx.recv() {
                Ok(EngineCmd::Play(req)) => Some(req),
                Ok(EngineCmd::Stop) => {
                    mark_stopped(&shared);
                    None
                }
                Ok(EngineCmd::Shutdown) | Err(_) => break,
                Ok(_) => None,
            }
        };

        // Drain queued Play/Stop/Shutdown commands in exact FIFO order so a Stop after Play is NEVER dropped
        let mut exiting = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                EngineCmd::Play(req) => {
                    next_play = Some(req);
                }
                EngineCmd::Stop => {
                    next_play = None;
                    mark_stopped(&shared);
                }
                EngineCmd::Shutdown => {
                    next_play = None;
                    exiting = true;
                    break;
                }
                _ => {}
            }
        }
        if exiting || shared.shutdown_flag.load(Ordering::Acquire) {
            break;
        }

        let Some(req) = next_play else {
            continue;
        };

        shared.stop_flag.store(false, Ordering::SeqCst);
        shared.pause_flag.store(req.start_paused, Ordering::SeqCst);
        shared.seek_target_ms.store(u64::MAX, Ordering::SeqCst);

        let result = if DsdReader::is_dsd_path(&req.path) {
            play_dsd_track(&req, &shared, &rx, &mut pending_play, &mut tube)
        } else {
            play_pcm_track(&req, &shared, &rx, &mut pending_play, &mut tube)
        };

        if shared.shutdown_flag.load(Ordering::Acquire) {
            break;
        }

        match result {
            Ok(natural_eof) => {
                if let Ok(mut s) = shared.snapshot.lock() {
                    s.peak_l = 0.0;
                    s.peak_r = 0.0;
                    if natural_eof && pending_play.is_none() {
                        s.state = PlayState::Stopped;
                        s.position_ms = s.duration_ms;
                        s.track_ended_seq += 1;
                    } else if pending_play.is_none() {
                        s.state = PlayState::Stopped;
                    }
                }
            }
            Err(err_msg) => {
                log::warn!("Playback error: {}", err_msg);
                if let Ok(mut s) = shared.snapshot.lock() {
                    s.state = PlayState::Stopped;
                    s.peak_l = 0.0;
                    s.peak_r = 0.0;
                    s.active_stream = None;
                    s.last_error = Some(err_msg);
                    s.signal_path = "Error".into();
                }
            }
        }
    }
    shared.worker_exited.store(true, Ordering::Release);
}

fn prepare_track_snapshot(
    path: &PathBuf,
    start_ms: u64,
    start_paused: bool,
    shared: &Arc<SharedState>,
    duration_ms: u64,
) {
    let meta = std::fs::metadata(path).ok();
    let fsize = meta.as_ref().map(|m| m.len() as i64).unwrap_or(0);
    let mut rec = parse_track_metadata(path, 0, fsize).unwrap_or_else(|| TrackRecord {
        id: 0,
        path: path.to_string_lossy().to_string(),
        title: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown")
            .to_string(),
        artist: "Unknown Artist".into(),
        album: "Unknown Album".into(),
        track_no: 0,
        year: 0,
        codec: "AUDIO".into(),
        sample_rate: 44100,
        bits_per_sample: 16,
        channels: 2,
        bitrate_kbps: 0,
        duration_ms,
        is_dsd: false,
        is_hires: false,
        mtime: 0,
        file_size: fsize,
    });
    if duration_ms > 0 {
        rec.duration_ms = duration_ms;
    }
    let cover = extract_cover_data_uri(path);
    if let Ok(mut c) = shared.cover_data_uri.lock() {
        *c = cover;
    }
    if let Ok(mut s) = shared.snapshot.lock() {
        s.state = if start_paused {
            PlayState::Paused
        } else {
            PlayState::Playing
        };
        s.track = Some(rec);
        s.cover_rev = s.cover_rev.wrapping_add(1);
        s.position_ms = clamp_pos(start_ms, duration_ms);
        s.duration_ms = duration_ms;
        s.peak_l = 0.0;
        s.peak_r = 0.0;
        s.last_error = None;
    }
}

fn drain_stop_or_play_cmds(
    rx: &Receiver<EngineCmd>,
    pending_play: &mut Option<PlayRequest>,
    shared: &Arc<SharedState>,
) -> bool {
    if shared.shutdown_flag.load(Ordering::Acquire) {
        *pending_play = None;
        return true;
    }
    let mut should_break = false;
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            EngineCmd::Play(req) => {
                *pending_play = Some(req);
                should_break = true;
            }
            EngineCmd::Stop => {
                *pending_play = None;
                should_break = true;
            }
            EngineCmd::Shutdown => {
                shared.shutdown_flag.store(true, Ordering::SeqCst);
                *pending_play = None;
                should_break = true;
            }
            _ => {}
        }
    }
    should_break
}

#[inline]
fn tube_wants_pcm(shared: &Arc<SharedState>) -> bool {
    let enabled = shared.tube_settings.lock().map(|t| t.enabled).unwrap_or(false);
    enabled && shared.tube_has_model.load(Ordering::Acquire)
}

#[inline]
fn dsp_requires_pcm(dsp: DspSettings, tube_needed: bool) -> bool {
    !dsp.direct_source
        && (dsp.vinyl_enabled
            || dsp.eq.enabled
            || tube_needed
            || (dsp.hf_restore.enabled && !dsp.hf_restore.auto_lossy_only))
}

#[inline]
fn effective_pcm_dsp_rate(src_sr: u32, is_lossy: bool, dsp: DspSettings) -> u32 {
    if !dsp.direct_source
        && dsp.hf_restore.enabled
        && dsp.hf_restore.upsample_2x
        && (!dsp.hf_restore.auto_lossy_only || is_lossy)
        && src_sr > 0
        && src_sr <= 96_000
    {
        src_sr.saturating_mul(2)
    } else {
        src_sr
    }
}

fn format_dsp_chain_label(dsp: DspSettings, is_lossy: bool, tube: &TubeStage) -> String {
    if dsp.direct_source {
        return "Direct Source".to_string();
    }
    let mut parts = Vec::new();
    if dsp.hf_restore.enabled {
        if !dsp.hf_restore.auto_lossy_only || is_lossy {
            let up = if dsp.hf_restore.upsample_2x { " 2×" } else { "" };
            parts.push(format!("HF Restore({:?}{})", dsp.hf_restore.strength, up));
        } else {
            parts.push("HF Restore(Bypass)".to_string());
        }
    }
    if dsp.vinyl_enabled {
        parts.push(format!(
            "AnalogVinyl({:?} · {})",
            dsp.vinyl_mode,
            dsp.vinyl_intensity.short_label()
        ));
    }
    if let Some(tube_lbl) = tube.signal_path_label(dsp.direct_source) {
        parts.push(tube_lbl);
    }
    if dsp.eq.enabled {
        parts.push("10-Band EQ".into());
    }
    if parts.is_empty() {
        "Float32".into()
    } else {
        parts.join(" + ")
    }
}

fn build_pcm_signal_path(
    info: &PcmInfo,
    dsp_sr: u32,
    dsp: DspSettings,
    tube: &TubeStage,
    stream: &ActiveStreamInfo,
) -> String {
    let up_tag = if dsp_sr > info.sample_rate {
        format!("  →  2× {:.1}kHz", dsp_sr as f64 / 1000.0)
    } else {
        String::new()
    };
    format!(
        "{} {:.1}kHz/{}bit{}  →  {}  →  {}",
        info.codec_name,
        info.sample_rate as f64 / 1000.0,
        info.bits_per_sample,
        up_tag,
        format_dsp_chain_label(dsp, info.is_lossy, tube),
        stream.format_label
    )
}

fn build_dsd_pcm_signal_path(
    codec_label: &str,
    dsd_mhz: f64,
    pcm_rate: u32,
    dsp: DspSettings,
    tube: &TubeStage,
    stream: &ActiveStreamInfo,
    fallback_note: Option<&str>,
) -> String {
    let mut base = format!(
        "{} {:.2}MHz  →  FIR {:.1}kHz  →  {}  →  {}",
        codec_label,
        dsd_mhz,
        pcm_rate as f64 / 1000.0,
        format_dsp_chain_label(dsp, false, tube),
        stream.format_label
    );
    if let Some(note) = fallback_note {
        base.push_str("  [");
        base.push_str(note);
        base.push(']');
    }
    base
}

fn play_pcm_track(
    req: &PlayRequest,
    shared: &Arc<SharedState>,
    rx: &Receiver<EngineCmd>,
    pending_play: &mut Option<PlayRequest>,
    tube: &mut TubeStage,
) -> Result<bool, String> {
    let path = &req.path;
    let start_ms = req.start_ms;
    let mut decoder = PcmDecoder::open(path).map_err(|e| format!("Decode open failed: {}", e))?;
    let info = decoder.info().clone();
    prepare_track_snapshot(path, start_ms, req.start_paused, shared, info.duration_ms);
    if start_ms > 0 {
        let _ = decoder.seek_ms(start_ms);
    }

    let out_cfg = shared.output_cfg.lock().unwrap().clone();
    let init_dsp = *shared.dsp_settings.lock().unwrap();
    let dsp_rate = effective_pcm_dsp_rate(info.sample_rate, info.is_lossy, init_dsp);
    let mut pre_upsampler = StereoResampler::new(info.sample_rate, dsp_rate);
    let mut dsp = DspChain::new(dsp_rate);
    dsp.set_source_is_lossy(info.is_lossy);
    dsp.apply_settings(init_dsp);
    tube.configure(dsp_rate);
    let _ = poll_tube_stage(shared, tube);
    sync_tube_status_snapshot(shared, tube, init_dsp.direct_source, dsp_rate);

    // Branch 1: ASIO PCM output
    if out_cfg.backend == OutputBackend::Asio {
        if let Some(clsid) = out_cfg.device_id.as_deref() {
            let rb = HeapRb::<f32>::new((dsp_rate as usize / 2).max(16384) * 2);
            let (mut prod, cons) = rb.split();
            let asio = AsioStream::open(
                clsid,
                &out_cfg.device_name,
                dsp_rate,
                false,
                false,
                Some(cons),
                None,
            )
            .map_err(|e| e.to_string())?;
            if req.start_paused {
                asio.set_paused(true);
            }
            let stream_info = asio.info().clone();
            if let Ok(mut s) = shared.snapshot.lock() {
                s.active_stream = Some(stream_info.clone());
                s.signal_path = build_pcm_signal_path(
                    &info,
                    dsp_rate,
                    init_dsp,
                    tube,
                    &stream_info,
                );
            }

            let mut decoded = Vec::with_capacity(8192);
            let mut dsp_buf = Vec::with_capacity(16384);
            let mut frames_played = 0u64;
            let mut base_ms = start_ms;
            let mut eof = false;

            while !shared.stop_flag.load(Ordering::Acquire) {
                if drain_stop_or_play_cmds(rx, pending_play, shared) {
                    break;
                }
                let tube_changed = poll_tube_stage(shared, tube);
                let latest_dsp = *shared.dsp_settings.lock().unwrap();
                let dsp_changed = latest_dsp != dsp.settings();
                if dsp_changed || tube_changed {
                    if effective_pcm_dsp_rate(info.sample_rate, info.is_lossy, latest_dsp)
                        != dsp_rate
                    {
                        let cur_pos = clamp_pos(
                            base_ms + (frames_played * 1000) / dsp_rate.max(1) as u64,
                            info.duration_ms,
                        );
                        *pending_play = Some(PlayRequest {
                            path: path.clone(),
                            start_ms: cur_pos,
                            start_paused: shared.pause_flag.load(Ordering::Acquire),
                        });
                        break;
                    }
                    dsp.apply_settings(latest_dsp);
                    sync_tube_status_snapshot(shared, tube, latest_dsp.direct_source, dsp_rate);
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.signal_path = build_pcm_signal_path(
                            &info,
                            dsp_rate,
                            latest_dsp,
                            tube,
                            &stream_info,
                        );
                    }
                }
                let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                if seek != u64::MAX {
                    let _ = decoder.seek_ms(seek);
                    pre_upsampler.reset();
                    dsp.reset();
                    tube.reset();
                    asio.flush_sync();
                    base_ms = seek;
                    frames_played = 0;
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.position_ms = clamp_pos(seek, info.duration_ms);
                    }
                }
                if shared.pause_flag.load(Ordering::Acquire) {
                    asio.set_paused(true);
                    while shared.pause_flag.load(Ordering::Acquire)
                        && !shared.stop_flag.load(Ordering::Acquire)
                    {
                        if drain_stop_or_play_cmds(rx, pending_play, shared) {
                            break;
                        }
                        if poll_tube_stage(shared, tube) {
                            let cur = *shared.dsp_settings.lock().unwrap();
                            sync_tube_status_snapshot(shared, tube, cur.direct_source, dsp_rate);
                        }
                        let latest_p = *shared.dsp_settings.lock().unwrap();
                        if effective_pcm_dsp_rate(info.sample_rate, info.is_lossy, latest_p)
                            != dsp_rate
                        {
                            let cur_pos = clamp_pos(
                                base_ms + (frames_played * 1000) / dsp_rate.max(1) as u64,
                                info.duration_ms,
                            );
                            *pending_play = Some(PlayRequest {
                                path: path.clone(),
                                start_ms: cur_pos,
                                start_paused: true,
                            });
                            break;
                        }
                        let seek_p = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                        if seek_p != u64::MAX {
                            let _ = decoder.seek_ms(seek_p);
                            pre_upsampler.reset();
                            dsp.reset();
                            tube.reset();
                            asio.flush_sync();
                            base_ms = seek_p;
                            frames_played = 0;
                            if let Ok(mut s) = shared.snapshot.lock() {
                                s.position_ms = clamp_pos(seek_p, info.duration_ms);
                            }
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    if pending_play.is_some() {
                        break;
                    }
                    asio.set_paused(false);
                    continue;
                }
                if !decoder
                    .next_stereo_f32(&mut decoded)
                    .map_err(|e| e.to_string())?
                {
                    eof = true;
                    dsp_buf.clear();
                    pre_upsampler.flush(&mut dsp_buf);
                    if !dsp_buf.is_empty() {
                        let _ = process_dsp_and_tube(&mut dsp, tube, &mut dsp_buf);
                        let mut offset = 0;
                        while offset < dsp_buf.len() && !shared.stop_flag.load(Ordering::Acquire) {
                            let pushed = prod.push_slice(&dsp_buf[offset..]);
                            offset += pushed;
                            if pushed == 0 {
                                thread::sleep(Duration::from_millis(4));
                            }
                        }
                    }
                    break;
                }
                dsp_buf.clear();
                pre_upsampler.process(&decoded, &mut dsp_buf);
                if dsp_buf.is_empty() {
                    continue;
                }
                let (pl, pr) = process_dsp_and_tube(&mut dsp, tube, &mut dsp_buf);
                let mut offset = 0;
                while offset < dsp_buf.len() && !shared.stop_flag.load(Ordering::Acquire) {
                    if shared.pause_flag.load(Ordering::Acquire)
                        || shared.seek_target_ms.load(Ordering::Acquire) != u64::MAX
                    {
                        break;
                    }
                    let pushed = prod.push_slice(&dsp_buf[offset..]);
                    offset += pushed;
                    if pushed == 0 {
                        thread::sleep(Duration::from_millis(4));
                    }
                }
                frames_played += (offset / 2) as u64;
                let pos_ms = base_ms + (frames_played * 1000) / dsp_rate.max(1) as u64;
                if let Ok(mut s) = shared.snapshot.lock() {
                    s.position_ms = clamp_pos(pos_ms, info.duration_ms);
                    s.peak_l = pl;
                    s.peak_r = pr;
                }
            }
            if eof {
                let mut waited = 0;
                while !prod.is_empty() && waited < 600 && !shared.stop_flag.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(10));
                    waited += 10;
                }
            }
            drop(asio);
            return Ok(eof);
        }
    }

    // Branch 2: WASAPI Exclusive (fallback to WASAPI Shared with rubato anti-aliased resampling)
    let want_excl = out_cfg.backend == OutputBackend::WasapiExclusive;
    let mut fallback_msg: Option<String> = None;
    let mut stream = match WasapiStream::open(
        out_cfg.device_id.as_deref(),
        dsp_rate,
        want_excl,
        false,
    ) {
        Ok(s) => s,
        Err(e) if want_excl => {
            let msg = format!("Exclusive fallback to Shared: {}", e);
            log::warn!("{}", msg);
            fallback_msg = Some(msg);
            WasapiStream::open(out_cfg.device_id.as_deref(), dsp_rate, false, false)
                .map_err(|e2| e2.to_string())?
        }
        Err(e) => return Err(e.to_string()),
    };

    let out_rate = stream.output_rate();
    let stream_info = stream.info().clone();
    let mut resampler = StereoResampler::new(dsp_rate, out_rate);
    if let Ok(mut s) = shared.snapshot.lock() {
        s.active_stream = Some(stream_info.clone());
        s.last_error = fallback_msg;
        s.signal_path = build_pcm_signal_path(
            &info,
            dsp_rate,
            init_dsp,
            tube,
            &stream_info,
        );
    }
    if !req.start_paused {
        stream.start().map_err(|e| e.to_string())?;
    }

    let mut decoded = Vec::with_capacity(8192);
    let mut dsp_buf: Vec<f32> = Vec::with_capacity(16384);
    let mut pending_f32: Vec<f32> = Vec::with_capacity(32768);
    let mut frames_played = 0u64;
    let mut base_ms = start_ms;
    let mut eof = false;

    while !shared.stop_flag.load(Ordering::Acquire) {
        if drain_stop_or_play_cmds(rx, pending_play, shared) {
            break;
        }
        let tube_changed = poll_tube_stage(shared, tube);
        let latest_dsp = *shared.dsp_settings.lock().unwrap();
        let dsp_changed = latest_dsp != dsp.settings();
        if dsp_changed || tube_changed {
            if effective_pcm_dsp_rate(info.sample_rate, info.is_lossy, latest_dsp) != dsp_rate {
                let cur_pos = clamp_pos(
                    base_ms + (frames_played * 1000) / out_rate.max(1) as u64,
                    info.duration_ms,
                );
                *pending_play = Some(PlayRequest {
                    path: path.clone(),
                    start_ms: cur_pos,
                    start_paused: shared.pause_flag.load(Ordering::Acquire),
                });
                break;
            }
            dsp.apply_settings(latest_dsp);
            sync_tube_status_snapshot(shared, tube, latest_dsp.direct_source, dsp_rate);
            if let Ok(mut s) = shared.snapshot.lock() {
                s.signal_path = build_pcm_signal_path(
                    &info,
                    dsp_rate,
                    latest_dsp,
                    tube,
                    &stream_info,
                );
            }
        }
        let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
        if seek != u64::MAX {
            let _ = decoder.seek_ms(seek);
            pre_upsampler.reset();
            dsp.reset();
            tube.reset();
            resampler.reset();
            pending_f32.clear();
            base_ms = seek;
            frames_played = 0;
            if let Ok(mut s) = shared.snapshot.lock() {
                s.position_ms = clamp_pos(seek, info.duration_ms);
            }
        }
        if shared.pause_flag.load(Ordering::Acquire) {
            stream.stop();
            while shared.pause_flag.load(Ordering::Acquire)
                && !shared.stop_flag.load(Ordering::Acquire)
            {
                if drain_stop_or_play_cmds(rx, pending_play, shared) {
                    break;
                }
                if poll_tube_stage(shared, tube) {
                    let cur = *shared.dsp_settings.lock().unwrap();
                    sync_tube_status_snapshot(shared, tube, cur.direct_source, dsp_rate);
                }
                let latest_p = *shared.dsp_settings.lock().unwrap();
                if effective_pcm_dsp_rate(info.sample_rate, info.is_lossy, latest_p) != dsp_rate {
                    let cur_pos = clamp_pos(
                        base_ms + (frames_played * 1000) / out_rate.max(1) as u64,
                        info.duration_ms,
                    );
                    *pending_play = Some(PlayRequest {
                        path: path.clone(),
                        start_ms: cur_pos,
                        start_paused: true,
                    });
                    break;
                }
                let seek_p = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                if seek_p != u64::MAX {
                    let _ = decoder.seek_ms(seek_p);
                    pre_upsampler.reset();
                    dsp.reset();
                    tube.reset();
                    resampler.reset();
                    pending_f32.clear();
                    base_ms = seek_p;
                    frames_played = 0;
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.position_ms = clamp_pos(seek_p, info.duration_ms);
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            if pending_play.is_some() {
                break;
            }
            if !shared.stop_flag.load(Ordering::Acquire) && pending_play.is_none() {
                let _ = stream.start();
            }
            continue;
        }

        let avail = stream
            .wait_available_frames(60)
            .map_err(|e| e.to_string())?;
        if avail == 0 {
            continue;
        }
        let need_samples = avail * 2;
        let mut peak_l = 0.0_f32;
        let mut peak_r = 0.0_f32;

        while pending_f32.len() < need_samples && !eof {
            if !decoder
                .next_stereo_f32(&mut decoded)
                .map_err(|e| e.to_string())?
            {
                eof = true;
                dsp_buf.clear();
                pre_upsampler.flush(&mut dsp_buf);
                if !dsp_buf.is_empty() {
                    let (pl, pr) = process_dsp_and_tube(&mut dsp, tube, &mut dsp_buf);
                    if pl > peak_l {
                        peak_l = pl;
                    }
                    if pr > peak_r {
                        peak_r = pr;
                    }
                    resampler.process(&dsp_buf, &mut pending_f32);
                }
                resampler.flush(&mut pending_f32);
                break;
            }
            dsp_buf.clear();
            pre_upsampler.process(&decoded, &mut dsp_buf);
            if dsp_buf.is_empty() {
                continue;
            }
            let (pl, pr) = process_dsp_and_tube(&mut dsp, tube, &mut dsp_buf);
            if pl > peak_l {
                peak_l = pl;
            }
            if pr > peak_r {
                peak_r = pr;
            }
            resampler.process(&dsp_buf, &mut pending_f32);
        }

        if pending_f32.is_empty() && eof {
            break;
        }
        if pending_f32.len() < need_samples && eof {
            pending_f32.resize(need_samples, 0.0);
        }
        let write_n = need_samples.min(pending_f32.len());
        stream
            .write_f32(&pending_f32[..write_n])
            .map_err(|e| e.to_string())?;
        pending_f32.drain(..write_n);

        frames_played += (write_n / 2) as u64;
        let pos_ms = base_ms + (frames_played * 1000) / out_rate.max(1) as u64;
        if let Ok(mut s) = shared.snapshot.lock() {
            s.position_ms = clamp_pos(pos_ms, info.duration_ms);
            if peak_l > 0.0 || peak_r > 0.0 {
                s.peak_l = peak_l;
                s.peak_r = peak_r;
            }
        }
    }

    stream.stop();
    Ok(eof)
}

fn play_dsd_track(
    req: &PlayRequest,
    shared: &Arc<SharedState>,
    rx: &Receiver<EngineCmd>,
    pending_play: &mut Option<PlayRequest>,
    tube: &mut TubeStage,
) -> Result<bool, String> {
    let path = &req.path;
    let start_ms = req.start_ms;
    let mut reader = DsdReader::open(path).map_err(|e| format!("DSD open failed: {}", e))?;
    let info = reader.info();
    prepare_track_snapshot(path, start_ms, req.start_paused, shared, info.duration_ms);
    if start_ms > 0 {
        let _ = reader.seek_ms(start_ms);
    }

    let out_cfg = shared.output_cfg.lock().unwrap().clone();
    let init_dsp = *shared.dsp_settings.lock().unwrap();
    let dsd_mhz = info.dsd_sample_rate as f64 / 1_000_000.0;
    let codec_label = if info.is_dsf { "DSF" } else { "DFF" };
    let mut fallback_notes: Vec<String> = Vec::new();

    let want_native_asio =
        out_cfg.backend == OutputBackend::Asio && out_cfg.dsd_mode == DsdOutputMode::NativeAsio;
    let want_dop =
        out_cfg.dsd_mode == DsdOutputMode::DoP && out_cfg.backend != OutputBackend::WasapiShared;
    let want_bitperfect_dsd = want_native_asio || want_dop;
    let switched_for_dsp = want_bitperfect_dsd && dsp_requires_pcm(init_dsp, tube_wants_pcm(shared));

    // Mode 1: ASIO Native DSD (bypassed automatically when active DSP requires PCM)
    if want_native_asio && !switched_for_dsp {
        if let Some(clsid) = out_cfg.device_id.as_deref() {
            let rb = HeapRb::<u8>::new(512 * 1024);
            let (mut prod, cons) = rb.split();
            match AsioStream::open(
                clsid,
                &out_cfg.device_name,
                info.dsd_sample_rate,
                true,
                false,
                None,
                Some(cons),
            ) {
                Ok(asio) => {
                    if req.start_paused {
                        asio.set_paused(true);
                    }
                    let stream_info = asio.info().clone();
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.active_stream = Some(stream_info.clone());
                        s.last_error = None;
                        s.signal_path = format!(
                            "{} {:.2}MHz 1-bit  →  Bit-Perfect  →  {}",
                            codec_label, dsd_mhz, stream_info.format_label
                        );
                    }
                    let mut left = Vec::with_capacity(8192);
                    let mut right = Vec::with_capacity(8192);
                    let mut interleaved = Vec::with_capacity(16384);
                    let mut bytes_per_ch_played = 0u64;
                    let mut base_ms = start_ms;
                    let mut eof = false;

                    while !shared.stop_flag.load(Ordering::Acquire) {
                        if drain_stop_or_play_cmds(rx, pending_play, shared) {
                            break;
                        }
                        if dsp_requires_pcm(*shared.dsp_settings.lock().unwrap(), tube_wants_pcm(shared)) {
                            let cur_pos = clamp_pos(
                                base_ms
                                    + (bytes_per_ch_played * 8 * 1000)
                                        / info.dsd_sample_rate.max(1) as u64,
                                info.duration_ms,
                            );
                            *pending_play = Some(PlayRequest {
                                path: path.clone(),
                                start_ms: cur_pos,
                                start_paused: shared.pause_flag.load(Ordering::Acquire),
                            });
                            break;
                        }
                        let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                        if seek != u64::MAX {
                            let _ = reader.seek_ms(seek);
                            asio.flush_sync();
                            base_ms = seek;
                            bytes_per_ch_played = 0;
                            if let Ok(mut s) = shared.snapshot.lock() {
                                s.position_ms = clamp_pos(seek, info.duration_ms);
                            }
                        }
                        if shared.pause_flag.load(Ordering::Acquire) {
                            asio.set_paused(true);
                            let mut dsp_switch = false;
                            while shared.pause_flag.load(Ordering::Acquire)
                                && !shared.stop_flag.load(Ordering::Acquire)
                            {
                                if drain_stop_or_play_cmds(rx, pending_play, shared) {
                                    break;
                                }
                                if dsp_requires_pcm(*shared.dsp_settings.lock().unwrap(), tube_wants_pcm(shared)) {
                                    let cur_pos = clamp_pos(
                                        base_ms
                                            + (bytes_per_ch_played * 8 * 1000)
                                                / info.dsd_sample_rate.max(1) as u64,
                                        info.duration_ms,
                                    );
                                    *pending_play = Some(PlayRequest {
                                        path: path.clone(),
                                        start_ms: cur_pos,
                                        start_paused: true,
                                    });
                                    dsp_switch = true;
                                    break;
                                }
                                let seek_p = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                                if seek_p != u64::MAX {
                                    let _ = reader.seek_ms(seek_p);
                                    asio.flush_sync();
                                    base_ms = seek_p;
                                    bytes_per_ch_played = 0;
                                    if let Ok(mut s) = shared.snapshot.lock() {
                                        s.position_ms = clamp_pos(seek_p, info.duration_ms);
                                    }
                                }
                                thread::sleep(Duration::from_millis(20));
                            }
                            if dsp_switch || pending_play.is_some() {
                                break;
                            }
                            asio.set_paused(false);
                            continue;
                        }
                        let n = reader
                            .read_planar_msb(&mut left, &mut right, 4096)
                            .map_err(|e| e.to_string())?;
                        if n == 0 {
                            eof = true;
                            break;
                        }
                        interleaved.clear();
                        for i in 0..n {
                            interleaved.push(left[i]);
                            interleaved.push(right[i]);
                        }
                        let mut off = 0;
                        while off < interleaved.len()
                            && !shared.stop_flag.load(Ordering::Acquire)
                        {
                            if shared.pause_flag.load(Ordering::Acquire)
                                || shared.seek_target_ms.load(Ordering::Acquire) != u64::MAX
                            {
                                break;
                            }
                            let p = prod.push_slice(&interleaved[off..]);
                            off += p;
                            if p == 0 {
                                thread::sleep(Duration::from_millis(4));
                            }
                        }
                        bytes_per_ch_played += (off / 2) as u64;
                        let pos_ms = base_ms
                            + (bytes_per_ch_played * 8 * 1000) / info.dsd_sample_rate.max(1) as u64;
                        if let Ok(mut s) = shared.snapshot.lock() {
                            s.position_ms = clamp_pos(pos_ms, info.duration_ms);
                            s.peak_l = 0.65;
                            s.peak_r = 0.65;
                        }
                    }
                    if eof {
                        // Drain remaining Native DSD ringbuf cleanly (~up to 1s) so track tail is never cut off
                        let mut waited = 0;
                        while !prod.is_empty()
                            && waited < 1000
                            && !shared.stop_flag.load(Ordering::Acquire)
                        {
                            thread::sleep(Duration::from_millis(10));
                            waited += 10;
                        }
                    }
                    drop(asio);
                    return Ok(eof);
                }
                Err(e) => {
                    let note = format!("ASIO Native DSD 不可用 ({})", e);
                    log::warn!("{}", note);
                    fallback_notes.push(note);
                }
            }
        }
    }

    // Mode 2: WASAPI Exclusive DoP (bypassed automatically when active DSP requires PCM)
    if want_dop && !switched_for_dsp {
        match WasapiStream::open(
            out_cfg.device_id.as_deref(),
            info.dop_sample_rate,
            true,
            true,
        ) {
            Ok(mut stream) => {
                let stream_info = stream.info().clone();
                if let Ok(mut s) = shared.snapshot.lock() {
                    s.active_stream = Some(stream_info.clone());
                    if !fallback_notes.is_empty() {
                        s.last_error = Some(fallback_notes.join("; "));
                    } else {
                        s.last_error = None;
                    }
                    s.signal_path = format!(
                        "{} {:.2}MHz 1-bit  →  DoP Bit-Perfect  →  {}",
                        codec_label, dsd_mhz, stream_info.format_label
                    );
                }
                if !req.start_paused {
                    stream.start().map_err(|e| e.to_string())?;
                }
                let mut dop_buf = Vec::with_capacity(32768);
                let mut pending = Vec::with_capacity(65536);
                let mut frames_played = 0u64;
                let mut base_ms = start_ms;
                let mut eof = false;

                while !shared.stop_flag.load(Ordering::Acquire) {
                    if drain_stop_or_play_cmds(rx, pending_play, shared) {
                        break;
                    }
                    if dsp_requires_pcm(*shared.dsp_settings.lock().unwrap(), tube_wants_pcm(shared)) {
                        let cur_pos = clamp_pos(
                            base_ms
                                + (frames_played * 1000) / info.dop_sample_rate.max(1) as u64,
                            info.duration_ms,
                        );
                        *pending_play = Some(PlayRequest {
                            path: path.clone(),
                            start_ms: cur_pos,
                            start_paused: shared.pause_flag.load(Ordering::Acquire),
                        });
                        break;
                    }
                    let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                    if seek != u64::MAX {
                        let _ = reader.seek_ms(seek);
                        pending.clear();
                        base_ms = seek;
                        frames_played = 0;
                        if let Ok(mut s) = shared.snapshot.lock() {
                            s.position_ms = clamp_pos(seek, info.duration_ms);
                        }
                    }
                    if shared.pause_flag.load(Ordering::Acquire) {
                        stream.stop();
                        let mut dsp_switch = false;
                        while shared.pause_flag.load(Ordering::Acquire)
                            && !shared.stop_flag.load(Ordering::Acquire)
                        {
                            if drain_stop_or_play_cmds(rx, pending_play, shared) {
                                break;
                            }
                            if dsp_requires_pcm(*shared.dsp_settings.lock().unwrap(), tube_wants_pcm(shared)) {
                                let cur_pos = clamp_pos(
                                    base_ms
                                        + (frames_played * 1000)
                                            / info.dop_sample_rate.max(1) as u64,
                                    info.duration_ms,
                                );
                                *pending_play = Some(PlayRequest {
                                    path: path.clone(),
                                    start_ms: cur_pos,
                                    start_paused: true,
                                });
                                dsp_switch = true;
                                break;
                            }
                            let seek_p = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                            if seek_p != u64::MAX {
                                let _ = reader.seek_ms(seek_p);
                                pending.clear();
                                base_ms = seek_p;
                                frames_played = 0;
                                if let Ok(mut s) = shared.snapshot.lock() {
                                    s.position_ms = clamp_pos(seek_p, info.duration_ms);
                                }
                            }
                            thread::sleep(Duration::from_millis(20));
                        }
                        if dsp_switch || pending_play.is_some() {
                            break;
                        }
                        if !shared.stop_flag.load(Ordering::Acquire) && pending_play.is_none() {
                            let _ = stream.start();
                        }
                        continue;
                    }
                    let avail = stream
                        .wait_available_frames(60)
                        .map_err(|e| e.to_string())?;
                    if avail == 0 {
                        continue;
                    }
                    let need_bytes = avail * 8;
                    while pending.len() < need_bytes && !eof {
                        let n = reader
                            .read_dop_32le(&mut dop_buf, avail.max(1024))
                            .map_err(|e| e.to_string())?;
                        if n == 0 {
                            eof = true;
                            break;
                        }
                        pending.extend_from_slice(&dop_buf);
                    }
                    if pending.is_empty() && eof {
                        break;
                    }
                    if pending.len() < need_bytes && eof {
                        let mut toggle = 0u8;
                        while pending.len() < need_bytes {
                            let m = if toggle == 0 { 0x05 } else { 0xFA };
                            toggle ^= 1;
                            pending.extend_from_slice(&[0x00, 0x69, 0x69, m, 0x00, 0x69, 0x69, m]);
                        }
                    }
                    let write_n = need_bytes.min(pending.len());
                    stream
                        .write_dop_32le(&pending[..write_n])
                        .map_err(|e| e.to_string())?;
                    pending.drain(..write_n);

                    frames_played += (write_n / 8) as u64;
                    let pos_ms =
                        base_ms + (frames_played * 1000) / info.dop_sample_rate.max(1) as u64;
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.position_ms = clamp_pos(pos_ms, info.duration_ms);
                        s.peak_l = 0.6;
                        s.peak_r = 0.6;
                    }
                }
                stream.stop();
                return Ok(eof);
            }
            Err(e) => {
                let note = format!("DoP 独占回退软解 PCM ({})", e);
                log::warn!("{}", note);
                fallback_notes.push(note);
            }
        }
    }

    // Mode 3: Software DSD->PCM FIR Decimation (clock-family matched + Analog Vinyl / EQ / HF Restore!)
    let target_pcm_rate = DsdToPcm::recommended_pcm_rate(info.dsd_sample_rate);
    let mut decimator = DsdToPcm::new(info.dsd_sample_rate, target_pcm_rate);
    let mut dsp = DspChain::new(target_pcm_rate);
    dsp.set_source_is_lossy(false);
    dsp.apply_settings(init_dsp);
    tube.configure(target_pcm_rate);
    let _ = poll_tube_stage(shared, tube);
    sync_tube_status_snapshot(shared, tube, init_dsp.direct_source, target_pcm_rate);

    let dsp_auto_note = if switched_for_dsp {
        Some("DSP 自动切 PCM".to_string())
    } else {
        None
    };

    // Mode 3a: ASIO PCM output when user chose ASIO backend
    if out_cfg.backend == OutputBackend::Asio {
        if let Some(clsid) = out_cfg.device_id.as_deref() {
            let rb = HeapRb::<f32>::new((target_pcm_rate as usize / 2).max(16384) * 2);
            let (mut prod, cons) = rb.split();
            match AsioStream::open(
                clsid,
                &out_cfg.device_name,
                target_pcm_rate,
                false,
                false,
                Some(cons),
                None,
            ) {
                Ok(asio) => {
                    if req.start_paused {
                        asio.set_paused(true);
                    }
                    let stream_info = asio.info().clone();
                    let note_text = match (&fallback_notes[..], &dsp_auto_note) {
                        ([], Some(d)) => Some(d.clone()),
                        (f, Some(d)) => Some(format!("{}; {}", f.join("; "), d)),
                        ([], None) => None,
                        (f, None) => Some(f.join("; ")),
                    };
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.active_stream = Some(stream_info.clone());
                        s.last_error = if fallback_notes.is_empty() {
                            None
                        } else {
                            Some(fallback_notes.join("; "))
                        };
                        s.signal_path = build_dsd_pcm_signal_path(
                            codec_label,
                            dsd_mhz,
                            target_pcm_rate,
                            init_dsp,
                            tube,
                            &stream_info,
                            note_text.as_deref(),
                        );
                    }
                    let mut left = Vec::with_capacity(8192);
                    let mut right = Vec::with_capacity(8192);
                    let mut pcm_chunk = Vec::with_capacity(8192);
                    let mut frames_played = 0u64;
                    let mut base_ms = start_ms;
                    let mut eof = false;

                    while !shared.stop_flag.load(Ordering::Acquire) {
                        if drain_stop_or_play_cmds(rx, pending_play, shared) {
                            break;
                        }
                        let tube_changed = poll_tube_stage(shared, tube);
                        let latest_dsp = *shared.dsp_settings.lock().unwrap();
                        if latest_dsp != dsp.settings() || tube_changed {
                            if switched_for_dsp
                                && !dsp_requires_pcm(latest_dsp, tube_wants_pcm(shared))
                            {
                                let cur_pos = clamp_pos(
                                    base_ms
                                        + (frames_played * 1000) / target_pcm_rate.max(1) as u64,
                                    info.duration_ms,
                                );
                                *pending_play = Some(PlayRequest {
                                    path: path.clone(),
                                    start_ms: cur_pos,
                                    start_paused: shared.pause_flag.load(Ordering::Acquire),
                                });
                                break;
                            }
                            dsp.apply_settings(latest_dsp);
                            sync_tube_status_snapshot(
                                shared,
                                tube,
                                latest_dsp.direct_source,
                                target_pcm_rate,
                            );
                            if let Ok(mut s) = shared.snapshot.lock() {
                                s.signal_path = build_dsd_pcm_signal_path(
                                    codec_label,
                                    dsd_mhz,
                                    target_pcm_rate,
                                    latest_dsp,
                                    tube,
                                    &stream_info,
                                    note_text.as_deref(),
                                );
                            }
                        }
                        let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                        if seek != u64::MAX {
                            let _ = reader.seek_ms(seek);
                            decimator.reset();
                            dsp.reset();
                            tube.reset();
                            asio.flush_sync();
                            base_ms = seek;
                            frames_played = 0;
                            if let Ok(mut s) = shared.snapshot.lock() {
                                s.position_ms = clamp_pos(seek, info.duration_ms);
                            }
                        }
                        if shared.pause_flag.load(Ordering::Acquire) {
                            asio.set_paused(true);
                            while shared.pause_flag.load(Ordering::Acquire)
                                && !shared.stop_flag.load(Ordering::Acquire)
                            {
                                if drain_stop_or_play_cmds(rx, pending_play, shared) {
                                    break;
                                }
                                let seek_p = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                                if seek_p != u64::MAX {
                                    let _ = reader.seek_ms(seek_p);
                                    decimator.reset();
                                    dsp.reset();
                                    tube.reset();
                                    asio.flush_sync();
                                    base_ms = seek_p;
                                    frames_played = 0;
                                    if let Ok(mut s) = shared.snapshot.lock() {
                                        s.position_ms = clamp_pos(seek_p, info.duration_ms);
                                    }
                                }
                                thread::sleep(Duration::from_millis(20));
                            }
                            if pending_play.is_some() {
                                break;
                            }
                            asio.set_paused(false);
                            continue;
                        }
                        let n = reader
                            .read_planar_msb(&mut left, &mut right, 4096)
                            .map_err(|e| e.to_string())?;
                        if n == 0 {
                            eof = true;
                            break;
                        }
                        pcm_chunk.clear();
                        decimator.convert(&left, &right, &mut pcm_chunk);
                        let (pl, pr) = process_dsp_and_tube(&mut dsp, tube, &mut pcm_chunk);
                        if dsp.settings().direct_source {
                            for s in pcm_chunk.iter_mut() {
                                *s = s.clamp(-1.0, 1.0);
                            }
                        }
                        let mut off = 0;
                        while off < pcm_chunk.len() && !shared.stop_flag.load(Ordering::Acquire) {
                            if shared.pause_flag.load(Ordering::Acquire)
                                || shared.seek_target_ms.load(Ordering::Acquire) != u64::MAX
                            {
                                break;
                            }
                            let p = prod.push_slice(&pcm_chunk[off..]);
                            off += p;
                            if p == 0 {
                                thread::sleep(Duration::from_millis(4));
                            }
                        }
                        frames_played += (off / 2) as u64;
                        let pos_ms =
                            base_ms + (frames_played * 1000) / target_pcm_rate.max(1) as u64;
                        if let Ok(mut s) = shared.snapshot.lock() {
                            s.position_ms = clamp_pos(pos_ms, info.duration_ms);
                            s.peak_l = pl;
                            s.peak_r = pr;
                        }
                    }
                    if eof {
                        let mut waited = 0;
                        while !prod.is_empty()
                            && waited < 600
                            && !shared.stop_flag.load(Ordering::Acquire)
                        {
                            thread::sleep(Duration::from_millis(10));
                            waited += 10;
                        }
                    }
                    drop(asio);
                    return Ok(eof);
                }
                Err(e) => {
                    let note = format!("ASIO PCM 回退 WASAPI ({})", e);
                    log::warn!("{}", note);
                    fallback_notes.push(note);
                }
            }
        }
    }

    // Mode 3b: WASAPI PCM output (avoid passing ASIO CLSID to WASAPI device selector)
    let wasapi_dev_id = if out_cfg.backend == OutputBackend::Asio {
        None
    } else {
        out_cfg.device_id.as_deref()
    };
    let want_excl = out_cfg.backend == OutputBackend::WasapiExclusive;
    let mut stream = WasapiStream::open(wasapi_dev_id, target_pcm_rate, want_excl, false)
        .or_else(|_| WasapiStream::open(wasapi_dev_id, target_pcm_rate, false, false))
        .map_err(|e| e.to_string())?;
    let out_rate = stream.output_rate();
    let stream_info = stream.info().clone();
    let mut resampler = StereoResampler::new(target_pcm_rate, out_rate);
    let error_summary = if fallback_notes.is_empty() {
        None
    } else {
        Some(fallback_notes.join("; "))
    };
    let path_note = match (&error_summary, &dsp_auto_note) {
        (None, Some(d)) => Some(d.clone()),
        (Some(f), Some(d)) => Some(format!("{}; {}", f, d)),
        (Some(f), None) => Some(f.clone()),
        (None, None) => None,
    };
    if let Ok(mut s) = shared.snapshot.lock() {
        s.active_stream = Some(stream_info.clone());
        s.last_error = error_summary.clone();
        s.signal_path = build_dsd_pcm_signal_path(
            codec_label,
            dsd_mhz,
            target_pcm_rate,
            init_dsp,
            tube,
            &stream_info,
            path_note.as_deref(),
        );
    }
    if !req.start_paused {
        stream.start().map_err(|e| e.to_string())?;
    }

    let mut left = Vec::with_capacity(8192);
    let mut right = Vec::with_capacity(8192);
    let mut pcm_chunk = Vec::with_capacity(8192);
    let mut pending_f32 = Vec::with_capacity(32768);
    let mut frames_played = 0u64;
    let mut base_ms = start_ms;
    let mut eof = false;

    while !shared.stop_flag.load(Ordering::Acquire) {
        if drain_stop_or_play_cmds(rx, pending_play, shared) {
            break;
        }
        let tube_changed = poll_tube_stage(shared, tube);
        let latest_dsp = *shared.dsp_settings.lock().unwrap();
        if latest_dsp != dsp.settings() || tube_changed {
            if switched_for_dsp && !dsp_requires_pcm(latest_dsp, tube_wants_pcm(shared)) {
                let cur_pos = clamp_pos(
                    base_ms + (frames_played * 1000) / out_rate.max(1) as u64,
                    info.duration_ms,
                );
                *pending_play = Some(PlayRequest {
                    path: path.clone(),
                    start_ms: cur_pos,
                    start_paused: shared.pause_flag.load(Ordering::Acquire),
                });
                break;
            }
            dsp.apply_settings(latest_dsp);
            sync_tube_status_snapshot(shared, tube, latest_dsp.direct_source, target_pcm_rate);
            if let Ok(mut s) = shared.snapshot.lock() {
                s.signal_path = build_dsd_pcm_signal_path(
                    codec_label,
                    dsd_mhz,
                    target_pcm_rate,
                    latest_dsp,
                    tube,
                    &stream_info,
                    path_note.as_deref(),
                );
            }
        }
        let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
        if seek != u64::MAX {
            let _ = reader.seek_ms(seek);
            decimator.reset();
            dsp.reset();
            tube.reset();
            resampler.reset();
            pending_f32.clear();
            base_ms = seek;
            frames_played = 0;
            if let Ok(mut s) = shared.snapshot.lock() {
                s.position_ms = clamp_pos(seek, info.duration_ms);
            }
        }
        if shared.pause_flag.load(Ordering::Acquire) {
            stream.stop();
            while shared.pause_flag.load(Ordering::Acquire)
                && !shared.stop_flag.load(Ordering::Acquire)
            {
                if drain_stop_or_play_cmds(rx, pending_play, shared) {
                    break;
                }
                let seek_p = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                if seek_p != u64::MAX {
                    let _ = reader.seek_ms(seek_p);
                    decimator.reset();
                    dsp.reset();
                    tube.reset();
                    resampler.reset();
                    pending_f32.clear();
                    base_ms = seek_p;
                    frames_played = 0;
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.position_ms = clamp_pos(seek_p, info.duration_ms);
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            if !shared.stop_flag.load(Ordering::Acquire) && pending_play.is_none() {
                let _ = stream.start();
            }
            continue;
        }
        let avail = stream
            .wait_available_frames(60)
            .map_err(|e| e.to_string())?;
        if avail == 0 {
            continue;
        }
        let need_samples = avail * 2;
        let mut peak_l = 0.0_f32;
        let mut peak_r = 0.0_f32;

        while pending_f32.len() < need_samples && !eof {
            let n = reader
                .read_planar_msb(&mut left, &mut right, 4096)
                .map_err(|e| e.to_string())?;
            if n == 0 {
                eof = true;
                resampler.flush(&mut pending_f32);
                break;
            }
            pcm_chunk.clear();
            decimator.convert(&left, &right, &mut pcm_chunk);
            let (pl, pr) = process_dsp_and_tube(&mut dsp, tube, &mut pcm_chunk);
            // When direct_source bypasses DspChain's final limiter, clamp FIR Gibbs overshoot
            // before handing f32 audio to WASAPI Shared / resampler.
            if dsp.settings().direct_source {
                for s in pcm_chunk.iter_mut() {
                    *s = s.clamp(-1.0, 1.0);
                }
            }
            if pl > peak_l {
                peak_l = pl;
            }
            if pr > peak_r {
                peak_r = pr;
            }
            resampler.process(&pcm_chunk, &mut pending_f32);
        }
        if pending_f32.is_empty() && eof {
            break;
        }
        if pending_f32.len() < need_samples && eof {
            pending_f32.resize(need_samples, 0.0);
        }
        let write_n = need_samples.min(pending_f32.len());
        stream
            .write_f32(&pending_f32[..write_n])
            .map_err(|e| e.to_string())?;
        pending_f32.drain(..write_n);

        frames_played += (write_n / 2) as u64;
        let pos_ms = base_ms + (frames_played * 1000) / out_rate.max(1) as u64;
        if let Ok(mut s) = shared.snapshot.lock() {
            s.position_ms = clamp_pos(pos_ms, info.duration_ms);
            if peak_l > 0.0 || peak_r > 0.0 {
                s.peak_l = peak_l;
                s.peak_r = peak_r;
            }
        }
    }
    stream.stop();
    Ok(eof)
}
