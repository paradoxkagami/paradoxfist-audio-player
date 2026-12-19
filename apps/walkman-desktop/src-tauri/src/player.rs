use ringbuf::traits::{Observer, Producer, Split};
use ringbuf::HeapRb;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use walkman_decode::{DsdReader, PcmDecoder};
use walkman_dsp::dsd_to_pcm::DsdToPcm;
use walkman_dsp::{DspChain, DspSettings};
use walkman_library::scanner::{extract_cover_data_uri, parse_track_metadata};
use walkman_library::TrackRecord;
use walkman_output::asio_out::AsioStream;
use walkman_output::wasapi_out::WasapiStream;
use walkman_output::{ActiveStreamInfo, DsdOutputMode, OutputBackend};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackSnapshot {
    pub state: PlayState,
    pub track: Option<TrackRecord>,
    pub cover_data_uri: Option<String>,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub peak_l: f32,
    pub peak_r: f32,
    pub active_stream: Option<ActiveStreamInfo>,
    pub signal_path: String,
    pub dsp: DspSettings,
    pub output_cfg: OutputConfig,
    pub last_error: Option<String>,
    pub track_ended_seq: u64,
}

enum EngineCmd {
    Play(PathBuf),
    Pause,
    Resume,
    Stop,
    Wake,
}

struct SharedState {
    snapshot: Mutex<PlaybackSnapshot>,
    dsp_settings: Mutex<DspSettings>,
    output_cfg: Mutex<OutputConfig>,
    stop_flag: AtomicBool,
    pause_flag: AtomicBool,
    seek_target_ms: AtomicU64, // u64::MAX = none
}

pub struct PlayerEngine {
    tx: Sender<EngineCmd>,
    shared: Arc<SharedState>,
}

impl PlayerEngine {
    pub fn new() -> Self {
        let initial_out = Self::detect_preferred_output();
        let initial_dsp = DspSettings::default();
        let shared = Arc::new(SharedState {
            snapshot: Mutex::new(PlaybackSnapshot {
                state: PlayState::Stopped,
                track: None,
                cover_data_uri: None,
                position_ms: 0,
                duration_ms: 0,
                peak_l: 0.0,
                peak_r: 0.0,
                active_stream: None,
                signal_path: "Idle".into(),
                dsp: initial_dsp,
                output_cfg: initial_out.clone(),
                last_error: None,
                track_ended_seq: 0,
            }),
            dsp_settings: Mutex::new(initial_dsp),
            output_cfg: Mutex::new(initial_out),
            stop_flag: AtomicBool::new(false),
            pause_flag: AtomicBool::new(false),
            seek_target_ms: AtomicU64::new(u64::MAX),
        });

        let (tx, rx) = mpsc::channel::<EngineCmd>();
        let worker_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("walkman-audio-engine".into())
            .spawn(move || engine_loop(rx, worker_shared))
            .expect("failed to spawn audio engine thread");

        Self { tx, shared }
    }

