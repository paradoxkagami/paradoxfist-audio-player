#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod player;

use directories::ProjectDirs;
use player::{OutputConfig, PlaybackSnapshot, PlayerEngine};
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::State;
use tauri_plugin_dialog::DialogExt;
use walkman_dsp::DspSettings;
use walkman_library::db::LibraryDb;
use walkman_library::scanner::scan_directory;
use walkman_library::TrackRecord;
use walkman_output::AudioDeviceInfo;

struct AppState {
    engine: PlayerEngine,
    db: Mutex<LibraryDb>,
}

#[tauri::command]
fn list_devices() -> Vec<AudioDeviceInfo> {
    walkman_output::list_all_devices()
}

#[tauri::command]
fn get_state(state: State<'_, AppState>) -> PlaybackSnapshot {
    state.engine.snapshot()
}

#[tauri::command]
fn get_tracks(filter: Option<String>, state: State<'_, AppState>) -> Result<Vec<TrackRecord>, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db.list_tracks(filter.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_folders(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db.list_folders().map_err(|e| e.to_string())
}

#[tauri::command]
fn scan_folder(path: String, state: State<'_, AppState>) -> Result<usize, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    scan_directory(&db, &PathBuf::from(path)).map_err(|e| e.to_string())
}

#[tauri::command]
fn rescan_all(state: State<'_, AppState>) -> Result<usize, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let _ = db.remove_missing_files();
    let folders = db.list_folders().map_err(|e| e.to_string())?;
    let mut total = 0;
    for f in folders {
        let p = PathBuf::from(&f);
        if p.is_dir() {
            total += scan_directory(&db, &p).unwrap_or(0);
        }
    }
    Ok(total)
}

#[tauri::command]
async fn pick_and_scan_folder(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    let picked = app.dialog().file().blocking_pick_folder();
    let Some(folder) = picked else {
        return Ok(0);
    };
    let path = folder
        .into_path()
        .map_err(|e| format!("Invalid folder path: {}", e))?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    scan_directory(&db, &path).map_err(|e| e.to_string())
}

#[tauri::command]
async fn pick_and_play_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let picked = app
        .dialog()
        .file()
        .add_filter(
            "Hi-Res Audio",
            &[
                "flac", "wav", "dsf", "dff", "mp3", "m4a", "aac", "ogg", "aiff", "opus",
            ],
        )
        .blocking_pick_file();
    let Some(file) = picked else {
        return Ok(false);
    };
    let path = file
        .into_path()
        .map_err(|e| format!("Invalid file path: {}", e))?;
    state.engine.play(path);
    Ok(true)
}

#[tauri::command]
fn play_track(path: String, state: State<'_, AppState>) {
    state.engine.play(PathBuf::from(path));
}

#[tauri::command]
fn toggle_pause(state: State<'_, AppState>) {
    let snap = state.engine.snapshot();
    match snap.state {
        player::PlayState::Playing => state.engine.pause(),
        player::PlayState::Paused => state.engine.resume(),
        player::PlayState::Stopped => {
            if let Some(t) = snap.track {
                state.engine.play(PathBuf::from(t.path));
            }
        }
    }
}

#[tauri::command]
fn stop_playback(state: State<'_, AppState>) {
    state.engine.stop();
}

#[tauri::command]
fn seek_to(ms: u64, state: State<'_, AppState>) {
    state.engine.seek(ms);
}

#[tauri::command]
fn set_dsp_settings(settings: DspSettings, state: State<'_, AppState>) {
    state.engine.update_dsp(settings);
}

#[tauri::command]
fn set_output_config(config: OutputConfig, state: State<'_, AppState>) {
    state.engine.update_output(config);
}

fn main() {
    env_logger::init();
    let db_path = ProjectDirs::from("com", "local", "walkman-rs")
        .map(|d| d.data_local_dir().join("library.db"))
        .unwrap_or_else(|| PathBuf::from("walkman_library.db"));
    let db = LibraryDb::open(&db_path).expect("failed to open library SQLite DB");
    let engine = PlayerEngine::new();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            engine,
            db: Mutex::new(db),
        })
        .invoke_handler(tauri::generate_handler![
            list_devices,
            get_state,
            get_tracks,
            get_folders,
            scan_folder,
            rescan_all,
            pick_and_scan_folder,
            pick_and_play_file,
            play_track,
            toggle_pause,
            stop_playback,
            seek_to,
            set_dsp_settings,
            set_output_config,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Walkman RS");
}
