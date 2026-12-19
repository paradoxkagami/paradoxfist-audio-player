//! Windows WASAPI output supporting Shared Mode (with high-precision linear/sinc resampling)
//! and Event-Driven Exclusive Mode (bit-perfect 16/24/32-bit PCM up to 384 kHz + DoP DSD).

use crate::{ActiveStreamInfo, AudioDeviceInfo, OutputBackend, OutputError, SampleFormat};
use wasapi::{DeviceCollection, Direction, SampleType, StreamMode, WaveFormat};

pub fn list_wasapi_devices() -> Result<Vec<AudioDeviceInfo>, OutputError> {
    // Run COM MTA enumeration on a dedicated helper thread so we never pollute
    // the GUI main thread's STA apartment (required by Tauri/OleInitialize).
    std::thread::spawn(|| {
        let _ = wasapi::initialize_mta();
        let default_id = wasapi::get_default_device(&Direction::Render)
            .ok()
            .and_then(|d| d.get_id().ok());
        let collection = DeviceCollection::new(&Direction::Render)
            .map_err(|e| OutputError::Wasapi(e.to_string()))?;
        let count = collection
            .get_nbr_devices()
            .map_err(|e| OutputError::Wasapi(e.to_string()))?;
        let mut out = Vec::new();
        for i in 0..count {
            if let Ok(dev) = collection.get_device_at_index(i) {
                let id = dev.get_id().unwrap_or_default();
                let name = dev
                    .get_friendlyname()
                    .unwrap_or_else(|_| "Unknown WASAPI".into());
                let is_default = default_id.as_deref() == Some(id.as_str());
                out.push(AudioDeviceInfo {
                    id,
                    name,
                    backend: OutputBackend::WasapiExclusive,
                    is_default,
                });
            }
        }
        Ok(out)
    })
    .join()
    .map_err(|_| OutputError::Wasapi("WASAPI enumeration thread panicked".into()))?
}

fn find_wasapi_device(device_id: Option<&str>) -> Result<wasapi::Device, OutputError> {
    let _ = wasapi::initialize_mta();
    if let Some(target_id) = device_id {
        if !target_id.is_empty() {
            let collection = DeviceCollection::new(&Direction::Render)
                .map_err(|e| OutputError::Wasapi(e.to_string()))?;
            let count = collection
                .get_nbr_devices()
                .map_err(|e| OutputError::Wasapi(e.to_string()))?;
            for i in 0..count {
                if let Ok(dev) = collection.get_device_at_index(i) {
                    if dev.get_id().ok().as_deref() == Some(target_id) {
                        return Ok(dev);
                    }
                }
            }
        }
    }
    wasapi::get_default_device(&Direction::Render)
        .map_err(|e| OutputError::DeviceNotFound(e.to_string()))
}

pub struct WasapiStream {
    audio_client: wasapi::AudioClient,
    render_client: wasapi::AudioRenderClient,
    event_handle: wasapi::Handle,
    buffer_frames: u32,
    sample_format: SampleFormat,
    output_rate: u32,
    info: ActiveStreamInfo,
    byte_scratch: Vec<u8>,
}

impl WasapiStream {
    /// Opens WASAPI Shared or Exclusive stream.
    /// When `dop_mode` is true, requests Exclusive 24/32-bit integer at `requested_rate`
    /// (176400 / 352800 / 705600 Hz) for bit-perfect DoP transport to USB DACs (e.g. Topping DX3 Pro+).
    pub fn open(
        device_id: Option<&str>,
        requested_rate: u32,
        exclusive: bool,
        dop_mode: bool,
    ) -> Result<Self, OutputError> {
        let device = find_wasapi_device(device_id)?;
        let device_name = device
            .get_friendlyname()
            .unwrap_or_else(|_| "WASAPI Device".into());

        if exclusive || dop_mode {
            Self::open_exclusive(&device, &device_name, requested_rate, dop_mode)
        } else {
            Self::open_shared(&device, &device_name)
        }
    }

