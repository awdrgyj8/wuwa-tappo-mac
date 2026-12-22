use block2::RcBlock;
use objc2::{rc::Retained, runtime::ProtocolObject, MainThreadMarker};
use objc2_app_kit::{NSMenuDidBeginTrackingNotification, NSMenuDidEndTrackingNotification};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};
use serde::Deserialize;
use serde_json::Value;
use std::{cell::RefCell, collections::BTreeSet, ptr::NonNull, sync::Mutex, time::Duration};
use crate::profile::Region;
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, MenuItemKind, PredefinedMenuItem, Submenu},
    tray::{TrayIcon, TrayIconBuilder},
    AppHandle, Emitter, LogicalPosition, Manager, WebviewWindow,
};

const TRAY_ID: &str = "wuwatappo-mac-tray";
const SCALE_PRESETS: [u32; 7] = [50, 75, 100, 125, 150, 175, 200];
const OPACITY_PRESETS: [u32; 5] = [0, 25, 50, 75, 100];
const AUTO_CHEST_RECORD_PREFIX: &str = "auto-chest-record-";
const AUTO_CHEST_ENTRY_LIMIT: usize = 5;
const AUTO_CHEST_TEXT_LIMIT: usize = 120;
/// AppKit can report the end of tracking before it sends the chosen item's action, so a
/// waiting rebuild must not release that item yet.
const MENU_CLOSE_SETTLE: Duration = Duration::from_millis(250);

#[derive(Clone, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
struct Labels {
    open_bag: String,
    open_atlas: String,
    open_exchange: String,
    open_room: String,
    hide_pet: String,
    show_pet: String,
    tray_open_settings: String,
    dock_settings: String,
    window_size: String,
    window_passthrough: String,
    game_mode: String,
    window_opacity: String,
    restart: String,
    quit: String,
    tray_tooltip: String,
}

impl Labels {
    /// Shown until the official frontend sends its translated labels.
    fn for_region(region: Region) -> Self {
        if region == Region::Cn {
            return Self::default();
        }
        Self {
            open_bag: "背包".into(),
            open_atlas: "圖鑑".into(),
            open_exchange: "合成".into(),
            open_room: "連線".into(),
            hide_pet: "隱藏桌寵".into(),
            show_pet: "顯示桌寵".into(),
            tray_open_settings: "設定".into(),
            dock_settings: "設定".into(),
            window_size: "桌寵大小".into(),
            window_passthrough: "滑鼠穿透".into(),
            game_mode: "遊戲模式".into(),
            window_opacity: "不透明度".into(),
            restart: "重新啟動".into(),
            quit: "結束 Wuwa Tappo".into(),
            tray_tooltip: "Wuwa Tappo".into(),
        }
    }
}

