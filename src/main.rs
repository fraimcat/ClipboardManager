#![windows_subsystem = "windows"]

mod history;

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arboard::{Clipboard, ImageData};
use auto_launch::{AutoLaunch, AutoLaunchBuilder, WindowsEnableMode};
use eframe::egui::{self, ViewportCommand};
use enigo::{Direction, Enigo, Keyboard};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use history::Entry;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const APP_ID: &str = "clipboard-manager";
const HOTKEY_KEY: &str = "hotkey";
/// Tells the app that the system started it at login.
const AT_LOGIN: &str = "--at-login";
const PANEL_SIZE: [f32; 2] = [380.0, 480.0];
/// The panel while it asks for a new hotkey.
const HOTKEY_SIZE: [f32; 2] = [300.0, 206.0];
const ROW_HEIGHT: f32 = 36.0;
const PREVIEW_IN_ROW: egui::Vec2 = egui::vec2(44.0, 26.0);
const PREVIEW_ON_HOVER: egui::Vec2 = egui::vec2(320.0, 240.0);
const FOOTER_HEIGHT: f32 = 40.0;
/// Vertical gap between widgets, and so between rows.
const GAP: f32 = 2.0;
const POLL: Duration = Duration::from_millis(500);

/// Set while the panel is hidden, and just before that, so that it draws nothing.
/// A hidden window is not redrawn and would flash its last frame when shown again.
static BLANK: AtomicBool = AtomicBool::new(false);

/// Changes whenever something is copied; a picture is only read then, as decoding it is slow.
#[cfg(target_os = "macos")]
fn change_count() -> i64 {
    objc2_app_kit::NSPasteboard::generalPasteboard().changeCount() as i64
}

#[cfg(windows)]
fn change_count() -> i64 {
    clipboard_win::raw::seq_num().map_or(0, |n| n.get().into())
}

// shortcut: Linux has no such counter, so a picture is read every two seconds, use XFixes events if that is slow
#[cfg(target_os = "linux")]
fn change_count() -> i64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |time| time.as_secs() as i64 / 2)
}

/// Whether the copying app (e.g. a password manager) asked clipboard managers to skip this content.
#[cfg(target_os = "macos")]
fn is_concealed() -> bool {
    objc2_app_kit::NSPasteboard::generalPasteboard()
        .types()
        .is_some_and(|types| {
            types.iter().any(|t| {
                matches!(
                    t.to_string().as_str(),
                    "org.nspasteboard.ConcealedType" | "org.nspasteboard.TransientType"
                )
            })
        })
}

#[cfg(windows)]
fn is_concealed() -> bool {
    [
        "ExcludeClipboardContentFromMonitorProcessing",
        "CanIncludeInClipboardHistory",
        "Clipboard Viewer Ignore",
    ]
    .iter()
    .filter_map(|name| clipboard_win::register_format(name))
    .any(|format| clipboard_win::is_format_avail(format.get()))
}

// shortcut: the hint is only visible on Wayland, query the X11 TARGETS atom to cover X11 sessions
#[cfg(target_os = "linux")]
fn is_concealed() -> bool {
    use wl_clipboard_rs::paste::{ClipboardType, Seat, get_mime_types};
    get_mime_types(ClipboardType::Regular, Seat::Unspecified)
        .is_ok_and(|types| types.contains("x-kde-passwordManagerHint"))
}

/// Signed distance from a point to a rounded rectangle, negative inside.
fn rounded_rect([x, y]: [f32; 2], [x0, y0, x1, y1]: [f32; 4], radius: f32) -> f32 {
    let dx = (x - (x0 + x1) / 2.0).abs() - (x1 - x0) / 2.0 + radius;
    let dy = (y - (y0 + y1) / 2.0).abs() - (y1 - y0) / 2.0 + radius;
    dx.max(dy).min(0.0) + dx.max(0.0).hypot(dy.max(0.0)) - radius
}

/// A thin clipboard outline, designed on an 18x18 grid and drawn at double size.
fn icon() -> Icon {
    const SIZE: u32 = 36;
    let inside = |p| {
        let clip = rounded_rect(p, [6.0, 1.2, 12.0, 4.6], 1.2);
        let board = rounded_rect(p, [3.0, 2.6, 15.0, 16.8], 2.8);
        let lines = rounded_rect(p, [6.0, 8.0, 12.0, 9.3], 0.65).min(rounded_rect(
            p,
            [6.0, 11.4, 10.0, 12.7],
            0.65,
        ));
        clip < 0.0 || lines < 0.0 || (clip > 0.9 && board < 0.0 && board > -1.35)
    };
    let mut rgba = Vec::new();
    for y in 0..SIZE {
        for x in 0..SIZE {
            // 4x4 samples per pixel for smooth edges.
            let hits = (0..16u32)
                .filter(|i| {
                    let sample = |pixel: u32, n: u32| (pixel as f32 + (n as f32 + 0.5) / 4.0) / 2.0;
                    inside([sample(x, i % 4), sample(y, i / 4)])
                })
                .count();
            rgba.extend([76, 139, 245, (hits * 255 / 16) as u8]);
        }
    }
    Icon::from_rgba(rgba, SIZE, SIZE).expect("buffer matches the size")
}

