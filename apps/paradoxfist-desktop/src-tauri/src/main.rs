#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod player;

use base64::Engine;
use directories::ProjectDirs;
use player::{OutputConfig, PlaybackSnapshot, PlayerEngine};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, State};
use tauri_plugin_dialog::DialogExt;
use paradoxfist_dsp::DspSettings;
use paradoxfist_library::db::LibraryDb;
use paradoxfist_library::scanner::scan_directory;
use paradoxfist_library::TrackRecord;
use paradoxfist_output::AudioDeviceInfo;
use paradoxfist_tube::{
    list_models_in_dir, load_model_file, resolve_managed_model_path, TubeModelEntry, TubeSettings,
};

struct AppState {
    engine: PlayerEngine,
    db: Mutex<LibraryDb>,
}

#[derive(Serialize)]
struct SkinInfo {
    available: bool,
    icons: HashMap<String, String>,
    cassette_shells: Vec<String>,
    reel_frame_count: usize,
}

fn find_skin_root() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("skins").join("default");
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    let cwd_skin = PathBuf::from("skins").join("default");
    if cwd_skin.is_dir() {
        return Some(cwd_skin);
    }
    None
}

fn file_to_data_uri(path: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some(format!("data:{};base64,{}", mime, b64))
}

#[tauri::command]
fn get_skin_info() -> SkinInfo {
    let Some(root) = find_skin_root() else {
        return SkinInfo {
            available: false,
            icons: HashMap::new(),
            cassette_shells: Vec::new(),
            reel_frame_count: 0,
        };
    };

    let mut icons = HashMap::new();
    for key in [
        "default_cover",
        "vinyl_banner",
        "btn_play",
        "btn_next",
        "btn_prev",
        "btn_shuffle",
        "btn_repeat_all",
        "btn_repeat_one",
        "ic_folder",
    ] {
        let p = root.join(format!("{}.png", key));
        if let Some(uri) = file_to_data_uri(&p) {
            icons.insert(key.to_string(), uri);
        }
    }

    let cassette_shells = Vec::new();
    let reel_frame_count = 0usize;

    SkinInfo {
        available: true,
        icons,
        cassette_shells,
        reel_frame_count,
    }
}

const MAX_SKIN_FILE_BYTES: u64 = 8 * 1024 * 1024;

fn is_allowed_skin_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp"))
        .unwrap_or(false)
}

#[tauri::command]
fn get_skin_asset(rel_path: String) -> Option<String> {
    // Reject absolute paths, drive prefixes (e.g. "C:\..." or "C:..."), and parent traversal
    let rel = Path::new(&rel_path);
    if rel.is_absolute() {
        return None;
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            Component::Prefix(_)
            | Component::RootDir
            | Component::ParentDir
            | Component::CurDir => return None,
        }
    }
    let root = find_skin_root()?;
    let root_canon = std::fs::canonicalize(&root).ok()?;
    let candidate = root.join(rel);
    let canon = std::fs::canonicalize(&candidate).ok()?;
    if !canon.starts_with(&root_canon) || !canon.is_file() || !is_allowed_skin_image(&canon) {
        return None;
    }
    let meta = std::fs::metadata(&canon).ok()?;
    if meta.len() > MAX_SKIN_FILE_BYTES {
        return None;
    }
    file_to_data_uri(&canon)
}

#[tauri::command]
fn list_devices() -> Vec<AudioDeviceInfo> {
    paradoxfist_output::list_all_devices()
}

#[tauri::command]
fn get_state(state: State<'_, AppState>) -> PlaybackSnapshot {
    state.engine.snapshot()
}

#[tauri::command]
fn get_cover(state: State<'_, AppState>) -> Option<String> {
    state.engine.current_cover()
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
            "Lossless & DSD Audio",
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
    state.engine.play(path, 0, false);
    Ok(true)
}

#[tauri::command]
fn play_track(
    path: String,
    start_ms: Option<u64>,
    start_paused: Option<bool>,
    state: State<'_, AppState>,
) {
    state
        .engine
        .play(PathBuf::from(path), start_ms.unwrap_or(0), start_paused.unwrap_or(false));
}

