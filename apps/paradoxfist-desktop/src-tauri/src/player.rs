use ringbuf::traits::{Observer, Producer, Split};
use ringbuf::HeapRb;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use paradoxfist_decode::{DsdReader, PcmDecoder};
use paradoxfist_dsp::dsd_to_pcm::DsdToPcm;
use paradoxfist_dsp::nam_tube::{scan_nam_dirs, NamModelInfo, PreparedNamTube};
use paradoxfist_dsp::{DspChain, DspSettings};
use paradoxfist_library::scanner::{extract_cover_data_uri, parse_track_metadata};
use paradoxfist_library::TrackRecord;
use paradoxfist_output::asio_out::AsioStream;
use paradoxfist_output::resampler::StereoResampler;
use paradoxfist_output::wasapi_out::WasapiStream;
use paradoxfist_output::{ActiveStreamInfo, DsdOutputMode, OutputBackend};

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
    pub output_cfg: OutputConfig,
    pub tube_models: Vec<NamModelInfo>,
    pub tube_active_model: Option<NamModelInfo>,
    pub tube_active_label: String,
    pub tube_status: String,
    pub tube_error: Option<String>,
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
    output_cfg: Mutex<OutputConfig>,
    tube_pending_bank: Mutex<Option<Option<PreparedNamTube>>>,
    tube_gen: AtomicU64,
    tube_load_seq: AtomicU64,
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
        let tube_models = scan_nam_dirs(&default_nam_search_dirs());
        let first_nam_path = tube_models.first().map(|m| PathBuf::from(&m.path));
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
                output_cfg: initial_out.clone(),
                tube_models,
                tube_active_model: None,
                tube_active_label: "Off".into(),
                tube_status: if first_nam_path.is_some() {
                    "loading".into()
                } else {
                    "idle".into()
                },
                tube_error: None,
                last_error: None,
                track_ended_seq: 0,
            }),
            cover_data_uri: Mutex::new(None),
            dsp_settings: Mutex::new(initial_dsp),
            output_cfg: Mutex::new(initial_out),
            tube_pending_bank: Mutex::new(None),
            tube_gen: AtomicU64::new(0),
            tube_load_seq: AtomicU64::new(0),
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

        if let Some(path) = first_nam_path {
            let bg_shared = Arc::clone(&shared);
            let bg_tx = tx.clone();
            let _ = thread::Builder::new()
                .name("paradoxfist-nam-preload".into())
                .spawn(move || {
                    let _ = load_nam_model_into_shared(&bg_shared, &bg_tx, path);
                });
        }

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

    pub fn refresh_nam_models(&self) -> Vec<NamModelInfo> {
        let mut models = scan_nam_dirs(&default_nam_search_dirs());
        if let Ok(mut s) = self.shared.snapshot.lock() {
            if let Some(active) = &s.tube_active_model {
                if !models
                    .iter()
                    .any(|m| m.path.eq_ignore_ascii_case(&active.path))
                {
                    models.push(active.clone());
                }
            }
            s.tube_models = models.clone();
        }
        models
    }

    pub fn load_nam_model_from_path(&self, path: PathBuf) -> Result<NamModelInfo, String> {
        load_nam_model_into_shared(&self.shared, &self.tx, path)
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
                output_cfg: OutputConfig::default(),
                tube_models: Vec::new(),
                tube_active_model: None,
                tube_active_label: "Off".into(),
                tube_status: "idle".into(),
                tube_error: None,
                last_error: None,
                track_ended_seq: 0,
            })
    }
}

fn load_nam_model_into_shared(
    shared: &Arc<SharedState>,
    tx: &Sender<EngineCmd>,
    path: PathBuf,
) -> Result<NamModelInfo, String> {
    let req_id = shared.tube_load_seq.fetch_add(1, Ordering::AcqRel) + 1;
    if let Ok(mut s) = shared.snapshot.lock() {
        s.tube_status = "loading".into();
        s.tube_error = None;
    }
    match PreparedNamTube::load_from_file(&path) {
        Ok(bank) => {
            let info = bank.info.clone();
            if shared.tube_load_seq.load(Ordering::Acquire) != req_id {
                return Ok(info);
            }
            if let Ok(mut slot) = shared.tube_pending_bank.lock() {
                if shared.tube_load_seq.load(Ordering::Acquire) != req_id {
                    return Ok(info);
                }
                *slot = Some(Some(bank));
            }
            shared.tube_gen.fetch_add(1, Ordering::Release);
            if let Ok(mut s) = shared.snapshot.lock() {
                if shared.tube_load_seq.load(Ordering::Acquire) == req_id {
                    if !s
                        .tube_models
                        .iter()
                        .any(|m| m.path.eq_ignore_ascii_case(&info.path))
                    {
                        s.tube_models.push(info.clone());
                    }
                    s.tube_active_model = Some(info.clone());
                    s.tube_status = "ready".into();
                    s.tube_error = None;
                }
            }
            let _ = tx.send(EngineCmd::Wake);
            Ok(info)
        }
        Err(e) => {
            if shared.tube_load_seq.load(Ordering::Acquire) == req_id {
                if let Ok(mut s) = shared.snapshot.lock() {
                    if shared.tube_load_seq.load(Ordering::Acquire) == req_id {
                        s.tube_status = "error".into();
                        s.tube_error = Some(e.clone());
                    }
                }
            }
            Err(e)
        }
    }
}

