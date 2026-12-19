//! Pure-Rust Windows COM ASIO driver loader for Topping DX3 Pro+ & pro USB DACs.
//! Supports ASIO PCM (32/24/16-bit/float with TPDF dither), DoP, and ASIO Native DSD
//! (`kAsioSetIoFormat = kASIODSDFormat`), with race-free Drop ordering, singleton
//! protection, atomic whole-frame ringbuf reads, and clean Pause/Flush handling.

use crate::{ActiveStreamInfo, AudioDeviceInfo, OutputBackend, OutputError, SampleFormat};
use ringbuf::traits::{Consumer, Observer};
use ringbuf::HeapCons;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use walkman_dsp::dither::TpdfDither;
use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::System::Com::{
    CLSIDFromString, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE,
    KEY_READ, REG_VALUE_TYPE,
};

#[link(name = "ole32")]
extern "system" {
    fn CoCreateInstance(
        rclsid: *const GUID,
        p_unk_outer: *mut c_void,
        dw_cls_context: u32,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> i32;
}

const ASE_OK: i32 = 0;
const ASE_SUCCESS: i32 = 0x3f4847a0;
const K_ASIO_SET_IO_FORMAT: i32 = 0x2311_1961;
const K_ASIO_PCM_FORMAT: i32 = 0;
const K_ASIO_DSD_FORMAT: i32 = 1;

const ASIOST_INT16_LSB: i32 = 16;
const ASIOST_INT24_LSB: i32 = 17;
const ASIOST_INT32_LSB: i32 = 18;
const ASIOST_FLOAT32_LSB: i32 = 19;
const ASIOST_INT32_LSB24: i32 = 23;
const ASIOST_DSD_INT8_LSB1: i32 = 32;
const ASIOST_DSD_INT8_MSB1: i32 = 33;
// Note: ASIOSTDSDInt8NER8 (40) is 1-sample-per-byte unpacked DSD (not 8 packed 1-bit samples/byte)
// and is intentionally rejected so player.rs falls back cleanly to DoP or DSD->PCM.
const ASIOST_DSD_INT8_NER8: i32 = 40;

#[repr(C)]
struct AsioIoFormat {
    format_type: i32,
    future: [u8; 512 - 4],
}

#[repr(C)]
struct AsioChannelInfo {
    channel: i32,
    is_input: i32,
    is_active: i32,
    channel_group: i32,
    sample_type: i32,
    name: [u8; 32],
}

#[repr(C)]
struct AsioBufferInfo {
    is_input: i32,
    channel_num: i32,
    buffers: [*mut c_void; 2],
}

#[repr(C)]
struct AsioCallbacks {
    buffer_switch: extern "C" fn(double_buffer_index: i32, direct_process: i32),
    sample_rate_did_change: extern "C" fn(s_rate: f64),
    asio_message:
        extern "C" fn(selector: i32, value: i32, message: *mut c_void, opt: *mut f64) -> i32,
    buffer_switch_time_info: extern "C" fn(
        params: *mut c_void,
        double_buffer_index: i32,
        direct_process: i32,
    ) -> *mut c_void,
}

#[repr(C)]
struct IAsioVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    init: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32,
    get_driver_name: unsafe extern "C" fn(*mut c_void, *mut u8),
    get_driver_version: unsafe extern "C" fn(*mut c_void) -> i32,
    get_error_message: unsafe extern "C" fn(*mut c_void, *mut u8),
    start: unsafe extern "C" fn(*mut c_void) -> i32,
    stop: unsafe extern "C" fn(*mut c_void) -> i32,
    get_channels: unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32) -> i32,
    get_latencies: unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32) -> i32,
    get_buffer_size:
        unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32, *mut i32, *mut i32) -> i32,
    can_sample_rate: unsafe extern "C" fn(*mut c_void, f64) -> i32,
    get_sample_rate: unsafe extern "C" fn(*mut c_void, *mut f64) -> i32,
    set_sample_rate: unsafe extern "C" fn(*mut c_void, f64) -> i32,
    get_clock_sources: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut i32) -> i32,
    set_clock_source: unsafe extern "C" fn(*mut c_void, i32) -> i32,
    get_sample_position: unsafe extern "C" fn(*mut c_void, *mut i64, *mut i64) -> i32,
    get_channel_info: unsafe extern "C" fn(*mut c_void, *mut AsioChannelInfo) -> i32,
    create_buffers: unsafe extern "C" fn(
        *mut c_void,
        *mut AsioBufferInfo,
        i32,
        i32,
        *const AsioCallbacks,
    ) -> i32,
    dispose_buffers: unsafe extern "C" fn(*mut c_void) -> i32,
    control_panel: unsafe extern "C" fn(*mut c_void) -> i32,
    future: unsafe extern "C" fn(*mut c_void, i32, *mut c_void) -> i32,
    output_ready: unsafe extern "C" fn(*mut c_void) -> i32,
}