impl Default for Labels {
    fn default() -> Self {
        Self {
            open_bag: "背包".into(),
            open_atlas: "图鉴".into(),
            open_exchange: "合成".into(),
            open_room: "联机".into(),
            hide_pet: "隐藏桌宠".into(),
            show_pet: "显示桌宠".into(),
            tray_open_settings: "设置".into(),
            dock_settings: "设置".into(),
            window_size: "桌宠大小".into(),
            window_passthrough: "鼠标穿透".into(),
            game_mode: "游戏模式".into(),
            window_opacity: "不透明度".into(),
            restart: "重新启动".into(),
            quit: "退出 Wuwa Tappo".into(),
            tray_tooltip: "Wuwa Tappo".into(),
        }
    }
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
struct MenuOptions {
    labels: Labels,
    pet_dock_visible: bool,
    pet_scale: u32,
    window_opacity: u32,
    window_passthrough: bool,
    game_mode: bool,
}

impl Default for MenuOptions {
    fn default() -> Self {
        Self {
            labels: Labels::default(),
            pet_dock_visible: true,
            pet_scale: 100,
            window_opacity: 100,
            window_passthrough: false,
            game_mode: false,
        }
    }
}

impl MenuOptions {
    fn from_args(args: &Value) -> Result<Self, String> {
        let options: Self = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
        if !(50..=200).contains(&options.pet_scale) {
            return Err("petScale must be between 50 and 200".into());
        }
        if options.window_opacity > 100 {
            return Err("windowOpacity must be between 0 and 100".into());
        }
        Ok(options)
    }
}

/// Recent rewards opened by scripts/mac-auto-chest.js, rendered at the top of every pet menu.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
struct AutoChestMenu {
    enabled: bool,
    summary: String,
    entries: Vec<String>,
}

impl AutoChestMenu {
    fn from_args(args: &Value) -> Result<Self, String> {
        let menu: Self = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
        if menu.entries.len() > AUTO_CHEST_ENTRY_LIMIT {
            return Err(format!(
                "auto chest menu accepts at most {AUTO_CHEST_ENTRY_LIMIT} entries"
            ));
        }
        Ok(Self {
            enabled: menu.enabled,
            summary: menu_text(&menu.summary)?,
            entries: menu
                .entries
                .iter()
                .map(|entry| menu_text(entry))
                .collect::<Result<_, _>>()?,
        })
    }
}

/// Native menu titles treat `&` as a mnemonic marker, so reward names keep it escaped.
fn menu_text(value: &str) -> Result<String, String> {
    let text: String = value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = text.trim();
    if text.chars().count() > AUTO_CHEST_TEXT_LIMIT {
        return Err("auto chest menu text is too long".into());
    }
    Ok(text.replace('&', "&&"))
}

/// Replacing a menu releases the old one, and muda closes a released menu even while the
/// user has it open. Rebuilds therefore wait until no menu is open.
#[derive(Debug, Default)]
struct MenuTracking {
    /// Identities of the open menus. The next one can open before the last reports closing.
    open: BTreeSet<usize>,
    /// The menus changed while one was open.
    stale: bool,
}

impl MenuTracking {
    fn begin(&mut self, menu: usize) {
        self.open.insert(menu);
    }

    /// Returns whether a rebuild that waited for the menus to close is now due.
    fn end(&mut self, menu: usize) -> bool {
        self.open.remove(&menu);
        self.stale && self.open.is_empty()
    }