/// Whether the desktop shows tray icons at all; e.g. stock GNOME needs an extension for that.
#[cfg(target_os = "linux")]
fn has_tray() -> bool {
    let query = || {
        let bus = zbus::blocking::Connection::session()?;
        let name = "org.kde.StatusNotifierWatcher".try_into()?;
        zbus::Result::Ok(zbus::blocking::fdo::DBusProxy::new(&bus)?.name_has_owner(name)?)
    };
    query().unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn has_tray() -> bool {
    true
}

/// The scroll offset closest to `offset` that shows the whole row.
fn scroll_to_row(row: usize, offset: f32, list_height: f32) -> f32 {
    let top = row as f32 * (ROW_HEIGHT + GAP);
    let lowest = (top + ROW_HEIGHT - list_height).max(0.0);
    offset.max(lowest).min(top)
}

/// The hotkey for a key press, if it is safe to take away from all other programs.
fn hotkey_from_press(key: egui::Key, pressed: egui::Modifiers) -> Option<HotKey> {
    let name = match key {
        egui::Key::Equals => "Equal",
        egui::Key::OpenBracket => "BracketLeft",
        egui::Key::CloseBracket => "BracketRight",
        egui::Key::Backtick => "Backquote",
        _ => key.name(),
    };
    let code = name.parse::<HotKey>().ok()?.key;
    // Holding Shift or Cmd on the way to a combination is not a choice yet.
    if matches!(
        code,
        Code::ShiftLeft
            | Code::ShiftRight
            | Code::ControlLeft
            | Code::ControlRight
            | Code::AltLeft
            | Code::AltRight
            | Code::MetaLeft
            | Code::MetaRight
            | Code::CapsLock
            | Code::Fn
    ) {
        return None;
    }
    let mut modifiers = Modifiers::empty();
    modifiers.set(Modifiers::CONTROL, pressed.ctrl);
    modifiers.set(Modifiers::ALT, pressed.alt);
    modifiers.set(Modifiers::SHIFT, pressed.shift);
    modifiers.set(Modifiers::META, pressed.mac_cmd);
    // Without these the key could no longer be used for typing.
    let function_key = name.starts_with('F') && name.len() > 1;
    let safe = function_key || pressed.ctrl || pressed.alt || pressed.mac_cmd;
    safe.then(|| HotKey::new(Some(modifiers), code))
}

/// How the system writes the hotkey: ⇧⌘V on macOS, Ctrl+Shift+V elsewhere.
fn hotkey_label(hotkey: HotKey) -> String {
    let names = if cfg!(target_os = "macos") {
        ["⌃", "⌥", "⇧", "⌘"]
    } else {
        ["Ctrl+", "Alt+", "Shift+", "Win+"]
    };
    let modifiers = [
        Modifiers::CONTROL,
        Modifiers::ALT,
        Modifiers::SHIFT,
        Modifiers::META,
    ];
    let mut label = String::new();
    for (modifier, name) in modifiers.into_iter().zip(names) {
        if hotkey.mods.contains(modifier) {
            label += name;
        }
    }
    let key = hotkey.key.to_string();
    let short = ["Key", "Digit", "Arrow"]
        .iter()
        .find_map(|prefix| key.strip_prefix(prefix));
    label + short.unwrap_or(&key)
}

/// Cmd+Shift+V on macOS, Ctrl+Shift+V elsewhere.
fn default_hotkey() -> HotKey {
    let main = if cfg!(target_os = "macos") {
        Modifiers::META
    } else {
        Modifiers::CONTROL
    };
    HotKey::new(Some(main | Modifiers::SHIFT), Code::KeyV)
}

fn hotkey_refusal(hotkey: HotKey, error: global_hotkey::Error) -> String {
    let label = hotkey_label(hotkey);
    match error {
        global_hotkey::Error::AlreadyRegistered(_) => {
            format!("Сочетание {label} занято другой программой")
        }
        _ => format!("Сочетание {label} не подходит, выберите другое"),
    }
}

fn hotkey_menu_text(hotkey: HotKey) -> String {
    format!("Горячая клавиша ({})…", hotkey_label(hotkey))
}

fn show_in_center(ctx: &egui::Context, size: [f32; 2]) {
    show_window(ctx, size);
    // shortcut: always the main screen, look up the cursor's one if several matter
    if let Some(screen) = ctx.input(|i| i.viewport().monitor_size) {
        let corner = (screen - egui::Vec2::from(size)) / 2.0;
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(corner.to_pos2()));
    }
}

