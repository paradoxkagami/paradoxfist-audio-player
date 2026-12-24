use crate::db::LibraryDb;
use crate::{LibraryError, TrackRecord};
use base64::Engine;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::Accessor;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;
use walkdir::WalkDir;

const SUPPORTED_EXTS: &[&str] = &[
    "flac", "wav", "wave", "mp3", "m4a", "aac", "ogg", "opus", "aiff", "aif", "dsf", "dff",
];

pub fn is_supported_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let lower = e.to_ascii_lowercase();
            SUPPORTED_EXTS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

pub fn scan_directory(db: &LibraryDb, dir: &Path) -> Result<usize, LibraryError> {
    if let Some(s) = dir.to_str() {
        db.add_folder(s)?;
    }
    let mut added_or_updated = 0usize;
    let mut pending: Vec<TrackRecord> = Vec::new();
    for entry in WalkDir::new(dir)
        .follow_links(true)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let path = entry.path();
        if !path.is_file() || !is_supported_audio(path) {
            continue;
        }
        let path_str = match path.to_str() {
            Some(s) => s,
            None => continue,
        };
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let file_size = meta.len() as i64;

        if let Ok(Some((old_m, old_s))) = db.get_cached_stamp(path_str) {
            if old_m == mtime && old_s == file_size {
                continue;
            }
        }
        if let Some(track) = parse_track_metadata(path, mtime, file_size) {
            pending.push(track);
        }
    }
    if !pending.is_empty() {
        db.begin_transaction()?;
        for track in &pending {
            if let Err(e) = db.upsert_track(track) {
                db.rollback_transaction();
                return Err(e);
            }
            added_or_updated += 1;
        }
        db.commit_transaction()?;
    }
    Ok(added_or_updated)
}

pub fn parse_track_metadata(path: &Path, mtime: i64, file_size: i64) -> Option<TrackRecord> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string();
    let fallback_album = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown Album")
        .to_string();

    if ext == "dsf" || ext == "dff" {
        return parse_dsd_metadata(path, &ext, &fallback_title, &fallback_album, mtime, file_size);
    }

    let mut title = fallback_title;
    let mut artist = "Unknown Artist".to_string();
    let mut album = fallback_album;
    let mut track_no = 0u32;
    let mut year = 0u32;
    let mut sample_rate = 44100u32;
    let mut bits = 16u16;
    let mut channels = 2u16;
    let mut bitrate_kbps = 0u32;
    let mut duration_ms = 0u64;

    if let Ok(tagged) = Probe::open(path).and_then(|p| p.read()) {
        let props = tagged.properties();
        duration_ms = props.duration().as_millis() as u64;
        if let Some(sr) = props.sample_rate() {
            sample_rate = sr;
        }
        if let Some(b) = props.bit_depth() {
            bits = b as u16;
        }
        if let Some(ch) = props.channels() {
            channels = ch as u16;
        }
        if let Some(br) = props.audio_bitrate() {
            bitrate_kbps = br;
        }
        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            if let Some(t) = tag.title() {
                if !t.trim().is_empty() {
                    title = t.to_string();
                }
            }
            if let Some(a) = tag.artist() {
                if !a.trim().is_empty() {
                    artist = a.to_string();
                }
            }
            if let Some(al) = tag.album() {
                if !al.trim().is_empty() {
                    album = al.to_string();
                }
            }
            if let Some(tr) = tag.track() {
                track_no = tr;
            }
            if let Some(y) = tag.year() {
                year = y;
            }
        }
    }

    let is_hires = sample_rate > 48000 || bits >= 24;
    Some(TrackRecord {
        id: 0,
        path: path.to_string_lossy().to_string(),
        title,
        artist,
        album,
        track_no,
        year,
        codec: ext.to_ascii_uppercase(),
        sample_rate,
        bits_per_sample: bits,
        channels,
        bitrate_kbps,
        duration_ms,
        is_dsd: false,
        is_hires,
        mtime,
        file_size,
    })
}