    /// Returns whether the menus may be replaced now; otherwise the rebuild stays due.
    fn may_rebuild(&mut self) -> bool {
        self.stale = !self.open.is_empty();
        !self.stale
    }
}

// Notifications arrive on the main thread, which also owns the observers.
thread_local! {
    static TRACKING_OBSERVERS: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>> =
        const { RefCell::new(Vec::new()) };
}

struct MenuState {
    tracking: Mutex<MenuTracking>,
    context: Mutex<Menu<tauri::Wry>>,
    tray: TrayIcon,
    options: Mutex<MenuOptions>,
    auto_chest: Mutex<Option<AutoChestMenu>>,
}

fn normal(app: &AppHandle, id: &str, title: &str) -> tauri::Result<MenuItemKind<tauri::Wry>> {
    Ok(MenuItemKind::MenuItem(MenuItem::with_id(
        app,
        id,
        title,
        true,
        None::<&str>,
    )?))
}

fn disabled(app: &AppHandle, id: &str, title: &str) -> tauri::Result<MenuItemKind<tauri::Wry>> {
    Ok(MenuItemKind::MenuItem(MenuItem::with_id(
        app,
        id,
        title,
        false,
        None::<&str>,
    )?))
}

fn checked(
    app: &AppHandle,
    id: &str,
    title: &str,
    value: bool,
) -> tauri::Result<MenuItemKind<tauri::Wry>> {
    Ok(MenuItemKind::Check(CheckMenuItem::with_id(
        app,
        id,
        title,
        true,
        value,
        None::<&str>,
    )?))
}

fn selection_menu(
    app: &AppHandle,
    title: &str,
    prefix: &str,
    presets: &[u32],
    selected: u32,
) -> tauri::Result<MenuItemKind<tauri::Wry>> {
    let submenu = Submenu::new(app, title, true)?;
    for preset in presets {
        submenu.append(&CheckMenuItem::with_id(
            app,
            format!("{prefix}-{preset}"),
            format!("{preset}%"),
            true,
            selected == *preset,
            None::<&str>,
        )?)?;
    }
    if !presets.contains(&selected) {
        submenu.append(&CheckMenuItem::with_id(
            app,
            format!("{prefix}-{selected}"),
            format!("{selected}%"),
            true,
            true,
            None::<&str>,
        )?)?;
    }
    Ok(MenuItemKind::Submenu(submenu))
}

fn auto_chest_items(
    app: &AppHandle,
    chest: &AutoChestMenu,
) -> tauri::Result<Vec<MenuItemKind<tauri::Wry>>> {
    let region = Region::from_app(app);
    let mut items = vec![checked(
        app,
        "toggle-auto-chest",
        region.text("自动领取宝箱（每 30 分钟）", "自動領取寶箱（每 30 分鐘）"),
        chest.enabled,
    )?];
    if !chest.summary.is_empty() {
        items.push(disabled(app, "auto-chest-summary", &chest.summary)?);
    }
    for (index, entry) in chest.entries.iter().enumerate() {
        items.push(normal(
            app,
            &format!("{AUTO_CHEST_RECORD_PREFIX}{index}"),
            entry,
        )?);
    }
    if !chest.entries.is_empty() {
        items.push(normal(
            app,
            "clear-auto-chest",
            region.text("清空领取记录", "清除領取紀錄"),
        )?);
    }
    items.push(MenuItemKind::Predefined(PredefinedMenuItem::separator(
        app,
    )?));
    Ok(items)
}

fn context_items(
    app: &AppHandle,
    options: &MenuOptions,
    chest: Option<&AutoChestMenu>,
    tray: bool,
) -> tauri::Result<Vec<MenuItemKind<tauri::Wry>>> {
    let labels = &options.labels;
    let region = Region::from_app(app);
    let visibility = if options.pet_dock_visible {
        &labels.hide_pet
    } else {
        &labels.show_pet
    };
    let settings = if tray {
        &labels.tray_open_settings
    } else {
        &labels.dock_settings
    };
    let mut items = match chest {
        Some(chest) => auto_chest_items(app, chest)?,
        None => Vec::new(),
    };
    items.extend([
        normal(app, "open-bag", &labels.open_bag)?,
        normal(app, "open-atlas", &labels.open_atlas)?,
        normal(app, "open-exchange", &labels.open_exchange)?,
        normal(app, "open-room", &labels.open_room)?,
        normal(app, "open-setting", settings)?,
        MenuItemKind::Predefined(PredefinedMenuItem::separator(app)?),
        normal(app, "toggle-pet", visibility)?,
        selection_menu(
            app,
            &labels.window_size,
            "pet-scale",
            &SCALE_PRESETS,
            options.pet_scale,
        )?,
        selection_menu(
            app,
            &labels.window_opacity,
            "window-opacity",
            &OPACITY_PRESETS,
            options.window_opacity,
        )?,
        checked(
            app,
            "toggle-passthrough",
            &labels.window_passthrough,
            options.window_passthrough,
        )?,
        checked(app, "toggle-game-mode", &labels.game_mode, options.game_mode)?,
        MenuItemKind::Predefined(PredefinedMenuItem::separator(app)?),
        normal(
            app,
            "input-access",
            region.text("启用键鼠监听…", "啟用鍵盤滑鼠監聽…"),
        )?,
        normal(app, "open-logs", region.text("查看日志", "檢視記錄檔"))?,
        MenuItemKind::Predefined(PredefinedMenuItem::separator(app)?),
        normal(app, "restart", &labels.restart)?,
        normal(app, "quit", &labels.quit)?,
    ]);
    Ok(items)
}

fn context_menu(
    app: &AppHandle,
    options: &MenuOptions,
    chest: Option<&AutoChestMenu>,
    tray: bool,
) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    for item in context_items(app, options, chest, tray)? {
        menu.append(&item)?;
    }
    Ok(menu)
}

