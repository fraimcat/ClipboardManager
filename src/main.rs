#![windows_subsystem = "windows"]

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arboard::Clipboard;
use eframe::egui::{self, ViewportCommand};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const APP_ID: &str = "clipboard-manager";
const HISTORY_KEY: &str = "history";
const MAX_ENTRIES: usize = 500;
// shortcut: larger texts are not recorded because all history is one file, move to SQLite if they matter
const MAX_ENTRY_BYTES: usize = 1024 * 1024;
const PANEL_SIZE: [f32; 2] = [380.0, 480.0];
const ROW_HEIGHT: f32 = 36.0;
const FOOTER_HEIGHT: f32 = 40.0;
const POLL: Duration = Duration::from_millis(500);

/// Puts `text` on top of the history, moving it there if it is already known.
fn push(history: &mut Vec<String>, text: String) {
    if text.trim().is_empty() || text.len() > MAX_ENTRY_BYTES {
        return;
    }
    history.retain(|entry| *entry != text);
    history.insert(0, text);
    history.truncate(MAX_ENTRIES);
}

/// Indices of the entries containing `query`, ignoring case.
fn search(history: &[String], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    (0..history.len())
        .filter(|&i| history[i].to_lowercase().contains(&query))
        .collect()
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

fn show_window(ctx: &egui::Context) {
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

fn create_tray(
    ctx: &egui::Context,
    quit: Arc<AtomicBool>,
) -> Result<TrayIcon, Box<dyn Error + Send + Sync>> {
    let open = MenuItem::new("Открыть", true, None);
    let exit = MenuItem::new("Выход", true, None);
    let menu = Menu::with_items(&[&open, &exit])?;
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

    let click_ctx = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            rect,
            ..
        } = event
        {
            move_to_icon(&click_ctx, rect);
            show_window(&click_ctx);
        }
    }));
    let menu_ctx = ctx.clone();
    let (open, exit) = (open.id().clone(), exit.id().clone());
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if event.id == open {
            show_window(&menu_ctx);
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
        style.spacing.item_spacing = egui::vec2(4.0, 2.0);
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
    clipboard: Clipboard,
    history: Vec<String>,
    /// Last text seen in the clipboard, so that a deleted entry is not recorded again.
    last: String,
    query: String,
    error: Option<String>,
}

impl App {
    /// Saves right away, because eframe does not autosave while the window is hidden.
    fn save_history(&self, frame: &mut eframe::Frame) {
        if let Some(storage) = frame.storage_mut() {
            eframe::set_value(storage, HISTORY_KEY, &self.history);
            storage.flush();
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
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            }
        }
        self.started = true;

        // A read error is normal here: the clipboard may hold an image or be locked by another app.
        if let Ok(text) = self.clipboard.get_text()
            && text != self.last
            && !is_concealed()
        {
            self.last.clone_from(&text);
            push(&mut self.history, text);
            self.save_history(frame);
        }
        ctx.request_repaint_after(POLL);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let events = ui.input(|i| i.raw.events.clone());
        let opened = events.contains(&egui::Event::WindowFocused(true));
        let mut hide = events.contains(&egui::Event::WindowFocused(false))
            || ui.input(|i| i.key_pressed(egui::Key::Escape));

        // Windows cannot blend the corners of a transparent window reliably.
        let rounded = self.tray.is_some() && !cfg!(windows);
        let panel = egui::Frame::new()
            .fill(ui.visuals().panel_fill)
            .corner_radius(if rounded { 14 } else { 0 })
            .inner_margin(12);
        egui::CentralPanel::default().frame(panel).show(ui, |ui| {
            let search_field = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Поиск")
                    .margin(egui::Margin::symmetric(12, 9))
                    .desired_width(f32::INFINITY),
            );
            if opened {
                search_field.request_focus();
            }
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.add_space(8.0);

            let found = search(&self.history, &self.query);
            let (mut copy, mut delete, mut clear) = (None, None, false);
            let list_height = ui.available_height() - FOOTER_HEIGHT;
            if found.is_empty() {
                let message = if self.history.is_empty() {
                    "Скопируйте текст, и он появится здесь"
                } else {
                    "Ничего не найдено"
                };
                ui.add_sized(
                    [ui.available_width(), list_height],
                    egui::Label::new(egui::RichText::new(message).weak()),
                );
            } else {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .max_height(list_height)
                    .show_rows(ui, ROW_HEIGHT, found.len(), |ui, rows| {
                        for &i in &found[rows] {
                            let text = &self.history[i];
                            let line = text.trim_start().lines().next().unwrap_or_default();
                            let line: String = line.chars().take(300).collect();
                            ui.horizontal(|ui| {
                                let width = ui.available_width() - ROW_HEIGHT - 4.0;
                                let entry = ui.add_sized(
                                    [width, ROW_HEIGHT],
                                    egui::Button::new(line)
                                        .right_text("") // aligns the text to the left
                                        .truncate()
                                        .frame_when_inactive(false),
                                );
                                if entry.clicked() {
                                    copy = Some(i);
                                }
                                entry.on_hover_ui(|ui| {
                                    ui.label(text.chars().take(1000).collect::<String>());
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
                // `logic` then sees the new clipboard text and moves the entry to the top.
                let result = self.clipboard.set_text(&self.history[i]);
                hide |= result.is_ok();
                self.error = result.err().map(|e| format!("Не удалось скопировать: {e}"));
            }
            if let Some(i) = delete
                && i < self.history.len()
            {
                self.history.remove(i);
                self.save_history(frame);
            }
        });

        if hide && self.tray.is_some() {
            self.query.clear();
            ui.ctx().send_viewport_cmd(ViewportCommand::Visible(false));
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

    let has_tray = has_tray();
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
            Ok(Box::new(App {
                tray: has_tray
                    .then(|| create_tray(&cc.egui_ctx, quit.clone()))
                    .transpose()?,
                quit,
                started: false,
                clipboard: Clipboard::new()?,
                history: cc
                    .storage
                    .and_then(|s| eframe::get_value(s, HISTORY_KEY))
                    .unwrap_or_default(),
                last: String::new(),
                query: String::new(),
                error: None,
            }))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_moves_duplicates_up_and_enforces_limits() {
        let mut history = Vec::new();
        for text in ["a", "b", "a", " \n"] {
            push(&mut history, text.into());
        }
        push(&mut history, "x".repeat(MAX_ENTRY_BYTES + 1));
        assert_eq!(history, ["a", "b"]);

        for i in 0..=MAX_ENTRIES {
            push(&mut history, i.to_string());
        }
        assert_eq!(history.len(), MAX_ENTRIES);
        assert_eq!(history[0], MAX_ENTRIES.to_string());
    }

    #[test]
    fn search_ignores_case_and_keeps_order() {
        let history = ["Привет, мир", "hello", "ПРИВЕТ"].map(String::from);
        assert_eq!(search(&history, " привет "), [0, 2]);
        assert_eq!(search(&history, ""), [0, 1, 2]);
        assert!(search(&history, "нет").is_empty());
    }
}