fn parse_dsd_metadata(
    path: &Path,
    ext: &str,
    fallback_title: &str,
    fallback_album: &str,
    mtime: i64,
    file_size: i64,
) -> Option<TrackRecord> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut sample_rate = 0u32;
    let mut channels = 2u16;
    let mut duration_ms = 0u64;
    let mut id3_offset = 0u64;

    if ext == "dsf" {
        if file_len < 92 {
            return None;
        }
        let mut dsd = [0u8; 28];
        file.read_exact(&mut dsd).ok()?;
        if &dsd[0..4] != b"DSD " {
            return None;
        }
        let dsd_sz = u64::from_le_bytes(dsd[4..12].try_into().ok()?);
        if dsd_sz < 28 || dsd_sz.checked_add(52).is_none_or(|e| e > file_len) {
            return None;
        }
        id3_offset = u64::from_le_bytes(dsd[20..28].try_into().ok()?);
        file.seek(SeekFrom::Start(dsd_sz)).ok()?;
        let mut fmt = [0u8; 52];
        file.read_exact(&mut fmt).ok()?;
        if &fmt[0..4] != b"fmt " {
            return None;
        }
        let fmt_size = u64::from_le_bytes(fmt[4..12].try_into().ok()?);
        if fmt_size < 52 {
            return None;
        }
        let format_id = u32::from_le_bytes(fmt[16..20].try_into().ok()?);
        channels = u32::from_le_bytes(fmt[24..28].try_into().ok()?) as u16;
        sample_rate = u32::from_le_bytes(fmt[28..32].try_into().ok()?);
        let bits_per_sample = u32::from_le_bytes(fmt[32..36].try_into().ok()?);
        if format_id != 0
            || channels != 2
            || sample_rate < 2_822_400
            || (bits_per_sample != 1 && bits_per_sample != 8)
        {
            return None;
        }
        if dsd_sz
            .checked_add(fmt_size)
            .and_then(|p| p.checked_add(12))
            .is_none_or(|end| end > file_len)
        {
            return None;
        }
        let sample_count = u64::from_le_bytes(fmt[36..44].try_into().ok()?);
        if sample_rate > 0 {
            duration_ms = ((sample_count as u128 * 1000) / sample_rate as u128) as u64;
        }
    } else {
        if file_len < 16 {
            return None;
        }
        let mut hdr = [0u8; 16];
        file.read_exact(&mut hdr).ok()?;
        if &hdr[0..4] != b"FRM8" || &hdr[12..16] != b"DSD " {
            return None;
        }
        let form_end = 12u64
            .checked_add(u64::from_be_bytes(hdr[4..12].try_into().ok()?))
            .map(|v| v.min(file_len))
            .unwrap_or(file_len);
        let mut pos = 16u64;
        let mut data_bytes = 0u64;
        let mut compression = *b"DSD ";
        let mut ch_hdr = [0u8; 12];
        while pos.checked_add(12).is_some_and(|he| he <= form_end) {
            file.seek(SeekFrom::Start(pos)).ok()?;
            file.read_exact(&mut ch_hdr).ok()?;
            let id = &ch_hdr[0..4];
            let sz = u64::from_be_bytes(ch_hdr[4..12].try_into().ok()?);
            let body = pos + 12;
            let Some(chunk_end) = body.checked_add(sz) else {
                break;
            };
            if chunk_end > file_len {
                break;
            }
            if id == b"PROP" && sz >= 4 {
                let mut pt = [0u8; 4];
                file.read_exact(&mut pt).ok()?;
                if &pt == b"SND " {
                    let mut sp = body + 4;
                    let pend = chunk_end;
                    while sp.checked_add(12).is_some_and(|she| she <= pend) {
                        file.seek(SeekFrom::Start(sp)).ok()?;
                        file.read_exact(&mut ch_hdr).ok()?;
                        let sid = &ch_hdr[0..4];
                        let ssz = u64::from_be_bytes(ch_hdr[4..12].try_into().ok()?);
                        let sbody = sp + 12;
                        let Some(send) = sbody.checked_add(ssz) else {
                            break;
                        };
                        if send > pend {
                            break;
                        }
                        if sid == b"FS  " && ssz >= 4 {
                            let mut fs = [0u8; 4];
                            file.read_exact(&mut fs).ok()?;
                            sample_rate = u32::from_be_bytes(fs);
                        } else if sid == b"CHNL" && ssz >= 2 {
                            let mut ch = [0u8; 2];
                            file.read_exact(&mut ch).ok()?;
                            channels = u16::from_be_bytes(ch);
                        } else if sid == b"CMPR" && ssz >= 4 {
                            file.read_exact(&mut compression).ok()?;
                        }
                        let Some(next_sp) = send.checked_add(ssz & 1) else {
                            break;
                        };
                        if next_sp <= sp {
                            break;
                        }
                        sp = next_sp;
                    }
                }
            } else if id == b"DSD " {
                data_bytes = sz;
            } else if id == b"ID3 " && sz >= 10 {
                id3_offset = body;
            }
            let Some(next_pos) = chunk_end.checked_add(sz & 1) else {
                break;
            };
            if next_pos <= pos {
                break;
            }
            pos = next_pos;
        }
        if &compression != b"DSD " || channels != 2 || sample_rate < 2_822_400 || data_bytes == 0 {
            return None;
        }
        let sample_count = data_bytes.saturating_mul(8) / channels as u64;
        duration_ms = ((sample_count as u128 * 1000) / sample_rate as u128) as u64;
    }

    if sample_rate < 1_000_000 {
        return None;
    }

    let mut title = fallback_title.to_string();
    let mut artist = "Unknown Artist".to_string();
    let mut album = fallback_album.to_string();
    let mut track_no = 0u32;
    let mut year = 0u32;

    if id3_offset > 0 && id3_offset + 10 < file_len {
        if let Some(tags) = read_id3v2_text(&mut file, id3_offset, file_len - id3_offset) {
            if let Some(v) = tags.title {
                title = v;
            }
            if let Some(v) = tags.artist {
                artist = v;
            }
            if let Some(v) = tags.album {
                album = v;
            }
            if let Some(v) = tags.track_no {
                track_no = v;
            }
            if let Some(v) = tags.year {
                year = v;
            }
        }
    }

    let bitrate_kbps = ((sample_rate as u64 * channels as u64) / 1000) as u32;
    Some(TrackRecord {
        id: 0,
        path: path.to_string_lossy().to_string(),
        title,
        artist,
        album,
        track_no,
        year,
        codec: if ext == "dsf" {
            "DSF".into()
        } else {
            "DFF".into()
        },
        sample_rate,
        bits_per_sample: 1,
        channels,
        bitrate_kbps,
        duration_ms,
        is_dsd: true,
        is_hires: true,
        mtime,
        file_size,
    })
}