#[repr(C)]
struct IAsio {
    vtbl: *const IAsioVtbl,
}

const BIT_REVERSE: [u8; 256] = {
    let mut tbl = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut r = 0u8;
        let mut b = 0u8;
        while b < 8 {
            r = (r << 1) | (((i as u8) >> b) & 1);
            b += 1;
        }
        tbl[i] = r;
        i += 1;
    }
    tbl
};

struct AsioCallbackState {
    driver: *mut IAsio,
    buf_l: [*mut u8; 2],
    buf_r: [*mut u8; 2],
    buffer_samples: usize,
    sample_type: i32,
    is_native_dsd: bool,
    is_dop: bool,
    pcm_cons: Option<HeapCons<f32>>,
    raw_cons: Option<HeapCons<u8>>,
    dither: TpdfDither,
}

unsafe impl Send for AsioCallbackState {}

static ASIO_STATE: Mutex<Option<AsioCallbackState>> = Mutex::new(None);
static ASIO_IN_USE: AtomicBool = AtomicBool::new(false);
static ASIO_ACTIVE: AtomicBool = AtomicBool::new(false);
static ASIO_PAUSED: AtomicBool = AtomicBool::new(false);

fn lock_asio_state() -> std::sync::MutexGuard<'static, Option<AsioCallbackState>> {
    ASIO_STATE.lock().unwrap_or_else(|e| e.into_inner())
}

unsafe fn write_silence_buffers(dst_l: *mut u8, dst_r: *mut u8, frames: usize, sample_type: i32, is_native_dsd: bool) {
    if is_native_dsd {
        let nbytes = frames / 8;
        std::slice::from_raw_parts_mut(dst_l, nbytes).fill(0x69);
        std::slice::from_raw_parts_mut(dst_r, nbytes).fill(0x69);
        return;
    }
    let bps = match sample_type {
        ASIOST_INT32_LSB | ASIOST_INT32_LSB24 | ASIOST_FLOAT32_LSB => 4,
        ASIOST_INT24_LSB => 3,
        ASIOST_INT16_LSB => 2,
        _ => 4,
    };
    std::slice::from_raw_parts_mut(dst_l, frames * bps).fill(0);
    std::slice::from_raw_parts_mut(dst_r, frames * bps).fill(0);
}

