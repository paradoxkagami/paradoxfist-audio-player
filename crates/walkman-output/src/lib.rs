pub mod asio_out;
pub mod resampler;
pub mod wasapi_out;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputBackend {
    WasapiShared,
    WasapiExclusive,
    Asio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DsdOutputMode {
    /// Bit-perfect DoP (DSD over PCM) via WASAPI Exclusive or ASIO PCM
    DoP,
    /// Native 1-bit DSD via ASIO kASIODSDFormat (Topping DX3 Pro+ etc.)
    NativeAsio,
    /// Software FIR decimation to 88.2 / 176.4 kHz PCM (works on any DAC, supports Vinyl/EQ)
    Pcm,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub backend: OutputBackend,
    pub is_default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SampleFormat {
    F32,
    I32,
    I24In32,
    I24Packed,
    I16,
    /// Raw 32-bit LE DoP frames ([0x00, b1, b0, marker])
    Dop32,
    /// Raw 24-bit packed LE DoP frames ([b1, b0, marker])
    Dop24,
    /// Raw planar 1-bit DSD bytes (MSB first per channel)
    NativeDsd,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveStreamInfo {
    pub backend: OutputBackend,
    pub device_name: String,
    pub sample_rate: u32,
    pub bits: u16,
    pub format_label: String,
    pub bit_perfect: bool,
}

#[derive(Debug, Error)]
pub enum OutputError {
    #[error("Audio device not found: {0}")]
    DeviceNotFound(String),
    #[error("WASAPI error: {0}")]
    Wasapi(String),
    #[error("ASIO error: {0}")]
    Asio(String),
    #[error("Unsupported format: {0}")]
    UnsupportedFormat(String),
}

pub fn list_all_devices() -> Vec<AudioDeviceInfo> {
    let mut list = Vec::new();
    if let Ok(mut wasapi_devs) = wasapi_out::list_wasapi_devices() {
        list.append(&mut wasapi_devs);
    }
    let mut asio_devs = asio_out::list_asio_drivers();
    list.append(&mut asio_devs);
    list
}
