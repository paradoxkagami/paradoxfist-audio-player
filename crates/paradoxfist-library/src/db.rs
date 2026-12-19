use crate::{LibraryError, TrackRecord};
use rusqlite::{params, Connection};
use std::path::Path;

pub struct LibraryDb {
    conn: Connection,
}

impl LibraryDb {
    pub fn open(db_path: &Path) -> Result<Self, LibraryError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS tracks (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 path TEXT NOT NULL UNIQUE,
                 title TEXT NOT NULL,
                 artist TEXT NOT NULL,
                 album TEXT NOT NULL,
                 track_no INTEGER NOT NULL DEFAULT 0,
                 year INTEGER NOT NULL DEFAULT 0,
                 codec TEXT NOT NULL,
                 sample_rate INTEGER NOT NULL DEFAULT 44100,
                 bits_per_sample INTEGER NOT NULL DEFAULT 16,
                 channels INTEGER NOT NULL DEFAULT 2,
                 bitrate_kbps INTEGER NOT NULL DEFAULT 0,
                 duration_ms INTEGER NOT NULL DEFAULT 0,
                 is_dsd INTEGER NOT NULL DEFAULT 0,
                 is_hires INTEGER NOT NULL DEFAULT 0,
                 mtime INTEGER NOT NULL DEFAULT 0,
                 file_size INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_tracks_album ON tracks(album);
             CREATE INDEX IF NOT EXISTS idx_tracks_artist ON tracks(artist);
             CREATE TABLE IF NOT EXISTS folders (
                 path TEXT PRIMARY KEY
             );",
        )?;
        Ok(Self { conn })
    }

    pub fn add_folder(&self, folder: &str) -> Result<(), LibraryError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO folders (path) VALUES (?1)",
            params![folder],
        )?;
        Ok(())
    }

    pub fn list_folders(&self) -> Result<Vec<String>, LibraryError> {
        let mut stmt = self.conn.prepare("SELECT path FROM folders ORDER BY path")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_cached_stamp(&self, path: &str) -> Result<Option<(i64, i64)>, LibraryError> {
        let mut stmt = self
            .conn
            .prepare("SELECT mtime, file_size FROM tracks WHERE path = ?1")?;
        let mut rows = stmt.query(params![path])?;
        if let Some(row) = rows.next()? {
            Ok(Some((row.get(0)?, row.get(1)?)))
        } else {
            Ok(None)
        }
    }

    pub fn begin_transaction(&self) -> Result<(), LibraryError> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    pub fn commit_transaction(&self) -> Result<(), LibraryError> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    pub fn rollback_transaction(&self) {
        let _ = self.conn.execute_batch("ROLLBACK");
    }

    pub fn upsert_track(&self, t: &TrackRecord) -> Result<(), LibraryError> {
        self.conn.execute(
            "INSERT INTO tracks (
                path, title, artist, album, track_no, year, codec, sample_rate,
                bits_per_sample, channels, bitrate_kbps, duration_ms, is_dsd, is_hires,
                mtime, file_size
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
             ON CONFLICT(path) DO UPDATE SET
                title=excluded.title, artist=excluded.artist, album=excluded.album,
                track_no=excluded.track_no, year=excluded.year, codec=excluded.codec,
                sample_rate=excluded.sample_rate, bits_per_sample=excluded.bits_per_sample,
                channels=excluded.channels, bitrate_kbps=excluded.bitrate_kbps,
                duration_ms=excluded.duration_ms, is_dsd=excluded.is_dsd,
                is_hires=excluded.is_hires, mtime=excluded.mtime, file_size=excluded.file_size",
            params![
                t.path,
                t.title,
                t.artist,
                t.album,
                t.track_no,
                t.year,
                t.codec,
                t.sample_rate,
                t.bits_per_sample,
                t.channels,
                t.bitrate_kbps,
                t.duration_ms,
                if t.is_dsd { 1 } else { 0 },
                if t.is_hires { 1 } else { 0 },
                t.mtime,
                t.file_size,
            ],
        )?;
        Ok(())
    }

    pub fn list_tracks(&self, filter: Option<&str>) -> Result<Vec<TrackRecord>, LibraryError> {
        let sql = match filter {
            Some("hires") => {
                "SELECT id,path,title,artist,album,track_no,year,codec,sample_rate,bits_per_sample,channels,bitrate_kbps,duration_ms,is_dsd,is_hires,mtime,file_size FROM tracks WHERE is_hires = 1 ORDER BY album, track_no, title"
            }
            Some("dsd") => {
                "SELECT id,path,title,artist,album,track_no,year,codec,sample_rate,bits_per_sample,channels,bitrate_kbps,duration_ms,is_dsd,is_hires,mtime,file_size FROM tracks WHERE is_dsd = 1 ORDER BY album, track_no, title"
            }
            _ => {
                "SELECT id,path,title,artist,album,track_no,year,codec,sample_rate,bits_per_sample,channels,bitrate_kbps,duration_ms,is_dsd,is_hires,mtime,file_size FROM tracks ORDER BY album, track_no, title"
            }
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok(TrackRecord {
                id: r.get(0)?,
                path: r.get(1)?,
                title: r.get(2)?,
                artist: r.get(3)?,
                album: r.get(4)?,
                track_no: r.get(5)?,
                year: r.get(6)?,
                codec: r.get(7)?,
                sample_rate: r.get(8)?,
                bits_per_sample: r.get(9)?,
                channels: r.get(10)?,
                bitrate_kbps: r.get(11)?,
                duration_ms: r.get(12)?,
                is_dsd: r.get::<_, i32>(13)? != 0,
                is_hires: r.get::<_, i32>(14)? != 0,
                mtime: r.get(15)?,
                file_size: r.get(16)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn remove_missing_files(&self) -> Result<usize, LibraryError> {
        let all = self.list_tracks(None)?;
        let mut removed = 0;
        for t in all {
            if !Path::new(&t.path).is_file() {
                self.conn
                    .execute("DELETE FROM tracks WHERE id = ?1", params![t.id])?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}