fn application_menu(
    app: &AppHandle,
    options: &MenuOptions,
    chest: Option<&AutoChestMenu>,
) -> tauri::Result<Menu<tauri::Wry>> {
    let region = Region::from_app(app);
    let application = Submenu::new(app, region.name(), true)?;
    application.append(&MenuItem::with_id(
        app,
        "open-about",
        region.text("关于 Wuwa Tappo", "關於 Wuwa Tappo"),
        true,
        None::<&str>,
    )?)?;
    let session_label = match app.try_state::<crate::session::SessionStore>() {
        Some(session) if session.is_ephemeral() => {
            region.text("登录信息：仅本次会话", "登入資訊：僅限本次")
        }
        Some(_) => region.text("登录信息：钥匙串", "登入資訊：鑰匙圈"),
        None => region.text("登录信息：尚未选择", "登入資訊：尚未選擇"),
    };
    application.append(&MenuItem::with_id(
        app,
        "session-mode",
        session_label,
        false,
        None::<&str>,
    )?)?;
    application.append(&MenuItem::with_id(
        app,
        "change-session-mode",
        region.text("重新选择登录保存方式（重启）", "重新選擇登入資訊保存方式（重新啟動）"),
        app.try_state::<crate::session::SessionStore>().is_some()
            && !std::env::args().any(|arg| arg == "--session-only"),
        None::<&str>,
    )?)?;
    application.append(&PredefinedMenuItem::separator(app)?)?;
    application.append(&MenuItem::with_id(
        app,
        "open-setting",
        &options.labels.tray_open_settings,
        true,
        Some("CmdOrCtrl+,"),
    )?)?;
    application.append(&MenuItem::with_id(
        app,
        "input-access",
        region.text("启用键鼠监听…", "啟用鍵盤滑鼠監聽…"),
        true,
        None::<&str>,
    )?)?;
    application.append(&PredefinedMenuItem::separator(app)?)?;
    application.append(&PredefinedMenuItem::hide(app, None)?)?;
    application.append(&PredefinedMenuItem::hide_others(app, None)?)?;
    application.append(&PredefinedMenuItem::show_all(app, None)?)?;
    application.append(&PredefinedMenuItem::separator(app)?)?;
    application.append(&MenuItem::with_id(
        app,
        "quit",
        &options.labels.quit,
        true,
        Some("CmdOrCtrl+Q"),
    )?)?;

    let edit = Submenu::with_items(
        app,
        region.text("编辑", "編輯"),
        true,
        &[
            &PredefinedMenuItem::undo(app, None)?,
            &PredefinedMenuItem::redo(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, None)?,
            &PredefinedMenuItem::copy(app, None)?,
            &PredefinedMenuItem::paste(app, None)?,
            &PredefinedMenuItem::select_all(app, None)?,
        ],
    )?;
    let pet = Submenu::new(app, "Wuwa Tappo", true)?;
    for item in context_items(app, options, chest, false)? {
        pet.append(&item)?;
    }
    Menu::with_items(app, &[&application, &edit, &pet])
}

fn event_for_id(id: &str) -> Option<(&'static str, Value)> {
    let event = match id {
        "open-bag" => ("dock-open-panel", Value::from("bag")),
        "open-atlas" => ("dock-open-panel", Value::from("atlas")),
        "open-exchange" => ("dock-open-panel", Value::from("exchange")),
        "open-room" => ("dock-open-panel", Value::from("room")),
        "open-setting" => ("dock-open-panel", Value::from("setting")),
        "toggle-pet" => ("tray-toggle-pet-visibility", Value::Null),
        "toggle-passthrough" => ("tray-toggle-window-passthrough", Value::Null),
        "toggle-game-mode" => ("tray-toggle-game-mode", Value::Null),
        "restart" => ("tray-restart", Value::Null),
        "quit" => ("tray-quit", Value::Null),
        "input-access" => ("mac-request-input-access", Value::Null),
        "open-about" => ("mac-open-about", Value::Null),
        "toggle-auto-chest" => ("mac-auto-chest-toggle", Value::Null),
        "clear-auto-chest" => ("mac-auto-chest-clear", Value::Null),
        _ => {
            if let Some(index) = id.strip_prefix(AUTO_CHEST_RECORD_PREFIX) {
                let index = index.parse::<usize>().ok()?;
                if index >= AUTO_CHEST_ENTRY_LIMIT {
                    return None;
                }
                return Some(("dock-open-panel", Value::from("bag")));
            }
            if let Some(value) = id.strip_prefix("pet-scale-") {
                let value = value.parse::<u32>().ok()?;
                if !(50..=200).contains(&value) {
                    return None;
                }
                return Some(("tray-set-pet-scale", Value::from(value)));
            }
            if let Some(value) = id.strip_prefix("window-opacity-") {
                let value = value.parse::<u32>().ok()?;
                if value > 100 {
                    return None;
                }
                return Some(("tray-set-window-opacity", Value::from(value)));
            }
            return None;
        }
    };
    Some(event)
}