extern "C" fn asio_buffer_switch(double_buffer_index: i32, _direct_process: i32) {
    if !ASIO_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let idx = (double_buffer_index & 1) as usize;
    if let Ok(mut guard) = ASIO_STATE.try_lock() {
        let Some(st) = guard.as_mut() else {
            return;
        };
        if !ASIO_ACTIVE.load(Ordering::Acquire) {
            return;
        }
        let dst_l = st.buf_l[idx];
        let dst_r = st.buf_r[idx];
        let frames = st.buffer_samples;

        unsafe {
            if ASIO_PAUSED.load(Ordering::Acquire) {
                write_silence_buffers(dst_l, dst_r, frames, st.sample_type, st.is_native_dsd);
            } else if st.is_native_dsd {
                let nbytes = frames / 8;
                let slice_l = std::slice::from_raw_parts_mut(dst_l, nbytes);
                let slice_r = std::slice::from_raw_parts_mut(dst_r, nbytes);
                let reverse = st.sample_type == ASIOST_DSD_INT8_LSB1;
                if let Some(cons) = st.raw_cons.as_mut() {
                    // Atomic whole-pair read: never pop L without R
                    for i in 0..nbytes {
                        if cons.occupied_len() >= 2 {
                            let lb = cons.try_pop().unwrap_or(0x69);
                            let rb = cons.try_pop().unwrap_or(0x69);
                            slice_l[i] = if reverse { BIT_REVERSE[lb as usize] } else { lb };
                            slice_r[i] = if reverse { BIT_REVERSE[rb as usize] } else { rb };
                        } else {
                            slice_l[i] = 0x69;
                            slice_r[i] = 0x69;
                        }
                    }
                } else {
                    slice_l.fill(0x69);
                    slice_r.fill(0x69);
                }
            } else if st.is_dop {
                if let Some(cons) = st.raw_cons.as_mut() {
                    match st.sample_type {
                        ASIOST_INT32_LSB | ASIOST_INT32_LSB24 => {
                            let sl = std::slice::from_raw_parts_mut(dst_l, frames * 4);
                            let sr = std::slice::from_raw_parts_mut(dst_r, frames * 4);
                            for f in 0..frames {
                                // Only pop when a complete 8-byte stereo DoP frame is available
                                if cons.occupied_len() >= 8 {
                                    let mut tmp = [0u8; 8];
                                    cons.pop_slice(&mut tmp);
                                    sl[f * 4..f * 4 + 4].copy_from_slice(&tmp[0..4]);
                                    sr[f * 4..f * 4 + 4].copy_from_slice(&tmp[4..8]);
                                } else {
                                    sl[f * 4..f * 4 + 4].fill(0);
                                    sr[f * 4..f * 4 + 4].fill(0);
                                }
                            }
                        }
                        ASIOST_INT24_LSB => {
                            let sl = std::slice::from_raw_parts_mut(dst_l, frames * 3);
                            let sr = std::slice::from_raw_parts_mut(dst_r, frames * 3);
                            for f in 0..frames {
                                if cons.occupied_len() >= 8 {
                                    let mut tmp = [0u8; 8];
                                    cons.pop_slice(&mut tmp);
                                    sl[f * 3..f * 3 + 3].copy_from_slice(&tmp[1..4]);
                                    sr[f * 3..f * 3 + 3].copy_from_slice(&tmp[5..8]);
                                } else {
                                    sl[f * 3..f * 3 + 3].fill(0);
                                    sr[f * 3..f * 3 + 3].fill(0);
                                }
                            }
                        }
                        _ => {
                            write_silence_buffers(dst_l, dst_r, frames, st.sample_type, false);
                        }
                    }
                }
            } else if let Some(cons) = st.pcm_cons.as_mut() {
                match st.sample_type {
                    ASIOST_INT32_LSB | ASIOST_INT32_LSB24 => {
                        let sl = std::slice::from_raw_parts_mut(dst_l as *mut i32, frames);
                        let sr = std::slice::from_raw_parts_mut(dst_r as *mut i32, frames);
                        let mask = if st.sample_type == ASIOST_INT32_LSB24 {
                            !0xFF_i32
                        } else {
                            !0_i32
                        };
                        for f in 0..frames {
                            let (l, r) = if cons.occupied_len() >= 2 {
                                let mut pair = [0.0_f32; 2];
                                cons.pop_slice(&mut pair);
                                (pair[0].clamp(-1.0, 1.0), pair[1].clamp(-1.0, 1.0))
                            } else {
                                (0.0, 0.0)
                            };
                            sl[f] = ((l as f64 * 2_147_483_647.0).round() as i32) & mask;
                            sr[f] = ((r as f64 * 2_147_483_647.0).round() as i32) & mask;
                        }
                    }
                    ASIOST_INT24_LSB => {
                        let sl = std::slice::from_raw_parts_mut(dst_l, frames * 3);
                        let sr = std::slice::from_raw_parts_mut(dst_r, frames * 3);
                        for f in 0..frames {
                            let (l, r) = if cons.occupied_len() >= 2 {
                                let mut pair = [0.0_f32; 2];
                                cons.pop_slice(&mut pair);
                                (pair[0].clamp(-1.0, 1.0), pair[1].clamp(-1.0, 1.0))
                            } else {
                                (0.0, 0.0)
                            };
                            let ql = (l * 8_388_607.0).round() as i32;
                            let qr = (r * 8_388_607.0).round() as i32;
                            sl[f * 3] = (ql & 0xFF) as u8;
                            sl[f * 3 + 1] = ((ql >> 8) & 0xFF) as u8;
                            sl[f * 3 + 2] = ((ql >> 16) & 0xFF) as u8;
                            sr[f * 3] = (qr & 0xFF) as u8;
                            sr[f * 3 + 1] = ((qr >> 8) & 0xFF) as u8;
                            sr[f * 3 + 2] = ((qr >> 16) & 0xFF) as u8;
                        }
                    }
                    ASIOST_FLOAT32_LSB => {
                        let sl = std::slice::from_raw_parts_mut(dst_l as *mut f32, frames);
                        let sr = std::slice::from_raw_parts_mut(dst_r as *mut f32, frames);
                        for f in 0..frames {
                            if cons.occupied_len() >= 2 {
                                let mut pair = [0.0_f32; 2];
                                cons.pop_slice(&mut pair);
                                sl[f] = pair[0];
                                sr[f] = pair[1];
                            } else {
                                sl[f] = 0.0;
                                sr[f] = 0.0;
                            }
                        }
                    }
                    ASIOST_INT16_LSB => {
                        let sl = std::slice::from_raw_parts_mut(dst_l as *mut i16, frames);
                        let sr = std::slice::from_raw_parts_mut(dst_r as *mut i16, frames);
                        for f in 0..frames {
                            let (l, r) = if cons.occupied_len() >= 2 {
                                let mut pair = [0.0_f32; 2];
                                cons.pop_slice(&mut pair);
                                (pair[0], pair[1])
                            } else {
                                (0.0, 0.0)
                            };
                            sl[f] = st.dither.quantize_i16(l);
                            sr[f] = st.dither.quantize_i16(r);
                        }
                    }
                    _ => {
                        write_silence_buffers(dst_l, dst_r, frames, st.sample_type, false);
                    }
                }
            }
            if !st.driver.is_null() {
                ((*(*st.driver).vtbl).output_ready)(st.driver as *mut c_void);
            }
        }
    }
}