/// Shows the panel when the hotkey is pressed; picking an entry then pastes it.
fn listen_to_hotkey(ctx: &egui::Context, paste: Arc<AtomicBool>, choosing: Arc<AtomicBool>) {
    let ctx = ctx.clone();
    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        if event.state == HotKeyState::Pressed {
            choosing.store(false, Ordering::Relaxed);
            paste.store(true, Ordering::Relaxed);
            show_in_center(&ctx, PANEL_SIZE);
        }
    }));
}

/// Presses Cmd+V or Ctrl+V once the previous window has the focus again.
fn press_paste(mut enigo: Enigo) {
    // Physical keys, so that it works in any keyboard layout.
    const MODIFIER_AND_V: (u16, u16) = if cfg!(target_os = "macos") {
        (55, 9)
    } else if cfg!(windows) {
        (0x1D, 0x2F)
    } else {
        (37, 55)
    };
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        let (modifier, v) = MODIFIER_AND_V;
        // On failure the text is still in the clipboard, ready for a manual paste.
        let _ = enigo
            .raw(modifier, Direction::Press)
            .and_then(|()| enigo.raw(v, Direction::Click));
        let _ = enigo.raw(modifier, Direction::Release);
    });
}

/// macOS keeps a windowless app active; other systems refocus the previous window themselves.
fn give_focus_back() {
    #[cfg(target_os = "macos")]
    if let Some(main_thread) = objc2::MainThreadMarker::new() {
        objc2_app_kit::NSApplication::sharedApplication(main_thread).hide(None);
    }
}

fn show_window(ctx: &egui::Context, size: [f32; 2]) {
    BLANK.store(false, Ordering::Relaxed);
    ctx.send_viewport_cmd(ViewportCommand::InnerSize(size.into()));
    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(ViewportCommand::Focus);
}

/// Puts the panel next to the tray icon: below a top bar, above a bottom one.
fn move_to_icon(ctx: &egui::Context, icon: tray_icon::Rect) {
    if icon.size.width == 0 {
        return; // Linux does not report where the icon is
    }
    let scale = f64::from(ctx.pixels_per_point());
    let (left, top) = (icon.position.x / scale, icon.position.y / scale);
    let right = left + f64::from(icon.size.width) / scale;
    let bottom = top + f64::from(icon.size.height) / scale;
    let height = f64::from(PANEL_SIZE[1]);
    let y = if top > height {
        top - height - 6.0
    } else {
        bottom + 6.0
    };
    let x = right - f64::from(PANEL_SIZE[0]);
    ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(
        x as f32, y as f32,
    )));
}

/// `None` if the app cannot tell its own path.
fn autostart() -> Option<AutoLaunch> {
    let path = std::env::current_exe().ok()?;
    AutoLaunchBuilder::new()
        .set_app_name(APP_ID)
        .set_app_path(path.to_str()?)
        .set_bundle_identifiers(&["local.clipboardmanager.app"])
        .set_windows_enable_mode(WindowsEnableMode::CurrentUser)
        .set_args(&[AT_LOGIN])
        .build()
        .ok()
}

fn starts_at_login(autostart: Option<&AutoLaunch>) -> bool {
    autostart.is_some_and(|a| a.is_enabled().unwrap_or(false))
}

fn create_tray(
    ctx: &egui::Context,
    quit: Arc<AtomicBool>,
    paste: Arc<AtomicBool>,
    choosing: Arc<AtomicBool>,
    toggle_autostart: Arc<AtomicBool>,
    hotkey_item: &MenuItem,
    autostart_item: &CheckMenuItem,
) -> Result<TrayIcon, Box<dyn Error + Send + Sync>> {
    let open = MenuItem::new("Открыть", true, None);
    let exit = MenuItem::new("Выход", true, None);
    let menu = Menu::with_items(&[&open, hotkey_item, autostart_item, &exit])?;
    let builder = TrayIconBuilder::new();
    // macOS recolors template icons to match the menu bar.
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon());
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(icon());
    let tray = builder
        .with_tooltip("Буфер обмена")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;

    let (click_ctx, click_paste) = (ctx.clone(), paste.clone());
    let click_choosing = choosing.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            rect,
            ..
        } = event
        {
            click_paste.store(false, Ordering::Relaxed);
            click_choosing.store(false, Ordering::Relaxed);
            show_window(&click_ctx, PANEL_SIZE);
            move_to_icon(&click_ctx, rect);
        }
    }));
    let menu_ctx = ctx.clone();
    let (open, choose, at_login, exit) = (
        open.id().clone(),
        hotkey_item.id().clone(),
        autostart_item.id().clone(),
        exit.id().clone(),
    );
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if event.id == open {
            paste.store(false, Ordering::Relaxed);
            choosing.store(false, Ordering::Relaxed);
            show_in_center(&menu_ctx, PANEL_SIZE);
        } else if event.id == choose {
            choosing.store(true, Ordering::Relaxed);
            show_in_center(&menu_ctx, HOTKEY_SIZE);
        } else if event.id == at_login {
            toggle_autostart.store(true, Ordering::Relaxed);
            menu_ctx.request_repaint();
        } else if event.id == exit {
            quit.store(true, Ordering::Relaxed);
            menu_ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    })));
    Ok(tray)
}

