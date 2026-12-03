//! Small desktop overlay shown after consecutive off-task decisions, or when
//! the user leaves Amber during a pause.

use std::{
    io::BufRead,
    sync::Arc,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::Duration,
};

use amber::{Rgb, focus::OFF_TASK_BODY};
use eframe::egui::{self, Color32, ViewportBuilder};
use tracing::{debug, info, warn};

const DIM_ALPHA: u8 = 200;
const SCRIM_ALPHA: u8 = 220;
const BORDER_WIDTH: f32 = 6.0;
const MAX_FIT_ATTEMPTS: u8 = 5;
const BODY_PREFIX: &str = "Please navigate away from the distraction.\nStay focused on ";
const BODY_COLOR: Color32 = Color32::from_gray(220);
const TITLE: &str = "Amber focus reminder";

/// Each screen's window needs its own title: the window is found by title, and
/// a shared title lets one overlay process find another process's window.
fn window_title(screen_index: usize) -> String {
    format!("{TITLE} (screen {screen_index})")
}

/// winit makes a click-through window layered, and Windows draws a layered
/// window only after its opacity is set. Without this the overlay is
/// present but invisible.
#[cfg(target_os = "windows")]
fn show_layered_window(title: &str) {
    type Hwnd = *mut std::ffi::c_void;
    const LWA_ALPHA: u32 = 2;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn FindWindowW(class: *const u16, title: *const u16) -> Hwnd;
        fn SetLayeredWindowAttributes(window: Hwnd, key: u32, alpha: u8, flags: u32) -> i32;
    }
    let wide_title: Vec<u16> = title.encode_utf16().chain([0]).collect();
    let window = unsafe { FindWindowW(std::ptr::null(), wide_title.as_ptr()) };
    if window.is_null() {
        warn!(title, "overlay window not found, so it stays invisible");
    } else if unsafe { SetLayeredWindowAttributes(window, 0, 255, LWA_ALPHA) } == 0 {
        warn!(error = %std::io::Error::last_os_error(), "overlay window could not be made visible");
    } else {
        info!(title, "overlay window made visible");
    }
}

#[cfg(not(target_os = "windows"))]
fn show_layered_window(_title: &str) {}

/// winit activates a macOS app when it launches, so the overlay would become
/// the frontmost app. Quitting it then hands focus back to whichever app was
/// in front before it opened, taking it from the terminal the user just chose.
#[cfg(target_os = "macos")]
fn keep_other_app_in_front(builder: &mut eframe::EventLoopBuilder<eframe::UserEvent>) {
    use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
    builder
        .with_activation_policy(ActivationPolicy::Accessory)
        .with_activate_ignoring_other_apps(false);
}

#[cfg(not(target_os = "macos"))]
fn keep_other_app_in_front(_builder: &mut eframe::EventLoopBuilder<eframe::UserEvent>) {}

pub fn run(
    message: String,
    accent: Option<Rgb>,
    task: Option<String>,
    body: Option<String>,
    screen_index: usize,
) -> eframe::Result {
    // The parent can close stdin when it decides the screen is back on task.
    // Keeping this read off the UI thread leaves the window responsive.
    let (close_sender, close_receiver) = mpsc::channel();
    thread::spawn(move || {
        let stdin = std::io::stdin();
        let _ = stdin.lock().read_line(&mut String::new());
        let _ = close_sender.send(());
    });
    info!(message, task = ?task, body = ?body, has_accent = accent.is_some(), screen_index, "overlay starting");
    let options = eframe::NativeOptions {
        event_loop_builder: Some(Box::new(|builder| keep_other_app_in_front(builder))),
        viewport: ViewportBuilder::default()
            .with_title(window_title(screen_index))
            .with_decorations(false)
            .with_has_shadow(false)
            .with_always_on_top()
            .with_transparent(true)
            .with_active(false)
            .with_mouse_passthrough(true)
            .with_taskbar(false),
        ..Default::default()
    };
    eframe::run_native(
        TITLE,
        options,
        Box::new(move |creation_context| {
            install_font(&creation_context.egui_ctx);
            let screen = amber::focus::screen(screen_index)
                .inspect_err(|error| {
                    warn!(screen_index, %error, "screen not found; overlay covers the window's own monitor")
                })
                .ok();
            Ok(Box::new(Overlay {
                screen,
                screen_index,
                fit_attempts: 0,
                fitted: false,
                message,
                task,
                body,
                accent: accent.map_or(Color32::WHITE, |[red, green, blue]| {
                    Color32::from_rgb(red, green, blue)
                }),
                close_receiver,
                layered_window_shown: false,
            }))
        }),
    )
}

fn install_font(context: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "Inter".into(),
        Arc::new(egui::FontData::from_static(include_bytes!(
            "../assets/fonts/Inter.ttf"
        ))),
    );
    fonts.font_data.insert(
        "Inter Bold".into(),
        Arc::new(
            egui::FontData::from_static(include_bytes!("../assets/fonts/Inter.ttf")).tweak(
                egui::FontTweak {
                    coords: egui::epaint::text::VariationCoords::new([
                        (b"wght", 700.0),
                        (b"opsz", 32.0),
                    ]),
                    ..Default::default()
                },
            ),
        ),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "Inter".into());
    fonts.families.insert(
        egui::FontFamily::Name("Amber Inter Bold".into()),
        vec!["Inter Bold".into(), "Inter".into()],
    );
    context.set_fonts(fonts);
}