#[derive(Default)]
struct SimpleId3 {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    track_no: Option<u32>,
    year: Option<u32>,
}

fn read_id3v2_text(file: &mut File, offset: u64, max_len: u64) -> Option<SimpleId3> {
    if max_len < 10 {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut hdr = [0u8; 10];
    file.read_exact(&mut hdr).ok()?;
    if &hdr[0..3] != b"ID3" {
        return None;
    }
    let ver = hdr[3];
    if ver != 3 && ver != 4 {
        return None;
    }
    let flags = hdr[5];
    let unsync = (flags & 0x80) != 0;
    let has_ext = (flags & 0x40) != 0;
    let tag_size = (((hdr[6] & 0x7f) as u64) << 21)
        | (((hdr[7] & 0x7f) as u64) << 14)
        | (((hdr[8] & 0x7f) as u64) << 7)
        | ((hdr[9] & 0x7f) as u64);
    let body_len = tag_size.min(max_len - 10).min(2 * 1024 * 1024) as usize;
    let mut raw_body = vec![0u8; body_len];
    file.read_exact(&mut raw_body).ok()?;
    // Undo tag-level unsynchronisation (0xFF 0x00 -> 0xFF) if flagged
    let body = if unsync {
        let mut clean = Vec::with_capacity(raw_body.len());
        let mut i = 0;
        while i < raw_body.len() {
            clean.push(raw_body[i]);
            if raw_body[i] == 0xFF && i + 1 < raw_body.len() && raw_body[i + 1] == 0x00 {
                i += 2;
            } else {
                i += 1;
            }
        }
        clean
    } else {
        raw_body
    };
    let mut p = 0usize;
    if has_ext && body.len() >= 4 {
        let ext_sz = if ver == 4 {
            (((body[0] & 0x7f) as usize) << 21)
                | (((body[1] & 0x7f) as usize) << 14)
                | (((body[2] & 0x7f) as usize) << 7)
                | ((body[3] & 0x7f) as usize)
        } else {
            (u32::from_be_bytes(body[0..4].try_into().ok()?) as usize).saturating_add(4)
        };
        p = ext_sz.min(body.len());
    }
    let mut out = SimpleId3::default();

    while p.checked_add(10).is_some_and(|he| he <= body.len()) {
        let fhdr = &body[p..p + 10];
        if fhdr[0] == 0 {
            break;
        }
        let fid = &fhdr[0..4];
        let fsize = if ver == 4 {
            (((fhdr[4] & 0x7f) as usize) << 21)
                | (((fhdr[5] & 0x7f) as usize) << 14)
                | (((fhdr[6] & 0x7f) as usize) << 7)
                | ((fhdr[7] & 0x7f) as usize)
        } else {
            u32::from_be_bytes(fhdr[4..8].try_into().ok()?) as usize
        };
        let Some(fend) = p.checked_add(10).and_then(|s| s.checked_add(fsize)) else {
            break;
        };
        if fsize == 0 || fend > body.len() {
            break;
        }
        if matches!(
            fid,
            b"TIT2" | b"TPE1" | b"TALB" | b"TRCK" | b"TYER" | b"TDRC"
        ) {
            let payload = &body[p + 10..fend.min(p + 10 + 4096)];
            let s = decode_id3_string(payload);
            if !s.is_empty() {
                match fid {
                    b"TIT2" => out.title = Some(s),
                    b"TPE1" => out.artist = Some(s),
                    b"TALB" => out.album = Some(s),
                    b"TRCK" => {
                        if let Some(n) = s.split('/').next().and_then(|x| x.trim().parse::<u32>().ok()) {
                            out.track_no = Some(n);
                        }
                    }
                    b"TYER" | b"TDRC" => {
                        if let Some(y) = s.get(..4).and_then(|x| x.parse::<u32>().ok()) {
                            out.year = Some(y);
                        }
                    }
                    _ => {}
                }
            }
        }
        p = fend;
    }
    Some(out)
}

fn decode_id3_string(payload: &[u8]) -> String {
    if payload.len() <= 1 {
        return String::new();
    }
    let enc = payload[0];
    let body = &payload[1..];
    let s = match enc {
        3 => String::from_utf8_lossy(body).to_string(),
        1 => {
            // UTF-16 with BOM
            if body.len() >= 2 && body[0] == 0xFF && body[1] == 0xFE {
                let u16s: Vec<u16> = body[2..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_le_bytes(c))
                    .collect();
                String::from_utf16_lossy(&u16s)
            } else if body.len() >= 2 && body[0] == 0xFE && body[1] == 0xFF {
                let u16s: Vec<u16> = body[2..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_be_bytes(c))
                    .collect();
                String::from_utf16_lossy(&u16s)
            } else {
                String::from_utf8_lossy(body).to_string()
            }
        }
        2 => {
            let u16s: Vec<u16> = body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_be_bytes(c))
                .collect();
            String::from_utf16_lossy(&u16s)
        }
        _ => body.iter().map(|&b| b as char).collect(),
    };
    s.trim_matches('\0').trim().to_string()
}