extern "C" fn asio_sample_rate_changed(_sr: f64) {}

extern "C" fn asio_message(
    selector: i32,
    value: i32,
    _message: *mut c_void,
    _opt: *mut f64,
) -> i32 {
    match selector {
        1 => match value {
            1 | 2 | 3 | 5 | 6 => 1,
            _ => 0,
        },
        2 => 2,
        3 => 1,
        _ => 0,
    }
}

extern "C" fn asio_buffer_switch_time_info(
    _params: *mut c_void,
    double_buffer_index: i32,
    direct_process: i32,
) -> *mut c_void {
    asio_buffer_switch(double_buffer_index, direct_process);
    ptr::null_mut()
}

static ASIO_CALLBACKS: AsioCallbacks = AsioCallbacks {
    buffer_switch: asio_buffer_switch,
    sample_rate_did_change: asio_sample_rate_changed,
    asio_message,
    buffer_switch_time_info: asio_buffer_switch_time_info,
};

pub fn list_asio_drivers() -> Vec<AudioDeviceInfo> {
    let mut results = Vec::new();
    unsafe {
        let mut root = HKEY::default();
        let subkey = HSTRING::from("SOFTWARE\\ASIO");
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, &subkey, 0, KEY_READ, &mut root).is_err() {
            return results;
        }
        let mut index = 0u32;
        loop {
            let mut name_buf = [0u16; 256];
            let mut name_len = name_buf.len() as u32;
            let status = RegEnumKeyExW(
                root,
                index,
                windows::core::PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                windows::core::PWSTR::null(),
                None,
                None,
            );
            if status.is_err() {
                break;
            }
            index += 1;
            let key_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            let mut sub = HKEY::default();
            let sub_h = HSTRING::from(&key_name);
            if RegOpenKeyExW(root, &sub_h, 0, KEY_READ, &mut sub).is_ok() {
                let clsid = query_reg_string(sub, "CLSID");
                let desc = query_reg_string(sub, "Description").unwrap_or_else(|| key_name.clone());
                let _ = RegCloseKey(sub);
                if let Some(clsid_str) = clsid {
                    let display = if desc.trim().is_empty() {
                        key_name.clone()
                    } else {
                        desc
                    };
                    results.push(AudioDeviceInfo {
                        id: clsid_str,
                        name: format!("ASIO: {}", display),
                        backend: OutputBackend::Asio,
                        is_default: false,
                    });
                }
            }
        }
        let _ = RegCloseKey(root);
    }
    results
}