struct Overlay {
    message: String,
    task: Option<String>,
    body: Option<String>,
    accent: Color32,
    close_receiver: Receiver<()>,
    screen: Option<amber::focus::Screen>,
    screen_index: usize,
    fit_attempts: u8,
    fitted: bool,
    layered_window_shown: bool,
}

impl Overlay {
    /// The window must land on its screen, then be sized to it. A move to a
    /// screen with another scale changes points per pixel, so the fit repeats
    /// until the window matches.
    fn fit_to_screen(&mut self, context: &egui::Context) {
        let points_per_screen_unit = if cfg!(target_os = "macos") {
            1.0
        } else {
            1.0 / context.pixels_per_point()
        };
        let wanted = match self.screen {
            Some(screen) => egui::Rect::from_min_size(
                egui::pos2(screen.x as f32, screen.y as f32) * points_per_screen_unit,
                egui::vec2(screen.width as f32, screen.height as f32) * points_per_screen_unit,
            ),
            None => match context.input(|input| input.viewport().monitor_size) {
                Some(size) => egui::Rect::from_min_size(egui::Pos2::ZERO, size),
                None => {
                    debug!("overlay waiting for the monitor size");
                    return;
                }
            },
        };
        let current = context.input(|input| input.viewport().outer_rect);
        let matches = current.is_some_and(|rect| {
            (rect.min - wanted.min).abs().max_elem() < 1.0
                && (rect.size() - wanted.size()).abs().max_elem() < 1.0
        });
        if matches {
            self.fitted = true;
            info!(screen_index = self.screen_index, attempts = self.fit_attempts, ?wanted, "overlay fits its screen");
        } else if self.fit_attempts >= MAX_FIT_ATTEMPTS {
            self.fitted = true;
            warn!(screen_index = self.screen_index, ?wanted, ?current, "overlay could not fit its screen");
        } else {
            self.fit_attempts += 1;
            context.send_viewport_cmd(egui::ViewportCommand::OuterPosition(wanted.min));
            context.send_viewport_cmd(egui::ViewportCommand::InnerSize(wanted.size()));
            debug!(screen_index = self.screen_index, attempt = self.fit_attempts, ?wanted, ?current, "overlay fit requested");
        }
    }

    fn subtitle(&self, max_width: f32) -> egui::text::LayoutJob {
        let font = egui::FontId::new(30.0, egui::FontFamily::Proportional);
        let format = |color| egui::TextFormat::simple(font.clone(), color);
        let mut job = egui::text::LayoutJob::default();
        match (&self.body, &self.task) {
            (Some(body), _) => job.append(body, 0.0, format(BODY_COLOR)),
            (None, Some(task)) => {
                job.append(BODY_PREFIX, 0.0, format(BODY_COLOR));
                job.append(task, 0.0, format(self.accent));
            }
            (None, None) => job.append(OFF_TASK_BODY, 0.0, format(BODY_COLOR)),
        }
        job.wrap = egui::text::TextWrapping {
            max_rows: 2,
            ..egui::text::TextWrapping::truncate_at_width(max_width)
        };
        job
    }
}

impl eframe::App for Overlay {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        egui::Rgba::TRANSPARENT.to_array()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !matches!(self.close_receiver.try_recv(), Err(TryRecvError::Empty)) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if !self.layered_window_shown {
            show_layered_window(&window_title(self.screen_index));
            self.layered_window_shown = true;
        }
        if !self.fitted {
            self.fit_to_screen(ui.ctx());
        }
        let painter = ui.painter();
        let title = painter.layout_no_wrap(
            self.message.clone(),
            egui::FontId::new(68.0, egui::FontFamily::Name("Amber Inter Bold".into())),
            Color32::WHITE,
        );
        let subtitle = painter.layout_job(self.subtitle(ui.max_rect().width() * 0.8));
        let padding = egui::vec2(36.0, 28.0);
        let gap = 20.0;
        let content_width = title.size().x.max(subtitle.size().x);
        let content_height = title.size().y + gap + subtitle.size().y;
        let panel_size = content_width + padding.x * 2.0;
        let panel_height = content_height + padding.y * 2.0;
        let panel = egui::Rect::from_center_size(
            ui.max_rect().center(),
            egui::vec2(panel_size, panel_height),
        );
        painter.rect_filled(ui.max_rect(), 0.0, Color32::from_black_alpha(SCRIM_ALPHA));
        painter.rect_filled(panel, 16.0, Color32::from_black_alpha(DIM_ALPHA));
        painter.rect_stroke(
            panel,
            16.0,
            egui::Stroke::new(BORDER_WIDTH, self.accent),
            egui::StrokeKind::Inside,
        );
        let content_top = panel.center().y - content_height * 0.5;
        painter.galley(
            egui::pos2(panel.center().x - title.size().x * 0.5, content_top),
            title.clone(),
            Color32::WHITE,
        );
        painter.galley(
            egui::pos2(
                panel.center().x - subtitle.size().x * 0.5,
                content_top + title.size().y + gap,
            ),
            subtitle,
            BODY_COLOR,
        );
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
}