fn default_nam_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(env_dir) = std::env::var("PARADOXFIST_NAM_DIR") {
        let p = PathBuf::from(env_dir);
        if p.is_dir() {
            dirs.push(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.join("nam"));
            dirs.push(dir.join("dsp").join("nam"));
            dirs.push(dir.join("data").join("nam"));
        }
    }
    dirs.push(PathBuf::from("nam"));
    dirs.push(PathBuf::from("dsp").join("nam"));
    dirs
}

fn sync_tube_bank_into_chain(
    shared: &Arc<SharedState>,
    dsp: &mut DspChain,
    applied_tube_gen: &mut u64,
) -> bool {
    let cur_gen = shared.tube_gen.load(Ordering::Acquire);
    if cur_gen != *applied_tube_gen {
        if let Ok(mut slot) = shared.tube_pending_bank.lock() {
            if let Some(next_bank) = slot.take() {
                dsp.install_tube_bank(next_bank);
            }
        }
        *applied_tube_gen = cur_gen;
        return true;
    }
    false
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
        s.tube_active_label = "Off".into();
        s.signal_path = "Stopped".into();
    }
}

fn engine_loop(rx: Receiver<EngineCmd>, shared: Arc<SharedState>) {
    let mut pending_play: Option<PlayRequest> = None;
    let mut active_tube_bank: Option<PreparedNamTube> = None;
    let mut applied_tube_gen: u64 = 0;

    loop {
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
            play_dsd_track(
                &req,
                &shared,
                &rx,
                &mut pending_play,
                &mut active_tube_bank,
                &mut applied_tube_gen,
            )
        } else {
            play_pcm_track(
                &req,
                &shared,
                &rx,
                &mut pending_play,
                &mut active_tube_bank,
                &mut applied_tube_gen,
            )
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
fn dsp_requires_pcm(dsp: DspSettings) -> bool {
    !dsp.direct_source
        && (dsp.vinyl_enabled
            || dsp.tube.enabled
            || dsp.eq.enabled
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

fn format_dsp_chain_label(
    dsp: DspSettings,
    is_lossy: bool,
    tube_active_label: Option<&str>,
) -> String {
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
    if let Some(tlbl) = tube_active_label {
        if !tlbl.is_empty() && tlbl != "Off" && !tlbl.starts_with("Bypass") {
            parts.push(tlbl.to_string());
        }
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

#[allow(clippy::too_many_arguments)]
fn build_pcm_signal_path(
    codec: &str,
    src_sr: u32,
    dsp_sr: u32,
    src_bits: u16,
    is_lossy: bool,
    dsp: DspSettings,
    tube_label: Option<&str>,
    stream: &ActiveStreamInfo,
) -> String {
    let up_tag = if dsp_sr > src_sr {
        format!("  →  2× {:.1}kHz", dsp_sr as f64 / 1000.0)
    } else {
        String::new()
    };
    format!(
        "{} {:.1}kHz/{}bit{}  →  {}  →  {}",
        codec,
        src_sr as f64 / 1000.0,
        src_bits,
        up_tag,
        format_dsp_chain_label(dsp, is_lossy, tube_label),
        stream.format_label
    )
}

fn build_dsd_pcm_signal_path(
    codec_label: &str,
    dsd_mhz: f64,
    pcm_rate: u32,
    dsp: DspSettings,
    tube_label: Option<&str>,
    stream: &ActiveStreamInfo,
    fallback_note: Option<&str>,
) -> String {
    let mut base = format!(
        "{} {:.2}MHz  →  FIR {:.1}kHz  →  {}  →  {}",
        codec_label,
        dsd_mhz,
        pcm_rate as f64 / 1000.0,
        format_dsp_chain_label(dsp, false, tube_label),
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
    active_tube_bank: &mut Option<PreparedNamTube>,
    applied_tube_gen: &mut u64,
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
    dsp.install_tube_bank(active_tube_bank.take());
    sync_tube_bank_into_chain(shared, &mut dsp, applied_tube_gen);
    dsp.apply_settings(init_dsp);
    let mut tube_label = dsp.tube_active_label();

    // Branch 1: ASIO PCM output (with automatic 2x -> 1x sample-rate fallback if hardware rejects 2x)
    if out_cfg.backend == OutputBackend::Asio {
        if let Some(clsid) = out_cfg.device_id.as_deref() {
            let rate_ladder = if dsp_rate > info.sample_rate {
                vec![dsp_rate, info.sample_rate]
            } else {
                vec![info.sample_rate]
            };
            let mut opened_asio: Option<(AsioStream, ringbuf::HeapProd<f32>, u32)> = None;
            let mut failed_rates: Vec<u32> = Vec::new();
            let mut last_err = String::new();
            for &try_rate in &rate_ladder {
                let rb = HeapRb::<f32>::new((try_rate as usize / 2).max(16384) * 2);
                let (prod, cons) = rb.split();
                match AsioStream::open(
                    clsid,
                    &out_cfg.device_name,
                    try_rate,
                    false,
                    false,
                    Some(cons),
                    None,
                ) {
                    Ok(stream) => {
                        opened_asio = Some((stream, prod, try_rate));
                        break;
                    }
                    Err(e) => {
                        failed_rates.push(try_rate);
                        last_err = e.to_string();
                        if try_rate != info.sample_rate {
                            log::info!(
                                "ASIO rate {} Hz unsupported ({}), falling back to {} Hz",
                                try_rate,
                                last_err,
                                info.sample_rate
                            );
                        }
                    }
                }
            }
            let (asio, mut prod, actual_dsp_rate) = opened_asio.ok_or(last_err)?;
            if actual_dsp_rate != dsp_rate {
                pre_upsampler = StereoResampler::new(info.sample_rate, actual_dsp_rate);
                dsp.configure(actual_dsp_rate);
                tube_label = dsp.tube_active_label();
            }
            let rate_needs_reopen = |next_desired: u32, failed: &[u32]| -> bool {
                let expected = if next_desired > info.sample_rate && !failed.contains(&next_desired)
                {
                    next_desired
                } else {
                    info.sample_rate
                };
                expected != actual_dsp_rate
            };
            if req.start_paused {
                asio.set_paused(true);
            }
            let stream_info = asio.info().clone();
            if let Ok(mut s) = shared.snapshot.lock() {
                s.active_stream = Some(stream_info.clone());
                s.tube_active_label = tube_label.clone().unwrap_or_else(|| "Off".into());
                s.signal_path = build_pcm_signal_path(
                    &info.codec_name,
                    info.sample_rate,
                    actual_dsp_rate,
                    info.bits_per_sample,
                    info.is_lossy,
                    init_dsp,
                    tube_label.as_deref(),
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
                let tube_swapped = sync_tube_bank_into_chain(shared, &mut dsp, applied_tube_gen);
                let latest_dsp = *shared.dsp_settings.lock().unwrap();
                if latest_dsp != dsp.settings() || tube_swapped {
                    let next_desired =
                        effective_pcm_dsp_rate(info.sample_rate, info.is_lossy, latest_dsp);
                    if rate_needs_reopen(next_desired, &failed_rates) {
                        let played_frames =
                            frames_played.saturating_sub((prod.occupied_len() / 2) as u64);
                        let cur_pos = clamp_pos(
                            base_ms + (played_frames * 1000) / actual_dsp_rate.max(1) as u64,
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
                    tube_label = dsp.tube_active_label();
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.tube_active_label = tube_label.clone().unwrap_or_else(|| "Off".into());
                        s.signal_path = build_pcm_signal_path(
                            &info.codec_name,
                            info.sample_rate,
                            actual_dsp_rate,
                            info.bits_per_sample,
                            info.is_lossy,
                            latest_dsp,
                            tube_label.as_deref(),
                            &stream_info,
                        );
                    }
                }
                let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                if seek != u64::MAX {
                    let _ = decoder.seek_ms(seek);
                    pre_upsampler.reset();
                    dsp.reset();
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
                        let latest_p = *shared.dsp_settings.lock().unwrap();
                        let next_desired =
                            effective_pcm_dsp_rate(info.sample_rate, info.is_lossy, latest_p);
                        if rate_needs_reopen(next_desired, &failed_rates) {
                            let played_frames =
                                frames_played.saturating_sub((prod.occupied_len() / 2) as u64);
                            let cur_pos = clamp_pos(
                                base_ms + (played_frames * 1000) / actual_dsp_rate.max(1) as u64,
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
                            asio.flush_sync();
                            base_ms = seek_p;
                            frames_played = 0;
                            if let Ok(mut s) = shared.snapshot.lock() {
                                s.position_ms = clamp_pos(seek_p, info.duration_ms);
                            }
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    if shared.stop_flag.load(Ordering::Acquire) || pending_play.is_some() {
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
                        let _ = dsp.process_f32(&mut dsp_buf);
                    }
                    dsp.flush_tail(&mut dsp_buf);
                    if !dsp_buf.is_empty() {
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
                let (pl, pr) = dsp.process_f32(&mut dsp_buf);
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
                let played_frames =
                    frames_played.saturating_sub((prod.occupied_len() / 2) as u64);
                let pos_ms = base_ms + (played_frames * 1000) / actual_dsp_rate.max(1) as u64;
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
            *active_tube_bank = dsp.take_tube_bank();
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
        s.tube_active_label = tube_label.clone().unwrap_or_else(|| "Off".into());
        s.signal_path = build_pcm_signal_path(
            &info.codec_name,
            info.sample_rate,
            dsp_rate,
            info.bits_per_sample,
            info.is_lossy,
            init_dsp,
            tube_label.as_deref(),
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
        let tube_swapped = sync_tube_bank_into_chain(shared, &mut dsp, applied_tube_gen);
        let latest_dsp = *shared.dsp_settings.lock().unwrap();
        if latest_dsp != dsp.settings() || tube_swapped {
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
            tube_label = dsp.tube_active_label();
            if let Ok(mut s) = shared.snapshot.lock() {
                s.tube_active_label = tube_label.clone().unwrap_or_else(|| "Off".into());
                s.signal_path = build_pcm_signal_path(
                    &info.codec_name,
                    info.sample_rate,
                    dsp_rate,
                    info.bits_per_sample,
                    info.is_lossy,
                    latest_dsp,
                    tube_label.as_deref(),
                    &stream_info,
                );
            }
        }
        let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
        if seek != u64::MAX {
            let _ = decoder.seek_ms(seek);
            pre_upsampler.reset();
            dsp.reset();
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
                    let (pl, pr) = dsp.process_f32(&mut dsp_buf);
                    if pl > peak_l {
                        peak_l = pl;
                    }
                    if pr > peak_r {
                        peak_r = pr;
                    }
                }
                dsp.flush_tail(&mut dsp_buf);
                if !dsp_buf.is_empty() {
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
            let (pl, pr) = dsp.process_f32(&mut dsp_buf);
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

    *active_tube_bank = dsp.take_tube_bank();
    stream.stop();
    Ok(eof)
}

fn play_dsd_track(
    req: &PlayRequest,
    shared: &Arc<SharedState>,
    rx: &Receiver<EngineCmd>,
    pending_play: &mut Option<PlayRequest>,
    active_tube_bank: &mut Option<PreparedNamTube>,
    applied_tube_gen: &mut u64,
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
    let switched_for_dsp = want_bitperfect_dsd && dsp_requires_pcm(init_dsp);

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
                        if dsp_requires_pcm(*shared.dsp_settings.lock().unwrap()) {
                            let played_bytes = bytes_per_ch_played
                                .saturating_sub((prod.occupied_len() / 2) as u64);
                            let cur_pos = clamp_pos(
                                base_ms
                                    + (played_bytes * 8 * 1000)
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
                                if dsp_requires_pcm(*shared.dsp_settings.lock().unwrap()) {
                                    let played_bytes = bytes_per_ch_played
                                        .saturating_sub((prod.occupied_len() / 2) as u64);
                                    let cur_pos = clamp_pos(
                                        base_ms
                                            + (played_bytes * 8 * 1000)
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
                            if dsp_switch
                                || shared.stop_flag.load(Ordering::Acquire)
                                || pending_play.is_some()
                            {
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
                        let played_bytes = bytes_per_ch_played
                            .saturating_sub((prod.occupied_len() / 2) as u64);
                        let pos_ms = base_ms
                            + (played_bytes * 8 * 1000) / info.dsd_sample_rate.max(1) as u64;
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
                    if dsp_requires_pcm(*shared.dsp_settings.lock().unwrap()) {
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
                            if dsp_requires_pcm(*shared.dsp_settings.lock().unwrap()) {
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
    dsp.install_tube_bank(active_tube_bank.take());
    sync_tube_bank_into_chain(shared, &mut dsp, applied_tube_gen);
    dsp.apply_settings(init_dsp);
    let mut tube_label = dsp.tube_active_label();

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
                        s.tube_active_label = tube_label.clone().unwrap_or_else(|| "Off".into());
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
                            tube_label.as_deref(),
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
                        let tube_swapped =
                            sync_tube_bank_into_chain(shared, &mut dsp, applied_tube_gen);
                        let latest_dsp = *shared.dsp_settings.lock().unwrap();
                        if latest_dsp != dsp.settings() || tube_swapped {
                            if switched_for_dsp && !dsp_requires_pcm(latest_dsp) {
                                let played_frames = frames_played
                                    .saturating_sub((prod.occupied_len() / 2) as u64);
                                let cur_pos = clamp_pos(
                                    base_ms
                                        + (played_frames * 1000) / target_pcm_rate.max(1) as u64,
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
                            tube_label = dsp.tube_active_label();
                            if let Ok(mut s) = shared.snapshot.lock() {
                                s.tube_active_label =
                                    tube_label.clone().unwrap_or_else(|| "Off".into());
                                s.signal_path = build_dsd_pcm_signal_path(
                                    codec_label,
                                    dsd_mhz,
                                    target_pcm_rate,
                                    latest_dsp,
                                    tube_label.as_deref(),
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
                                    asio.flush_sync();
                                    base_ms = seek_p;
                                    frames_played = 0;
                                    if let Ok(mut s) = shared.snapshot.lock() {
                                        s.position_ms = clamp_pos(seek_p, info.duration_ms);
                                    }
                                }
                                thread::sleep(Duration::from_millis(20));
                            }
                            if shared.stop_flag.load(Ordering::Acquire) || pending_play.is_some() {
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
                            pcm_chunk.clear();
                            dsp.flush_tail(&mut pcm_chunk);
                            if !pcm_chunk.is_empty() {
                                let mut off = 0;
                                while off < pcm_chunk.len()
                                    && !shared.stop_flag.load(Ordering::Acquire)
                                {
                                    let p = prod.push_slice(&pcm_chunk[off..]);
                                    off += p;
                                    if p == 0 {
                                        thread::sleep(Duration::from_millis(4));
                                    }
                                }
                            }
                            break;
                        }
                        pcm_chunk.clear();
                        decimator.convert(&left, &right, &mut pcm_chunk);
                        let (pl, pr) = dsp.process_f32(&mut pcm_chunk);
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
                        let played_frames =
                            frames_played.saturating_sub((prod.occupied_len() / 2) as u64);
                        let pos_ms =
                            base_ms + (played_frames * 1000) / target_pcm_rate.max(1) as u64;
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
                    *active_tube_bank = dsp.take_tube_bank();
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
        s.tube_active_label = tube_label.clone().unwrap_or_else(|| "Off".into());
        s.last_error = error_summary.clone();
        s.signal_path = build_dsd_pcm_signal_path(
            codec_label,
            dsd_mhz,
            target_pcm_rate,
            init_dsp,
            tube_label.as_deref(),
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
        let tube_swapped = sync_tube_bank_into_chain(shared, &mut dsp, applied_tube_gen);
        let latest_dsp = *shared.dsp_settings.lock().unwrap();
        if latest_dsp != dsp.settings() || tube_swapped {
            if switched_for_dsp && !dsp_requires_pcm(latest_dsp) {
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
            tube_label = dsp.tube_active_label();
            if let Ok(mut s) = shared.snapshot.lock() {
                s.tube_active_label = tube_label.clone().unwrap_or_else(|| "Off".into());
                s.signal_path = build_dsd_pcm_signal_path(
                    codec_label,
                    dsd_mhz,
                    target_pcm_rate,
                    latest_dsp,
                    tube_label.as_deref(),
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
                pcm_chunk.clear();
                dsp.flush_tail(&mut pcm_chunk);
                if !pcm_chunk.is_empty() {
                    resampler.process(&pcm_chunk, &mut pending_f32);
                }
                resampler.flush(&mut pending_f32);
                break;
            }
            pcm_chunk.clear();
            decimator.convert(&left, &right, &mut pcm_chunk);
            let (pl, pr) = dsp.process_f32(&mut pcm_chunk);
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
    *active_tube_bank = dsp.take_tube_bank();
    stream.stop();
    Ok(eof)
}