fn apply_style(ctx: &egui::Context) {
    let system_font = if cfg!(target_os = "macos") {
        "/System/Library/Fonts/SFNS.ttf"
    } else {
        r"C:\Windows\Fonts\segoeui.ttf"
    };
    // Elsewhere, or if the file is missing, egui's own font stays.
    if let Ok(bytes) = std::fs::read(system_font) {
        let mut fonts = egui::FontDefinitions::default();
        let data = egui::FontData::from_owned(bytes);
        fonts.font_data.insert("system".into(), Arc::new(data));
        let family = fonts.families.entry(egui::FontFamily::Proportional);
        family.or_default().insert(0, "system".into());
        ctx.set_fonts(fonts);
    }

    ctx.all_styles_mut(|style| {
        for (text_style, font) in &mut style.text_styles {
            font.size = match text_style {
                egui::TextStyle::Small => 12.0,
                _ => 14.0,
            };
        }
        style.spacing.item_spacing = egui::vec2(4.0, GAP);
        style.spacing.button_padding = egui::vec2(10.0, 6.0);
        style.interaction.selectable_labels = false;

        let dark = style.visuals.dark_mode;
        let gray = egui::Color32::from_gray;
        let (panel, field, hover, press, text) = if dark {
            (gray(30), gray(44), gray(52), gray(64), gray(235))
        } else {
            (gray(250), gray(236), gray(230), gray(216), gray(28))
        };
        let visuals = &mut style.visuals;
        visuals.panel_fill = panel;
        visuals.text_edit_bg_color = Some(field);
        visuals.selection.bg_fill = egui::Color32::from_rgb(76, 139, 245).gamma_multiply(0.5);
        let widgets = &mut visuals.widgets;
        for (widget, fill) in [
            (&mut widgets.inactive, field),
            (&mut widgets.hovered, hover),
            (&mut widgets.active, press),
            (&mut widgets.open, hover),
        ] {
            widget.weak_bg_fill = fill;
            widget.bg_stroke = egui::Stroke::NONE;
            widget.fg_stroke.color = text;
            widget.corner_radius = 8.into();
            widget.expansion = 0.0;
        }
        widgets.noninteractive.fg_stroke.color = text;
    });
}

struct App {
    /// `None` if the desktop has no tray: the app is then an ordinary window.
    tray: Option<TrayIcon>,
    /// Set by the tray menu; closing the window only hides it otherwise.
    quit: Arc<AtomicBool>,
    started: bool,
    /// `None` if the system has no global hotkeys, e.g. Wayland without XWayland.
    hotkeys: Option<GlobalHotKeyManager>,
    hotkey: HotKey,
    /// The tray menu item, which shows the current hotkey.
    hotkey_item: MenuItem,
    autostart: Option<AutoLaunch>,
    autostart_item: CheckMenuItem,
    /// Set by the tray menu, whose handler cannot hold the item itself.
    toggle_autostart: Arc<AtomicBool>,
    /// Whether the panel asks for a new hotkey instead of showing the history.
    choosing: Arc<AtomicBool>,
    /// Whether the panel was opened by the hotkey, so that the picked entry is also pasted.
    paste: Arc<AtomicBool>,
    /// Position among the found entries, moved with the arrow keys.
    selected: usize,
    scroll: f32,
    /// Whether the panel has had the focus since it was shown.
    focused: bool,
    /// Whether an empty frame was already drawn before hiding.
    blank_drawn: bool,
    /// Whether hiding also returns the focus to the previous program.
    focus_back: bool,
    clipboard: Clipboard,
    history: Vec<Entry>,
    /// Last thing seen in the clipboard, so that a deleted entry is not recorded again.
    last: Option<Entry>,
    /// The folder with copied pictures.
    images: PathBuf,
    /// `change_count` when a picture was last read.
    image_read: i64,
    /// Small pictures for the list, loaded while the panel is open.
    previews: HashMap<u64, Option<egui::TextureHandle>>,
    query: String,
    error: Option<String>,
}