#[tauri::command]
fn toggle_pause(state: State<'_, AppState>) {
    let snap = state.engine.snapshot();
    match snap.state {
        player::PlayState::Playing => state.engine.pause(),
        player::PlayState::Paused => state.engine.resume(),
        player::PlayState::Stopped => {
            if let Some(t) = snap.track {
                state.engine.play(PathBuf::from(t.path), 0, false);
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

fn resolve_models_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("models");
        }
    }
    PathBuf::from("models")
}

fn spawn_tube_loader(loader: player::TubeLoaderHandle, path: PathBuf) {
    loader.begin();
    let slim = loader.initial_slim();
    std::thread::Builder::new()
        .name("paradoxfist-nam-loader".into())
        .spawn(move || match load_model_file(&path, slim) {
            Ok(bank) => loader.finish_ok(bank),
            Err(e) => loader.finish_err(e.to_string()),
        })
        .unwrap_or_else(|e| {
            let msg = format!("无法启动模型加载线程: {e}");
            log::warn!("{msg}");
            std::process::abort();
        });
}

#[tauri::command]
fn set_tube_settings(settings: TubeSettings, state: State<'_, AppState>) {
    state.engine.update_tube_settings(settings);
}

#[tauri::command]
fn list_tube_models() -> Vec<TubeModelEntry> {
    list_models_in_dir(&resolve_models_dir())
}

#[tauri::command]
fn load_tube_model(model_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let path = resolve_managed_model_path(&resolve_models_dir(), &model_id)
        .map_err(|e| e.to_string())?;
    spawn_tube_loader(state.engine.tube_loader_handle(), path);
    Ok(())
}

#[tauri::command]
async fn pick_and_load_tube_model(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let picked = app
        .dialog()
        .file()
        .add_filter("Neural Amp Modeler (.nam)", &["nam"])
        .blocking_pick_file();
    let Some(file) = picked else {
        return Ok(false);
    };
    let path = file
        .into_path()
        .map_err(|e| format!("Invalid model path: {e}"))?;
    spawn_tube_loader(state.engine.tube_loader_handle(), path);
    Ok(true)
}

#[tauri::command]
fn clear_tube_model(state: State<'_, AppState>) {
    state.engine.clear_tube_model();
}

#[tauri::command]
fn set_output_config(config: OutputConfig, state: State<'_, AppState>) {
    state.engine.update_output(config);
}

#[tauri::command]
fn toggle_fullscreen(window: tauri::WebviewWindow) -> Result<bool, String> {
    let next = !window.is_fullscreen().map_err(|e| e.to_string())?;
    window.set_fullscreen(next).map_err(|e| e.to_string())?;
    Ok(next)
}

#[tauri::command]
fn set_fullscreen(window: tauri::WebviewWindow, fullscreen: bool) -> Result<bool, String> {
    window.set_fullscreen(fullscreen).map_err(|e| e.to_string())?;
    Ok(fullscreen)
}

#[tauri::command]
fn is_fullscreen(window: tauri::WebviewWindow) -> Result<bool, String> {
    window.is_fullscreen().map_err(|e| e.to_string())
}

#[tauri::command]
fn minimize_to_tray(window: tauri::WebviewWindow) -> Result<(), String> {
    window.hide().map_err(|e| e.to_string())
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

fn setup_system_tray(app: &tauri::App) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "tray_show", "显示主窗口", true, None::<&str>)?;
    let play_item = MenuItem::with_id(app, "tray_toggle_pause", "播放 / 暂停", true, None::<&str>)?;
    let stop_item = MenuItem::with_id(app, "tray_stop", "停止播放", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "tray_quit", "退出 ParadoxFist", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &play_item, &stop_item, &sep, &quit_item])?;

    let tray_icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png"))
        .ok()
        .or_else(|| app.default_window_icon().cloned());

    let mut builder = TrayIconBuilder::with_id("paradoxfist-tray")
        .menu(&menu)
        .tooltip("ParadoxFist Audio Player")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "tray_show" => show_main_window(app),
            "tray_toggle_pause" => {
                let state = app.state::<AppState>();
                let snap = state.engine.snapshot();
                match snap.state {
                    player::PlayState::Playing => state.engine.pause(),
                    player::PlayState::Paused => state.engine.resume(),
                    player::PlayState::Stopped => {
                        if let Some(t) = snap.track {
                            state.engine.play(PathBuf::from(t.path), 0, false);
                        }
                    }
                }
            }
            "tray_stop" => {
                app.state::<AppState>().engine.stop();
            }
            "tray_quit" => {
                app.state::<AppState>()
                    .engine
                    .shutdown(std::time::Duration::from_millis(1500));
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                show_main_window(tray.app_handle());
            }
            _ => {}
        });

    if let Some(icon) = tray_icon {
        builder = builder.icon(icon);
    }
    builder.build(app)?;
    Ok(())
}

/// Resolves SQLite library path. In portable green mode (when `portable.flag` or a `data/`
/// folder exists alongside the executable), keeps `library.db` self-contained in `<exe_dir>/data/`.
fn resolve_db_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let data_dir = dir.join("data");
            if dir.join("portable.flag").is_file() || data_dir.is_dir() {
                let _ = std::fs::create_dir_all(&data_dir);
                return data_dir.join("library.db");
            }
        }
    }
    ProjectDirs::from("com", "paradoxfist", "audio-player")
        .map(|d| d.data_local_dir().join("library.db"))
        .unwrap_or_else(|| PathBuf::from("paradoxfist_library.db"))
}

fn main() {
    env_logger::init();
    let db_path = resolve_db_path();
    let db = LibraryDb::open(&db_path).expect("failed to open library SQLite DB");
    let engine = PlayerEngine::new();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            setup_system_tray(app)?;
            Ok(())
        })
        .manage(AppState {
            engine,
            db: Mutex::new(db),
        })
        .invoke_handler(tauri::generate_handler![
            get_skin_info,
            get_skin_asset,
            list_devices,
            get_state,
            get_cover,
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
            set_tube_settings,
            list_tube_models,
            load_tube_model,
            pick_and_load_tube_model,
            clear_tube_model,
            set_output_config,
            toggle_fullscreen,
            set_fullscreen,
            is_fullscreen,
            minimize_to_tray,
        ])
        .build(tauri::generate_context!())
        .expect("error while building ParadoxFist Audio Player");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            app_handle
                .state::<AppState>()
                .engine
                .shutdown(std::time::Duration::from_millis(1500));
        }
    });
}