fn choose_session_after_restart(app: &AppHandle) -> Result<(), String> {
    let path = app
        .path()
        .app_config_dir()
        .map_err(|error| error.to_string())?
        .join("session-mode.json");
    crate::startup::clear_mode(&path, Region::from_app(app))?;
    app.emit("tray-restart", Value::Null).map_err(|error| error.to_string())
}

pub fn setup(app: &AppHandle) -> Result<(), String> {
    let options = MenuOptions {
        labels: Labels::for_region(Region::from_app(app)),
        ..MenuOptions::default()
    };
    let tray_menu = context_menu(app, &options, None, true).map_err(|e| e.to_string())?;
    let context = context_menu(app, &options, None, false).map_err(|e| e.to_string())?;
    let icon = app.default_window_icon().cloned().ok_or("Application icon is unavailable")?;
    let tray = TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip(crate::profile::Region::from_app(app).name())
        .menu(&tray_menu)
        .show_menu_on_left_click(true)
        .build(app)
        .map_err(|e| e.to_string())?;
    app.set_menu(application_menu(app, &options, None).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    if !app.manage(MenuState {
        tracking: Mutex::default(),
        context: Mutex::new(context),
        tray,
        options: Mutex::new(options),
        auto_chest: Mutex::new(None),
    }) {
        return Err("native menu already initialized".into());
    }
    observe_tracking(app)?;
    app.on_menu_event(|app, event| {
        let id = event.id().as_ref();
        if app.get_webview_window("main").is_none() {
            match id {
                "quit" => {
                    app.exit(0);
                    return;
                }
                "restart" => app.restart(),
                _ => {}
            }
        }
        let result = if id == "open-logs" {
            crate::system::open_log_dir(app)
        } else if id == "change-session-mode" {
            choose_session_after_restart(app)
        } else if let Some((name, payload)) = event_for_id(id) {
            app.emit(name, payload).map_err(|e| e.to_string())
        } else {
            Ok(())
        };
        if let Err(error) = result {
            eprintln!("native menu action failed: {error}");
        }
    });
    Ok(())
}

fn observe_tracking(app: &AppHandle) -> Result<(), String> {
    MainThreadMarker::new().ok_or("Menu observers must start on the main thread")?;
    let center = NSNotificationCenter::defaultCenter();
    let names = unsafe {
        [
            (NSMenuDidBeginTrackingNotification, true),
            (NSMenuDidEndTrackingNotification, false),
        ]
    };
    for (name, opened) in names {
        let app = app.clone();
        let handler = RcBlock::new(move |notification: NonNull<NSNotification>| {
            let Some(menu) = unsafe { notification.as_ref() }.object() else {
                return;
            };
            tracking_changed(&app, Retained::as_ptr(&menu) as usize, opened);
        });
        // Without a queue the handler runs while AppKit posts, before any later menu update.
        let observer = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &handler)
        };
        TRACKING_OBSERVERS.with(|observers| observers.borrow_mut().push(observer));
    }
    Ok(())
}

fn tracking_changed(app: &AppHandle, menu: usize, opened: bool) {
    let Some(state) = app.try_state::<MenuState>() else {
        return;
    };
    let due = match state.tracking.lock() {
        Ok(mut tracking) if opened => {
            tracking.begin(menu);
            false
        }
        Ok(mut tracking) => tracking.end(menu),
        Err(_) => false,
    };
    if !due {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(MENU_CLOSE_SETTLE).await;
        let handle = app.clone();
        if let Err(error) = app.run_on_main_thread(move || {
            let state = handle.state::<MenuState>();
            // A direct update may have rebuilt the menus in the meantime.
            let stale = state.tracking.lock().is_ok_and(|tracking| tracking.stale);
            if stale {
                if let Err(error) = refresh(&handle, &state) {
                    eprintln!("Could not update the menus after they closed: {error}");
                }
            }
        }) {
            eprintln!("Could not schedule the menu update: {error}");
        }
    });
}

/// Applies the current options and chest records, or leaves that until the open menu closes.
fn refresh(app: &AppHandle, state: &MenuState) -> Result<Value, String> {
    let may_rebuild = state
        .tracking
        .lock()
        .map_err(|_| "native menu state poisoned")?
        .may_rebuild();
    if may_rebuild {
        rebuild(app, state)
    } else {
        Ok(Value::Null)
    }
}