unsafe fn query_reg_string(key: HKEY, value_name: &str) -> Option<String> {
    let val_h = HSTRING::from(value_name);
    let mut buf = [0u16; 256];
    let mut byte_len = (buf.len() * 2) as u32;
    let mut rtype = REG_VALUE_TYPE::default();
    if RegQueryValueExW(
        key,
        PCWSTR(val_h.as_ptr()),
        None,
        Some(&mut rtype),
        Some(buf.as_mut_ptr() as *mut u8),
        Some(&mut byte_len),
    )
    .is_ok()
    {
        let u16_len = (byte_len as usize) / 2;
        let trimmed = buf[..u16_len]
            .iter()
            .take_while(|&&c| c != 0)
            .copied()
            .collect::<Vec<_>>();
        Some(String::from_utf16_lossy(&trimmed))
    } else {
        None
    }
}

pub struct AsioStream {
    driver: *mut IAsio,
    info: ActiveStreamInfo,
    sample_format: SampleFormat,
}

unsafe impl Send for AsioStream {}

impl AsioStream {
    pub fn open(
        clsid_str: &str,
        device_name: &str,
        sample_rate: u32,
        is_native_dsd: bool,
        is_dop: bool,
        pcm_cons: Option<HeapCons<f32>>,
        raw_cons: Option<HeapCons<u8>>,
    ) -> Result<Self, OutputError> {
        // Singleton guard: ASIO driver callbacks are process-global
        if ASIO_IN_USE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(OutputError::Asio(
                "Another ASIO stream is already active".into(),
            ));
        }