impl App {
    /// Copies the entry and, after the hotkey, pastes it. Returns whether the panel is done.
    fn pick(&mut self, i: usize) -> bool {
        let entry = self.history[i].clone();
        let copied = match &entry {
            Entry::Text(text) => self.clipboard.set_text(text).is_ok(),
            Entry::Files(paths) => {
                if let Some(lost) = paths.iter().find(|path| !path.exists()) {
                    let lost = lost.to_string_lossy();
                    self.error = Some(format!("Файл перемещён или удалён: {lost}"));
                    return false;
                }
                // macOS silently drops files the app may not read. Opening one makes it ask the user.
                if cfg!(target_os = "macos")
                    && let Some(closed) = paths.iter().find(|p| std::fs::File::open(p).is_err())
                {
                    let closed = closed.to_string_lossy();
                    self.error = Some(format!(
                        "Нет доступа к файлу {closed}. Включите папку для ClipboardManager: \
                         Системные настройки → Конфиденциальность и безопасность → \
                         Файлы и папки."
                    ));
                    return false;
                }
                self.clipboard.set().file_list(paths).is_ok()
                    && self.clipboard.get().file_list().is_ok()
            }
            Entry::Image { id, .. } => history::load_image(&self.images, *id)
                .is_some_and(|image| self.clipboard.set_image(image).is_ok()),
        };
        if !copied {
            self.error = Some("Не удалось скопировать, попробуйте ещё раз".into());
            return false;
        }
        // Not recorded as new: the system may give back other paths or pixels than it got.
        self.image_read = change_count();
        self.last = match &entry {
            Entry::Files(_) => self.clipboard.get().file_list().ok().map(Entry::Files),
            _ => Some(entry.clone()),
        };
        history::push(&mut self.history, entry);
        self.error = None;
        if self.paste.load(Ordering::Relaxed) {
            match Enigo::new(&enigo::Settings::default()) {
                Ok(enigo) => press_paste(enigo),
                Err(_) if cfg!(target_os = "macos") => {
                    self.error = Some(
                        "Скопировано. Чтобы запись вставлялась сама, включите ClipboardManager: \
                         Системные настройки → Конфиденциальность и безопасность → \
                         Универсальный доступ."
                            .into(),
                    );
                    return false;
                }
                Err(_) => {
                    self.error = Some("Скопировано, но вставьте сами: Ctrl+V".into());
                    return false;
                }
            }
        }
        true
    }

    /// Replaces the hotkey, or keeps the old one if the system refuses the new one.
    fn set_hotkey(&mut self, hotkey: HotKey, frame: &mut eframe::Frame) {
        let Some(hotkeys) = &self.hotkeys else {
            return; // the error is already on screen
        };
        let _ = hotkeys.unregister(self.hotkey); // fails if it was refused at startup
        if let Err(e) = hotkeys.register(hotkey) {
            let _ = hotkeys.register(self.hotkey);
            self.error = Some(hotkey_refusal(hotkey, e));
            return;
        }
        self.error = None;
        self.hotkey = hotkey;
        self.hotkey_item.set_text(hotkey_menu_text(hotkey));
        if let Some(storage) = frame.storage_mut() {
            storage.set_string(HOTKEY_KEY, hotkey.to_string());
            storage.flush();
        }
    }

    /// Asks for a new hotkey. Returns whether the panel is done.
    fn hotkey_ui(
        &mut self,
        ui: &mut egui::Ui,
        events: &[egui::Event],
        frame: &mut eframe::Frame,
    ) -> bool {
        for event in events {
            match event {
                egui::Event::Key {
                    key,
                    physical_key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                } => {
                    // The physical key is the same in every keyboard layout.
                    let key = physical_key.unwrap_or(*key);
                    if let Some(hotkey) = hotkey_from_press(key, *modifiers) {
                        self.set_hotkey(hotkey, frame);
                    }
                }
                // egui reports the system shortcuts for these as events of their own.
                egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) => {
                    self.error = Some("Это сочетание нужно для обычного копирования".into());
                }
                _ => {}
            }
        }