    fn detect_preferred_output() -> OutputConfig {
        let devices = walkman_output::list_all_devices();
        // Auto-select Topping USB DAC in WASAPI Exclusive if present, else default WASAPI Shared
        if let Some(d) = devices.iter().find(|d| {
            d.backend != OutputBackend::Asio
                && d.name.to_ascii_uppercase().contains("TOPPING")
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

    pub fn play(&self, path: PathBuf) {
        self.shared.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.tx.send(EngineCmd::Play(path));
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
            s.output_cfg = cfg.clone();
        }
        let _ = self.tx.send(EngineCmd::Wake);
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.shared
            .snapshot
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| PlaybackSnapshot {
                state: PlayState::Stopped,
                track: None,
                cover_data_uri: None,
                position_ms: 0,
                duration_ms: 0,
                peak_l: 0.0,
                peak_r: 0.0,
                active_stream: None,
                signal_path: "Idle".into(),
                dsp: DspSettings::default(),
                output_cfg: OutputConfig::default(),
                last_error: None,
                track_ended_seq: 0,
            })
    }
}

fn engine_loop(rx: Receiver<EngineCmd>, shared: Arc<SharedState>) {
    let mut pending_play: Option<PathBuf> = None;

    loop {
        let next_path = if let Some(p) = pending_play.take() {
            Some(p)
        } else {
            match rx.recv() {
                Ok(EngineCmd::Play(p)) => Some(p),
                Ok(EngineCmd::Stop) => {
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.state = PlayState::Stopped;
                        s.position_ms = 0;
                        s.peak_l = 0.0;
                        s.peak_r = 0.0;
                        s.active_stream = None;
                        s.signal_path = "Stopped".into();
                    }
                    None
                }
                Ok(_) => None,
                Err(_) => break,
            }
        };

        let Some(path) = next_path else { continue };

        // Drain any queued older Play commands so rapid track skipping jumps straight to the latest
        let mut target = path;
        while let Ok(cmd) = rx.try_recv() {
            if let EngineCmd::Play(newer) = cmd {
                target = newer;
            }
        }

        shared.stop_flag.store(false, Ordering::SeqCst);
        shared.pause_flag.store(false, Ordering::SeqCst);
        shared.seek_target_ms.store(u64::MAX, Ordering::SeqCst);

        let result = if DsdReader::is_dsd_path(&target) {
            play_dsd_track(&target, &shared, &rx, &mut pending_play)
        } else {
            play_pcm_track(&target, &shared, &rx, &mut pending_play)
        };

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
}

fn prepare_track_snapshot(path: &PathBuf, shared: &Arc<SharedState>, duration_ms: u64) {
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
    if let Ok(mut s) = shared.snapshot.lock() {
        s.state = PlayState::Playing;
        s.track = Some(rec);
        s.cover_data_uri = cover;
        s.position_ms = 0;
        s.duration_ms = duration_ms;
        s.peak_l = 0.0;
        s.peak_r = 0.0;
        s.last_error = None;
    }
}

fn drain_non_stop_cmds(rx: &Receiver<EngineCmd>, pending_play: &mut Option<PathBuf>) -> bool {
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            EngineCmd::Play(p) => {
                *pending_play = Some(p);
                return true;
            }
            EngineCmd::Stop => return true,
            _ => {}
        }
    }
    false
}

fn build_pcm_signal_path(
    codec: &str,
    src_sr: u32,
    src_bits: u16,
    dsp: DspSettings,
    stream: &ActiveStreamInfo,
) -> String {
    let dsp_str = if dsp.direct_source {
        "Direct Source".to_string()
    } else {
        let mut parts = Vec::new();
        if dsp.vinyl_enabled {
            parts.push(format!("RealVinyl({:?})", dsp.vinyl_mode));
        }
        if dsp.eq.enabled {
            parts.push("10-Band EQ".into());
        }
        if parts.is_empty() {
            "Float32".into()
        } else {
            parts.join(" + ")
        }
    };
    format!(
        "{} {:.1}kHz/{}bit  →  {}  →  {}",
        codec,
        src_sr as f64 / 1000.0,
        src_bits,
        dsp_str,
        stream.format_label
    )
}

/// Simple high-quality linear/cubic stereo resampler for WASAPI Shared rate mismatch.
fn resample_stereo_linear(input: &[f32], in_rate: u32, out_rate: u32, phase: &mut f64, out: &mut Vec<f32>) {
    out.clear();
    if in_rate == out_rate || input.len() < 4 {
        out.extend_from_slice(input);
        return;
    }
    let in_frames = input.len() / 2;
    let step = in_rate as f64 / out_rate as f64;
    let mut pos = *phase;
    while (pos as usize) + 1 < in_frames {
        let idx = pos as usize;
        let frac = (pos - idx as f64) as f32;
        let l0 = input[idx * 2];
        let r0 = input[idx * 2 + 1];
        let l1 = input[(idx + 1) * 2];
        let r1 = input[(idx + 1) * 2 + 1];
        out.push(l0 + (l1 - l0) * frac);
        out.push(r0 + (r1 - r0) * frac);
        pos += step;
    }
    *phase = pos - (in_frames - 1) as f64;
    if *phase < 0.0 {
        *phase = 0.0;
    }
}