    fn open_shared(device: &wasapi::Device, device_name: &str) -> Result<Self, OutputError> {
        let mut audio_client = device
            .get_iaudioclient()
            .map_err(|e| OutputError::Wasapi(e.to_string()))?;
        let mix_fmt = audio_client
            .get_mixformat()
            .map_err(|e| OutputError::Wasapi(e.to_string()))?;
        let rate = mix_fmt.get_samplespersec();
        let wave_fmt = WaveFormat::new(32, 32, &SampleType::Float, rate as usize, 2, None);

        let (def_time, _min_time) = audio_client
            .get_device_period()
            .map_err(|e| OutputError::Wasapi(e.to_string()))?;
        audio_client
            .initialize_client(
                &wave_fmt,
                &Direction::Render,
                &StreamMode::EventsShared {
                    autoconvert: true,
                    buffer_duration_hns: def_time.max(200_000),
                },
            )
            .map_err(|e| OutputError::Wasapi(format!("Shared init failed: {}", e)))?;

        let event_handle = audio_client
            .set_get_eventhandle()
            .map_err(|e| OutputError::Wasapi(e.to_string()))?;
        let buffer_frames = audio_client
            .get_buffer_size()
            .map_err(|e| OutputError::Wasapi(e.to_string()))?;
        let render_client = audio_client
            .get_audiorenderclient()
            .map_err(|e| OutputError::Wasapi(e.to_string()))?;

        Ok(Self {
            audio_client,
            render_client,
            event_handle,
            buffer_frames,
            sample_format: SampleFormat::F32,
            output_rate: rate,
            info: ActiveStreamInfo {
                backend: OutputBackend::WasapiShared,
                device_name: device_name.to_string(),
                sample_rate: rate,
                bits: 32,
                format_label: format!("WASAPI Shared {} Hz / 32-bit float", rate),
                bit_perfect: false,
            },
            byte_scratch: Vec::with_capacity(buffer_frames as usize * 8),
        })
    }