/// Extracts embedded cover art (capped at 4 MB) as a `data:image/...;base64,...` URI for UI display.
pub fn extract_cover_data_uri(path: &Path) -> Option<String> {
    const MAX_COVER_BYTES: usize = 4 * 1024 * 1024;
    if let Ok(tagged) = Probe::open(path).and_then(|p| p.read()) {
        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            if let Some(pic) = tag.pictures().first() {
                if pic.data().len() <= MAX_COVER_BYTES {
                    let mime = pic
                        .mime_type()
                        .map(|m| m.as_str())
                        .unwrap_or("image/jpeg");
                    let b64 = base64::engine::general_purpose::STANDARD.encode(pic.data());
                    return Some(format!("data:{};base64,{}", mime, b64));
                }
            }
        }
    }
    // Fallback: folder.jpg / cover.jpg / front.jpg in the same directory
    if let Some(dir) = path.parent() {
        for name in ["cover.jpg", "folder.jpg", "front.jpg", "cover.png", "folder.png"] {
            let p = dir.join(name);
            if p.is_file() {
                if let Ok(bytes) = std::fs::read(&p) {
                    if bytes.len() <= 4 * 1024 * 1024 {
                        let mime = if name.ends_with(".png") {
                            "image/png"
                        } else {
                            "image/jpeg"
                        };
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        return Some(format!("data:{};base64,{}", mime, b64));
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn scanner_rejects_dst_compressed_dff() {
        let path = std::env::temp_dir().join("paradoxfist_test_dst.dff");
        let mut f = File::create(&path).unwrap();
        // Minimal FRM8/DSD container with PROP/SND (FS=2822400, CHNL=2, CMPR="DST ") + DSD chunk
        let mut prop_body = Vec::new();
        prop_body.extend_from_slice(b"SND ");
        prop_body.extend_from_slice(b"FS  ");
        prop_body.extend_from_slice(&4u64.to_be_bytes());
        prop_body.extend_from_slice(&2_822_400u32.to_be_bytes());
        prop_body.extend_from_slice(b"CHNL");
        prop_body.extend_from_slice(&2u64.to_be_bytes());
        prop_body.extend_from_slice(&2u16.to_be_bytes());
        prop_body.extend_from_slice(b"CMPR");
        prop_body.extend_from_slice(&4u64.to_be_bytes());
        prop_body.extend_from_slice(b"DST ");

        let mut body = Vec::new();
        body.extend_from_slice(b"DSD ");
        body.extend_from_slice(b"PROP");
        body.extend_from_slice(&(prop_body.len() as u64).to_be_bytes());
        body.extend_from_slice(&prop_body);
        body.extend_from_slice(b"DSD ");
        body.extend_from_slice(&16u64.to_be_bytes());
        body.extend_from_slice(&[0x69u8; 16]);

        f.write_all(b"FRM8").unwrap();
        f.write_all(&(body.len() as u64).to_be_bytes()).unwrap();
        f.write_all(&body).unwrap();
        drop(f);

        let rec = parse_track_metadata(&path, 0, 128);
        let _ = std::fs::remove_file(&path);
        assert!(rec.is_none(), "DST-compressed DFF must be rejected by scanner");
    }

    #[test]
    fn scanner_rejects_invalid_dsf_bits_and_fmt_size() {
        let path = std::env::temp_dir().join("paradoxfist_test_bad.dsf");
        let mut buf = vec![0u8; 104];
        buf[0..4].copy_from_slice(b"DSD ");
        buf[4..12].copy_from_slice(&28u64.to_le_bytes());
        buf[28..32].copy_from_slice(b"fmt ");
        buf[32..40].copy_from_slice(&52u64.to_le_bytes());
        buf[52..56].copy_from_slice(&2u32.to_le_bytes()); // channels = 2
        buf[56..60].copy_from_slice(&2_822_400u32.to_le_bytes());
        buf[60..64].copy_from_slice(&4u32.to_le_bytes()); // invalid bits_per_sample = 4
        buf[80..84].copy_from_slice(b"data");
        buf[84..92].copy_from_slice(&24u64.to_le_bytes());
        std::fs::write(&path, &buf).unwrap();

        let rec = parse_track_metadata(&path, 0, buf.len() as i64);
        let _ = std::fs::remove_file(&path);
        assert!(rec.is_none(), "DSF with bits_per_sample=4 must be rejected");
    }
}