        let mut done = false;
        ui.vertical_centered(|ui| {
            ui.add_space(6.0);
            ui.label("Горячая клавиша");
            ui.add_space(8.0);
            ui.label(egui::RichText::new(hotkey_label(self.hotkey)).size(30.0));
            ui.add_space(8.0);
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            } else {
                let modifiers = if cfg!(target_os = "macos") {
                    "⌃, ⌥ или ⌘"
                } else {
                    "Ctrl или Alt"
                };
                let hint = format!("Нажмите новое сочетание с {modifiers}\nили клавишу F1–F12");
                ui.label(egui::RichText::new(hint).weak());
            }
            ui.add_space(12.0);
            done = ui.button("Готово").clicked();
        });
        done
    }

    /// Saves right away, because eframe does not autosave while the window is hidden.
    fn switch_autostart(&mut self, ctx: &egui::Context) {
        let was_on = starts_at_login(self.autostart.as_ref());
        if let Some(autostart) = &self.autostart {
            // The result is read back below.
            let _ = if was_on {
                autostart.disable()
            } else {
                autostart.enable()
            };
        }
        let is_on = starts_at_login(self.autostart.as_ref());
        self.autostart_item.set_checked(is_on);
        if is_on == was_on {
            self.error = Some("Не удалось изменить запуск при входе".into());
            self.choosing.store(false, Ordering::Relaxed);
            self.paste.store(false, Ordering::Relaxed);
            show_in_center(ctx, PANEL_SIZE);
        }
    }

    /// What is in the clipboard, with the pixels if it is a picture.
    fn read_clipboard(&mut self) -> Option<(Entry, Option<ImageData<'static>>)> {
        // Copied files also come as text with their names.
        if let Ok(paths) = self.clipboard.get().file_list()
            && !paths.is_empty()
        {
            return Some((Entry::Files(paths), None));
        }
        if let Ok(text) = self.clipboard.get_text() {
            return Some((Entry::Text(text), None));
        }
        let count = change_count();
        if count == self.image_read {
            return None;
        }
        let image = self.clipboard.get_image().ok()?;
        self.image_read = count;
        Some((Entry::of_image(&image), Some(image)))
    }

    fn preview(&mut self, ctx: &egui::Context, id: u64) -> Option<egui::TextureHandle> {
        let load = || {
            let image = history::load_preview(&self.images, id)?;
            let size = [image.width() as usize, image.height() as usize];
            let pixels = egui::ColorImage::from_rgba_unmultiplied(size, &image);
            Some(ctx.load_texture(format!("{id:x}"), pixels, egui::TextureOptions::LINEAR))
        };
        self.previews.entry(id).or_insert_with(load).clone()
    }

    fn save_history(&self, frame: &mut eframe::Frame) {
        if let Some(storage) = frame.storage_mut() {
            history::save(storage, &self.history, &self.images);
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.tray.is_some() {
            let closing =
                ctx.input(|i| i.viewport().close_requested()) && !self.quit.load(Ordering::Relaxed);
            if closing {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            }
            // eframe always shows the window on the first frame.
            if closing || !self.started {
                BLANK.store(true, Ordering::Relaxed);
            }
        }
        self.started = true;
        if BLANK.load(Ordering::Relaxed) {
            self.focused = false;
        }
        if self.toggle_autostart.swap(false, Ordering::Relaxed) {
            self.switch_autostart(ctx);
        }

        // Finding nothing is normal: the clipboard may be locked by another app.
        if let Some((entry, image)) = self.read_clipboard()
            && self.last.as_ref() != Some(&entry)
            && !is_concealed()
        {
            self.last = Some(entry.clone());
            let saved = match (&entry, image) {
                (Entry::Image { id, .. }, Some(image)) => {
                    history::save_image(&self.images, *id, image).is_ok()
                }
                _ => true,
            };
            if saved {
                history::push(&mut self.history, entry);
                self.save_history(frame);
            }
        }
        ctx.request_repaint_after(POLL);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if BLANK.load(Ordering::Relaxed) {
            // The window is opaque there, and empty would mean black.
            if cfg!(windows) {
                let fill = ui.visuals().panel_fill;
                ui.painter().rect_filled(ui.max_rect(), 0, fill);
            }
            if !self.blank_drawn {
                self.blank_drawn = true;
                ui.ctx().request_repaint();
                return;
            }
            ui.ctx().send_viewport_cmd(ViewportCommand::Visible(false));
            if std::mem::take(&mut self.focus_back) {
                give_focus_back();
            }
            return;
        }
        self.blank_drawn = false;

        let events = ui.input(|i| i.raw.events.clone());
        // The last one counts: events that came while the window was hidden arrive together.
        let focus = events.iter().rev().find_map(|event| match event {
            egui::Event::WindowFocused(focused) => Some(*focused),
            _ => None,
        });
        let opened = focus == Some(true);
        // X11 reports every newly shown window as unfocused first, which is not a click elsewhere.
        let lost_focus = focus == Some(false) && self.focused;
        if focus == Some(false) && !self.focused {
            ui.ctx().send_viewport_cmd(ViewportCommand::Focus);
        }
        self.focused = focus.unwrap_or(self.focused);
        let mut done = ui.input(|i| i.key_pressed(egui::Key::Escape));

        let search_id = egui::Id::unique("search");
        // Taken before the search field sees them, but only from it: other widgets need Enter too.
        let (up, down, enter) = if ui.memory(|m| m.has_focus(search_id)) {
            ui.input_mut(|i| {
                let mut pressed = |key| i.consume_key(egui::Modifiers::NONE, key);
                (
                    pressed(egui::Key::ArrowUp),
                    pressed(egui::Key::ArrowDown),
                    pressed(egui::Key::Enter),
                )
            })
        } else {
            (false, false, false)
        };

        // Windows cannot blend the corners of a transparent window reliably.
        let rounded = self.tray.is_some() && !cfg!(windows);
        let panel = egui::Frame::new()
            .fill(ui.visuals().panel_fill)
            .corner_radius(if rounded { 14 } else { 0 })
            .inner_margin(12);
        let choosing = self.choosing.load(Ordering::Relaxed);
        egui::CentralPanel::default().frame(panel).show(ui, |ui| {
            if choosing {
                done |= self.hotkey_ui(ui, &events, frame);
                return;
            }
            let search_field = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .id(search_id)
                    .hint_text("Поиск")
                    .margin(egui::Margin::symmetric(12, 9))
                    .desired_width(f32::INFINITY),
            );
            if opened {
                search_field.request_focus();
            }
            if opened || search_field.changed() {
                self.selected = 0;
                self.scroll = 0.0;
            }
            if let Some(error) = &self.error {
                ui.add_space(6.0);
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.add_space(8.0);

            let found = history::search(&self.history, &self.query);
            let (mut copy, mut delete, mut clear) = (None, None, false);
            let list_height = ui.available_height() - FOOTER_HEIGHT;
            if up || down {
                self.selected = if up {
                    self.selected.saturating_sub(1)
                } else {
                    self.selected + 1
                };
            }
            // Deleting or searching may have shortened the list.
            self.selected = self.selected.min(found.len().saturating_sub(1));
            if up || down {
                self.scroll = scroll_to_row(self.selected, self.scroll, list_height);
            }
            if enter {
                copy = found.get(self.selected).copied();
            }
            if found.is_empty() {
                let message = if self.history.is_empty() {
                    "Скопируйте что-нибудь, и оно появится здесь"
                } else {
                    "Ничего не найдено"
                };
                ui.add_sized(
                    [ui.available_width(), list_height],
                    egui::Label::new(egui::RichText::new(message).weak()),
                );
            } else {
                let area = egui::ScrollArea::vertical()
                    .vertical_scroll_offset(self.scroll)
                    .auto_shrink(false)
                    .max_height(list_height)
                    .show_rows(ui, ROW_HEIGHT, found.len(), |ui, rows| {
                        for row in rows {
                            let i = found[row];
                            let item = self.history[i].clone();
                            let title = item.title();
                            let line = title.trim_start().lines().next().unwrap_or_default();
                            let mut line: String = line.chars().take(300).collect();
                            let mut preview = None;
                            match item {
                                Entry::Text(_) => {}
                                Entry::Files(_) => line.insert_str(0, "📄 "),
                                Entry::Image { id, .. } => preview = self.preview(ui.ctx(), id),
                            }
                            let small = preview.as_ref().map(|texture| {
                                egui::Image::new(texture).fit_to_exact_size(PREVIEW_IN_ROW)
                            });
                            ui.horizontal(|ui| {
                                let width = ui.available_width() - ROW_HEIGHT - 4.0;
                                let entry = ui.add_sized(
                                    [width, ROW_HEIGHT],
                                    egui::Button::opt_image_and_text(small, Some(line.into()))
                                        .right_text("") // aligns the text to the left
                                        .truncate()
                                        .selected(row == self.selected)
                                        .frame_when_inactive(row == self.selected),
                                );
                                if entry.clicked() {
                                    copy = Some(i);
                                }
                                entry.on_hover_ui(|ui| {
                                    if let Some(texture) = &preview {
                                        ui.add(
                                            egui::Image::new(texture).max_size(PREVIEW_ON_HOVER),
                                        );
                                    }
                                    ui.label(item.details().chars().take(1000).collect::<String>());
                                });
                                let remove = ui.add_sized(
                                    [ROW_HEIGHT, ROW_HEIGHT],
                                    egui::Button::new(egui::RichText::new("×").weak())
                                        .frame_when_inactive(false),
                                );
                                remove.widget_info(|| {
                                    let kind = egui::Role::Button;
                                    egui::WidgetInfo::labeled(kind, true, "Удалить")
                                });
                                if remove.on_hover_text("Удалить").clicked() {
                                    delete = Some(i);
                                }
                            });
                        }
                    });
                self.scroll = area.state.clamped_offset().y;
            }

            ui.add_space(8.0);
            egui::Sides::new().show(
                ui,
                |ui| {
                    ui.add_space(10.0);
                    let count = format!("Записей: {}", self.history.len());
                    ui.label(egui::RichText::new(count).small().weak());
                },
                |ui| {
                    ui.menu_button("Очистить", |ui| {
                        if ui.button("Удалить всю историю").clicked() {
                            clear = true;
                        }
                    });
                },
            );

            if clear {
                self.history.clear();
                self.save_history(frame);
            }
            if let Some(i) = copy {
                done |= self.pick(i);
                self.save_history(frame);
            }
            if let Some(i) = delete
                && i < self.history.len()
            {
                self.history.remove(i);
                self.save_history(frame);
            }
        });

        if self.tray.is_none() {
            if done && self.paste.swap(false, Ordering::Relaxed) {
                ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
            }
        } else if done || lost_focus {
            self.query.clear();
            self.previews.clear();
            self.choosing.store(false, Ordering::Relaxed);
            self.focus_back = done;
            BLANK.store(true, Ordering::Relaxed);
            ui.ctx().request_repaint();
        }
    }

    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0.0; 4] // the rounded corners show what is behind the window
    }
}

