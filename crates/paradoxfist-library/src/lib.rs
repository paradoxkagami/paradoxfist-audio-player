pub mod db;
pub mod scanner;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackRecord {
    pub id: i64,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track_no: u32,
    pub year: u32,
    pub codec: String,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub channels: u16,
    pub bitrate_kbps: u32,
    pub duration_ms: u64,
    pub is_dsd: bool,
    pub is_hires: bool,
    pub mtime: i64,
    pub file_size: i64,
}
