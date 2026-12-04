use std::sync::atomic::Ordering;
use crate::{
    domain::{GameDetectionSettings, GameDetectionSettingsInput},
    AppState,
};
use rusqlite::{params, OptionalExtension};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Position, Size, State};

const DETECTION_SETTING: &str = "game_detection_enabled";

#[tauri::command]
pub fn get_game_detection_settings(
    state: State<'_, AppState>,
) -> Result<GameDetectionSettings, String> {
    Ok(GameDetectionSettings {
        enabled: state.game_detection_enabled.load(Ordering::Relaxed),
    })
}

pub(crate) fn detection_enabled(db: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let value: Option<String> = db.query_row(
        "SELECT value FROM app_settings WHERE key = ?1", [DETECTION_SETTING], |row| row.get(0),
    ).optional()?;
    Ok(value.is_none_or(|value| value == "true"))
}

#[tauri::command]
pub fn save_game_detection_settings(
    input: GameDetectionSettingsInput,
    state: State<'_, AppState>,
) -> Result<GameDetectionSettings, String> {
    let db = state
        .db
        .lock()
        .map_err(|_| "本地数据库锁定失败".to_string())?;
    db.execute(
        "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![DETECTION_SETTING, input.enabled.to_string()],
    )
    .map_err(|error| format!("保存客户端检测设置失败：{error}"))?;
    state.game_detection_enabled.store(input.enabled, Ordering::Relaxed);
    if !input.enabled {
        *state.game_phase.lock().map_err(|_| "更新游戏阶段失败")? = crate::domain::GamePhase::Disconnected;
    }
    Ok(GameDetectionSettings {
        enabled: input.enabled,
    })
}

#[tauri::command]
pub fn show_champion_rank_overlay(
    payload: crate::domain::GameState,
    app: AppHandle,
) -> Result<(), String> {
    if !crate::domain::should_show_rank_overlay(&payload) {
        return hide_champion_rank_overlay(app);
    }

    let window = app
        .get_webview_window("champion-rank-overlay")
        .ok_or_else(|| "英雄排名浮层窗口未初始化。".to_string())?;
    if !position_rank_overlay(&window)? { return hide_champion_rank_overlay(app); }
    let visible = window.is_visible().map_err(|error| format!("读取排名浮层状态失败：{error}"))?;
    if !visible {
        window.set_ignore_cursor_events(true)
            .map_err(|error| format!("设置排名浮层鼠标穿透失败：{error}"))?;
        window.show().map_err(|error| format!("显示英雄排名浮层失败：{error}"))?;
    }
    let state = app.state::<AppState>();
    let mut displayed = state.rank_overlay_payload.lock().map_err(|_| "读取排名浮层数据失败")?;
    if !visible || displayed.as_ref() != Some(&payload) {
        window.emit("champion-rank:update", &payload)
            .map_err(|error| format!("发送英雄排名数据失败：{error}"))?;
        *displayed = Some(payload);
    }
    Ok(())
}

#[tauri::command]
pub fn hide_champion_rank_overlay(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("champion-rank-overlay") {
        if !window.is_visible().map_err(|error| format!("读取排名浮层状态失败：{error}"))? {
            return Ok(());
        }
        window
            .hide()
            .map_err(|error| format!("隐藏英雄排名浮层失败：{error}"))?;
    }
    Ok(())
}

#[cfg(windows)]
fn position_rank_overlay(window: &tauri::WebviewWindow) -> Result<bool, String> {
    use std::ffi::c_void;
    #[repr(C)] struct Rect { left: i32, top: i32, right: i32, bottom: i32 }
    #[repr(C)] struct Point { x: i32, y: i32 }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowThreadProcessId(hwnd: *mut c_void, process_id: *mut u32) -> u32;
        fn GetForegroundWindow() -> *mut c_void;
        fn GetClientRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
        fn ClientToScreen(hwnd: *mut c_void, point: *mut Point) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn QueryFullProcessImageNameW(process: *mut c_void, flags: u32, path: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(process: *mut c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    let hwnd = unsafe { GetForegroundWindow() };
    let mut pid = 0;
    if hwnd.is_null() || unsafe { GetWindowThreadProcessId(hwnd, &mut pid) } == 0 {
        return Ok(false);
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() { return Ok(false); }
    let mut path = vec![0u16; 32768];
    let mut size = path.len() as u32;
    let success = unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut size) };
    unsafe { CloseHandle(process) };
    if success == 0 { return Ok(false); }
    let path = String::from_utf16_lossy(&path[..size as usize]);
    let name = std::path::Path::new(&path).file_name().and_then(|name| name.to_str()).unwrap_or_default();
    if !["LeagueClientUx.exe", "LeagueClient.exe"].iter().any(|exe| name.eq_ignore_ascii_case(exe)) {
        return Ok(false);
    }
    let mut rect = Rect { left: 0, top: 0, right: 0, bottom: 0 };
    let mut origin = Point { x: 0, y: 0 };
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 || unsafe { ClientToScreen(hwnd, &mut origin) } == 0 || rect.right <= 0 || rect.bottom <= 0 { return Ok(false); }
    let size = PhysicalSize::new(rect.right as u32, rect.bottom as u32);
    if window.inner_size().ok() != Some(size) {
        window.set_size(Size::Physical(size)).map_err(|e| format!("调整英雄排名浮层大小失败：{e}"))?;
    }
    let position = PhysicalPosition::new(origin.x, origin.y);
    if window.outer_position().ok() != Some(position) {
        window.set_position(Position::Physical(position)).map_err(|e| format!("定位英雄排名浮层失败：{e}"))?;
    }
    Ok(true)
}

#[cfg(not(windows))]
fn position_rank_overlay(_: &tauri::WebviewWindow) -> Result<bool, String> { Ok(false) }