    fn open_exclusive(
        device: &wasapi::Device,
        device_name: &str,
        rate: u32,
        dop_mode: bool,
    ) -> Result<Self, OutputError> {
        // Candidate bit-perfect hardware formats in descending precision order.
        // For DoP, only 24/32-bit integer formats carry the 0x05/0xFA marker cleanly.
        let candidates: &[(usize, usize, SampleType, SampleFormat, &str)] = if dop_mode {
            &[
                (32, 24, SampleType::Int, SampleFormat::Dop32, "24-in-32 DoP"),
                (32, 32, SampleType::Int, SampleFormat::Dop32, "32-bit DoP"),
                (24, 24, SampleType::Int, SampleFormat::Dop24, "24-bit DoP"),
            ]
        } else {
            &[
                (32, 32, SampleType::Int, SampleFormat::I32, "32-bit PCM"),
                (32, 24, SampleType::Int, SampleFormat::I24In32, "24-in-32 PCM"),
                (24, 24, SampleType::Int, SampleFormat::I24Packed, "24-bit PCM"),
                (32, 32, SampleType::Float, SampleFormat::F32, "32-bit float"),
                (16, 16, SampleType::Int, SampleFormat::I16, "16-bit PCM"),
            ]
        };

        let mut last_err = String::new();
        for &(store_bits, valid_bits, ref stype, sfmt, label) in candidates {
            let mut audio_client = match device.get_iaudioclient() {
                Ok(c) => c,
                Err(e) => {
                    last_err = e.to_string();
                    continue;
                }
            };
            let wave_fmt = WaveFormat::new(store_bits, valid_bits, stype, rate as usize, 2, None);
            match audio_client.is_supported_exclusive_with_quirks(&wave_fmt) {
                Ok(actual_fmt) => {
                    let (def_time, min_time) = audio_client
                        .get_device_period()
                        .unwrap_or((100_000, 100_000));
                    // 20 ms period for rock-solid Hi-Res / DSD352.8k streaming
                    let period = def_time.max(min_time).max(200_000);
                    let init_res = audio_client.initialize_client(
                        &actual_fmt,
                        &Direction::Render,
                        &StreamMode::EventsExclusive { period_hns: period },
                    );
                    let init_res = if init_res.is_err() {
                        // Retry with driver's exact default period (required by some XMOS USB DACs)
                        if let Ok(mut retry_client) = device.get_iaudioclient() {
                            let r = retry_client.initialize_client(
                                &actual_fmt,
                                &Direction::Render,
                                &StreamMode::EventsExclusive { period_hns: def_time },
                            );
                            if r.is_ok() {
                                audio_client = retry_client;
                            }
                            r
                        } else {
                            init_res
                        }
                    } else {
                        init_res
                    };

                    match init_res {
                        Ok(()) => {
                            let event_handle = audio_client
                                .set_get_eventhandle()
                                .map_err(|e| OutputError::Wasapi(e.to_string()))?;
                            let buffer_frames = audio_client
                                .get_buffer_size()
                                .map_err(|e| OutputError::Wasapi(e.to_string()))?;
                            let render_client = audio_client
                                .get_audiorenderclient()
                                .map_err(|e| OutputError::Wasapi(e.to_string()))?;
                            let bytes_per_frame = (store_bits / 8) * 2;
                            return Ok(Self {
                                audio_client,
                                render_client,
                                event_handle,
                                buffer_frames,
                                sample_format: sfmt,
                                output_rate: rate,
                                info: ActiveStreamInfo {
                                    backend: OutputBackend::WasapiExclusive,
                                    device_name: device_name.to_string(),
                                    sample_rate: rate,
                                    bits: valid_bits as u16,
                                    format_label: format!("WASAPI Exclusive {} Hz / {}", rate, label),
                                    bit_perfect: true,
                                },
                                byte_scratch: Vec::with_capacity(
                                    buffer_frames as usize * bytes_per_frame,
                                ),
                            });
                        }
                        Err(e) => {
                            last_err = format!("{} @ {}Hz: {}", label, rate, e);
                        }
                    }
                }
                Err(e) => {
                    last_err = format!("{} @ {}Hz unsupported: {}", label, rate, e);
                }
            }
        }
        Err(OutputError::UnsupportedFormat(format!(
            "Exclusive {} @ {}Hz failed ({})",
            device_name, rate, last_err
        )))
    }

    pub fn info(&self) -> &ActiveStreamInfo {
        &self.info
    }

    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    pub fn sample_format(&self) -> SampleFormat {
        self.sample_format
    }

    pub fn buffer_frames(&self) -> u32 {
        self.buffer_frames
    }

    pub fn start(&self) -> Result<(), OutputError> {
        // Pre-fill initial buffer with silence so Exclusive event callback fires immediately
        let bpf = self.bytes_per_frame();
        let silence = vec![0u8; self.buffer_frames as usize * bpf];
        let _ = self
            .render_client
            .write_to_device(self.buffer_frames as usize, &silence, None);
        self.audio_client
            .start_stream()
            .map_err(|e| OutputError::Wasapi(e.to_string()))
    }

    pub fn stop(&self) {
        let _ = self.audio_client.stop_stream();
    }

    pub fn reset(&self) {
        let _ = self.audio_client.stop_stream();
        let _ = self.audio_client.reset_stream();
    }

    fn bytes_per_frame(&self) -> usize {
        match self.sample_format {
            SampleFormat::F32
            | SampleFormat::I32
            | SampleFormat::I24In32
            | SampleFormat::Dop32 => 8,
            SampleFormat::I24Packed | SampleFormat::Dop24 => 6,
            SampleFormat::I16 => 4,
            SampleFormat::NativeDsd => 2,
        }
    }

    /// Waits for next WASAPI buffer event and returns the number of frames available to write.
    pub fn wait_available_frames(&self, timeout_ms: u32) -> Result<usize, OutputError> {
        let _ = self.event_handle.wait_for_event(timeout_ms);
        if self.info.backend == OutputBackend::WasapiExclusive {
            // In event-driven Exclusive mode, each wakeup requests a full buffer_frames period
            Ok(self.buffer_frames as usize)
        } else {
            let padding = self
                .audio_client
                .get_current_padding()
                .map_err(|e| OutputError::Wasapi(e.to_string()))?;
            Ok(self.buffer_frames.saturating_sub(padding) as usize)
        }
    }