fn main() -> eframe::Result {
    // The history may hold private data: keep other local users out of its folder.
    #[cfg(unix)]
    if let Some(dir) = eframe::storage_dir(APP_ID) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o700)))
            .map_err(|e| eframe::Error::AppCreation(e.into()))?;
    }

    let mut has_tray = has_tray();
    // At login the desktop may show its tray later than it starts the app.
    if std::env::args().any(|arg| arg == AT_LOGIN) {
        for _ in 0..30 {
            if has_tray {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
            has_tray = self::has_tray();
        }
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Буфер обмена")
            .with_app_id(APP_ID)
            .with_taskbar(false)
            .with_window_type(egui::X11WindowType::Utility)
            .with_inner_size(PANEL_SIZE)
            .with_decorations(!has_tray)
            .with_transparent(has_tray && !cfg!(windows))
            .with_window_level(if has_tray {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }),
        persist_window: false,
        event_loop_builder: Some(Box::new(|_builder| {
            #[cfg(target_os = "macos")]
            {
                use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
                _builder
                    .with_activation_policy(ActivationPolicy::Accessory) // no Dock icon
                    .with_activate_ignoring_other_apps(false); // starts in the background
            }
            // Wayland cannot hide a window, so prefer XWayland.
            // shortcut: without XWayland closing leaves the window open, recreate it if that matters
            #[cfg(target_os = "linux")]
            if std::env::var_os("DISPLAY").is_some() {
                use winit::platform::x11::EventLoopBuilderExtX11;
                _builder.with_x11();
            }
        })),
        ..Default::default()
    };
    eframe::run_native(
        APP_ID,
        options,
        Box::new(|cc| {
            apply_style(&cc.egui_ctx);
            let quit = Arc::new(AtomicBool::new(false));
            let paste = Arc::new(AtomicBool::new(false));
            let choosing = Arc::new(AtomicBool::new(false));
            let hotkey = cc
                .storage
                .and_then(|s| s.get_string(HOTKEY_KEY)?.parse().ok())
                .unwrap_or_else(default_hotkey);
            let hotkey_item = MenuItem::new(hotkey_menu_text(hotkey), true, None);
            let autostart = autostart();
            let at_login = starts_at_login(autostart.as_ref());
            let autostart_item = CheckMenuItem::new("Запускать при входе", true, at_login, None);
            let toggle_autostart = Arc::new(AtomicBool::new(false));
            listen_to_hotkey(&cc.egui_ctx, paste.clone(), choosing.clone());
            let refused = |e| hotkey_refusal(hotkey, e);
            let (hotkeys, error) = match GlobalHotKeyManager::new() {
                Ok(manager) => {
                    let error = manager.register(hotkey).err();
                    (Some(manager), error.map(refused))
                }
                Err(e) => (None, Some(refused(e))),
            };
            Ok(Box::new(App {
                tray: has_tray
                    .then(|| {
                        create_tray(
                            &cc.egui_ctx,
                            quit.clone(),
                            paste.clone(),
                            choosing.clone(),
                            toggle_autostart.clone(),
                            &hotkey_item,
                            &autostart_item,
                        )
                    })
                    .transpose()?,
                quit,
                started: false,
                hotkeys,
                hotkey,
                hotkey_item,
                autostart,
                autostart_item,
                toggle_autostart,
                choosing,
                paste,
                selected: 0,
                scroll: 0.0,
                focused: false,
                blank_drawn: false,
                focus_back: false,
                clipboard: Clipboard::new()?,
                history: cc.storage.map(history::load).unwrap_or_default(),
                last: None,
                images: eframe::storage_dir(APP_ID)
                    .ok_or("no folder for the history")?
                    .join("images"),
                image_read: 0,
                previews: HashMap::new(),
                query: String::new(),
                error,
            }))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolling_moves_only_as_far_as_needed() {
        let step = ROW_HEIGHT + GAP;
        let height = 3.0 * step;
        assert_eq!(scroll_to_row(1, 0.0, height), 0.0); // already visible
        assert_eq!(scroll_to_row(3, 0.0, height), step - GAP); // down to the last row
        assert_eq!(scroll_to_row(2, 5.0 * step, height), 2.0 * step); // up to the first row
    }

    #[test]
    fn hotkeys_need_a_modifier_and_survive_saving() {
        use egui::{Key, Modifiers as Pressed};
        assert!(hotkey_from_press(Key::V, Pressed::NONE).is_none());
        assert!(hotkey_from_press(Key::V, Pressed::SHIFT).is_none());
        assert!(hotkey_from_press(Key::F, Pressed::NONE).is_none());
        assert!(hotkey_from_press(Key::F5, Pressed::NONE).is_some());
        assert!(hotkey_from_press(Key::ShiftLeft, Pressed::COMMAND).is_none());

        let keys = [Key::V, Key::Num1, Key::Space, Key::ArrowUp, Key::Backtick];
        for key in keys.into_iter().chain([Key::Equals, Key::OpenBracket]) {
            let hotkey = hotkey_from_press(key, Pressed::CTRL | Pressed::SHIFT).unwrap();
            assert_eq!(hotkey.to_string().parse().ok(), Some(hotkey));
        }

        let expected = if cfg!(target_os = "macos") {
            "⇧⌘V"
        } else {
            "Ctrl+Shift+V"
        };
        assert_eq!(hotkey_label(default_hotkey()), expected);
    }
}