        let res = Self::open_inner(
            clsid_str,
            device_name,
            sample_rate,
            is_native_dsd,
            is_dop,
            pcm_cons,
            raw_cons,
        );
        if res.is_err() {
            ASIO_IN_USE.store(false, Ordering::Release);
        }
        res
    }

    fn open_inner(
        clsid_str: &str,
        device_name: &str,
        sample_rate: u32,
        is_native_dsd: bool,
        is_dop: bool,
        pcm_cons: Option<HeapCons<f32>>,
        raw_cons: Option<HeapCons<u8>>,
    ) -> Result<Self, OutputError> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let h_clsid = HSTRING::from(clsid_str);
            let clsid = CLSIDFromString(PCWSTR(h_clsid.as_ptr())).map_err(|e| {
                OutputError::Asio(format!("Invalid ASIO CLSID {}: {}", clsid_str, e))
            })?;

            let mut raw_ptr: *mut c_void = ptr::null_mut();
            let hr = CoCreateInstance(
                &clsid,
                ptr::null_mut(),
                CLSCTX_INPROC_SERVER.0,
                &clsid,
                &mut raw_ptr,
            );
            if hr < 0 || raw_ptr.is_null() {
                return Err(OutputError::Asio(format!(
                    "CoCreateInstance failed (hr=0x{:08x})",
                    hr as u32
                )));
            }
            let driver = raw_ptr as *mut IAsio;
            let vtbl = &*(*driver).vtbl;

            if (vtbl.init)(raw_ptr, ptr::null_mut()) == 0 {
                let mut msg = [0u8; 128];
                (vtbl.get_error_message)(raw_ptr, msg.as_mut_ptr());
                let err_str = String::from_utf8_lossy(&msg)
                    .trim_end_matches('\0')
                    .to_string();
                (vtbl.release)(raw_ptr);
                return Err(OutputError::Asio(format!("ASIO init failed: {}", err_str)));
            }

            let mut io_fmt = AsioIoFormat {
                format_type: if is_native_dsd {
                    K_ASIO_DSD_FORMAT
                } else {
                    K_ASIO_PCM_FORMAT
                },
                future: [0u8; 508],
            };
            let fmt_rc = (vtbl.future)(
                raw_ptr,
                K_ASIO_SET_IO_FORMAT,
                &mut io_fmt as *mut _ as *mut c_void,
            );
            if is_native_dsd && fmt_rc != ASE_SUCCESS && fmt_rc != ASE_OK {
                (vtbl.release)(raw_ptr);
                return Err(OutputError::Asio(format!(
                    "Driver does not support ASIO Native DSD (rc=0x{:x})",
                    fmt_rc
                )));
            }

            let sr_rc = (vtbl.set_sample_rate)(raw_ptr, sample_rate as f64);
            if sr_rc != ASE_OK && sr_rc != ASE_SUCCESS {
                (vtbl.release)(raw_ptr);
                return Err(OutputError::Asio(format!(
                    "ASIO setSampleRate({}) failed (rc={})",
                    sample_rate, sr_rc
                )));
            }

            let mut min_sz = 0i32;
            let mut max_sz = 0i32;
            let mut pref_sz = 0i32;
            let mut gran = 0i32;
            if (vtbl.get_buffer_size)(raw_ptr, &mut min_sz, &mut max_sz, &mut pref_sz, &mut gran)
                != ASE_OK
            {
                (vtbl.release)(raw_ptr);
                return Err(OutputError::Asio("ASIO getBufferSize failed".into()));
            }
            let buf_sz = pref_sz.max(min_sz).max(256);
            if is_native_dsd && (buf_sz % 8 != 0) {
                (vtbl.release)(raw_ptr);
                return Err(OutputError::Asio(format!(
                    "ASIO DSD buffer size {} is not 8-bit aligned",
                    buf_sz
                )));
            }

            let mut ch_info = AsioChannelInfo {
                channel: 0,
                is_input: 0,
                is_active: 0,
                channel_group: 0,
                sample_type: -1,
                name: [0u8; 32],
            };
            let ch_rc = (vtbl.get_channel_info)(raw_ptr, &mut ch_info);
            if ch_rc != ASE_OK && ch_rc != ASE_SUCCESS {
                (vtbl.release)(raw_ptr);
                return Err(OutputError::Asio(format!(
                    "ASIO getChannelInfo failed (rc={})",
                    ch_rc
                )));
            }
            let stype = ch_info.sample_type;

            // Validate sample_type strictly before creating buffers
            let (sfmt, bits, mode_str) = if is_native_dsd {
                match stype {
                    ASIOST_DSD_INT8_LSB1 | ASIOST_DSD_INT8_MSB1 => (
                        SampleFormat::NativeDsd,
                        1u16,
                        format!(
                            "ASIO Native DSD {:.2} MHz (type {})",
                            sample_rate as f64 / 1_000_000.0,
                            stype
                        ),
                    ),
                    ASIOST_DSD_INT8_NER8 => {
                        (vtbl.release)(raw_ptr);
                        return Err(OutputError::Asio(
                            "ASIO DSD sample_type=40 (DSDInt8NER8, 1-sample-per-byte) is unsupported; use DoP or DSD->PCM".into(),
                        ));
                    }
                    other => {
                        (vtbl.release)(raw_ptr);
                        return Err(OutputError::Asio(format!(
                            "Unsupported ASIO DSD sample_type={}",
                            other
                        )));
                    }
                }
            } else if is_dop {
                match stype {
                    ASIOST_INT32_LSB | ASIOST_INT32_LSB24 => (
                        SampleFormat::Dop32,
                        24u16,
                        format!("ASIO DoP {} Hz (32-bit)", sample_rate),
                    ),
                    ASIOST_INT24_LSB => (
                        SampleFormat::Dop24,
                        24u16,
                        format!("ASIO DoP {} Hz (24-bit)", sample_rate),
                    ),
                    other => {
                        (vtbl.release)(raw_ptr);
                        return Err(OutputError::Asio(format!(
                            "Unsupported ASIO DoP sample_type={}",
                            other
                        )));
                    }
                }
            } else {
                match stype {
                    ASIOST_INT32_LSB => (
                        SampleFormat::I32,
                        32,
                        format!("ASIO {} Hz / 32-bit PCM", sample_rate),
                    ),
                    ASIOST_INT32_LSB24 => (
                        SampleFormat::I24In32,
                        24,
                        format!("ASIO {} Hz / 24-in-32 PCM", sample_rate),
                    ),
                    ASIOST_INT24_LSB => (
                        SampleFormat::I24Packed,
                        24,
                        format!("ASIO {} Hz / 24-bit PCM", sample_rate),
                    ),
                    ASIOST_FLOAT32_LSB => (
                        SampleFormat::F32,
                        32,
                        format!("ASIO {} Hz / 32-bit float", sample_rate),
                    ),
                    ASIOST_INT16_LSB => (
                        SampleFormat::I16,
                        16,
                        format!("ASIO {} Hz / 16-bit PCM", sample_rate),
                    ),
                    other => {
                        (vtbl.release)(raw_ptr);
                        return Err(OutputError::Asio(format!(
                            "Unsupported ASIO PCM sample_type={}",
                            other
                        )));
                    }
                }
            };

            let mut buf_infos = [
                AsioBufferInfo {
                    is_input: 0,
                    channel_num: 0,
                    buffers: [ptr::null_mut(); 2],
                },
                AsioBufferInfo {
                    is_input: 0,
                    channel_num: 1,
                    buffers: [ptr::null_mut(); 2],
                },
            ];
            let cb_rc = (vtbl.create_buffers)(
                raw_ptr,
                buf_infos.as_mut_ptr(),
                2,
                buf_sz,
                &ASIO_CALLBACKS,
            );
            if cb_rc != ASE_OK && cb_rc != ASE_SUCCESS {
                (vtbl.release)(raw_ptr);
                return Err(OutputError::Asio(format!(
                    "ASIO createBuffers({}) failed (rc={})",
                    buf_sz, cb_rc
                )));
            }

            ASIO_PAUSED.store(false, Ordering::Release);
            {
                let mut guard = lock_asio_state();
                *guard = Some(AsioCallbackState {
                    driver,
                    buf_l: [
                        buf_infos[0].buffers[0] as *mut u8,
                        buf_infos[0].buffers[1] as *mut u8,
                    ],
                    buf_r: [
                        buf_infos[1].buffers[0] as *mut u8,
                        buf_infos[1].buffers[1] as *mut u8,
                    ],
                    buffer_samples: buf_sz as usize,
                    sample_type: stype,
                    is_native_dsd,
                    is_dop,
                    pcm_cons,
                    raw_cons,
                    dither: TpdfDither::new(),
                });
            }
            ASIO_ACTIVE.store(true, Ordering::Release);

            let start_rc = (vtbl.start)(raw_ptr);
            if start_rc != ASE_OK && start_rc != ASE_SUCCESS {
                ASIO_ACTIVE.store(false, Ordering::SeqCst);
                *lock_asio_state() = None;
                let _ = (vtbl.dispose_buffers)(raw_ptr);
                (vtbl.release)(raw_ptr);
                return Err(OutputError::Asio(format!(
                    "ASIO start failed (rc={})",
                    start_rc
                )));
            }

            Ok(Self {
                driver,
                sample_format: sfmt,
                info: ActiveStreamInfo {
                    backend: OutputBackend::Asio,
                    device_name: device_name.to_string(),
                    sample_rate,
                    bits,
                    format_label: mode_str,
                    bit_perfect: true,
                },
            })
        }
    }

    pub fn set_paused(&self, paused: bool) {
        ASIO_PAUSED.store(paused, Ordering::Release);
    }

    /// Synchronously clears the consumer ring buffer before the producer pushes post-seek audio.
    /// Acquiring `ASIO_STATE` guarantees no concurrent callback reads the consumer while clearing,
    /// eliminating the race where an async flush could wipe newly decoded post-seek samples.
    pub fn flush_sync(&self) {
        let prev_paused = ASIO_PAUSED.swap(true, Ordering::AcqRel);
        {
            let mut guard = lock_asio_state();
            if let Some(st) = guard.as_mut() {
                if let Some(c) = st.pcm_cons.as_mut() {
                    c.clear();
                }
                if let Some(c) = st.raw_cons.as_mut() {
                    c.clear();
                }
            }
        }
        ASIO_PAUSED.store(prev_paused, Ordering::Release);
    }

    pub fn info(&self) -> &ActiveStreamInfo {
        &self.info
    }

    pub fn sample_format(&self) -> SampleFormat {
        self.sample_format
    }
}

impl Drop for AsioStream {
    fn drop(&mut self) {
        // Strict race-free teardown order:
        // 1. Stop driver callbacks first;
        // 2. Flip ASIO_ACTIVE = false;
        // 3. Acquire ASIO_STATE mutex to guarantee any in-flight callback has exited, then clear state;
        // 4. Dispose ASIO buffers & release COM driver;
        // 5. Release singleton guard.
        unsafe {
            if !self.driver.is_null() {
                let raw_ptr = self.driver as *mut c_void;
                let vtbl = &*(*self.driver).vtbl;
                let _ = (vtbl.stop)(raw_ptr);
                ASIO_ACTIVE.store(false, Ordering::SeqCst);
                ASIO_PAUSED.store(false, Ordering::Release);
                {
                    let mut guard = lock_asio_state();
                    *guard = None;
                }
                let _ = (vtbl.dispose_buffers)(raw_ptr);
                (vtbl.release)(raw_ptr);
                self.driver = ptr::null_mut();
            } else {
                ASIO_ACTIVE.store(false, Ordering::SeqCst);
                *lock_asio_state() = None;
            }
        }
        ASIO_IN_USE.store(false, Ordering::Release);
    }
}