    /// Writes interleaved stereo f32 samples (length = frames * 2) to WASAPI.
    pub fn write_f32(&mut self, stereo_f32: &[f32]) -> Result<(), OutputError> {
        let frames = stereo_f32.len() / 2;
        if frames == 0 {
            return Ok(());
        }
        self.byte_scratch.clear();
        match self.sample_format {
            SampleFormat::F32 => {
                self.byte_scratch.reserve(stereo_f32.len() * 4);
                for &s in stereo_f32 {
                    self.byte_scratch.extend_from_slice(&s.to_le_bytes());
                }
            }
            SampleFormat::I32 | SampleFormat::I24In32 => {
                self.byte_scratch.reserve(stereo_f32.len() * 4);
                for &s in stereo_f32 {
                    let q = ((s.clamp(-1.0, 1.0) as f64) * 2_147_483_647.0)
                        .round()
                        .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
                    let q = if self.sample_format == SampleFormat::I24In32 {
                        q & !0xFF
                    } else {
                        q
                    };
                    self.byte_scratch.extend_from_slice(&q.to_le_bytes());
                }
            }
            SampleFormat::I24Packed => {
                self.byte_scratch.reserve(stereo_f32.len() * 3);
                for &s in stereo_f32 {
                    let q = (s.clamp(-1.0, 1.0) * 8_388_607.0)
                        .round()
                        .clamp(-8_388_608.0, 8_388_607.0) as i32;
                    self.byte_scratch.push((q & 0xFF) as u8);
                    self.byte_scratch.push(((q >> 8) & 0xFF) as u8);
                    self.byte_scratch.push(((q >> 16) & 0xFF) as u8);
                }
            }
            SampleFormat::I16 => {
                self.byte_scratch.reserve(stereo_f32.len() * 2);
                for &s in stereo_f32 {
                    let q = (s.clamp(-1.0, 1.0) * 32767.0)
                        .round()
                        .clamp(-32768.0, 32767.0) as i16;
                    self.byte_scratch.extend_from_slice(&q.to_le_bytes());
                }
            }
            SampleFormat::Dop32 | SampleFormat::Dop24 | SampleFormat::NativeDsd => {
                return Err(OutputError::UnsupportedFormat(
                    "write_f32 called on DSD/DoP stream".into(),
                ));
            }
        }
        self.render_client
            .write_to_device(frames, &self.byte_scratch, None)
            .map_err(|e| OutputError::Wasapi(e.to_string()))
    }

    /// Writes pre-packed 32-bit LE DoP frames (`[0x00, b1, b0, marker]`, 8 bytes/stereo frame).
    /// Automatically strips padding byte 0 if hardware negotiated 24-bit packed DoP.
    pub fn write_dop_32le(&mut self, dop32_bytes: &[u8]) -> Result<(), OutputError> {
        let frames = dop32_bytes.len() / 8;
        if frames == 0 {
            return Ok(());
        }
        match self.sample_format {
            SampleFormat::Dop32 => self
                .render_client
                .write_to_device(frames, &dop32_bytes[..frames * 8], None)
                .map_err(|e| OutputError::Wasapi(e.to_string())),
            SampleFormat::Dop24 => {
                self.byte_scratch.clear();
                self.byte_scratch.reserve(frames * 6);
                for sample4 in dop32_bytes[..frames * 8].chunks_exact(4) {
                    // Drop LSB padding byte [0], keep [b1, b0, marker]
                    self.byte_scratch.extend_from_slice(&sample4[1..4]);
                }
                self.render_client
                    .write_to_device(frames, &self.byte_scratch, None)
                    .map_err(|e| OutputError::Wasapi(e.to_string()))
            }
            _ => Err(OutputError::UnsupportedFormat(
                "write_dop_32le called on non-DoP stream".into(),
            )),
        }
    }
}