fn play_pcm_track(
    path: &PathBuf,
    shared: &Arc<SharedState>,
    rx: &Receiver<EngineCmd>,
    pending_play: &mut Option<PathBuf>,
) -> Result<bool, String> {
    let mut decoder = PcmDecoder::open(path).map_err(|e| format!("Decode open failed: {}", e))?;
    let info = decoder.info().clone();
    prepare_track_snapshot(path, shared, info.duration_ms);

    let out_cfg = shared.output_cfg.lock().unwrap().clone();
    let mut dsp = DspChain::new(info.sample_rate);
    let init_dsp = *shared.dsp_settings.lock().unwrap();
    dsp.apply_settings(init_dsp);

    // Branch 1: ASIO PCM output
    if out_cfg.backend == OutputBackend::Asio {
        if let Some(clsid) = out_cfg.device_id.as_deref() {
            let rb = HeapRb::<f32>::new((info.sample_rate as usize / 2).max(16384) * 2);
            let (mut prod, cons) = rb.split();
            let asio = AsioStream::open(
                clsid,
                &out_cfg.device_name,
                info.sample_rate,
                false,
                false,
                Some(cons),
                None,
            )
            .map_err(|e| e.to_string())?;
            let stream_info = asio.info().clone();
            if let Ok(mut s) = shared.snapshot.lock() {
                s.active_stream = Some(stream_info.clone());
                s.signal_path = build_pcm_signal_path(
                    &info.codec_name,
                    info.sample_rate,
                    info.bits_per_sample,
                    init_dsp,
                    &stream_info,
                );
            }

            let mut decoded = Vec::with_capacity(8192);
            let mut frames_played = 0u64;
            let mut base_ms = 0u64;
            let mut eof = false;

            while !shared.stop_flag.load(Ordering::Acquire) {
                if drain_non_stop_cmds(rx, pending_play) {
                    break;
                }
                let latest_dsp = *shared.dsp_settings.lock().unwrap();
                if latest_dsp != dsp.settings() {
                    dsp.apply_settings(latest_dsp);
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.signal_path = build_pcm_signal_path(
                            &info.codec_name,
                            info.sample_rate,
                            info.bits_per_sample,
                            latest_dsp,
                            &stream_info,
                        );
                    }
                }
                let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                if seek != u64::MAX {
                    let _ = decoder.seek_ms(seek);
                    dsp.reset();
                    base_ms = seek;
                    frames_played = 0;
                }
                if shared.pause_flag.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                if !decoder
                    .next_stereo_f32(&mut decoded)
                    .map_err(|e| e.to_string())?
                {
                    eof = true;
                    break;
                }
                let (pl, pr) = dsp.process_f32(&mut decoded);
                let mut offset = 0;
                while offset < decoded.len() && !shared.stop_flag.load(Ordering::Acquire) {
                    if shared.pause_flag.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(15));
                        continue;
                    }
                    let pushed = prod.push_slice(&decoded[offset..]);
                    offset += pushed;
                    if pushed == 0 {
                        thread::sleep(Duration::from_millis(4));
                    }
                }
                frames_played += (decoded.len() / 2) as u64;
                let pos_ms = base_ms + (frames_played * 1000) / info.sample_rate.max(1) as u64;
                if let Ok(mut s) = shared.snapshot.lock() {
                    s.position_ms = pos_ms.min(info.duration_ms.max(pos_ms));
                    s.peak_l = pl;
                    s.peak_r = pr;
                }
            }
            if eof {
                // Drain remaining ring buffer
                let mut waited = 0;
                while !prod.is_empty() && waited < 400 && !shared.stop_flag.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(10));
                    waited += 10;
                }
            }
            drop(asio);
            return Ok(eof);
        }
    }

    // Branch 2: WASAPI Exclusive (fallback to WASAPI Shared if hardware rejects rate)
    let want_excl = out_cfg.backend == OutputBackend::WasapiExclusive;
    let mut stream = match WasapiStream::open(
        out_cfg.device_id.as_deref(),
        info.sample_rate,
        want_excl,
        false,
    ) {
        Ok(s) => s,
        Err(e) if want_excl => {
            log::warn!("WASAPI Exclusive failed ({}), falling back to Shared", e);
            WasapiStream::open(out_cfg.device_id.as_deref(), info.sample_rate, false, false)
                .map_err(|e2| e2.to_string())?
        }
        Err(e) => return Err(e.to_string()),
    };

    let out_rate = stream.output_rate();
    let stream_info = stream.info().clone();
    if let Ok(mut s) = shared.snapshot.lock() {
        s.active_stream = Some(stream_info.clone());
        s.signal_path = build_pcm_signal_path(
            &info.codec_name,
            info.sample_rate,
            info.bits_per_sample,
            init_dsp,
            &stream_info,
        );
    }
    stream.start().map_err(|e| e.to_string())?;

    let mut decoded = Vec::with_capacity(8192);
    let mut resampled = Vec::with_capacity(8192);
    let mut pending_f32: Vec<f32> = Vec::with_capacity(32768);
    let mut phase = 0.0_f64;
    let mut frames_played = 0u64;
    let mut base_ms = 0u64;
    let mut eof = false;

    while !shared.stop_flag.load(Ordering::Acquire) {
        if drain_non_stop_cmds(rx, pending_play) {
            break;
        }
        let latest_dsp = *shared.dsp_settings.lock().unwrap();
        if latest_dsp != dsp.settings() {
            dsp.apply_settings(latest_dsp);
            if let Ok(mut s) = shared.snapshot.lock() {
                s.signal_path = build_pcm_signal_path(
                    &info.codec_name,
                    info.sample_rate,
                    info.bits_per_sample,
                    latest_dsp,
                    &stream_info,
                );
            }
        }
        let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
        if seek != u64::MAX {
            let _ = decoder.seek_ms(seek);
            dsp.reset();
            pending_f32.clear();
            phase = 0.0;
            base_ms = seek;
            frames_played = 0;
        }
        if shared.pause_flag.load(Ordering::Acquire) {
            stream.stop();
            while shared.pause_flag.load(Ordering::Acquire)
                && !shared.stop_flag.load(Ordering::Acquire)
            {
                if drain_non_stop_cmds(rx, pending_play) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if !shared.stop_flag.load(Ordering::Acquire) && pending_play.is_none() {
                let _ = stream.start();
            }
            continue;
        }

        let avail = stream.wait_available_frames(60).unwrap_or(0);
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
                break;
            }
            let (pl, pr) = dsp.process_f32(&mut decoded);
            if pl > peak_l {
                peak_l = pl;
            }
            if pr > peak_r {
                peak_r = pr;
            }
            if info.sample_rate != out_rate {
                resample_stereo_linear(&decoded, info.sample_rate, out_rate, &mut phase, &mut resampled);
                pending_f32.extend_from_slice(&resampled);
            } else {
                pending_f32.extend_from_slice(&decoded);
            }
        }

        if pending_f32.is_empty() && eof {
            break;
        }

        // Pad final partial frame in Exclusive mode to exact period size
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
            s.position_ms = pos_ms.min(info.duration_ms.max(pos_ms));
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
    path: &PathBuf,
    shared: &Arc<SharedState>,
    rx: &Receiver<EngineCmd>,
    pending_play: &mut Option<PathBuf>,
) -> Result<bool, String> {
    let mut reader = DsdReader::open(path).map_err(|e| format!("DSD open failed: {}", e))?;
    let info = reader.info();
    prepare_track_snapshot(path, shared, info.duration_ms);

    let out_cfg = shared.output_cfg.lock().unwrap().clone();
    let dsd_mhz = info.dsd_sample_rate as f64 / 1_000_000.0;
    let codec_label = if info.is_dsf { "DSF" } else { "DFF" };

    // Mode 1: ASIO Native DSD (Topping DX3 Pro+ -> true 1-bit DSD64/128/256/512!)
    if out_cfg.backend == OutputBackend::Asio && out_cfg.dsd_mode == DsdOutputMode::NativeAsio {
        if let Some(clsid) = out_cfg.device_id.as_deref() {
            let rb = HeapRb::<u8>::new(512 * 1024);
            let (mut prod, cons) = rb.split();
            if let Ok(asio) = AsioStream::open(
                clsid,
                &out_cfg.device_name,
                info.dsd_sample_rate,
                true,
                false,
                None,
                Some(cons),
            ) {
                let stream_info = asio.info().clone();
                if let Ok(mut s) = shared.snapshot.lock() {
                    s.active_stream = Some(stream_info.clone());
                    s.signal_path = format!(
                        "{} {:.2}MHz 1-bit  →  Bit-Perfect  →  {}",
                        codec_label, dsd_mhz, stream_info.format_label
                    );
                }
                let mut left = Vec::with_capacity(8192);
                let mut right = Vec::with_capacity(8192);
                let mut interleaved = Vec::with_capacity(16384);
                let mut bytes_per_ch_played = 0u64;
                let mut base_ms = 0u64;
                let mut eof = false;

                while !shared.stop_flag.load(Ordering::Acquire) {
                    if drain_non_stop_cmds(rx, pending_play) {
                        break;
                    }
                    let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                    if seek != u64::MAX {
                        let _ = reader.seek_ms(seek);
                        base_ms = seek;
                        bytes_per_ch_played = 0;
                    }
                    if shared.pause_flag.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(20));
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
                    while off < interleaved.len() && !shared.stop_flag.load(Ordering::Acquire) {
                        let p = prod.push_slice(&interleaved[off..]);
                        off += p;
                        if p == 0 {
                            thread::sleep(Duration::from_millis(4));
                        }
                    }
                    bytes_per_ch_played += n as u64;
                    let pos_ms = base_ms
                        + (bytes_per_ch_played * 8 * 1000) / info.dsd_sample_rate.max(1) as u64;
                    if let Ok(mut s) = shared.snapshot.lock() {
                        s.position_ms = pos_ms.min(info.duration_ms.max(pos_ms));
                        s.peak_l = 0.65;
                        s.peak_r = 0.65;
                    }
                }
                drop(asio);
                return Ok(eof);
            }
        }
    }

    // Mode 2: WASAPI Exclusive DoP (Bit-perfect 0x05/0xFA DoP to Topping DX3 Pro+!)
    let try_dop = out_cfg.dsd_mode == DsdOutputMode::DoP
        && out_cfg.backend != OutputBackend::WasapiShared;
    if try_dop {
        if let Ok(mut stream) = WasapiStream::open(
            out_cfg.device_id.as_deref(),
            info.dop_sample_rate,
            true,
            true,
        ) {
            let stream_info = stream.info().clone();
            if let Ok(mut s) = shared.snapshot.lock() {
                s.active_stream = Some(stream_info.clone());
                s.signal_path = format!(
                    "{} {:.2}MHz 1-bit  →  DoP Bit-Perfect  →  {}",
                    codec_label, dsd_mhz, stream_info.format_label
                );
            }
            stream.start().map_err(|e| e.to_string())?;
            let mut dop_buf = Vec::with_capacity(32768);
            let mut pending = Vec::with_capacity(65536);
            let mut frames_played = 0u64;
            let mut base_ms = 0u64;
            let mut eof = false;

            while !shared.stop_flag.load(Ordering::Acquire) {
                if drain_non_stop_cmds(rx, pending_play) {
                    break;
                }
                let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
                if seek != u64::MAX {
                    let _ = reader.seek_ms(seek);
                    pending.clear();
                    base_ms = seek;
                    frames_played = 0;
                }
                if shared.pause_flag.load(Ordering::Acquire) {
                    stream.stop();
                    while shared.pause_flag.load(Ordering::Acquire)
                        && !shared.stop_flag.load(Ordering::Acquire)
                    {
                        if drain_non_stop_cmds(rx, pending_play) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    if !shared.stop_flag.load(Ordering::Acquire) && pending_play.is_none() {
                        let _ = stream.start();
                    }
                    continue;
                }
                let avail = stream.wait_available_frames(60).unwrap_or(0);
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
                    // Pad trailing DoP frames with valid DSD silence (0x69)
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
                let pos_ms = base_ms + (frames_played * 1000) / info.dop_sample_rate.max(1) as u64;
                if let Ok(mut s) = shared.snapshot.lock() {
                    s.position_ms = pos_ms.min(info.duration_ms.max(pos_ms));
                    s.peak_l = 0.6;
                    s.peak_r = 0.6;
                }
            }
            stream.stop();
            return Ok(eof);
        }
    }

    // Mode 3: Software DSD->PCM FIR Decimation (works on ANY sound card + supports RealVinyl & 10-band EQ!)
    let target_pcm_rate = if info.dsd_sample_rate >= 5_644_800 {
        176_400
    } else {
        88_200
    };
    let mut decimator = DsdToPcm::new(info.dsd_sample_rate, target_pcm_rate);
    let mut dsp = DspChain::new(target_pcm_rate);
    let init_dsp = *shared.dsp_settings.lock().unwrap();
    dsp.apply_settings(init_dsp);

    let want_excl = out_cfg.backend == OutputBackend::WasapiExclusive;
    let mut stream = WasapiStream::open(
        out_cfg.device_id.as_deref(),
        target_pcm_rate,
        want_excl,
        false,
    )
    .or_else(|_| WasapiStream::open(out_cfg.device_id.as_deref(), target_pcm_rate, false, false))
    .map_err(|e| e.to_string())?;
    let out_rate = stream.output_rate();
    let stream_info = stream.info().clone();
    if let Ok(mut s) = shared.snapshot.lock() {
        s.active_stream = Some(stream_info.clone());
        s.signal_path = format!(
            "{} {:.2}MHz  →  FIR {}kHz  →  {}  →  {}",
            codec_label,
            dsd_mhz,
            target_pcm_rate / 1000,
            if init_dsp.vinyl_enabled && !init_dsp.direct_source {
                format!("RealVinyl({:?})", init_dsp.vinyl_mode)
            } else {
                "Float32".into()
            },
            stream_info.format_label
        );
    }
    stream.start().map_err(|e| e.to_string())?;

    let mut left = Vec::with_capacity(8192);
    let mut right = Vec::with_capacity(8192);
    let mut pcm_chunk = Vec::with_capacity(8192);
    let mut resampled = Vec::with_capacity(8192);
    let mut pending_f32 = Vec::with_capacity(32768);
    let mut phase = 0.0_f64;
    let mut frames_played = 0u64;
    let mut base_ms = 0u64;
    let mut eof = false;

    while !shared.stop_flag.load(Ordering::Acquire) {
        if drain_non_stop_cmds(rx, pending_play) {
            break;
        }
        let latest_dsp = *shared.dsp_settings.lock().unwrap();
        if latest_dsp != dsp.settings() {
            dsp.apply_settings(latest_dsp);
        }
        let seek = shared.seek_target_ms.swap(u64::MAX, Ordering::SeqCst);
        if seek != u64::MAX {
            let _ = reader.seek_ms(seek);
            decimator.reset();
            dsp.reset();
            pending_f32.clear();
            phase = 0.0;
            base_ms = seek;
            frames_played = 0;
        }
        if shared.pause_flag.load(Ordering::Acquire) {
            stream.stop();
            while shared.pause_flag.load(Ordering::Acquire)
                && !shared.stop_flag.load(Ordering::Acquire)
            {
                if drain_non_stop_cmds(rx, pending_play) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if !shared.stop_flag.load(Ordering::Acquire) && pending_play.is_none() {
                let _ = stream.start();
            }
            continue;
        }
        let avail = stream.wait_available_frames(60).unwrap_or(0);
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
                break;
            }
            pcm_chunk.clear();
            decimator.convert(&left, &right, &mut pcm_chunk);
            let (pl, pr) = dsp.process_f32(&mut pcm_chunk);
            if pl > peak_l {
                peak_l = pl;
            }
            if pr > peak_r {
                peak_r = pr;
            }
            if target_pcm_rate != out_rate {
                resample_stereo_linear(&pcm_chunk, target_pcm_rate, out_rate, &mut phase, &mut resampled);
                pending_f32.extend_from_slice(&resampled);
            } else {
                pending_f32.extend_from_slice(&pcm_chunk);
            }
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
            s.position_ms = pos_ms.min(info.duration_ms.max(pos_ms));
            if peak_l > 0.0 || peak_r > 0.0 {
                s.peak_l = peak_l;
                s.peak_r = peak_r;
            }
        }
    }
    stream.stop();
    Ok(eof)
}