fn rebuild(app: &AppHandle, state: &MenuState) -> Result<Value, String> {
    let options = state
        .options
        .lock()
        .map_err(|_| "native menu state poisoned")?
        .clone();
    let chest = state
        .auto_chest
        .lock()
        .map_err(|_| "native menu state poisoned")?
        .clone();
    let tray_menu = context_menu(app, &options, chest.as_ref(), true).map_err(|e| e.to_string())?;
    let context = context_menu(app, &options, chest.as_ref(), false).map_err(|e| e.to_string())?;
    state
        .tray
        .set_menu(Some(tray_menu))
        .map_err(|e| e.to_string())?;
    state
        .tray
        .set_tooltip(Some(&options.labels.tray_tooltip))
        .map_err(|e| e.to_string())?;
    app.set_menu(application_menu(app, &options, chest.as_ref()).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    *state
        .context
        .lock()
        .map_err(|_| "native menu state poisoned")? = context;
    Ok(Value::Null)
}

pub fn sync(app: &AppHandle, args: &Value) -> Result<Value, String> {
    let options = MenuOptions::from_args(args)?;
    let state = app
        .try_state::<MenuState>()
        .ok_or("native menu not initialized")?;
    {
        let mut current = state
            .options
            .lock()
            .map_err(|_| "native menu state poisoned")?;
        if *current == options {
            // Rebuilding three menus on the main thread for identical options is waste.
            return Ok(Value::Null);
        }
        *current = options;
    }
    refresh(app, &state)
}

pub fn sync_auto_chest(app: &AppHandle, args: &Value) -> Result<Value, String> {
    let chest = AutoChestMenu::from_args(args)?;
    let state = app
        .try_state::<MenuState>()
        .ok_or("native menu not initialized")?;
    {
        let mut current = state
            .auto_chest
            .lock()
            .map_err(|_| "native menu state poisoned")?;
        if current.as_ref() == Some(&chest) {
            return Ok(Value::Null);
        }
        *current = Some(chest);
    }
    refresh(app, &state)
}

pub fn popup(app: &AppHandle, window: &WebviewWindow, x: f64, y: f64) -> Result<Value, String> {
    if !x.is_finite() || !y.is_finite() {
        return Err("context menu coordinates must be finite".into());
    }
    let state = app
        .try_state::<MenuState>()
        .ok_or("native menu not initialized")?;
    let menu = state
        .context
        .lock()
        .map_err(|_| "native menu state poisoned")?
        .clone();
    window
        .popup_menu_at(&menu, LogicalPosition::new(x, y))
        .map_err(|e| e.to_string())?;
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_open_menu_is_not_replaced_until_it_closes() {
        let mut tracking = MenuTracking::default();
        assert!(tracking.may_rebuild());
        tracking.begin(1);
        assert!(!tracking.may_rebuild());
        assert!(!tracking.may_rebuild());
        assert!(tracking.end(1), "the waiting rebuild is due once the menu closes");
        assert!(tracking.may_rebuild());
        assert!(!tracking.stale);
    }

    #[test]
    fn closing_a_menu_without_pending_changes_rebuilds_nothing() {
        let mut tracking = MenuTracking::default();
        tracking.begin(1);
        assert!(!tracking.end(1));
        assert!(!tracking.end(1), "an unmatched close is ignored");
    }

    #[test]
    fn a_menu_reopened_before_the_rebuild_keeps_it_waiting() {
        let mut tracking = MenuTracking::default();
        tracking.begin(1);
        assert!(!tracking.may_rebuild());
        assert!(tracking.end(1));
        tracking.begin(2);
        assert!(!tracking.may_rebuild());
        assert!(tracking.end(2));
    }

    #[test]
    fn overlapping_menus_wait_for_the_last_one() {
        for (first, last) in [(1, 2), (2, 1)] {
            let mut tracking = MenuTracking::default();
            tracking.begin(1);
            tracking.begin(2);
            assert!(!tracking.may_rebuild());
            assert!(!tracking.end(first), "another menu is still open");
            assert!(tracking.end(last));
        }
    }

    #[test]
    fn normal_shutdown_actions_preserve_frontend_flush_events() {
        assert_eq!(event_for_id("quit"), Some(("tray-quit", Value::Null)));
        assert_eq!(event_for_id("restart"), Some(("tray-restart", Value::Null)));
    }

    #[test]
    fn native_panel_events_match_frontend_tab_validator() {
        for (id, tab) in [
            ("open-bag", "bag"),
            ("open-atlas", "atlas"),
            ("open-exchange", "exchange"),
            ("open-room", "room"),
            ("open-setting", "setting"),
        ] {
            assert_eq!(event_for_id(id), Some(("dock-open-panel", json!(tab))));
        }
        assert_eq!(event_for_id("toggle-game-mode"), Some(("tray-toggle-game-mode", Value::Null)));
    }

    #[test]
    fn scale_and_opacity_payloads_are_numbers() {
        assert_eq!(
            event_for_id("pet-scale-125"),
            Some(("tray-set-pet-scale", json!(125)))
        );
        assert_eq!(
            event_for_id("window-opacity-0"),
            Some(("tray-set-window-opacity", json!(0)))
        );
        assert!(event_for_id("pet-scale-201").is_none());
        assert!(event_for_id("window-opacity-101").is_none());
        assert!(event_for_id("pet-scale-nan").is_none());
    }

    #[test]
    fn auto_chest_actions_toggle_clear_and_open_the_bag() {
        assert_eq!(
            event_for_id("toggle-auto-chest"),
            Some(("mac-auto-chest-toggle", Value::Null))
        );
        assert_eq!(
            event_for_id("clear-auto-chest"),
            Some(("mac-auto-chest-clear", Value::Null))
        );
        for index in 0..AUTO_CHEST_ENTRY_LIMIT {
            assert_eq!(
                event_for_id(&format!("auto-chest-record-{index}")),
                Some(("dock-open-panel", json!("bag")))
            );
        }
        assert!(event_for_id("auto-chest-record-5").is_none());
        assert!(event_for_id("auto-chest-record-x").is_none());
        assert!(event_for_id("auto-chest-summary").is_none());
    }

    #[test]
    fn auto_chest_menu_text_is_bounded_and_single_line() {
        let menu = AutoChestMenu::from_args(&json!({
            "enabled": true,
            "summary": " 已自动领取 2 件，最近获得： ",
            "entries": ["11/02 14:30  今汐\n夏日（角色·金）", "A & B"]
        }))
        .unwrap();
        assert!(menu.enabled);
        assert_eq!(menu.summary, "已自动领取 2 件，最近获得：");
        assert_eq!(menu.entries[0], "11/02 14:30  今汐 夏日（角色·金）");
        assert_eq!(menu.entries[1], "A && B");
        assert_eq!(
            AutoChestMenu::from_args(&json!({})).unwrap(),
            AutoChestMenu::default()
        );
        assert!(AutoChestMenu::from_args(&json!({ "entries": vec!["x"; 6] })).is_err());
        assert!(AutoChestMenu::from_args(&json!({ "summary": "x".repeat(121) })).is_err());
        assert!(AutoChestMenu::from_args(&json!({ "enabled": "yes" })).is_err());
    }

    #[test]
    fn global_menu_defaults_are_traditional_until_the_frontend_syncs() {
        let global = Labels::for_region(Region::Global);
        assert_eq!(global.open_atlas, "圖鑑");
        assert_eq!(global.tray_open_settings, "設定");
        assert_eq!(global.window_passthrough, "滑鼠穿透");
        assert_eq!(Labels::for_region(Region::Cn).open_atlas, "图鉴");
    }

    #[test]
    fn options_preserve_original_percentage_limits() {
        let options = MenuOptions::from_args(&json!({
            "labels": { "openBag": "Backpack" },
            "petDockVisible": false,
            "petScale": 51,
            "windowOpacity": 0,
            "windowPassthrough": true,
            "gameMode": true,
        }))
        .unwrap();
        assert_eq!(options.labels.open_bag, "Backpack");
        assert_eq!(options.labels.open_atlas, "图鉴");
        assert!(!options.pet_dock_visible);
        assert_eq!(options.pet_scale, 51);
        assert_eq!(options.window_opacity, 0);
        assert!(options.window_passthrough);
        assert!(options.game_mode);
        assert!(MenuOptions::from_args(&json!({ "petScale": 49 })).is_err());
        assert!(MenuOptions::from_args(&json!({ "windowOpacity": 101 })).is_err());
    }
}
