// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The mixer window. Strings come from [`crate::i18n`], colors from [`crate::theme`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

static TRAY_QUIT: AtomicBool = AtomicBool::new(false);
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Layout, Pos2, Rect, RichText, Sense, Slider, Stroke,
    Ui, Vec2,
};
use boombox_backend::{Session, Snapshot};
use boombox_config::{Config, RouteTarget, SidetoneSource};
use boombox_dsp::{response_db, FilterKind, MicType, VoiceMode, SAMPLE_RATE, SPECTRUM_BANDS, SPECTRUM_LABELS};
use boombox_engine::DspParams;

use crate::i18n::I18n;
use crate::theme::{self, Colors, Form, Motion, Theme};
use crate::update::{self, Release};

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavPage { Mixer, Eq, Routing, Settings, Diagnostics }

#[derive(Clone, Copy, PartialEq, Eq)]
enum EnrollStage { Intro, Check, Countdown, Recording, Result }

pub struct BoomBoxApp {
    config: Config,
    path: std::path::PathBuf,
    session: Option<Session>,
    boot_rx: Option<Receiver<Result<Session, String>>>,
    games_rx: Option<Receiver<Vec<String>>>,
    update_rx: Option<Receiver<Result<Release, String>>>,
    update_status: String,
    update_release: Option<Release>,
    meter_floor_db: f32,
    enroll_open: bool,
    enroll_stage: EnrollStage,
    enroll_countdown: Option<Instant>,
    enroll_error: Option<String>,
    error: Option<String>,
    snap: Snapshot,
    preview: [bool; 4],
    themes: Vec<Theme>,
    i18n: I18n,
    eq: Option<EqEdit>,
    band: usize,
    dirty: Option<Instant>,
    egg_clicks: u8,
    egg_until: Option<Instant>,
    levels: [f32; 6],
    wizard_step: u8,
    defaults_applied: bool,
    tray: Option<TrayState>,
    allow_close: bool,
    nav: NavPage,
    tab: usize,
    /// Channel index whose "Add app" dialog is open.
    add_app: Option<usize>,
    add_app_text: String,
}

#[cfg(windows)]
struct TrayState { _tray: tray_icon::TrayIcon }
#[cfg(not(windows))]
struct TrayState;

#[derive(Clone, Copy)]
struct EqEdit { channel: Option<usize> }

impl BoomBoxApp {
    pub fn new(ctx: &eframe::CreationContext<'_>, _background: bool) -> Self {
        let path = boombox_config::config_path();
        let config = match Config::load_or_default(&path) {
            Ok(config) => config,
            Err(err) => {
                log::error!("settings file: {err}");
                // Keep the person's file: the next save would replace it with defaults.
                match Config::keep_unreadable(&path) {
                    Some(copy) => log::error!("kept the unreadable settings as {}", copy.display()),
                    None => log::error!("could not keep a copy of the unreadable settings"),
                }
                Config::default()
            }
        };
        // Keep the login entry current: an older one opened the window at
        // every sign-in, and a moved install would leave it pointing nowhere.
        if config.start_on_login {
            if let Err(err) = boombox_backend::set_start_on_login(true) {
                log::warn!("could not refresh the start-with-Windows entry: {err}");
            }
        }
        let themes = theme::load_themes();
        let mut i18n = I18n::load();
        if config.locale.is_empty() { i18n.set_locale(""); } else { i18n.set_locale(&config.locale); }
        let config_for_boot = config.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || { let _ = tx.send(Session::start(&config_for_boot)); });
        // Finding installed games touches the registry and a few folders. Do
        // it off the UI thread so the window opens at once.
        let (games_tx, games_rx) = mpsc::channel();
        thread::spawn(move || { let _ = games_tx.send(boombox_config::detect_installed_games()); });
        let tray = init_tray(ctx.egui_ctx.clone());
        let app = Self {
            config, path, session: None, boot_rx: Some(rx), games_rx: Some(games_rx), error: None,
            update_rx: None, update_status: String::new(), update_release: None,
            meter_floor_db: -60.0,
            enroll_open: false, enroll_stage: EnrollStage::Intro, enroll_countdown: None, enroll_error: None,
            snap: Snapshot::default(), preview: [false; 4], themes, i18n,
            eq: None, band: 0, dirty: None, egg_clicks: 0, egg_until: None,
            levels: [0.0; 6], wizard_step: 0, defaults_applied: false, tray,
            allow_close: false, nav: NavPage::Mixer, tab: 0, add_app: None, add_app_text: String::new(),
        };
        theme::apply(&ctx.egui_ctx, &app.colors());
        let _ = _background;
        app
    }

    pub fn colors(&self) -> Colors { theme::by_id(&self.themes, &self.config.theme_id).colors.clone() }
    fn t(&self, key: &str) -> String { self.i18n.t(key) }
    fn theme(&self) -> &Theme { theme::by_id(&self.themes, &self.config.theme_id) }

    fn push(&mut self) {
        if let Some(session) = &self.session {
            session.set_dsp(DspParams::from_config_with_preview(&self.config, self.preview));
            session.set_target_profile(&self.config.mic.voice_profile);
            session.set_routing(&self.config.pins, self.config.route_unassigned_to_game);
            session.set_devices(&self.config.output_device, &self.config.input_device);
            session.set_host_options(&boombox_backend::HostOptions {
                silence_apps: self.config.silence_apps,
                park_device: self.config.windows_park_device.clone(),
                mic_cable: self.config.windows_mic_cable.clone(),
                make_default: self.config.windows_make_default,
                monitor_mic: self.config.monitor_mic,
                sidetone_volume: self.config.sidetone_volume,
                sidetone_source: self.config.sidetone_source,
                ambient_threshold_db: self.config.ambient_threshold_db,
                ambient_range_db: self.config.ambient_range_db,
                force_ignore_echo: self.config.force_ignore_echo,
                playback_id: self.config.output_device.clone(),
                comms_playback_id: voice_output_id(&self.snap.outputs, &self.config.output_device),
                // Mix sidetone into the headphone bus. Opening A50 Voice separately
                // failed and could steal the device Discord needs for PTT sounds.
                sidetone_output: String::new(),
                stream_device: if self.config.stream_mix { self.config.stream.windows_device.clone() } else { String::new() },
                comms_capture_id: self.config.input_device.clone(),
                saved_console: self.config.saved_console.clone(),
                saved_multimedia: self.config.saved_multimedia.clone(),
                saved_comms_playback: self.config.saved_comms_playback.clone(),
                saved_comms_capture: self.config.saved_comms_capture.clone(),
                saved_capture: self.config.saved_capture.clone(),
                channel_outputs: std::array::from_fn(|index| self.config.channels[index].output_device.clone()),
                virtual_devices: self.config.windows_virtual_devices,
                game_surround: self.config.windows_game_surround,
            });
        }
        self.dirty = Some(Instant::now());
    }

    fn save_now(&mut self) {
        self.config.sanitize();
        if let Err(err) = self.config.save(&self.path) {
            log::error!("could not save settings: {err}");
            self.error = Some(err.to_string());
        }
        self.dirty = None;
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        let _ = &self.tray;
        if TRAY_QUIT.swap(false, Ordering::Relaxed) {
            self.allow_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn poll_target_enrollment(&mut self) {
        let Some(session) = &self.session else { return; };
        let Some(result) = session.take_target_enrollment() else { return; };
        match result {
            Ok(profile) => {
                self.config.mic.voice_profile = profile;
                self.config.mic.voice_profile_invalid = false;
                self.config.mic.voice.mode = VoiceMode::MyVoice;
                self.enroll_error = None;
                self.enroll_stage = EnrollStage::Result;
                self.push();
            }
            Err(err) => {
                self.enroll_error = Some(err);
                self.enroll_stage = EnrollStage::Result;
            }
        }
    }

    fn poll_boot(&mut self) {
        let Some(rx) = self.boot_rx.take() else { return; };
        match rx.try_recv() {
            Ok(Ok(session)) => { self.session = Some(session); self.push(); }
            Ok(Err(err)) => self.error = Some(err),
            Err(TryRecvError::Empty) => self.boot_rx = Some(rx),
            Err(TryRecvError::Disconnected) => self.error = Some(self.t("status.connecting")),
        }
    }

    fn poll_update(&mut self) {
        let Some(rx) = &self.update_rx else { return; };
        match rx.try_recv() {
            Ok(Ok(release)) => {
                let current = env!("CARGO_PKG_VERSION");
                self.update_status = if update::is_newer(&release.version, current) {
                    format!("Update available: {} (installed {})", release.version, current)
                } else {
                    format!("Up to date ({})", current)
                };
                self.update_release = Some(release);
                self.update_rx = None;
            }
            Ok(Err(err)) => {
                self.update_status = format!("Update check failed: {err}");
                self.update_rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.update_status = "Update check stopped".into();
                self.update_rx = None;
            }
        }
    }

    /// The game scan runs on a worker thread. When it answers, remember the
    /// keys so a game can be pinned by name and so routing can recognise one
    /// that is also on a background list.
    fn poll_games(&mut self) {
        let Some(rx) = self.games_rx.take() else { return; };
        match rx.try_recv() {
            Ok(games) => {
                if self.config.remember_games(games) { self.push(); }
            }
            Err(TryRecvError::Empty) => self.games_rx = Some(rx),
            Err(TryRecvError::Disconnected) => {}
        }
    }

    fn retry(&mut self) {
        self.error = None;
        let config = self.config.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || { let _ = tx.send(Session::start(&config)); });
        self.boot_rx = Some(rx);
    }
}

impl Drop for BoomBoxApp {
    fn drop(&mut self) { let _ = self.config.save(&self.path); }
}

impl eframe::App for BoomBoxApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_boot();
        self.poll_update();
        self.poll_tray(ctx);
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.config.minimize_on_close && !self.allow_close {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }
        self.poll_target_enrollment();
        self.poll_games();
        if let Some(session) = &self.session { self.snap = session.snapshot(); }
        self.follow_windows_defaults();
        self.apply_device_defaults();
        for (index, peak) in self.snap.channel_peaks.iter().enumerate() {
            self.levels[index] = self.levels[index].max(*peak) * 0.82 + peak * 0.18;
        }
        self.levels[4] = self.levels[4].max(self.snap.mic_peak) * 0.82 + self.snap.mic_peak * 0.18;
        self.levels[5] = self.levels[5].max(self.snap.headphone_peak) * 0.82 + self.snap.headphone_peak * 0.18;
        if let Some(dirty) = self.dirty { if dirty.elapsed() > Duration::from_millis(400) { self.save_now(); } }
        let colors = self.colors();
        theme::apply(ctx, &colors);
        ctx.request_repaint_after(Duration::from_millis(33));

        egui::SidePanel::left("nav")
            .exact_width(RAIL_WIDTH)
            .resizable(false)
            .frame(Frame::new().fill(colors.bg).inner_margin(egui::Margin::symmetric(0, 12)))
            .show(ctx, |ui| { self.left_rail(ui, &colors); });
        egui::TopBottomPanel::top("topbar")
            .frame(Frame::new().fill(colors.bg_elevated).inner_margin(egui::Margin::symmetric(20, 10)).stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(40,44,55,120))))
            .show(ctx, |ui| { self.top_header(ui, &colors); });
        egui::TopBottomPanel::bottom("chatmix")
            .frame(Frame::new().fill(colors.bg_elevated).inner_margin(egui::Margin::symmetric(20, 10)).stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(40,44,55,120))))
            .show(ctx, |ui| { self.chatmix_bar(ui, &colors); });
        egui::CentralPanel::default()
            .frame(Frame::new().fill(colors.bg_elevated).inner_margin(egui::Margin::symmetric(16, 14)))
            .show(ctx, |ui| { self.main_page(ui, &colors); });

        self.wizard(ctx, &colors);
        self.eq_window(ctx, &colors);
        self.add_app_window(ctx, &colors);
        self.enrollment_window(ctx, &colors);
        self.egg_layer(ctx, &colors);
    }
}

impl BoomBoxApp {
    fn left_rail(&mut self, ui: &mut Ui, colors: &Colors) {
        ui.vertical_centered(|ui| {
            ui.add_space(8.0);
            let (logo_rect, logo_resp) = ui.allocate_exact_size(Vec2::new(RAIL_WIDTH, 30.0), Sense::click());
            draw_boombox_mark(ui.painter(), logo_rect.center(), colors.text, colors.accent);
            let logo_resp = logo_resp.on_hover_text("Boom-Box");
            if logo_resp.clicked() {
                self.go_to(NavPage::Mixer);
                self.tab = 0;
                // A few quick clicks on the logo show the theme's easter egg.
                self.egg_clicks = self.egg_clicks.saturating_add(1);
                let needed = self.theme().egg.clicks.max(1);
                if self.egg_clicks >= needed {
                    self.egg_clicks = 0;
                    self.egg_until = Some(Instant::now() + Duration::from_secs(10));
                }
            }
            ui.add_space(18.0);
            // Icon with its name underneath, and a longer description on hover.
            let navs = [
                (NavPage::Mixer, 0usize, "nav.mixer"),
                (NavPage::Eq, 1, "nav.eq"),
                (NavPage::Routing, 2, "nav.routing"),
                (NavPage::Settings, 3, "nav.settings"),
                (NavPage::Diagnostics, 4, "nav.diagnostics"),
            ];
            for (page, kind, key) in navs {
                let selected = self.nav == page;
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(RAIL_WIDTH, 52.0), Sense::click());
                if resp.hovered() && !selected {
                    ui.painter().rect_filled(rect.shrink2(Vec2::new(6.0, 2.0)), CornerRadius::same(6), Color32::from_rgba_unmultiplied(255,255,255,8));
                }
                if selected {
                    ui.painter().rect_filled(rect.shrink2(Vec2::new(6.0, 2.0)), CornerRadius::same(6), colors.accent.gamma_multiply(0.14));
                    ui.painter().rect_filled(Rect::from_min_max(rect.left_top(), Pos2::new(rect.left() + 3.0, rect.bottom())), CornerRadius::ZERO, colors.accent);
                }
                let c = if selected { colors.text } else { colors.text_muted };
                draw_nav_icon(ui.painter(), Pos2::new(rect.center().x, rect.top() + 18.0), kind, c);
                // Shrink a long translated name (Einstellungen, Diagnostiikka)
                // to fit the rail rather than spill past it.
                let name = self.t(key);
                let room = RAIL_WIDTH - 8.0;
                let mut galley = ui.painter().layout_no_wrap(name.clone(), egui::FontId::proportional(11.0), c);
                if galley.size().x > room {
                    let size = (11.0 * room / galley.size().x).max(8.0);
                    galley = ui.painter().layout_no_wrap(name, egui::FontId::proportional(size), c);
                }
                let at = Pos2::new(rect.center().x - galley.size().x / 2.0, rect.bottom() - 12.0 - galley.size().y / 2.0);
                ui.painter().galley(at, galley, c);
                let resp = resp.on_hover_text(self.t(&format!("{key}.hint")));
                if resp.clicked() { self.go_to(page); }
                ui.add_space(4.0);
            }
        });
    }

    fn top_header(&mut self, ui: &mut Ui, colors: &Colors) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 20.0;
            let tabs = ["Mixer", "Mic", "Game", "Chat", "Media", "Aux"];
            for (i, name) in tabs.iter().enumerate() {
                let selected = self.tab == i && self.nav == NavPage::Mixer;
                let color = if selected { colors.text } else { colors.text_muted };
                let font = egui::FontId::proportional(13.0);
                let galley = ui.painter().layout_no_wrap((*name).to_string(), font.clone(), color);
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(galley.size().x + 4.0, 28.0), Sense::click());
                ui.painter().galley(Pos2::new(rect.center().x - galley.size().x/2.0, rect.center().y - galley.size().y/2.0), galley, color);
                if selected {
                    ui.painter().rect_filled(Rect::from_min_max(Pos2::new(rect.left(), rect.bottom()-2.0), Pos2::new(rect.right(), rect.bottom())), CornerRadius::ZERO, colors.accent);
                } else if resp.hovered() {
                    ui.painter().rect_filled(Rect::from_min_max(Pos2::new(rect.left(), rect.bottom()-2.0), Pos2::new(rect.right(), rect.bottom())), CornerRadius::ZERO, colors.hairline);
                }
                if resp.clicked() { self.tab = i; self.go_to(NavPage::Mixer); }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let mut streamer = self.config.stream_mix;
                if self.streamer_toggle(ui, colors, &mut streamer) {
                    self.config.stream_mix = streamer;
                    self.push();
                }
                ui.label(RichText::new(self.t("stream.mode")).size(12.0).color(colors.text_muted)).on_hover_text(self.t("stream.mode.hint"));
                ui.add_space(8.0);
                let status = if self.boot_rx.is_some() { self.t("status.connecting") } else if self.session.is_some() { self.t("status.running") } else { self.t("status.offline") };
                let dot_color = if self.session.is_some() { colors.ok } else { colors.warning };
                let (d,_) = ui.allocate_exact_size(Vec2::splat(6.0), Sense::hover());
                ui.painter().circle_filled(d.center(), 3.0, dot_color);
                ui.label(RichText::new(status).size(11.5).color(colors.text_muted));
            });
        });
        if let Some(warning) = &self.snap.warning.clone() { banner(ui, colors.warning, warning); }
        if let Some(error) = self.error.clone() {
            ui.horizontal(|ui| { banner(ui, colors.danger, &error); if ui.button(self.t("retry")).clicked() { self.retry(); } });
        }
    }

    fn streamer_toggle(&self, ui: &mut Ui, colors: &Colors, on: &mut bool) -> bool {
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(36.0, 20.0), Sense::click());
        if resp.clicked() { *on = !*on; }
        let bg = if *on { colors.accent.gamma_multiply(0.35) } else { Color32::from_rgb(40,44,55) };
        let border = if *on { colors.accent.gamma_multiply(0.7) } else { colors.hairline };
        ui.painter().rect_filled(rect, CornerRadius::same(10), bg);
        ui.painter().rect_stroke(rect, CornerRadius::same(10), Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);
        let cx = if *on { rect.right() - 10.0 } else { rect.left() + 10.0 };
        ui.painter().circle_filled(Pos2::new(cx, rect.center().y), 6.0, if *on { colors.accent } else { Color32::from_rgb(140,148,165) });
        resp.clicked()
    }

    fn main_page(&mut self, ui: &mut Ui, colors: &Colors) {
        match self.nav {
            NavPage::Mixer => {
                if self.tab == 0 {
                    self.mixer_grid(ui, colors);
                } else {
                    self.channel_detail(ui, colors, self.tab);
                }
            }
            NavPage::Eq => self.eq_page(ui, colors),
            NavPage::Routing => self.routing_page(ui, colors),
            NavPage::Settings => self.settings_page(ui, colors),
            NavPage::Diagnostics => self.diagnostics_page(ui, colors),
        }
    }

    fn mixer_grid(&mut self, ui: &mut Ui, colors: &Colors) {
        let spacing = 12.0_f32;
        let col_w = 185.0_f32;
        let group_w = col_w * 6.0 + spacing * 5.0;
        let avail = ui.available_width();
        let left_pad = if avail > group_w { ((avail - group_w) / 2.0).max(0.0) } else { 0.0 };
        let render = |ui: &mut Ui, app: &mut BoomBoxApp| {
            if left_pad > 0.0 { ui.add_space(left_pad); }
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = spacing;
                app.master_strip(ui, colors, col_w);
                app.mic_strip(ui, colors, col_w);
                app.channel_strip(ui, colors, col_w, 0);
                app.channel_strip(ui, colors, col_w, 1);
                app.channel_strip(ui, colors, col_w, 2);
                app.channel_strip(ui, colors, col_w, 3);
            });
        };
        if avail < 1200.0 {
            egui::ScrollArea::horizontal().auto_shrink([false, false]).show(ui, |ui| { render(ui, self); });
        } else {
            render(ui, self);
        }
    }

    fn channel_detail(&mut self, ui: &mut Ui, colors: &Colors, tab: usize) {
        let (title, accent, ch_index) = match tab {
            1 => ("MIC", colors.mic, None),
            2 => ("GAME", colors.game, Some(0usize)),
            3 => ("CHAT", colors.chat, Some(1usize)),
            4 => ("MEDIA", colors.media, Some(2usize)),
            _ => ("AUX", colors.aux, Some(3usize)),
        };
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(Vec2::new(8.0,14.0), Sense::hover());
                ui.painter().circle_filled(Pos2::new(dot.left()+4.0, dot.center().y), 4.0, accent);
                ui.label(RichText::new(title).size(20.0).strong().color(colors.text));
            });
            ui.add_space(12.0);
            Frame::new().fill(colors.panel).stroke(Stroke::new(1.0_f32, colors.hairline)).corner_radius(CornerRadius::same(10)).inner_margin(16.0).show(ui, |ui| {
                ui.label(RichText::new("Gain & Output").size(13.0).strong().color(colors.text_muted));
                ui.add_space(8.0);
                if let Some(idx) = ch_index {
                    let mut vol = self.config.channels[idx].volume;
                    let max = if self.config.allow_volume_over_100 { 1.5 } else { 1.0 };
                    if ui.add(Slider::new(&mut vol, 0.0..=max).text("Volume")).changed() { self.config.channels[idx].volume = vol; self.push(); }
                    let mut muted = self.config.channels[idx].muted;
                    if ui.checkbox(&mut muted, "Muted").changed() { self.config.channels[idx].muted = muted; self.push(); }
                    self.channel_output(ui, idx);
                    if idx == 0 {
                        let mut auto = self.config.channels[0].auto_level;
                        if ui.checkbox(&mut auto, self.t("game.auto_level"))
                            .on_hover_text(self.t("game.auto_level.hint"))
                            .changed()
                        {
                            self.config.channels[0].auto_level = auto;
                            self.push();
                        }
                    }
                    if idx >= 2 {
                        let mut background = self.config.channels[idx].background_mode;
                        if ui.checkbox(&mut background, self.t("channel.background"))
                            .on_hover_text(self.t("channel.background.hint"))
                            .changed()
                        {
                            self.config.channels[idx].background_mode = background;
                            if background {
                                self.config.channels[idx].volume = 0.7;
                            }
                            self.push();
                        }
                    }
                } else {
                    let mut vol = self.config.mic.volume;
                    let max = if self.config.allow_volume_over_100 { 1.5 } else { 1.0 };
                    if ui.add(Slider::new(&mut vol, 0.0..=max).text("Volume")).changed() { self.config.mic.volume = vol; self.push(); }
                    let mut muted = self.config.mic.muted;
                    if ui.checkbox(&mut muted, "Muted").changed() { self.config.mic.muted = muted; self.push(); }
                    let mut monitor = self.config.monitor_mic;
                    if ui.checkbox(&mut monitor, self.t("mic.monitor")).on_hover_text(self.t("mic.monitor.hint")).changed() { self.config.monitor_mic = monitor; self.push(); }
                    ui.horizontal(|ui| { ui.label(self.t("mic.sidetone")).on_hover_text(self.t("mic.sidetone.hint")); let mut side = self.config.sidetone_volume; if ui.add(Slider::new(&mut side, 0.0..=1.0)).on_hover_text(self.t("mic.sidetone.hint")).changed() { self.config.sidetone_volume = side; self.push(); } });
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Sidetone source");
                        let mut source = self.config.sidetone_source;
                        if ui.selectable_value(&mut source, SidetoneSource::Raw, "Raw (diagnostic)").clicked() { self.config.sidetone_source = source; self.push(); }
                        if ui.selectable_value(&mut source, SidetoneSource::Ambient, "Ambient (echo-cancelled)").clicked() { self.config.sidetone_source = source; self.push(); }
                        if ui.selectable_value(&mut source, SidetoneSource::Cleaned, "Cleaned (Discord feed)").clicked() { self.config.sidetone_source = source; self.push(); }
                    });
                    if self.config.sidetone_source == SidetoneSource::Ambient {
                        ui.horizontal(|ui| {
                            ui.label("Bubble tightness");
                            let mut threshold = self.config.ambient_threshold_db;
                            if ui.add(Slider::new(&mut threshold, -70.0..=-10.0).text("dB")).on_hover_text("Higher rejects more of the room").changed() { self.config.ambient_threshold_db = threshold; self.push(); }
                        });
                        ui.horizontal(|ui| {
                            ui.label("Far attenuation");
                            let mut range = self.config.ambient_range_db;
                            if ui.add(Slider::new(&mut range, -40.0..=0.0).text("dB")).changed() { self.config.ambient_range_db = range; self.push(); }
                        });
                    }
                }
            });
            if ch_index.is_none() {
                ui.add_space(12.0);
                self.mic_panel(ui, colors);
            } else {
                ui.add_space(12.0);
                self.channel_panel(ui, colors, ch_index.unwrap());
            }
            ui.add_space(12.0);
            Frame::new().fill(colors.panel).stroke(Stroke::new(1.0_f32, colors.hairline)).corner_radius(CornerRadius::same(10)).inner_margin(16.0).show(ui, |ui| {
                ui.label(RichText::new("10-Band Parametric EQ").size(13.0).strong().color(colors.text_muted));
                ui.add_space(8.0);
                let edit = EqEdit { channel: ch_index };
                self.eq_inline(ui, colors, edit);
            });
            if let Some(idx) = ch_index {
                ui.add_space(12.0);
                Frame::new().fill(colors.panel).stroke(Stroke::new(1.0_f32, colors.hairline)).corner_radius(CornerRadius::same(10)).inner_margin(16.0).show(ui, |ui| {
                    ui.label(RichText::new("Routed Apps").size(13.0).strong().color(colors.text_muted));
                    ui.add_space(8.0);
                    self.channel_apps(ui, colors, idx, accent);
                });
            }
        });
    }

fn strip_frame(ui: &mut Ui, colors: &Colors, width: f32, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(colors.panel)
        .stroke(Stroke::new(1.0_f32, colors.hairline))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(16.0)
        .show(ui, |ui| {
            ui.set_width((width - 32.0).max(120.0));
            ui.set_min_height(ui.available_height().max(420.0));
            add(ui);
        });
}

    fn master_strip(&mut self, ui: &mut Ui, colors: &Colors, width: f32) {
        let accent = colors.master;
        Self::strip_frame(ui, colors, width, |ui| {
            ui.vertical(|ui| {
                strip_header(ui, colors, accent, "MASTER", &format!("{}%", (self.config.master_volume * 100.0).round() as i32));
                ui.add_space(10.0);
                ui.label(RichText::new("Output").size(10.5).color(colors.text_muted));
                self.device_combo_compact(ui, true);
                ui.add_space(10.0);
                let mut vol = self.config.master_volume;
                let max = if self.config.allow_volume_over_100 { 1.5 } else { 1.0 };
                let changed = if self.config.stream_mix {
                    let mut stream = self.config.stream.master;
                    let changed = ui.vertical_centered(|ui| { dual_fader(ui, colors, accent, &mut vol, &mut stream, true, self.levels[5], max) }).inner;
                    fader_legend(ui, colors, &self.t("stream.you"), &self.t("stream.stream"));
                    if changed { self.config.stream.master = stream; }
                    changed
                } else {
                    ui.vertical_centered(|ui| { single_fader(ui, colors, accent, &mut vol, self.levels[5], max) }).inner
                };
                if changed { self.config.master_volume = vol; self.push(); }
                ui.add_space(10.0);
                ui.vertical_centered(|ui| {
                    ui.horizontal(|ui| {
                        let muted = self.config.master_muted;
                        if ghost_toggle_button(ui, colors, "M", muted, colors.danger).clicked() {
                            self.config.master_muted = !muted;
                            self.push();
                        }
                        ui.add_space(6.0);
                        if ghost_toggle_button(ui, colors, "EQ", false, accent).clicked() { self.eq = Some(EqEdit { channel: Some(0) }); }
                    });
                });
                ui.add_space(12.0);
                let rect = ui.available_rect_before_wrap();
                let y = ui.cursor().top();
                ui.painter().line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)], Stroke::new(1.0_f32, Color32::from_rgb(37,41,50)));
                ui.add_space(10.0);
                ui.label(RichText::new("ROUTED APPS").size(10.0).color(colors.text_muted));
                ui.add_space(6.0);
                ui.label(RichText::new("All channels").size(11.0).color(colors.text_muted));
            });
        });
    }

    fn mic_strip(&mut self, ui: &mut Ui, colors: &Colors, width: f32) {
        let accent = colors.mic;
        Self::strip_frame(ui, colors, width, |ui| {
            ui.vertical(|ui| {
                strip_header(ui, colors, accent, "MIC", &format!("{}%", (self.config.mic.volume * 100.0).round() as i32));
                ui.add_space(10.0);
                ui.label(RichText::new("Input").size(10.5).color(colors.text_muted));
                self.device_combo_compact(ui, false);
                ui.add_space(10.0);
                let mut vol = self.config.mic.volume;
                let max = if self.config.allow_volume_over_100 { 1.5 } else { 1.0 };
                let changed = if self.config.stream_mix {
                    let mut sv = self.config.stream.mic_volume;
                    let on = self.config.stream.mic;
                    let changed = ui.vertical_centered(|ui| { dual_fader(ui, colors, accent, &mut vol, &mut sv, on, self.levels[4], max) }).inner;
                    fader_legend(ui, colors, &self.t("stream.call"), &self.t("stream.stream"));
                    if changed { self.config.stream.mic_volume = sv; }
                    changed
                } else {
                    ui.vertical_centered(|ui| { single_fader(ui, colors, accent, &mut vol, self.levels[4], max) }).inner
                };
                if changed { self.config.mic.volume = vol; self.push(); }
                ui.add_space(10.0);
                ui.vertical_centered(|ui| {
                    ui.horizontal(|ui| {
                        let muted = self.config.mic.muted;
                        if ghost_toggle_button(ui, colors, "M", muted, colors.danger).clicked() { self.config.mic.muted = !muted; self.push(); }
                        ui.add_space(6.0);
                        if ghost_toggle_button(ui, colors, "EQ", self.eq.map(|e| e.channel.is_none()).unwrap_or(false), accent).clicked() { self.eq = Some(EqEdit { channel: None }); }
                        ui.add_space(6.0);
                        if ghost_toggle_button(ui, colors, "MON", self.config.monitor_mic, accent).on_hover_text(self.t("mic.monitor")).clicked() { self.config.monitor_mic = !self.config.monitor_mic; self.push(); }
                    });
                });
                ui.add_space(12.0);
                let rect = ui.available_rect_before_wrap();
                let y = ui.cursor().top();
                ui.painter().line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)], Stroke::new(1.0_f32, Color32::from_rgb(37,41,50)));
                ui.add_space(10.0);
                ui.label(RichText::new("MIC CHAIN").size(10.0).color(colors.text_muted));
                ui.add_space(6.0);
                ui.label(RichText::new(if self.config.mic.muted { "Muted" } else { "Active" }).size(11.0).color(colors.text_muted));
            });
        });
    }

    fn channel_strip(&mut self, ui: &mut Ui, colors: &Colors, width: f32, index: usize) {
        let accent = colors.channel(index);
        let name = match index { 0 => "GAME", 1 => "CHAT", 2 => "MEDIA", _ => "AUX" };
        Self::strip_frame(ui, colors, width, |ui| {
            ui.vertical(|ui| {
                strip_header(ui, colors, accent, name, &format!("{}%", (self.config.channels[index].volume * 100.0).round() as i32));
                ui.add_space(10.0);
                ui.label(RichText::new("Output").size(10.5).color(colors.text_muted));
                self.channel_output_compact(ui, index);
                ui.add_space(10.0);
                let mut vol = self.config.channels[index].volume;
                let max = if self.config.allow_volume_over_100 { 1.5 } else { 1.0 };
                let changed = if self.config.stream_mix {
                    let mut sv = self.config.stream.volumes[index];
                    let on = self.config.stream.channels[index];
                    let changed = ui.vertical_centered(|ui| { dual_fader(ui, colors, accent, &mut vol, &mut sv, on, self.levels[index], max) }).inner;
                    fader_legend(ui, colors, &self.t("stream.you"), &self.t("stream.stream"));
                    if changed { self.config.stream.volumes[index] = sv; }
                    changed
                } else {
                    ui.vertical_centered(|ui| { single_fader(ui, colors, accent, &mut vol, self.levels[index], max) }).inner
                };
                if changed { self.config.channels[index].volume = vol; self.push(); }
                ui.add_space(10.0);
                ui.vertical_centered(|ui| {
                    ui.horizontal(|ui| {
                        let muted = self.config.channels[index].muted;
                        if ghost_toggle_button(ui, colors, "M", muted, colors.danger).clicked() { self.config.channels[index].muted = !muted; self.push(); }
                        ui.add_space(6.0);
                        if ghost_toggle_button(ui, colors, "EQ", self.eq.map(|e| e.channel == Some(index)).unwrap_or(false), accent).clicked() { self.eq = Some(EqEdit { channel: Some(index) }); self.band = 0; }
                    });
                });
                if index == 0 || index >= 2 {
                    ui.add_space(4.0);
                    ui.vertical_centered(|ui| {
                        ui.horizontal(|ui| {
                            if index == 0 {
                                let on = self.config.channels[0].auto_level;
                                if ghost_toggle_button(ui, colors, "AL", on, accent)
                                    .on_hover_text(self.t("game.auto_level.hint"))
                                    .clicked()
                                {
                                    self.config.channels[0].auto_level = !on;
                                    self.push();
                                }
                            } else {
                                let on = self.config.channels[index].background_mode;
                                if ghost_toggle_button(ui, colors, "BG", on, accent)
                                    .on_hover_text(self.t("channel.background.hint"))
                                    .clicked()
                                {
                                    self.config.channels[index].background_mode = !on;
                                    // Background listening starts at 70%, not
                                    // at full volume over the top of a call.
                                    if !on {
                                        self.config.channels[index].volume = 0.7;
                                    }
                                    self.push();
                                }
                            }
                        });
                    });
                }
                ui.add_space(12.0);
                let rect = ui.available_rect_before_wrap();
                let y = ui.cursor().top();
                ui.painter().line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)], Stroke::new(1.0_f32, Color32::from_rgb(37,41,50)));
                ui.add_space(10.0);
                ui.label(RichText::new("ROUTED APPS").size(10.0).color(colors.text_muted));
                ui.add_space(6.0);
                self.channel_apps_compact(ui, colors, index, accent);
            });
        });
    }

    fn chatmix_bar(&mut self, ui: &mut Ui, colors: &Colors) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("CHAT MIX").size(11.0).strong().color(colors.text_muted));
            ui.add_space(12.0);
            ui.label(RichText::new("GAME").size(11.0).color(colors.game));
            let mut balance = self.config.balance;
            if chatmix_crossfader(ui, colors, &mut balance) { self.config.balance = balance; self.push(); }
            ui.label(RichText::new("CHAT").size(11.0).color(colors.chat));
        });
    }

    fn eq_page(&mut self, ui: &mut Ui, colors: &Colors) {
        page_header(ui, colors, &self.t("nav.eq.title"), &self.t("nav.eq.hint"));
        ui.horizontal(|ui| {
            for (label, ch) in [("MIC", None), ("GAME", Some(0)), ("CHAT", Some(1)), ("MEDIA", Some(2)), ("AUX", Some(3))] {
                if ui.selectable_label(self.eq.map(|e| e.channel) == Some(ch), label).clicked() { self.eq = Some(EqEdit { channel: ch }); self.band = 0; }
            }
        });
        ui.add_space(8.0);
        if self.eq.is_none() { self.eq = Some(EqEdit { channel: Some(0) }); }
        if let Some(edit) = self.eq.clone() { self.eq_inline(ui, colors, edit); }
    }

    fn eq_inline(&mut self, ui: &mut Ui, colors: &Colors, edit: EqEdit) {
        let eq = match edit.channel { Some(index) => &mut self.config.channels[index].eq, None => &mut self.config.mic.eq };
        let mut settings = *eq;
        let mut changed = false;

        // Whole-EQ row: on/off and a preset, with what the preset does.
        let current = boombox_config::matching_preset_key(&settings);
        ui.horizontal(|ui| {
            let mut enabled = settings.enabled;
            if ui.checkbox(&mut enabled, self.t("eq.enable")).changed() { settings.enabled = enabled; changed = true; }
            ui.add_space(12.0);
            ui.label(self.t("eq.preset"));
            let shown = current.map(|key| self.t(&format!("preset.{key}"))).unwrap_or_else(|| self.t("preset.custom"));
            let mut picked: Option<&'static str> = None;
            egui::ComboBox::from_id_salt("preset-inline").selected_text(shown).width(150.0).show_ui(ui, |ui| {
                for preset in boombox_config::eq_presets() {
                    let item = ui.selectable_label(current == Some(preset.key), self.t(&format!("preset.{}", preset.key)))
                        .on_hover_text(self.t(&format!("preset.{}.hint", preset.key)));
                    if item.clicked() { picked = Some(preset.key); }
                }
            });
            if let Some(key) = picked {
                if let Some(preset) = boombox_config::eq_presets().into_iter().find(|p| p.key == key) { settings = preset.eq; changed = true; }
            }
            if let Some(key) = current {
                ui.label(RichText::new(self.t(&format!("preset.{key}.hint"))).size(11.5).color(colors.text_muted));
            }
        });
        ui.add_space(4.0);

        let zones = [self.t("eq.zone.bass"), self.t("eq.zone.mids"), self.t("eq.zone.treble")];
        eq_plot(ui, &mut settings, &mut self.band, colors, &mut changed, &zones);
        ui.label(RichText::new(self.t("eq.drag_hint")).size(11.0).color(colors.text_muted));
        ui.add_space(6.0);

        // Band picker: every band is reachable without hunting for its dot.
        let last = settings.bands.len().saturating_sub(1);
        self.band = self.band.min(last);
        ui.horizontal_wrapped(|ui| {
            for (index, band) in settings.bands.iter().enumerate() {
                let text = RichText::new(format!("{}", index + 1)).color(if band.enabled { colors.text } else { colors.text_muted });
                let hover = format!("{} · {}", self.t(filter_key(band.kind)), format_hz(band.frequency_hz));
                if ui.selectable_label(self.band == index, text).on_hover_text(hover).clicked() { self.band = index; }
            }
        });
        ui.add_space(4.0);

        let index = self.band;
        let flat = boombox_dsp::EqSettings::flat().bands[index];
        let band = &mut settings.bands[index];
        Frame::new().fill(colors.panel).corner_radius(CornerRadius::same(8)).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(self.t("eq.band").replace("{n}", &(index + 1).to_string())).size(15.0).strong().color(colors.accent));
                ui.add_space(8.0);
                let mut kind = band.kind;
                egui::ComboBox::from_id_salt("kind-inline").selected_text(self.t(filter_key(kind))).width(220.0).show_ui(ui, |ui| {
                    for c in FilterKind::all() { ui.selectable_value(&mut kind, c, self.t(filter_key(c))); }
                }).response.on_hover_text(self.t("eq.kind"));
                if kind != band.kind { band.kind = kind; changed = true; }
                let mut enabled = band.enabled;
                if ui.checkbox(&mut enabled, self.t("eq.band_on")).changed() { band.enabled = enabled; changed = true; }
                if ui.button(self.t("eq.reset_band")).clicked() && *band != flat { *band = flat; changed = true; }
            });
            ui.add_space(6.0);
            ui.spacing_mut().slider_width = (ui.available_width() - 190.0).clamp(180.0, 460.0);
            let has_gain = !matches!(band.kind, FilterKind::LowPass | FilterKind::HighPass);
            egui::Grid::new("eq-band-grid").num_columns(2).spacing([14.0, 2.0]).show(ui, |ui| {
                ui.label(RichText::new(self.t("eq.frequency")).strong());
                let mut freq = band.frequency_hz;
                let slider = Slider::new(&mut freq, 20.0..=20_000.0).logarithmic(true)
                    .custom_formatter(|v, _| format_hz(v as f32))
                    .custom_parser(parse_hz);
                if ui.add(slider).on_hover_text(self.t("eq.frequency.hint")).changed() { band.frequency_hz = freq; changed = true; }
                ui.end_row();
                ui.label("");
                ui.label(RichText::new(self.t("eq.frequency.hint")).size(11.0).color(colors.text_muted));
                ui.end_row();

                ui.label(RichText::new(self.t("eq.gain")).strong());
                let mut gain = band.gain_db;
                let slider = Slider::new(&mut gain, -18.0..=18.0).step_by(0.5).trailing_fill(false)
                    .custom_formatter(|v, _| format!("{v:+.1} dB"));
                if ui.add_enabled(has_gain, slider).on_hover_text(self.t("eq.gain.hint")).changed() { band.gain_db = gain; changed = true; }
                ui.end_row();
                ui.label("");
                let gain_hint = if has_gain { self.t("eq.gain.hint") } else { self.t("eq.gain.none") };
                ui.label(RichText::new(gain_hint).size(11.0).color(colors.text_muted));
                ui.end_row();

                ui.label(RichText::new(self.t("eq.width")).strong());
                let mut q = band.q;
                let words = [self.t("eq.width.narrow"), self.t("eq.width.medium"), self.t("eq.width.wide")];
                // Reversed so that moving right makes the band wider (a lower Q).
                let slider = Slider::new(&mut q, 10.0..=0.2).logarithmic(true)
                    .custom_formatter(|v, _| {
                        let word = if v >= 3.0 { &words[0] } else if v >= 0.9 { &words[1] } else { &words[2] };
                        format!("{word} (Q {v:.1})")
                    });
                if ui.add(slider).on_hover_text(self.t("eq.width.hint")).changed() { band.q = q; changed = true; }
                ui.end_row();
                ui.label("");
                ui.label(RichText::new(self.t("eq.width.hint")).size(11.0).color(colors.text_muted));
                ui.end_row();
            });
        });
        if changed { match edit.channel { Some(index) => self.config.channels[index].eq = settings, None => self.config.mic.eq = settings } self.push(); }
    }

    fn routing_page(&mut self, ui: &mut Ui, colors: &Colors) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            page_header(ui, colors, &self.t("nav.routing.title"), &self.t("nav.routing.hint"));
            self.apps_tray(ui, colors);
            ui.add_space(8.0);
            for i in 0..4 { self.channel_routing_row(ui, colors, i); ui.add_space(6.0); }
            self.unrouted_apps(ui, colors);
        });
    }

    fn channel_routing_row(&mut self, ui: &mut Ui, colors: &Colors, index: usize) {
        let color = colors.channel(index);
        let key = ["channel.game","channel.chat","channel.media","channel.aux"][index];
        Frame::new().fill(colors.bg_elevated).corner_radius(CornerRadius::same(8)).inner_margin(10.0).show(ui, |ui| {
            ui.horizontal(|ui| { ui.label(RichText::new(self.t(key)).strong().color(color)); ui.with_layout(Layout::right_to_left(Align::Center), |ui| { self.channel_output(ui, index); }); });
            self.channel_apps(ui, colors, index, color);
        });
    }

    fn diagnostics_page(&mut self, ui: &mut Ui, colors: &Colors) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            page_header(ui, colors, &self.t("nav.diagnostics.title"), &self.t("nav.diagnostics.hint"));
            let floor = self.meter_floor_db;

            diag_card(ui, colors, "Microphone", colors.mic, |ui| {
                level_row(ui, colors, "Your mic", self.snap.mic_in_rms, self.snap.mic_in_peak, None, colors.mic, floor);
                level_row(ui, colors, "Sent to calls", self.snap.mic_rms, self.snap.mic_peak, None, colors.ok, floor);
                if self.config.monitor_mic {
                    level_row(ui, colors, "Sidetone", self.snap.sidetone_rms, self.snap.sidetone_peak, None, colors.accent, floor);
                }
                let profile = &self.config.mic.voice_profile;
                if self.config.mic.voice.mode == VoiceMode::MyVoice && !profile.is_empty() && !self.config.mic.voice_profile_invalid {
                    ui.add_space(2.0);
                    self.match_meter(ui, colors);
                }
            });

            diag_card(ui, colors, "Channels", colors.text, |ui| {
                for (index, name) in ["Game", "Chat", "Media", "Aux"].iter().enumerate() {
                    let input = self.snap.channel_in_peaks[index];
                    let post = self.snap.channel_post_peaks[index];
                    level_row(ui, colors, name, post, post, Some(input), colors.channel(index), floor);
                }
                ui.label(RichText::new("The faint bar is what the app sends; the bright bar is after your volume.").size(11.0).color(colors.text_muted));
            });

            diag_card(ui, colors, "Headphones", colors.text, |ui| {
                level_row(ui, colors, "Output", self.snap.headphone_peak, self.snap.headphone_peak, None, colors.accent, floor);
            });

            egui::CollapsingHeader::new(RichText::new("Details for troubleshooting").size(13.0).color(colors.text_muted))
                .id_salt("diag-details")
                .default_open(false)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Meter range").size(12.0).color(colors.text_muted));
                        for choice in [-90.0_f32, -60.0, -40.0] {
                            ui.selectable_value(&mut self.meter_floor_db, choice, format!("{choice:.0} dB"));
                        }
                    });
                    ui.add_space(4.0);
                    level_row(ui, colors, "Echo reference", self.snap.aec_ref_rms, self.snap.aec_ref_peak, None, colors.accent, floor);
                    level_row(ui, colors, "Echo left over", self.snap.aec_residual_rms, self.snap.aec_residual_peak, None, colors.ok, floor);
                    ui.label(RichText::new(format!(
                        "Echo delay {:.1} ms, {}",
                        self.snap.aec_lag as f32 / 48.0,
                        if self.snap.aec_frozen { "paused" } else { "adapting" }
                    )).size(11.0).color(colors.text_muted));
                    ui.add_space(6.0);
                    spectrum_view(ui, "Mic spectrum", &self.snap.mic_spectrum, colors.mic, colors, floor);
                    if self.config.monitor_mic {
                        spectrum_view(ui, "Sidetone spectrum", &self.snap.sidetone_spectrum, colors.accent, colors, floor);
                    }
                    ui.label(RichText::new("Bars show average level; the white tick is the recent peak (dBFS).").size(11.0).color(colors.text_muted));
                });
        });
    }
    fn settings_page(&mut self, ui: &mut Ui, colors: &Colors) {
        egui::ScrollArea::vertical().auto_shrink([false,false]).show(ui, |ui| {
            page_header(ui, colors, &self.t("section.settings"), &self.t("nav.settings.hint"));
            self.options_panel(ui, colors);
            ui.add_space(10.0);
            #[cfg(windows)]
            {
                ui.label(RichText::new(self.t("vdev.title")).size(18.0).strong().color(colors.text));
                ui.add_space(6.0);
                self.devices_panel(ui, colors);
                ui.add_space(10.0);
            }            ui.label(RichText::new(self.t("stream.title")).size(18.0).strong().color(colors.text));
            ui.add_space(6.0);
            self.stream_panel(ui, colors);
            ui.add_space(10.0);
            ui.label(RichText::new(self.t("hp.title")).size(18.0).strong().color(colors.text));
            ui.add_space(6.0);
            self.headphone_panel(ui, colors);
            ui.add_space(10.0);
            ui.label(RichText::new(self.t("section.mic")).size(18.0).strong().color(colors.text));
            ui.add_space(6.0);
            self.mic_panel(ui, colors);
        });
    }

    /// Boom-Box's own devices (Windows): served over USB/IP, so they need
    /// usbip-win2 but no driver of ours.
    #[cfg(windows)]
    fn devices_panel(&mut self, ui: &mut Ui, colors: &Colors) {
        Frame::new().fill(colors.bg_elevated).corner_radius(CornerRadius::same(12)).inner_margin(10.0).show(ui, |ui| {
            ui.label(RichText::new(self.t("vdev.hint")).size(12.5).color(colors.text_muted));
            ui.add_space(4.0);
            let mut on = self.config.windows_virtual_devices;
            if ui.checkbox(&mut on, self.t("vdev.on")).changed() { self.config.windows_virtual_devices = on; self.push(); }
            ui.add_enabled_ui(self.config.windows_virtual_devices, |ui| {
                let mut surround = self.config.windows_game_surround;
                if ui.checkbox(&mut surround, self.t("vdev.surround")).changed() { self.config.windows_game_surround = surround; self.push(); }
                ui.label(RichText::new(self.t("vdev.surround.hint")).size(11.5).color(colors.text_muted));
            });
            if !self.snap.virtual_status.is_empty() {
                ui.label(RichText::new(&self.snap.virtual_status).size(12.0).color(colors.text));
            }
        });
    }

    /// Streamer Mode: a second mix for OBS and friends, with its own levels
    /// and only the sources the person puts on it.
    fn stream_panel(&mut self, ui: &mut Ui, colors: &Colors) {
        Frame::new().fill(colors.bg_elevated).corner_radius(CornerRadius::same(12)).inner_margin(10.0).show(ui, |ui| {
            ui.label(RichText::new(self.t("stream.hint")).size(12.5).color(colors.text_muted));
            ui.add_space(4.0);
            let mut on = self.config.stream_mix;
            if ui.checkbox(&mut on, self.t("stream.on")).changed() { self.config.stream_mix = on; self.push(); }
            ui.add_enabled_ui(self.config.stream_mix, |ui| {
                ui.add_space(4.0);
                ui.label(RichText::new(self.t("stream.sources")).size(13.0).strong().color(colors.text));
                ui.horizontal_wrapped(|ui| {
                    let mut mic = self.config.stream.mic;
                    if ui.checkbox(&mut mic, self.t("section.mic")).changed() { self.config.stream.mic = mic; self.push(); }
                    for (index, key) in ["channel.game", "channel.chat", "channel.media", "channel.aux"].iter().enumerate() {
                        let mut send = self.config.stream.channels[index];
                        if ui.checkbox(&mut send, self.t(key)).changed() { self.config.stream.channels[index] = send; self.push(); }
                    }
                });
                ui.label(RichText::new(self.t("stream.sources.hint")).size(11.5).color(colors.text_muted));
                ui.add_space(4.0);
                #[cfg(windows)]
                self.stream_device_combo(ui, colors);
                let mut apply = self.config.apply_balance_to_stream;
                if ui.checkbox(&mut apply, self.t("stream.balance")).changed() { self.config.apply_balance_to_stream = apply; self.push(); }
            });
        });
    }

    /// Where the stream mix is played. Not the headphones, the microphone
    /// cable or the "Move apps to" device: each would mix it into something
    /// else.
    #[cfg(windows)]
    fn stream_device_combo(&mut self, ui: &mut Ui, colors: &Colors) {
        let taken = [self.config.output_device.clone(), self.config.windows_mic_cable.clone(), self.config.windows_park_device.clone()];
        let devices: Vec<_> = self.snap.outputs.iter().filter(|d| !taken.iter().any(|t| !t.is_empty() && *t == d.name)).cloned().collect();
        let current = self.config.stream.windows_device.clone();
        let none = self.t("stream.device.none");
        let shown = devices.iter().find(|d| d.name == current).map(|d| d.description.clone()).unwrap_or_else(|| none.clone());
        let mut choice = current.clone();
        ui.horizontal(|ui| {
            ui.label(self.t("stream.device"));
            egui::ComboBox::from_id_salt("stream-device").selected_text(shown).show_ui(ui, |ui| {
                ui.selectable_value(&mut choice, String::new(), none.clone());
                for d in &devices { ui.selectable_value(&mut choice, d.name.clone(), d.description.clone()); }
            });
        });
        ui.label(RichText::new(self.t("stream.device.hint")).size(11.5).color(colors.text_muted));
        if choice != current { self.config.stream.windows_device = choice; self.push(); }
    }

    /// What you hear: headset correction, bass, crossfeed. Headphones only;
    /// the stream mix is left as it is.
    fn headphone_panel(&mut self, ui: &mut Ui, colors: &Colors) {
        use boombox_dsp::{BassMode, Crossfeed, HeadsetProfile};
        Frame::new().fill(colors.bg_elevated).corner_radius(CornerRadius::same(12)).inner_margin(10.0).show(ui, |ui| {
            let mut hp = self.config.headphones;
            ui.horizontal(|ui| {
                ui.label(self.t("hp.profile"));
                egui::ComboBox::from_id_salt("hp-profile").selected_text(self.t(hp.profile.label_key())).show_ui(ui, |ui| {
                    for choice in HeadsetProfile::all() { ui.selectable_value(&mut hp.profile, choice, self.t(choice.label_key())); }
                });
            });
            ui.label(RichText::new(self.t("hp.profile.hint")).size(11.0).color(colors.text_muted));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(self.t("hp.bass"));
                for choice in BassMode::all() { ui.selectable_value(&mut hp.bass, choice, self.t(choice.label_key())); }
            });
            ui.label(RichText::new(self.t("hp.bass.hint")).size(11.0).color(colors.text_muted));
            ui.checkbox(&mut hp.loudness, self.t("hp.loudness"));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(self.t("hp.crossfeed"));
                for choice in Crossfeed::all() { ui.selectable_value(&mut hp.crossfeed, choice, self.t(choice.label_key())); }
            });
            ui.label(RichText::new(self.t("hp.crossfeed.hint")).size(11.0).color(colors.text_muted));
            if hp != self.config.headphones { self.config.headphones = hp; self.push(); }
        });
    }

    fn device_combo_compact(&mut self, ui: &mut Ui, output: bool) {
        let (devices, current) = if output { (self.snap.outputs.clone(), self.config.output_device.clone()) } else { (self.snap.inputs.clone(), self.config.input_device.clone()) };
        let label = devices.iter().find(|d| d.name == current).map(|d| d.description.clone()).unwrap_or_else(|| self.t("device.default"));
        let mut choice = current.clone();
        egui::ComboBox::from_id_salt(if output { "out-compact" } else { "in-compact" }).width(ui.available_width()).selected_text(truncate(&label, 18)).show_ui(ui, |ui| {
            ui.selectable_value(&mut choice, String::new(), self.t("device.default"));
            for d in &devices { ui.selectable_value(&mut choice, d.name.clone(), d.description.clone()); }
        });
        if choice != current {
            if output { self.config.output_device = choice; self.config.output_chosen = true; }
            else {
                let detected = devices.iter().find(|d| d.name == choice).map(|d| MicType::detect(&d.description)).unwrap_or(MicType::Unknown);
                self.config.input_device = choice;
                if self.config.mic.mic_type == MicType::Unknown && detected != MicType::Unknown { self.config.mic.mic_type = detected; }
            }
            self.push();
        }
    }

    fn channel_output_compact(&mut self, ui: &mut Ui, index: usize) {
        let devices = self.snap.outputs.clone();
        let current = self.config.channels[index].output_device.clone();
        let shown = if current.is_empty() { self.t("output.same") } else { devices.iter().find(|d| d.name == current).map(|d| d.description.clone()).unwrap_or_else(|| current.clone()) };
        let mut choice = current.clone();
        egui::ComboBox::from_id_salt(("ch-out-c", index)).width(ui.available_width()).selected_text(truncate(&shown, 16)).show_ui(ui, |ui| {
            ui.selectable_value(&mut choice, String::new(), self.t("output.same"));
            for d in &devices { ui.selectable_value(&mut choice, d.name.clone(), d.description.clone()); }
        });
        if choice != current { self.config.channels[index].output_device = choice; self.push(); }
    }

    fn channel_apps_compact(&mut self, ui: &mut Ui, colors: &Colors, index: usize, color: Color32) {
        let apps = self.apps_on(index);
        let frame = Frame::new().fill(colors.bg).corner_radius(CornerRadius::same(6)).inner_margin(6.0);
        let (_inner, dropped) = ui.dnd_drop_zone::<String, _>(frame, |ui| {
            ui.set_min_height(54.0); ui.set_min_width(ui.available_width());
            if apps.is_empty() { ui.label(RichText::new(self.t("apps.drop")).size(10.5).color(colors.text_muted)); }
            for app in &apps {
                let key = app.match_key.clone(); let label = app.label.clone();
                let response = ui.dnd_drag_source(egui::Id::new(("chipc", index, &key)), key.clone(), |ui| { app_pill(ui, colors, &label, color); }).response;
                response.context_menu(|ui| { for target in targets() { if ui.button(self.target_label(target)).clicked() { self.move_app(&key, &label, target); ui.close(); } } });
                ui.add_space(2.0);
            }
        });
        if let Some(key) = dropped {
            let key = (*key).clone();
            let label = self.snap.apps.iter().find(|a| a.match_key == key).map(|a| a.label.clone()).unwrap_or_else(|| key.clone());
            if let Some(target) = RouteTarget::from_index(index) { self.move_app(&key, &label, target); }
        }
        if ui.small_button(self.t("apps.add")).clicked() {
            self.add_app = Some(index);
            self.add_app_text.clear();
        }
    }
    fn channel_output(&mut self, ui: &mut Ui, index: usize) {
        let devices = self.snap.outputs.clone();
        let current = self.config.channels[index].output_device.clone();
        let shown = if current.is_empty() { self.t("output.same") } else { devices.iter().find(|d| d.name == current).map(|d| d.description.clone()).unwrap_or_else(|| current.clone()) };
        let mut choice = current.clone();
        ui.horizontal(|ui| {
            ui.label(self.t("output.channel"));
            egui::ComboBox::from_id_salt(("channel-out", index)).selected_text(shown).show_ui(ui, |ui| {
                ui.selectable_value(&mut choice, String::new(), self.t("output.same"));
                for device in &devices { ui.selectable_value(&mut choice, device.name.clone(), device.description.clone()); }
            });
        });
        if choice != current { self.config.channels[index].output_device = choice; self.push(); }
    }

    fn channel_apps(&mut self, ui: &mut Ui, colors: &Colors, index: usize, color: Color32) {
        let apps = self.apps_on(index);
        let dragging = ui.ctx().dragged_id().is_some();
        let frame = Frame::new().fill(colors.bg).inner_margin(8.0).corner_radius(CornerRadius::same(10));
        let (inner, dropped) = ui.dnd_drop_zone::<String, _>(frame, |ui| {
            ui.set_min_height(64.0); ui.set_min_width(ui.available_width());
            if apps.is_empty() { ui.vertical_centered(|ui| { ui.add_space(12.0); ui.label(RichText::new(self.t("apps.drop")).size(12.0).color(colors.text_muted)); }); }
            for app in &apps {
                let key = app.match_key.clone(); let label = app.label.clone();
                let response = ui.dnd_drag_source(egui::Id::new(("chip", index, &key)), key.clone(), |ui| { self.app_chip(ui, colors, &label, app.capture_peak, color); }).response;
                response.context_menu(|ui| { ui.label(self.t("apps.move")); for target in targets() { if ui.button(self.target_label(target)).clicked() { self.move_app(&key, &label, target); ui.close(); } } });
                ui.add_space(4.0);
            }
        });
        if dragging && inner.response.contains_pointer() { ui.painter_at(inner.response.rect).rect_stroke(inner.response.rect, CornerRadius::same(10), Stroke::new(2.0_f32, color), egui::StrokeKind::Inside); }
        if let Some(key) = dropped { let key = (*key).clone(); let label = self.snap.apps.iter().find(|a| a.match_key == key).map(|a| a.label.clone()).unwrap_or_else(|| key.clone()); if let Some(target) = RouteTarget::from_index(index) { self.move_app(&key, &label, target); } }
        if ui.small_button(self.t("apps.add")).clicked() {
            self.add_app = Some(index);
            self.add_app_text.clear();
        }
    }

    fn app_chip(&self, ui: &mut Ui, colors: &Colors, label: &str, peak: f32, color: Color32) {
        let letter = label.chars().find(|ch| ch.is_alphanumeric()).map(|ch| ch.to_ascii_uppercase()).unwrap_or('?');
        Frame::new().fill(colors.panel).corner_radius(CornerRadius::same(8)).inner_margin(7.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
                ui.painter().rect_filled(rect, CornerRadius::same(7), color);
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, letter.to_string(), egui::FontId::proportional(15.0), colors.bg);
                ui.vertical(|ui| { ui.label(RichText::new(label).size(13.0).strong()); let (bar, _) = ui.allocate_exact_size(Vec2::new((ui.available_width()-34.0).max(40.0), 4.0), Sense::hover()); ui.painter().rect_filled(bar, CornerRadius::same(2), colors.bg_elevated); let lit = Rect::from_min_max(bar.left_top(), Pos2::new(bar.left()+bar.width()*peak.clamp(0.0,1.0), bar.bottom())); ui.painter().rect_filled(lit, CornerRadius::same(2), color); });
            });
        });
    }

    fn apps_on(&self, index: usize) -> Vec<boombox_engine::LiveApp> {
        dedupe_apps(self.snap.apps.iter().filter(|app| boombox_engine::assigned_channel(&app.match_key, &self.config.pins, self.config.route_unassigned_to_game) == Some(index)).cloned().collect())
    }

    fn apps_tray(&mut self, ui: &mut Ui, colors: &Colors) {
        Frame::new().fill(colors.bg_elevated).corner_radius(CornerRadius::same(10)).inner_margin(10.0).show(ui, |ui| {
            ui.label(RichText::new(self.t("apps.tray")).strong());
            if self.snap.apps.is_empty() { ui.label(RichText::new(self.t("apps.empty")).color(colors.text_muted)); return; }
            ui.horizontal_wrapped(|ui| {
                for app in dedupe_apps(self.snap.apps.clone()) {
                    let channel = boombox_engine::assigned_channel(&app.match_key, &self.config.pins, self.config.route_unassigned_to_game);
                    let color = channel.map(|i| colors.channel(i)).unwrap_or(colors.text_muted);
                    let key = app.match_key.clone(); let label = app.label.clone();
                    // A fixed width: a tile that takes "the rest of the row"
                    // pushes the next one off the right edge of the window.
                    let response = ui.dnd_drag_source(egui::Id::new(("tray", &key)), key.clone(), |ui| {
                        ui.allocate_ui(Vec2::new(220.0, 48.0), |ui| { self.app_chip(ui, colors, &label, app.capture_peak, color); });
                    }).response;
                    response.context_menu(|ui| { for target in targets() { if ui.button(self.target_label(target)).clicked() { self.move_app(&key, &label, target); ui.close(); } } });
                }
            });
        });
    }

    fn unrouted_apps(&mut self, ui: &mut Ui, colors: &Colors) {
        let apps = dedupe_apps(self.snap.apps.iter().filter(|app| boombox_engine::assigned_channel(&app.match_key, &self.config.pins, self.config.route_unassigned_to_game).is_none()).cloned().collect());
        if apps.is_empty() { return; }
        ui.add_space(8.0); ui.label(RichText::new(self.t("apps.aside")).size(13.0).color(colors.text_muted));
        for app in apps { ui.horizontal(|ui| { ui.label(&app.label); let key = app.match_key.clone(); let label = app.label.clone(); let response = ui.dnd_drag_source(egui::Id::new(("aside", &key)), key.clone(), |ui| { ui.label(self.t("apps.drag")); }).response; response.context_menu(|ui| { for target in targets() { if ui.button(self.target_label(target)).clicked() { self.move_app(&key, &label, target); ui.close(); } } }); }); }
    }

    fn mic_panel(&mut self, ui: &mut Ui, colors: &Colors) {
        Frame::new().fill(colors.bg_elevated).corner_radius(CornerRadius::same(12)).inner_margin(10.0).show(ui, |ui| {
            ui.horizontal(|ui| { ui.label(RichText::new(self.t("mic.title")).strong().color(colors.mic)); meter(ui, self.levels[4], colors.mic, colors); if ui.button(self.t("eq")).clicked() { self.eq = Some(EqEdit { channel: None }); } });
            ui.horizontal(|ui| { ui.label(self.t("input")); self.device_combo(ui, false); });
            // Where the cleaned microphone goes. Without it Discord hears nothing
            // from the cable, so it sits next to the input, not only in Settings.
            #[cfg(windows)] { let label = self.t("windows.mic_cable"); let none = self.t("windows.mic_cable.none"); self.endpoint_combo(ui, "mic-panel-cable", &label, &none, false); }
            // Two modes: the microphone as it is, or only your voice.
            let mut mode = self.config.mic.voice.mode;
            ui.horizontal(|ui| { for choice in VoiceMode::all() { if ui.selectable_value(&mut mode, choice, self.t(choice.label_key())).clicked() { self.config.mic.voice.mode = mode; self.push(); } } });
            let my_voice = self.config.mic.voice.mode == VoiceMode::MyVoice;
            let hint = if my_voice { "mic.hint.my_voice" } else { "mic.hint.microphone" };
            ui.label(RichText::new(self.t(hint)).size(11.0).color(colors.text_muted));
            if my_voice {
                ui.horizontal(|ui| {
                    let enrolled = !self.config.mic.voice_profile.is_empty();
                    if ui.button(self.t("mic.target.enroll")).clicked() && self.session.is_some() {
                        self.enroll_open = true;
                        self.enroll_stage = EnrollStage::Intro;
                        self.enroll_countdown = None;
                        self.enroll_error = None;
                    }
                    if (enrolled || self.config.mic.voice_profile_invalid) && ui.button(self.t("mic.target.clear")).clicked() {
                        self.config.mic.voice_profile.clear();
                        self.config.mic.voice_profile_invalid = false;
                        self.push();
                    }
                    let status = if self.config.mic.voice_profile_invalid {
                        self.t("mic.target.repair")
                    } else if !enrolled {
                        self.t("mic.target.none")
                    } else if self.snap.target_status.is_empty() {
                        self.t("mic.target.ready")
                    } else {
                        self.snap.target_status.clone()
                    };
                    ui.label(RichText::new(status).size(12.0).color(colors.text_muted));
                });
                let profile = &self.config.mic.voice_profile;
                if !profile.is_empty() && !self.config.mic.voice_profile_invalid {
                    if profile.len() != boombox_dsp::VOICE_PROFILE_LEN {
                        ui.label(RichText::new(self.t("mic.target.upgrade")).size(11.0).color(colors.warning));
                    }
                    self.match_meter(ui, colors);
                }
                ui.label(RichText::new(self.t("mic.target.overlap")).size(11.0).color(colors.text_muted));
            } else {
                let mut denoise = self.config.mic.voice.denoise;
                if ui.checkbox(&mut denoise, self.t("mic.denoise")).on_hover_text(self.t("mic.denoise.hint")).changed() { self.config.mic.voice.denoise = denoise; self.push(); }
            }
            if my_voice || self.config.mic.voice.denoise {
                ui.horizontal(|ui| { ui.label(self.t("mic.strength")); let mut strength = self.config.mic.voice.strength; if ui.add(Slider::new(&mut strength, 0.0..=1.0)).changed() { self.config.mic.voice.strength = strength; self.push(); } });
            }
            ui.horizontal(|ui| { ui.label(self.t("mic.input_gain")).on_hover_text(self.t("mic.input_gain.hint")); let mut boost = self.config.mic.input_gain_db; if ui.add(Slider::new(&mut boost, 0.0..=30.0).suffix(" dB")).on_hover_text(self.t("mic.input_gain.hint")).changed() { self.config.mic.input_gain_db = boost; self.push(); } });
            egui::CollapsingHeader::new(self.t("mic.advanced")).id_salt("mic-advanced").default_open(false).show(ui, |ui| {
                ui.horizontal(|ui| { ui.label(self.t("mic.type")); let mut kind = self.config.mic.mic_type; let selected = self.t(kind.label_key()); egui::ComboBox::from_id_salt("mic-type").selected_text(selected).show_ui(ui, |ui| { for choice in MicType::all() { ui.selectable_value(&mut kind, choice, self.t(choice.label_key())); } }); if kind != self.config.mic.mic_type { self.config.mic.mic_type = kind; self.push(); } });
                ui.horizontal(|ui| { ui.label(self.t("mic.highpass_hz")).on_hover_text(self.t("mic.highpass_hz.hint")); let mut hz = self.config.mic.highpass_hz; if ui.add(Slider::new(&mut hz, 40.0..=200.0).suffix(" Hz")).on_hover_text(self.t("mic.highpass_hz.hint")).changed() { self.config.mic.highpass_hz = hz; self.push(); } });
                let mut proximity = self.config.mic.proximity_boost; if ui.checkbox(&mut proximity, self.t("mic.proximity")).on_hover_text(self.t("mic.proximity.hint")).changed() { self.config.mic.proximity_boost = proximity; self.push(); }
                let mut auto_level = self.config.mic.auto_level; if ui.checkbox(&mut auto_level, self.t("mic.auto_level")).on_hover_text(self.t("mic.auto_level.hint")).changed() { self.config.mic.auto_level = auto_level; self.push(); }
                let mut gate = self.config.mic.gate.enabled; if ui.checkbox(&mut gate, self.t("mic.gate")).changed() { self.config.mic.gate.enabled = gate; self.push(); }
                let mut comp = self.config.mic.compressor.enabled; if ui.checkbox(&mut comp, self.t("mic.compressor")).changed() { self.config.mic.compressor.enabled = comp; self.push(); }
            });
            // Advice only: Boom-Box never changes Discord's settings.
            egui::CollapsingHeader::new(self.t("mic.discord.title")).id_salt("mic-discord").default_open(false).show(ui, |ui| {
                for key in ["mic.discord.noise", "mic.discord.agc", "mic.discord.echo", "mic.discord.sensitivity", "mic.discord.test"] {
                    ui.label(RichText::new(format!("• {}", self.t(key))).size(12.0));
                }
                ui.label(RichText::new(self.t("mic.discord.note")).size(11.0).color(colors.text_muted));
            });
        });
    }

    /// My voice's live decision: how open the microphone is, and what decides.
    fn match_meter(&self, ui: &mut Ui, colors: &Colors) {
        let open = self.snap.target_open.clamp(0.0, 1.0);
        let source = boombox_dsp::MatchSource::from_u8(self.snap.target_source);
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.t("mic.match.title")).size(12.0));
            let (text, color) = if source == boombox_dsp::MatchSource::Off {
                (self.t("mic.match.off"), colors.text_muted)
            } else if !self.snap.target_speaking {
                (self.t("mic.match.quiet"), colors.text_muted)
            } else if open >= 0.7 {
                (self.t("mic.match.you"), colors.ok)
            } else if open <= 0.3 {
                (self.t("mic.match.other"), colors.warning)
            } else {
                (self.t("mic.match.checking"), colors.text_muted)
            };
            let (bar, _) = ui.allocate_exact_size(Vec2::new(120.0, 8.0), Sense::hover());
            ui.painter().rect_filled(bar, CornerRadius::same(3), colors.panel);
            let lit = Rect::from_min_max(bar.left_top(), Pos2::new(bar.left() + bar.width() * open, bar.bottom()));
            ui.painter().rect_filled(lit, CornerRadius::same(3), color);
            ui.label(RichText::new(text).size(12.0).color(color));
            let by = match source {
                boombox_dsp::MatchSource::VoiceLock => "mic.match.lock",
                boombox_dsp::MatchSource::Voiceprint => "mic.match.voiceprint",
                boombox_dsp::MatchSource::Starting => "mic.match.starting",
                boombox_dsp::MatchSource::Off => "",
            };
            if !by.is_empty() {
                ui.label(RichText::new(format!("· {}", self.t(by))).size(11.0).color(colors.text_muted));
            }
        });
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }

    fn channel_panel(&mut self, ui: &mut Ui, colors: &Colors, index: usize) {
        let accent = colors.channel(index);
        let name = match index { 0 => "GAME", 1 => "CHAT", 2 => "MEDIA", _ => "AUX" };
        Frame::new().fill(colors.bg_elevated).corner_radius(CornerRadius::same(12)).inner_margin(10.0).show(ui, |ui| {
            ui.horizontal(|ui| { ui.label(RichText::new(name).strong().color(accent)); meter(ui, self.levels[index], accent, colors); if ui.button(self.t("eq")).clicked() { self.eq = Some(EqEdit { channel: Some(index) }); self.band = 0; } });
            ui.horizontal(|ui| { ui.label(self.t("output.channel")); self.channel_output(ui, index); });
            let mut vol = self.config.channels[index].volume;
            let max = if self.config.allow_volume_over_100 { 1.5 } else { 1.0 };
            if ui.add(Slider::new(&mut vol, 0.0..=max).text("Volume")).changed() { self.config.channels[index].volume = vol; self.push(); }
            let mut muted = self.config.channels[index].muted;
            if ui.checkbox(&mut muted, "Muted").changed() { self.config.channels[index].muted = muted; self.push(); }
            if index == 0 {
                let mut auto = self.config.channels[0].auto_level;
                if ui.checkbox(&mut auto, self.t("game.auto_level")).on_hover_text(self.t("game.auto_level.hint")).changed() {
                    self.config.channels[0].auto_level = auto;
                    self.push();
                }
            }
            if index >= 2 {
                let mut background = self.config.channels[index].background_mode;
                if ui.checkbox(&mut background, self.t("channel.background")).on_hover_text(self.t("channel.background.hint")).changed() {
                    self.config.channels[index].background_mode = background;
                    if background { self.config.channels[index].volume = 0.7; }
                    self.push();
                }
            }
        });
    }

    fn options_panel(&mut self, ui: &mut Ui, colors: &Colors) {
        Frame::new().fill(colors.bg_elevated).corner_radius(CornerRadius::same(12)).inner_margin(10.0).show(ui, |ui| {
            ui.horizontal(|ui| { ui.label(self.t("output")); self.device_combo(ui, true); });
            ui.label(RichText::new(self.t("sink.hint")).size(13.0).color(colors.text_muted));
            self.sink_combo(ui, "silent-sink");
            let mut route = self.config.route_unassigned_to_game; if ui.checkbox(&mut route, self.t("route.unassigned")).changed() { self.config.route_unassigned_to_game = route; self.push(); }
            let mut allow_over = self.config.allow_volume_over_100; if ui.checkbox(&mut allow_over, self.t("volume.over100")).changed() { self.config.allow_volume_over_100 = allow_over; if !allow_over { self.config.master_volume = self.config.master_volume.min(1.0); self.config.mic.volume = self.config.mic.volume.min(1.0); for c in &mut self.config.channels { c.volume = c.volume.min(1.0); } } self.push(); }
            let mut login = self.config.start_on_login; if ui.checkbox(&mut login, self.t("login")).changed() { match boombox_backend::set_start_on_login(login) { Ok(()) => { self.config.start_on_login = login; self.push(); } Err(err) => self.error = Some(err), } }
            let mut minimize = self.config.minimize_on_close; if ui.checkbox(&mut minimize, self.t("settings.close_to_tray")).changed() { self.config.minimize_on_close = minimize; self.push(); }
            ui.add_space(6.0);
            ui.label(RichText::new("Updates").size(13.0).strong().color(colors.text_muted));
            if self.update_rx.is_none() && ui.button("Check for updates").clicked() {
                let (tx, rx) = mpsc::channel();
                self.update_rx = Some(rx);
                self.update_status = "Checking GitHub…".into();
                self.update_release = None;
                thread::spawn(move || { let _ = tx.send(update::check_latest()); });
            }
            if !self.update_status.is_empty() { ui.label(&self.update_status); }
            if let Some(release) = self.update_release.clone() {
                ui.horizontal(|ui| {
                    if ui.button(format!("Download {}", release.download_name)).clicked() {
                        if let Err(err) = update::open_url(&release.download_url) { self.error = Some(err); }
                    }
                    if ui.button("Release notes").clicked() {
                        if let Err(err) = update::open_url(&release.page_url) { self.error = Some(err); }
                    }
                });
            }
            #[cfg(windows)] self.windows_options(ui, colors);
            ui.horizontal(|ui| { ui.label(self.t("theme")); let mut id = self.config.theme_id.clone(); let themes = self.themes.clone(); egui::ComboBox::from_id_salt("theme").selected_text(self.t(&theme::by_id(&themes, &id).name_key)).show_ui(ui, |ui| { for theme in &themes { ui.selectable_value(&mut id, theme.id.clone(), self.t(&theme.name_key)); } }); if id != self.config.theme_id { self.config.theme_id = id; self.egg_clicks = 0; self.push(); } });
            ui.horizontal(|ui| { ui.label(self.t("language")); let mut locale = self.config.locale.clone(); let locales = self.i18n.locales(); let current = if locale.is_empty() { format!("{} Â· {}", self.t("language.system"), self.i18n.language_name(self.i18n.locale())) } else { self.i18n.language_name(&locale) }; egui::ComboBox::from_id_salt("language").selected_text(current).show_ui(ui, |ui| { ui.selectable_value(&mut locale, String::new(), self.t("language.system")); for id in &locales { ui.selectable_value(&mut locale, id.clone(), self.i18n.language_name(id)); } }); if locale != self.config.locale { self.config.locale = locale; if self.config.locale.is_empty() { self.i18n.set_locale(""); } else { self.i18n.set_locale(&self.config.locale); } self.push(); } });
        });
    }

    #[cfg(windows)]
    fn windows_options(&mut self, ui: &mut Ui, colors: &Colors) {
        let mut silence = self.config.silence_apps;
        if ui.checkbox(&mut silence, self.t("windows.silence")).changed() { self.config.silence_apps = silence; self.config.silence_chosen = true; self.push(); }
        let make_default = self.config.windows_make_default;
        if ui.button(self.t(if make_default { "windows.default.on" } else { "windows.default" })).clicked() { self.config.windows_make_default = !make_default; if self.config.windows_make_default { self.config.output_chosen = true; } self.push(); }
        ui.label(RichText::new(self.t("windows.default.hint")).size(12.0).color(colors.text_muted));
        self.endpoint_combo(ui, "windows-mic", &self.t("windows.mic_cable"), &self.t("windows.mic_cable.none"), false);
    }

    #[cfg(windows)]
    fn endpoint_combo(&mut self, ui: &mut Ui, salt: &str, label: &str, none: &str, park: bool) {
        let devices = if park { self.snap.outputs.clone() } else { self.snap.outputs.iter().filter(|d| boombox_backend::looks_like_user_cable(&d.description)).cloned().collect() };
        let configured = if park { self.config.windows_park_device.clone() } else { self.config.windows_mic_cable.clone() };
        let current = if devices.iter().any(|d| d.name == configured) { configured.clone() } else { String::new() };
        let shown = devices.iter().find(|d| d.name == current).map(|d| d.description.clone()).unwrap_or_else(|| none.to_string());
        let mut choice = current;
        ui.horizontal(|ui| { ui.label(label); egui::ComboBox::from_id_salt(salt).selected_text(shown).show_ui(ui, |ui| { ui.selectable_value(&mut choice, String::new(), none); for d in &devices { ui.selectable_value(&mut choice, d.name.clone(), d.description.clone()); } }); });
        if choice != configured { if park { self.config.windows_park_device = choice; } else { self.config.windows_mic_cable = choice; } self.push(); }
    }

    fn device_combo(&mut self, ui: &mut Ui, output: bool) {
        let (devices, current) = if output { (self.snap.outputs.clone(), self.config.output_device.clone()) } else { (self.snap.inputs.clone(), self.config.input_device.clone()) };
        let label = devices.iter().find(|d| d.name == current).map(|d| d.description.clone()).unwrap_or_else(|| self.t("device.default"));
        let mut choice = current.clone();
        egui::ComboBox::from_id_salt(if output { "output" } else { "input" }).selected_text(label).show_ui(ui, |ui| { ui.selectable_value(&mut choice, String::new(), self.t("device.default")); for d in &devices { ui.selectable_value(&mut choice, d.name.clone(), d.description.clone()); } });
        if choice != current {
            if output { self.config.output_device = choice; self.config.output_chosen = true; }
            else { let detected = devices.iter().find(|d| d.name == choice).map(|d| MicType::detect(&d.description)).unwrap_or(MicType::Unknown); self.config.input_device = choice; if self.config.mic.mic_type == MicType::Unknown && detected != MicType::Unknown { self.config.mic.mic_type = detected; } }
            self.push();
        }
    }

    /// Change page. The EQ page keeps the channel it is editing in `self.eq`;
    /// leaving the page clears it, or the floating EQ window would open
    /// with that channel the moment you click away.
    fn go_to(&mut self, page: NavPage) {
        if self.nav == NavPage::Eq && page != NavPage::Eq {
            self.eq = None;
        }
        self.nav = page;
    }

    fn eq_window(&mut self, ctx: &egui::Context, colors: &Colors) {
        if self.nav == NavPage::Eq { return; }
        let Some(edit) = self.eq.clone() else { return; };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.eq = None;
            return;
        }
        let mut open = true;
        egui::Window::new(self.t("eq.title"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .show(ctx, |ui| { self.eq_inline(ui, colors, edit); });
        if !open { self.eq = None; }
    }

    /// Pin a program that is not playing yet. Windows has no built-in file
    /// picker in this build, so the dialog takes an .exe name and offers the
    /// games the launcher scan found.
    fn add_app_window(&mut self, ctx: &egui::Context, colors: &Colors) {
        let Some(target) = self.add_app else { return; };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.add_app = None;
            return;
        }
        let channel_key =
            ["channel.game", "channel.chat", "channel.media", "channel.aux"][target.min(3)];
        let title = self.t("apps.add.title").replace("{channel}", &self.t(channel_key));
        let hint = self.t("apps.add.hint");
        let detected = self.t("apps.add.detected");
        let add = self.t("apps.add.button");
        let cancel = self.t("apps.add.cancel");
        let games = self.config.known_games.clone();
        let mut text = self.add_app_text.clone();
        let mut chosen: Option<String> = None;
        let mut closed = false;
        let mut open = true;
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(380.0)
            .show(ctx, |ui| {
                ui.label(RichText::new(&hint).size(12.5).color(colors.text_muted));
                ui.add_space(6.0);
                let response = ui.add(
                    egui::TextEdit::singleline(&mut text)
                        .hint_text("elitedangerous64.exe")
                        .desired_width(f32::INFINITY),
                );
                // Take focus when the dialog opens, then leave it alone so a
                // suggestion or button can be clicked.
                if text.is_empty() {
                    response.request_focus();
                }
                let key = app_key_from_input(&text);
                let valid = key.len() > 4;
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && valid {
                    chosen = Some(key.clone());
                }
                if target == 0 && !games.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new(&detected).size(12.0).strong());
                    egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                        for game in &games {
                            if ui.selectable_label(false, game).clicked() {
                                text = game.clone();
                            }
                        }
                    });
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(valid, egui::Button::new(&add)).clicked() {
                        chosen = Some(key.clone());
                    }
                    if ui.button(&cancel).clicked() {
                        closed = true;
                    }
                });
            });
        if let Some(key) = chosen {
            let label = app_label_from_key(&key);
            if let Some(target) = RouteTarget::from_index(target) {
                self.move_app(&key, &label, target);
            }
            self.add_app = None;
            self.add_app_text.clear();
        } else {
            self.add_app_text = text;
            if !open || closed {
                self.add_app = None;
            }
        }
    }

    fn egg_layer(&self, ctx: &egui::Context, colors: &Colors) {
        let Some(until) = self.egg_until else { return; };
        if Instant::now() > until { return; }
        let theme = self.theme().clone();
        let caption = self.t(&theme.egg.caption_key);
        egui::Area::new(egui::Id::new("egg")).anchor(egui::Align2::LEFT_TOP, egui::vec2(18.0, 64.0)).show(ctx, |ui| {
            Frame::new().fill(colors.panel).corner_radius(CornerRadius::same(14)).inner_margin(12.0).stroke(Stroke::new(1.0_f32, colors.hairline)).show(ui, |ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(180.0, 110.0), Sense::hover());
                paint_egg(ui, rect, &theme, colors);
                ui.label(RichText::new(caption).color(colors.text));
            });
        });
    }

    fn mic_choice(&mut self, ui: &mut Ui, colors: &Colors, app: &boombox_engine::LiveApp) {
        let app_name = app.label.clone();
        ui.label(RichText::new(self.t("mic.who").replace("{app}", &app_name)).strong());
        let current = self.config.mic_cleaner_for(&app.match_key).to_string();
        let mut choice = current.clone();
        ui.radio_value(&mut choice, "app".to_string(), self.t("mic.who.app").replace("{app}", &app_name));
        ui.radio_value(&mut choice, "boombox".to_string(), self.t("mic.who.boombox"));
        if choice != current {
            self.config.set_mic_cleaner(&app.match_key, &app_name, &choice);
            if choice == "boombox" && self.config.mic.voice.mode == VoiceMode::Microphone && !self.config.mic.voice.denoise { self.config.mic.voice.denoise = true; self.config.mic.compressor = boombox_dsp::CompressorParams::clean(); self.config.mic.highpass = true; }
            // The app will listen to the cable, so make sure Boom-Box writes to it.
            #[cfg(windows)]
            if choice == "boombox" && !self.snap.outputs.iter().any(|d| d.name == self.config.windows_mic_cable) {
                if let Some(cable) = self.snap.outputs.iter().find(|d| boombox_backend::looks_like_user_cable(&d.description)) { self.config.windows_mic_cable = cable.name.clone(); }
            }
            self.push();
        }
        if choice == "boombox" { let steps = self.t(mic_steps_key(&app.match_key)); ui.label(RichText::new(steps.clone()).size(13.0).color(colors.text)); ui.horizontal(|ui| { if ui.button(self.t("mic.copy")).clicked() { ui.ctx().copy_text(steps); } }); let status = self.mic_check_line(app); ui.label(RichText::new(status.1).color(if status.0 { colors.ok } else { colors.warning })); }
    }

    fn mic_check_line(&self, app: &boombox_engine::LiveApp) -> (bool, String) {
        let name = &app.label;
        if app.capture_input.is_empty() { return (false, self.t("mic.check.unknown").replace("{app}", name)); }
        let cable = self.snap.outputs.iter().find(|d| d.name == self.config.windows_mic_cable).map(|d| d.description.clone()).unwrap_or_default();
        if uses_boombox_mic(&app.capture_input, &cable) { (true, self.t("mic.check.ok").replace("{app}", name).replace("{device}", &app.capture_input)) } else { (false, self.t("mic.check.other").replace("{app}", name).replace("{device}", &app.capture_input)) }
    }

    fn move_app(&mut self, key: &str, label: &str, target: RouteTarget) { self.config.upsert_pin(key, label, target); self.push(); }

    fn enrollment_window(&mut self, ctx: &egui::Context, colors: &Colors) {
        if !self.enroll_open { return; }
        let mut open = true;
        egui::Window::new("Enroll my voice")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(480.0);
                match self.enroll_stage {
                    EnrollStage::Intro => {
                        ui.label(RichText::new("Guided voice enrollment").size(16.0).strong());
                        ui.add_space(6.0);
                        ui.label("My voice keeps your voice and turns other people in the room down. The noise model adds about 40 ms of delay; the voice check adds none.");
                        ui.add_space(4.0);
                        ui.label("We will check your microphone, count down, then record about 12 seconds of you reading aloud. Pauses do not count, so take your time.");
                        ui.add_space(4.0);
                        ui.label("The voice models run only while My voice is selected. Your voice profile is stored on this computer and never uploaded.");
                        ui.add_space(4.0);
                        ui.label(RichText::new("Someone talking at the same time as you can be turned down, but not removed completely.").color(colors.text_muted));
                        ui.add_space(8.0);
                        if ui.button("Start microphone check").clicked() {
                            self.enroll_stage = EnrollStage::Check;
                        }
                        if ui.button("Cancel").clicked() { open = false; }
                    }
                    EnrollStage::Check => {
                        ui.label(RichText::new("Step 1 — microphone check").size(16.0).strong());
                        ui.add_space(6.0);
                        ui.label("Talk normally. The meter should move clearly when you speak.");
                        db_meter(ui, "Raw mic", self.snap.mic_in_rms, self.snap.mic_in_peak, colors.mic, colors, self.meter_floor_db);
                        let ready = self.snap.mic_in_peak > 0.01;
                        ui.label(RichText::new(if ready {
                            "Good input level detected."
                        } else {
                            "No clear signal yet. Move closer, speak up, or choose another microphone."
                        }).size(12.0).color(if ready { colors.ok } else { colors.warning }));
                        ui.add_space(8.0);
                        if ui.add_enabled(ready, egui::Button::new("Continue to countdown")).clicked() {
                            self.enroll_countdown = Some(Instant::now() + Duration::from_secs(3));
                            self.enroll_stage = EnrollStage::Countdown;
                        }
                        if ui.button("Cancel").clicked() { open = false; }
                        ctx.request_repaint();
                    }
                    EnrollStage::Countdown => {
                        let remaining = self.enroll_countdown.map(|until| until.saturating_duration_since(Instant::now()).as_secs_f32()).unwrap_or(0.0);
                        let label = if remaining > 2.0 { "3" } else if remaining > 1.0 { "2" } else if remaining > 0.0 { "1" } else { "Speak now" };
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new(label).size(48.0).strong().color(colors.accent));
                            ui.label("Relax and speak naturally when it says speak now.");
                        });
                        if remaining <= 0.0 {
                            if let Some(session) = &self.session { session.start_target_enrollment(); }
                            self.enroll_stage = EnrollStage::Recording;
                        }
                        if ui.button("Cancel").clicked() { open = false; }
                        ctx.request_repaint();
                    }
                    EnrollStage::Recording => {
                        ui.label(RichText::new("Step 2 — recording").size(16.0).strong());
                        ui.add_space(6.0);
                        ui.label("Read this aloud at your normal volume and pace, with the microphone where it usually is. If you reach the end, start again from the top.");
                        ui.add_space(4.0);
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.label(RichText::new("The quick brown fox jumps over the lazy dog. Seven bright lanterns floated above the quiet harbor while a small crew packed boxes of warm bread, green apples, and fresh coffee. Nobody hurried, and everyone agreed that the morning felt unusually calm. Please call me back when you have finished checking the schedule for Thursday.").size(14.0));
                        });
                        db_meter(ui, "Raw mic", self.snap.mic_in_rms, self.snap.mic_in_peak, colors.mic, colors, self.meter_floor_db);
                        ui.add_space(4.0);
                        let needed = self.snap.enroll_needed_ms.max(1) as f32;
                        let heard = (self.snap.enroll_speech_ms as f32).min(needed);
                        let progress = if self.snap.enroll_checking { 1.0 } else { heard / needed };
                        let text = if self.snap.enroll_checking {
                            "Building your voice profile…".to_string()
                        } else {
                            format!("{:.0} of {:.0} seconds of speech", heard / 1000.0, needed / 1000.0)
                        };
                        ui.add(egui::ProgressBar::new(progress).text(text));
                        ui.label(RichText::new(&self.snap.target_status).size(12.0).color(colors.text_muted));
                        ui.add_space(8.0);
                        if ui.button("Cancel enrollment").clicked() {
                            if let Some(session) = &self.session { session.cancel_target_enrollment(); }
                            self.enroll_stage = EnrollStage::Intro;
                        }
                        ctx.request_repaint();
                    }
                    EnrollStage::Result => {
                        if let Some(err) = &self.enroll_error {
                            ui.label(RichText::new("Enrollment did not finish").size(16.0).strong().color(colors.danger));
                            ui.add_space(6.0);
                            ui.label(err);
                            ui.label("Your previous voice profile and mode were left unchanged.");
                        } else {
                            ui.label(RichText::new("Voice profile ready").size(16.0).strong().color(colors.ok));
                            ui.add_space(6.0);
                            ui.label("My voice is ready. Voice Lock starts in a moment: watch the Match bar on the mic panel while you talk.");
                            ui.label("You can change the voice mode at any time without deleting this profile.");
                        }
                        ui.add_space(8.0);
                        if ui.button("Retry enrollment").clicked() {
                            self.enroll_stage = EnrollStage::Check;
                            self.enroll_error = None;
                            self.enroll_countdown = None;
                        }
                        if ui.button("Done").clicked() { open = false; }
                    }
                }
            });
        if !open { self.enroll_open = false; }
    }

    fn wizard(&mut self, ctx: &egui::Context, colors: &Colors) {
        if self.config.setup_done { return; }
        let mut open = true;
        egui::Window::new(self.t("wizard.title")).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            ui.set_min_width(420.0);
            ui.label(RichText::new(self.t("wizard.intro")).size(14.0).color(colors.text_muted));
            ui.add_space(8.0);
            match self.wizard_step {
                0 => { ui.label(RichText::new(self.t("wizard.headphones")).size(16.0).strong()); self.device_combo(ui, true); }
                1 => { ui.label(RichText::new(self.t("wizard.mic")).size(16.0).strong()); self.device_combo(ui, false); }
                2 => { ui.label(RichText::new(self.t("wizard.sink")).size(16.0).strong()); self.sink_combo(ui, "wizard-sink"); }
                _ => { ui.label(RichText::new(self.t("wizard.apps")).size(16.0).strong()); let chat = self.apps_on(1); if let Some(app) = chat.first().cloned() { self.mic_choice(ui, colors, &app); } else { ui.label(self.t("mic.who.generic")); } }
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if self.wizard_step > 0 && ui.button(self.t("wizard.back")).clicked() { self.wizard_step -= 1; }
                if self.wizard_step < 3 { if ui.button(self.t("wizard.next")).clicked() { self.wizard_step += 1; } } else if ui.button(self.t("wizard.done")).clicked() { self.config.setup_done = true; self.push(); open = false; }
                if ui.button(self.t("wizard.skip")).clicked() { self.config.setup_done = true; self.push(); open = false; }
            });
        });
        let _ = open;
    }

    fn sink_combo(&mut self, ui: &mut Ui, salt: &str) {
        let devices = self.snap.outputs.clone();
        let current = self.config.windows_park_device.clone();
        let shown = devices.iter().find(|d| d.name == current).map(|d| d.description.clone()).unwrap_or_else(|| self.t("sink.none"));
        let mut choice = current.clone();
        ui.horizontal(|ui| { ui.label(self.t("sink")); egui::ComboBox::from_id_salt(salt).selected_text(shown).show_ui(ui, |ui| { ui.selectable_value(&mut choice, String::new(), self.t("sink.none")); for d in &devices { ui.selectable_value(&mut choice, d.name.clone(), d.description.clone()); } }); });
        if choice != current { self.config.windows_park_device = choice; self.config.sink_chosen = true; self.push(); }
    }

    fn apply_device_defaults(&mut self) {
        if self.defaults_applied || self.snap.outputs.is_empty() { return; }
        self.prefer_game_headphones();
        // Never auto-select a silent sink. That legacy path mutes apps and
        // made browser/game audio disappear when process loopback supplied
        // silence. The person must choose a sink explicitly now.
        self.defaults_applied = true; self.push();
    }

    fn target_label(&self, target: RouteTarget) -> String {
        match target { RouteTarget::Game => self.t("channel.game"), RouteTarget::Chat => self.t("channel.chat"), RouteTarget::Media => self.t("channel.media"), RouteTarget::Aux => self.t("channel.aux"), RouteTarget::Direct => self.t("route.direct") }
    }

    fn follow_windows_defaults(&mut self) {
        if !self.config.windows_make_default {
            let had_saved = !self.config.saved_console.is_empty() || !self.config.saved_multimedia.is_empty() || !self.config.saved_comms_playback.is_empty() || !self.config.saved_comms_capture.is_empty() || !self.config.saved_capture.is_empty();
            if had_saved && self.snap.saved_console.is_empty() && self.snap.saved_multimedia.is_empty() { self.config.saved_console.clear(); self.config.saved_multimedia.clear(); self.config.saved_comms_playback.clear(); self.config.saved_comms_capture.clear(); self.config.saved_capture.clear(); self.dirty = Some(Instant::now()); }
            return;
        }
        let changed = self.snap.saved_console != self.config.saved_console || self.snap.saved_multimedia != self.config.saved_multimedia || self.snap.saved_comms_playback != self.config.saved_comms_playback || self.snap.saved_comms_capture != self.config.saved_comms_capture || self.snap.saved_capture != self.config.saved_capture;
        if changed && (!self.snap.saved_console.is_empty() || !self.snap.saved_multimedia.is_empty()) { self.config.saved_console = self.snap.saved_console.clone(); self.config.saved_multimedia = self.snap.saved_multimedia.clone(); self.config.saved_comms_playback = self.snap.saved_comms_playback.clone(); self.config.saved_comms_capture = self.snap.saved_comms_capture.clone(); self.config.saved_capture = self.snap.saved_capture.clone(); self.dirty = Some(Instant::now()); }
    }

    fn prefer_game_headphones(&mut self) {
        if self.config.output_chosen || self.snap.outputs.is_empty() { return; }
        let current = self.snap.outputs.iter().find(|d| d.name == self.config.output_device);
        let current_is_voice = current.map(|d| is_voice_name(&d.description)).unwrap_or(self.config.output_device.is_empty());
        let Some(game) = self.snap.outputs.iter().find(|d| is_game_name(&d.description)) else { return; };
        if current_is_voice && game.name != self.config.output_device { self.config.output_device = game.name.clone(); self.config.output_chosen = true; self.push(); }
    }
}

/// A page title with one plain line under it saying what the page is for.
fn page_header(ui: &mut Ui, colors: &Colors, title: &str, about: &str) {
    ui.label(RichText::new(title).size(20.0).strong().color(colors.text));
    ui.label(RichText::new(about).size(12.5).color(colors.text_muted));
    ui.add_space(10.0);
}

/// Wide enough for the longest page name under its icon.
const RAIL_WIDTH: f32 = 76.0;

/// The app's mark: a small boom box, two speakers and a handle.
fn draw_boombox_mark(p: &egui::Painter, c: Pos2, color: Color32, accent: Color32) {
    let body = Rect::from_center_size(Pos2::new(c.x, c.y + 2.0), Vec2::new(30.0, 17.0));
    let s = Stroke::new(1.5_f32, color);
    p.rect_stroke(body, CornerRadius::same(3), s, egui::StrokeKind::Middle);
    // Handle.
    p.line_segment([Pos2::new(body.left() + 7.0, body.top()), Pos2::new(body.left() + 9.0, body.top() - 5.0)], s);
    p.line_segment([Pos2::new(body.left() + 9.0, body.top() - 5.0), Pos2::new(body.right() - 9.0, body.top() - 5.0)], s);
    p.line_segment([Pos2::new(body.right() - 9.0, body.top() - 5.0), Pos2::new(body.right() - 7.0, body.top())], s);
    // Speakers.
    for dx in [-8.0_f32, 8.0] {
        let center = Pos2::new(c.x + dx, body.center().y);
        p.circle_stroke(center, 5.0, s);
        p.circle_filled(center, 1.8, accent);
    }
}

fn draw_nav_icon(p: &egui::Painter, c: Pos2, kind: usize, color: Color32) {
    let s = Stroke::new(1.5_f32, color);
    match kind {
        0 => { // mixer
            for dx in [-7.0_f32, -2.0, 3.0, 8.0] {
                let x = c.x + dx - 1.5;
                p.line_segment([Pos2::new(x, c.y-8.0), Pos2::new(x, c.y+8.0)], Stroke::new(1.2_f32, color.gamma_multiply(0.5)));
                let y = c.y + match dx as i32 { -7 => 2.0, -2 => -3.0, 3 => 4.0, _ => -1.0 };
                p.rect_filled(Rect::from_center_size(Pos2::new(x,y), Vec2::new(4.0,3.0)), CornerRadius::same(1), color);
            }
        }
        1 => { // eq
            p.line_segment([Pos2::new(c.x-8.0,c.y), Pos2::new(c.x+8.0,c.y)], Stroke::new(1.0_f32, color.gamma_multiply(0.4)));
            let pts=[Pos2::new(c.x-8.0,c.y+2.0),Pos2::new(c.x-3.0,c.y-5.0),Pos2::new(c.x+2.0,c.y+4.0),Pos2::new(c.x+8.0,c.y-3.0)];
            p.add(egui::Shape::line(pts.to_vec(), Stroke::new(1.5_f32, color)));
        }
        2 => { // routing
            p.circle_stroke(Pos2::new(c.x-6.0,c.y-4.0), 2.5, s); p.circle_stroke(Pos2::new(c.x-6.0,c.y+5.0), 2.5, s);
            p.circle_stroke(Pos2::new(c.x+7.0,c.y), 2.5, s);
            p.line_segment([Pos2::new(c.x-3.5,c.y-3.0), Pos2::new(c.x+4.5,c.y-0.5)], s);
            p.line_segment([Pos2::new(c.x-3.5,c.y+4.0), Pos2::new(c.x+4.5,c.y+0.5)], s);
        }
        4 => { // diagnostics
            p.line_segment([Pos2::new(c.x-8.0,c.y+6.0), Pos2::new(c.x-2.0,c.y-1.0)], s);
            p.line_segment([Pos2::new(c.x-2.0,c.y-1.0), Pos2::new(c.x+2.0,c.y+3.0)], s);
            p.line_segment([Pos2::new(c.x+2.0,c.y+3.0), Pos2::new(c.x+8.0,c.y-6.0)], Stroke::new(2.0_f32, color));
        }
        _ => { // settings
            p.circle_stroke(c, 3.5, s);
            for i in 0..6 { let a=(i as f32)*std::f32::consts::TAU/6.0; let p1=Pos2::new(c.x+a.cos()*5.5,c.y+a.sin()*5.5); let p2=Pos2::new(c.x+a.cos()*8.0,c.y+a.sin()*8.0); p.line_segment([p1,p2], Stroke::new(2.0_f32,color)); }
        }
    }
}

fn strip_header(ui: &mut Ui, colors: &Colors, accent: Color32, title: &str, readout: &str) {
    ui.horizontal(|ui| {
        let (dot, _) = ui.allocate_exact_size(Vec2::new(6.0, 12.0), Sense::hover());
        ui.painter().circle_filled(Pos2::new(dot.left()+3.0, dot.center().y), 3.0, accent);
        ui.add_space(2.0);
        ui.label(RichText::new(title).size(11.0).strong().color(colors.text).extra_letter_spacing(0.8));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(readout).size(11.0).color(colors.text_muted));
        });
    });
}

fn single_fader(ui: &mut Ui, colors: &Colors, accent: Color32, value: &mut f32, level: f32, max: f32) -> bool {
    let desired = Vec2::new(ui.available_width().max(60.0), 220.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click_and_drag());
    let meter_w = 6.0;
    let fader_x = rect.left() + 18.0;
    let fader_w = (rect.width() - 36.0).clamp(10.0, 18.0);
    let track = Rect::from_min_max(Pos2::new(fader_x, rect.top()+6.0), Pos2::new(fader_x+fader_w, rect.bottom()-6.0));
    ui.painter().rect_filled(track, CornerRadius::same(4), colors.bg);
    let meter_rect = Rect::from_min_max(Pos2::new(rect.right()-meter_w-4.0, track.top()), Pos2::new(rect.right()-4.0, track.bottom()));
    ui.painter().rect_filled(meter_rect, CornerRadius::same(2), colors.bg);
    let lvl = level.clamp(0.0, 1.0);
    let lit_h = meter_rect.height() * lvl;
    let lit = Rect::from_min_max(Pos2::new(meter_rect.left(), meter_rect.bottom()-lit_h), meter_rect.right_bottom());
    let meter_color = if lvl > 0.92 { colors.danger } else if lvl > 0.75 { colors.warning } else { colors.ok };
    ui.painter().rect_filled(lit, CornerRadius::same(2), meter_color);
    let t = (*value / max).clamp(0.0, 1.0);
    let fill = Rect::from_min_max(Pos2::new(track.left(), track.bottom() - track.height()*t), track.right_bottom());
    ui.painter().rect_filled(fill, CornerRadius::same(4), accent.gamma_multiply(0.35));
    let knob_y = track.bottom() - track.height()*t;
    let knob = Rect::from_center_size(Pos2::new(track.center().x, knob_y), Vec2::new(fader_w+10.0, 8.0));
    ui.painter().rect_filled(knob, CornerRadius::same(3), accent);
    let mut changed = false;
    if resp.dragged() || resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let nt = ((track.bottom() - pos.y) / track.height()).clamp(0.0, 1.0);
            *value = nt * max;
            changed = true;
        }
    }
    changed
}

/// Two faders side by side: left is what you hear, right is the stream
/// level. When `stream_on` is false the right fader is drawn faded; it can
/// still be set, so the level is ready when the source is put on stream.
fn dual_fader(ui: &mut Ui, colors: &Colors, accent: Color32, personal: &mut f32, stream: &mut f32, stream_on: bool, level: f32, max: f32) -> bool {
    let desired = Vec2::new(ui.available_width().max(70.0), 220.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click_and_drag());
    let meter_w = 6.0;
    let gap = 8.0;
    let fader_w = 12.0;
    let left_x = rect.left() + 10.0;
    let right_x = left_x + fader_w + gap;
    let track1 = Rect::from_min_max(Pos2::new(left_x, rect.top()+6.0), Pos2::new(left_x+fader_w, rect.bottom()-6.0));
    let track2 = Rect::from_min_max(Pos2::new(right_x, rect.top()+6.0), Pos2::new(right_x+fader_w, rect.bottom()-6.0));
    for track in [track1, track2] { ui.painter().rect_filled(track, CornerRadius::same(4), colors.bg); }
    let meter_rect = Rect::from_min_max(Pos2::new(rect.right()-meter_w-4.0, track1.top()), Pos2::new(rect.right()-4.0, track1.bottom()));
    ui.painter().rect_filled(meter_rect, CornerRadius::same(2), colors.bg);
    let lvl = level.clamp(0.0, 1.0);
    let lit = Rect::from_min_max(Pos2::new(meter_rect.left(), meter_rect.bottom()-meter_rect.height()*lvl), meter_rect.right_bottom());
    let meter_color = if lvl > 0.92 { colors.danger } else if lvl > 0.75 { colors.warning } else { colors.ok };
    ui.painter().rect_filled(lit, CornerRadius::same(2), meter_color);
    let vals = [*personal, *stream];
    let stream_col = if stream_on { colors.ok } else { colors.text_muted.gamma_multiply(0.5) };
    let cols = [accent, stream_col];
    let tracks = [track1, track2];
    for i in 0..2 {
        let t = (vals[i] / max).clamp(0.0, 1.0);
        let track = tracks[i];
        let fill = Rect::from_min_max(Pos2::new(track.left(), track.bottom() - track.height()*t), track.right_bottom());
        ui.painter().rect_filled(fill, CornerRadius::same(4), cols[i].gamma_multiply(0.35));
        let knob_y = track.bottom() - track.height()*t;
        let knob = Rect::from_center_size(Pos2::new(track.center().x, knob_y), Vec2::new(fader_w+8.0, 7.0));
        ui.painter().rect_filled(knob, CornerRadius::same(3), cols[i]);
    }
    let mut changed = false;
    if resp.dragged() || resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let (target, track) = if pos.x < track2.center().x { (&mut *personal, track1) } else { (&mut *stream, track2) };
            let nt = ((track.bottom() - pos.y) / track.height()).clamp(0.0, 1.0);
            *target = nt * max;
            changed = true;
        }
    }
    changed
}

/// Names the two faders of a `dual_fader`, in their colours, under them.
fn fader_legend(ui: &mut Ui, colors: &Colors, left: &str, right: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new(left).size(10.5).color(colors.text_muted));
        ui.label(RichText::new(right).size(10.5).color(colors.ok));
    });
}

/// "elitedangerous64.exe" from a name, a path, or a name with no extension.
fn app_key_from_input(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let file = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    let mut key = file.to_ascii_lowercase();
    if !key.ends_with(".exe") {
        key.push_str(".exe");
    }
    key
}

/// A readable label for a pin. "elitedangerous64.exe" becomes "Elitedangerous64".
fn app_label_from_key(key: &str) -> String {
    let stem = key.strip_suffix(".exe").unwrap_or(key);
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => key.to_string(),
    }
}

fn ghost_toggle_button(ui: &mut Ui, colors: &Colors, label: &str, active: bool, active_color: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(34.0, 24.0), Sense::click());
    let bg = if active { active_color.gamma_multiply(0.18) } else { Color32::TRANSPARENT };
    let stroke = if active { Stroke::new(1.0_f32, active_color.gamma_multiply(0.55)) } else { Stroke::new(1.0_f32, colors.hairline.gamma_multiply(0.6)) };
    let fg = if active { active_color } else { colors.text_muted };
    ui.painter().rect_filled(rect, CornerRadius::same(6), bg);
    ui.painter().rect_stroke(rect, CornerRadius::same(6), stroke, egui::StrokeKind::Inside);
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::proportional(10.5), fg);
    if resp.hovered() && !active {
        ui.painter().rect_filled(rect, CornerRadius::same(6), Color32::from_rgba_unmultiplied(255,255,255,8));
    }
    resp
}

fn app_pill(ui: &mut Ui, colors: &Colors, label: &str, color: Color32) {
    Frame::new().fill(colors.panel).corner_radius(CornerRadius::same(6)).inner_margin(egui::Margin::symmetric(6, 3)).show(ui, |ui| {
        ui.horizontal(|ui| {
            let (dot, _) = ui.allocate_exact_size(Vec2::splat(6.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 3.0, color);
            ui.label(RichText::new(truncate(label, 14)).size(11.0).color(colors.text));
        });
    });
}

fn chatmix_crossfader(ui: &mut Ui, colors: &Colors, balance: &mut f32) -> bool {
    let desired = Vec2::new(ui.available_width().clamp(120.0, 420.0), 24.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click_and_drag());
    ui.painter().rect_filled(rect, CornerRadius::same(6), colors.bg);
    let mid = rect.center().x;
    let t = (*balance).clamp(-1.0, 1.0);
    let knob_x = mid + t * (rect.width() / 2.0 - 8.0);
    let left_fill = Rect::from_min_max(Pos2::new(knob_x.min(mid), rect.top()+4.0), Pos2::new(mid, rect.bottom()-4.0));
    let right_fill = Rect::from_min_max(Pos2::new(mid, rect.top()+4.0), Pos2::new(knob_x.max(mid), rect.bottom()-4.0));
    ui.painter().rect_filled(left_fill, CornerRadius::same(3), colors.game.gamma_multiply(0.45));
    ui.painter().rect_filled(right_fill, CornerRadius::same(3), colors.chat.gamma_multiply(0.45));
    ui.painter().rect_filled(Rect::from_center_size(Pos2::new(knob_x, rect.center().y), Vec2::new(10.0, 18.0)), CornerRadius::same(4), colors.text);
    let mut changed = false;
    if resp.dragged() || resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            *balance = ((pos.x - mid) / (rect.width()/2.0 - 8.0)).clamp(-1.0, 1.0);
            changed = true;
        }
    }
    changed
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { let mut out: String = s.chars().take(max.saturating_sub(1)).collect(); out.push_str("..."); out }
}

fn targets() -> [RouteTarget; 5] {
    [RouteTarget::Game, RouteTarget::Chat, RouteTarget::Media, RouteTarget::Aux, RouteTarget::Direct]
}

fn dedupe_apps(apps: Vec<boombox_engine::LiveApp>) -> Vec<boombox_engine::LiveApp> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for app in apps { if seen.insert(app.match_key.clone()) { out.push(app); } }
    out
}

fn banner(ui: &mut Ui, color: Color32, text: &str) {
    Frame::new().fill(color.gamma_multiply(0.12)).corner_radius(CornerRadius::same(6)).inner_margin(6.0).show(ui, |ui| {
        ui.label(RichText::new(text).size(12.0).color(color));
    });
}

fn format_dbfs(linear: f32) -> String {
    if linear <= 1.0e-6 {
        "-inf".into()
    } else {
        format!("{:.1}", 20.0 * linear.log10())
    }
}

fn db_norm(linear: f32, floor_db: f32) -> f32 {
    if linear <= 1.0e-6 {
        return 0.0;
    }
    ((20.0 * linear.log10() - floor_db) / -floor_db).clamp(0.0, 1.0)
}

/// A titled card on the Diagnostics page.
fn diag_card(ui: &mut Ui, colors: &Colors, title: &str, accent: Color32, body: impl FnOnce(&mut Ui)) {
    Frame::new().fill(colors.bg_elevated).corner_radius(CornerRadius::same(12)).inner_margin(14.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).size(14.0).strong().color(accent));
        ui.add_space(6.0);
        body(ui);
    });
    ui.add_space(10.0);
}

/// One level: a name, a bar across the card and a single number. `ghost`
/// draws a faint bar behind it (a channel's level before its volume).
fn level_row(ui: &mut Ui, colors: &Colors, label: &str, level: f32, peak: f32, ghost: Option<f32>, color: Color32, floor_db: f32) {
    // Meter ballistics, in dB: rise in about 60 ms, fall in about 350 ms, and
    // the peak tick holds for a second, then drops 20 dB a second.
    let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.1);
    let id = ui.id().with(("level_row", label));
    let (mut shown, mut ghost_shown, mut held, mut held_for) =
        ui.data(|d| d.get_temp::<(f32, f32, f32, f32)>(id)).unwrap_or((-120.0, -120.0, -120.0, 0.0));
    let ease = |shown: &mut f32, target: f32| {
        let tau = if target > *shown { 0.06 } else { 0.35 };
        *shown += (target - *shown) * (1.0 - (-dt / tau).exp());
    };
    let to_db = |v: f32| 20.0 * v.max(1.0e-6).log10();
    ease(&mut shown, to_db(level));
    ease(&mut ghost_shown, to_db(ghost.unwrap_or(0.0)));
    let peak_db = to_db(peak).max(shown);
    if peak_db >= held {
        held = peak_db;
        held_for = 0.0;
    } else {
        held_for += dt;
        if held_for > 1.0 {
            held = (held - 20.0 * dt).max(peak_db);
        }
    }
    ui.data_mut(|d| d.insert_temp(id, (shown, ghost_shown, held, held_for)));
    let from_db = |db: f32| 10f32.powf(db / 20.0);
    let level = from_db(shown);
    let peak = from_db(held);
    let ghost = ghost.map(|_| from_db(ghost_shown));
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(Vec2::new(110.0, 18.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.label(RichText::new(label).size(12.5).color(colors.text));
        });
        let width = (ui.available_width() - 64.0).max(80.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 8.0), Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(4), colors.bg);
        let bar = |value: f32| Rect::from_min_size(rect.min, Vec2::new(rect.width() * db_norm(value, floor_db), rect.height()));
        if let Some(ghost) = ghost {
            painter.rect_filled(bar(ghost), CornerRadius::same(4), color.gamma_multiply(0.3));
        }
        let lit = if peak > 0.99 { colors.danger } else if peak > 0.89 { colors.warning } else { color };
        painter.rect_filled(bar(level), CornerRadius::same(4), lit);
        if peak > level {
            let x = rect.left() + rect.width() * db_norm(peak, floor_db);
            painter.line_segment([Pos2::new(x, rect.top() - 1.0), Pos2::new(x, rect.bottom() + 1.0)], Stroke::new(1.5_f32, colors.text));
        }
        let text = if 20.0 * level.max(1.0e-9).log10() < floor_db { "—".to_string() } else { format!("{:.0} dB", 20.0 * level.log10()) };
        ui.label(RichText::new(text).size(12.0).monospace().color(colors.text_muted));
    });
}

fn db_meter(ui: &mut Ui, label: &str, rms: f32, peak: f32, color: Color32, colors: &Colors, floor_db: f32) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(11.0).color(colors.text_muted));
        let (rect, _) = ui.allocate_exact_size(Vec2::new(220.0, 12.0), Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(2), colors.bg);
        let rms_width = rect.width() * db_norm(rms, floor_db);
        let rms_rect = Rect::from_min_size(rect.min, Vec2::new(rms_width, rect.height()));
        let meter_color = if peak > 0.99 { colors.danger } else if peak > 0.89 { colors.warning } else { color };
        ui.painter().rect_filled(rms_rect, CornerRadius::same(2), meter_color);
        let peak_x = rect.left() + rect.width() * db_norm(peak, floor_db);
        ui.painter().line_segment(
            [Pos2::new(peak_x, rect.top()), Pos2::new(peak_x, rect.bottom())],
            Stroke::new(2.0_f32, colors.text),
        );
        ui.label(RichText::new(format!("{} / {} dBFS", format_dbfs(rms), format_dbfs(peak))).size(11.0).monospace().color(colors.text));
    });
}

fn spectrum_view(ui: &mut Ui, title: &str, levels: &[f32; SPECTRUM_BANDS], color: Color32, colors: &Colors, floor_db: f32) {
    ui.label(RichText::new(title).size(12.0).strong().color(colors.text));
    let total_width = 460.0;
    let bar_width = total_width / SPECTRUM_BANDS as f32 - 2.0;
    ui.horizontal(|ui| {
        for (index, level) in levels.iter().enumerate() {
            ui.vertical(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(bar_width, 52.0), Sense::hover());
                ui.painter().rect_filled(rect, CornerRadius::same(2), colors.bg);
                let height = rect.height() * db_norm(*level, floor_db);
                let lit = Rect::from_min_max(
                    Pos2::new(rect.left(), rect.bottom() - height),
                    rect.right_bottom(),
                );
                let db = 20.0 * (*level).max(1.0e-6).log10();
                let band_color = if db > -6.0 { colors.danger } else if db > -18.0 { colors.warning } else { color };
                ui.painter().rect_filled(lit, CornerRadius::same(2), band_color);
                ui.label(RichText::new(SPECTRUM_LABELS[index]).size(9.0).color(colors.text_muted));
            });
        }
    });
}

fn meter(ui: &mut Ui, level: f32, color: Color32, colors: &Colors) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(80.0, 6.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(3), colors.bg);
    let lvl = level.clamp(0.0, 1.0);
    let lit = Rect::from_min_max(rect.left_top(), Pos2::new(rect.left() + rect.width() * lvl, rect.bottom()));
    ui.painter().rect_filled(lit, CornerRadius::same(3), color);
}

fn paint_egg(ui: &mut Ui, rect: Rect, theme: &Theme, colors: &Colors) {
    let t = ui.input(|i| i.time) as f32;
    for shape in &theme.egg.shapes {
        let (dx, dy) = match theme.egg.motion {
            Motion::Float => ((t * 0.9 + shape.x * 6.0).sin() * 3.0, (t * 0.7 + shape.y * 5.0).cos() * 3.0),
            Motion::Hop => (0.0, (t * 2.0 + shape.x * 4.0).sin().abs() * -6.0),
            Motion::Sway => ((t * 0.8 + shape.y * 3.0).sin() * 5.0, 0.0),
            Motion::Pulse => (0.0, 0.0),
        };
        let pulse = if matches!(theme.egg.motion, Motion::Pulse) { 1.0 + (t * 1.5 + shape.x * 3.0).sin() * 0.08 } else { 1.0 };
        let center = Pos2::new(rect.left() + shape.x * rect.width() + dx, rect.top() + shape.y * rect.height() + dy);
        let size = Vec2::new(shape.w * rect.width() * pulse, shape.h * rect.height() * pulse);
        let color = colors.token(&shape.token);
        paint_shape(ui, shape.form, center, size, t * 10.0, color);
    }
}

fn paint_shape(ui: &mut Ui, form: Form, center: Pos2, size: Vec2, rotate: f32, color: Color32) {
    match form {
        Form::Circle => { ui.painter().circle_filled(center, size.x.max(size.y) * 0.5, color); }
        Form::Round => { let r = Rect::from_center_size(center, size); ui.painter().rect_filled(r, CornerRadius::same((size.x.min(size.y)*0.35) as u8), color); }
        Form::Leaf => {
            let r = size.x.max(size.y) * 0.5;
            let mut pts = Vec::new();
            for i in 0..12 { let a = rotate.to_radians() + (i as f32) * std::f32::consts::TAU / 12.0; let rr = if i % 2 == 0 { r } else { r * 0.55 }; pts.push(Pos2::new(center.x + a.cos()*rr, center.y + a.sin()*rr*0.7)); }
            ui.painter().add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
        }
    }
}

fn eq_plot(ui: &mut Ui, settings: &mut boombox_dsp::EqSettings, selected: &mut usize, colors: &Colors, changed: &mut bool, zones: &[String; 3]) {
    let desired = Vec2::new(ui.available_width(), 210.0);
    let (outer, response) = ui.allocate_exact_size(desired, Sense::click_and_drag());
    let painter = ui.painter();
    painter.rect_filled(outer, CornerRadius::same(8), colors.bg);
    // Room for the dB scale on the left and the Hz scale at the bottom.
    let rect = Rect::from_min_max(outer.min + Vec2::new(34.0, 18.0), outer.max - Vec2::new(10.0, 18.0));
    let small = egui::FontId::proportional(10.0);
    // Bass / voices / treble bands behind the curve.
    for (i, (from, to)) in [(20.0_f32, 250.0_f32), (250.0, 4_000.0), (4_000.0, 20_000.0)].into_iter().enumerate() {
        let zone = Rect::from_x_y_ranges(freq_to_x(from, rect)..=freq_to_x(to, rect), outer.top()..=rect.bottom());
        if i == 1 { painter.rect_filled(zone, CornerRadius::ZERO, colors.panel.gamma_multiply(0.45)); }
        painter.text(Pos2::new(zone.center().x, outer.top() + 3.0), egui::Align2::CENTER_TOP, &zones[i], small.clone(), colors.text_muted);
    }
    for db in [-18.0_f32, -12.0, -6.0, 0.0, 6.0, 12.0, 18.0] {
        let y = db_to_y(db, rect);
        painter.line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)], Stroke::new(1.0_f32, if (db.abs()) < 0.1 { colors.hairline } else { colors.hairline.gamma_multiply(0.35) }));
        if db.abs() < 13.0 {
            painter.text(Pos2::new(rect.left() - 6.0, y), egui::Align2::RIGHT_CENTER, if db == 0.0 { "0".to_string() } else { format!("{db:+.0}") }, small.clone(), colors.text_muted);
        }
    }
    for hz in [50.0_f32, 100.0, 200.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0] {
        let x = freq_to_x(hz, rect);
        painter.line_segment([Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())], Stroke::new(1.0_f32, colors.hairline.gamma_multiply(0.35)));
        painter.text(Pos2::new(x, rect.bottom() + 3.0), egui::Align2::CENTER_TOP, format_hz(hz).replace(" Hz", "").replace(" kHz", "k"), small.clone(), colors.text_muted);
    }
    let mut pts = Vec::new();
    let n = 240;
    for i in 0..=n {
        let t = i as f32 / n as f32;
        let freq = 20.0_f32 * (1000.0_f32).powf(t);
        let db = response_db(settings, freq, SAMPLE_RATE as f32);
        pts.push(Pos2::new(freq_to_x(freq, rect), db_to_y(db, rect)));
    }
    let curve = if settings.enabled { colors.accent } else { colors.text_muted };
    if pts.len() >= 2 { painter.add(egui::Shape::line(pts, Stroke::new(2.0_f32, curve))); }
    let dot_y = |band: &boombox_dsp::EqBand| if matches!(band.kind, FilterKind::LowPass | FilterKind::HighPass) { db_to_y(0.0, rect) } else { db_to_y(band.gain_db, rect) };
    for (index, band) in settings.bands.iter().enumerate() {
        let pos = Pos2::new(freq_to_x(band.frequency_hz, rect), dot_y(band));
        let chosen = index == *selected;
        if !band.enabled && !chosen { continue; }
        let radius = if chosen { 9.0 } else { 7.0 };
        let fill = if chosen { colors.accent } else if band.enabled { colors.hairline } else { colors.bg };
        painter.circle(pos, radius, fill, Stroke::new(1.0_f32, if chosen { colors.text } else { colors.text_muted }));
        painter.text(pos, egui::Align2::CENTER_CENTER, format!("{}", index + 1), egui::FontId::proportional(9.5), if chosen { colors.accent_ink } else { colors.text });
    }
    if let Some(pointer) = response.interact_pointer_pos() {
        let mut best = *selected;
        let mut best_d = f32::MAX;
        for (index, band) in settings.bands.iter().enumerate() {
            if !band.enabled && index != *selected { continue; }
            let pos = Pos2::new(freq_to_x(band.frequency_hz, rect), dot_y(band));
            let d = pos.distance(pointer);
            if d < best_d { best_d = d; best = index; }
        }
        if response.drag_started() || response.clicked() { if best_d < 28.0 { *selected = best; } }
        if response.dragged() {
            let band = &mut settings.bands[*selected];
            band.frequency_hz = x_to_freq(pointer.x, rect).clamp(20.0, 20_000.0);
            if !matches!(band.kind, FilterKind::LowPass | FilterKind::HighPass) {
                band.gain_db = (y_to_db(pointer.y, rect).clamp(-18.0, 18.0) * 2.0).round() / 2.0;
            }
            band.enabled = true;
            *changed = true;
        }
    }
}

/// "80 Hz", "1.25 kHz", "12 kHz".
fn format_hz(hz: f32) -> String {
    if hz >= 10_000.0 {
        format!("{:.0} kHz", hz / 1_000.0)
    } else if hz >= 1_000.0 {
        let k = format!("{:.2}", hz / 1_000.0);
        format!("{} kHz", k.trim_end_matches('0').trim_end_matches('.'))
    } else {
        format!("{hz:.0} Hz")
    }
}

/// Accepts what [`format_hz`] writes, and plain numbers: "1.2k", "1.2 kHz", "800".
fn parse_hz(text: &str) -> Option<f64> {
    let t = text.trim().to_ascii_lowercase().replace("hz", "");
    let t = t.trim();
    match t.strip_suffix('k') {
        Some(k) => k.trim().parse::<f64>().ok().map(|v| v * 1_000.0),
        None => t.parse::<f64>().ok(),
    }
}

fn freq_to_x(freq: f32, rect: Rect) -> f32 {
    let t = (freq.max(20.0).ln() - 20.0_f32.ln()) / (20_000.0_f32.ln() - 20.0_f32.ln());
    rect.left() + t.clamp(0.0, 1.0) * rect.width()
}
fn x_to_freq(x: f32, rect: Rect) -> f32 {
    let t = ((x - rect.left()) / rect.width()).clamp(0.0, 1.0);
    (20.0_f32.ln() + t * (20_000.0_f32.ln() - 20.0_f32.ln())).exp()
}
fn db_to_y(db: f32, rect: Rect) -> f32 {
    let t = (db.clamp(-18.0, 18.0) + 18.0) / 36.0;
    rect.bottom() - t * rect.height()
}
fn y_to_db(y: f32, rect: Rect) -> f32 {
    let t = ((rect.bottom() - y) / rect.height()).clamp(0.0, 1.0);
    t * 36.0 - 18.0
}

fn filter_key(kind: FilterKind) -> &'static str {
    match kind {
        FilterKind::Peak => "filter.peak",
        FilterKind::LowShelf => "filter.low_shelf",
        FilterKind::HighShelf => "filter.high_shelf",
        FilterKind::LowPass => "filter.low_pass",
        FilterKind::HighPass => "filter.high_pass",
    }
}

fn mic_steps_key(match_key: &str) -> &'static str {
    let key = match_key.to_ascii_lowercase();
    if key.contains("discord") { "mic.steps.discord" }
    else if key.contains("teams") { "mic.steps.teams" }
    else if key.contains("zoom") { "mic.steps.zoom" }
    else { "mic.steps.generic" }
}

fn uses_boombox_mic(device: &str, cable: &str) -> bool {
    if device.is_empty() { return false; }
    let d = device.to_ascii_lowercase();
    if d.contains("cable output") || d.contains("vb-audio") { return true; }
    if !cable.is_empty() && d.contains(&cable.to_ascii_lowercase()) { return true; }
    false
}

fn is_game_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("game") && !name.contains("virtual audio device") && !name.contains("microphone")
}
fn is_voice_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    (name.contains("voice") || name.contains("earphone")) && !name.contains("virtual audio device")
}

fn voice_output_id(outputs: &[boombox_backend::AudioDevice], headphones: &str) -> String {
    outputs.iter().find(|d| d.name != headphones && is_voice_name(&d.description)).map(|d| d.name.clone()).unwrap_or_else(|| headphones.to_string())
}

#[cfg(windows)]
fn init_tray(ctx: egui::Context) -> Option<TrayState> {
    use tray_icon::{menu::{Menu, MenuEvent, MenuItem}, TrayIconBuilder, TrayIconEvent};
    let menu = Menu::new();
    let show = MenuItem::new("Show Boom-Box", true, None);
    let quit = MenuItem::new("Quit Boom-Box", true, None);
    let show_id = show.id().clone();
    let quit_id = quit.id().clone();
    let _ = menu.append(&show);
    let _ = menu.append(&quit);
    let icon = tray_icon_icon()?;
    let tray = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip("Boom-Box").with_icon(icon).build().ok()?;
    let ctx_click = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if matches!(
            event,
            TrayIconEvent::Click { button: tray_icon::MouseButton::Left, .. } | TrayIconEvent::DoubleClick { .. }
        ) {
            show_main_window(&ctx_click);
        }
    }));
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if event.id == show_id {
            show_main_window(&ctx);
        } else if event.id == quit_id {
            TRAY_QUIT.store(true, Ordering::Relaxed);
            // A hidden window does not run its update loop, so the flag alone is
            // never read. Wake the window, and exit anyway if it does not close.
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.request_repaint();
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                std::process::exit(0);
            });
        }
    }));
    Some(TrayState { _tray: tray })
}

/// Bring the main window back from the tray. Closing hides the window, and a
/// hidden window does not run its update loop, so egui never reads a
/// "show" command sent to it: the tray's Show did nothing. Windows is asked
/// directly to show our own window (found by title and this process), and the
/// egui commands follow so its idea of the window matches.
#[cfg(windows)]
fn show_main_window(ctx: &egui::Context) {
    #[link(name = "user32")]
    extern "system" {
        fn FindWindowExW(parent: isize, after: isize, class: *const u16, title: *const u16) -> isize;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
        fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
    }
    let title: Vec<u16> = "Boom-Box\0".encode_utf16().collect();
    let me = std::process::id();
    // SAFETY: plain Win32 calls with a valid null-terminated title.
    unsafe {
        let mut hwnd = 0;
        loop {
            hwnd = FindWindowExW(0, hwnd, std::ptr::null(), title.as_ptr());
            if hwnd == 0 {
                break;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == me {
                ShowWindow(hwnd, 9); // SW_RESTORE: shows a hidden window too
                SetForegroundWindow(hwnd);
                break;
            }
        }
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}
#[cfg(not(windows))]
fn init_tray(_ctx: egui::Context) -> Option<TrayState> { None }
#[cfg(windows)]
fn tray_icon_icon() -> Option<tray_icon::Icon> {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/boombox.png")).ok()?;
    tray_icon::Icon::from_rgba(icon.rgba, icon.width, icon.height).ok()
}

#[cfg(test)]
mod tests {
    use super::{format_hz, parse_hz};

    #[test]
    fn hz_text_reads_naturally_and_parses_back() {
        assert_eq!(format_hz(80.0), "80 Hz");
        assert_eq!(format_hz(1_000.0), "1 kHz");
        assert_eq!(format_hz(1_250.0), "1.25 kHz");
        assert_eq!(format_hz(2_500.0), "2.5 kHz");
        assert_eq!(format_hz(12_000.0), "12 kHz");
        for hz in [80.0_f32, 1_250.0, 2_500.0, 12_000.0] {
            assert_eq!(parse_hz(&format_hz(hz)), Some(hz as f64));
        }
        assert_eq!(parse_hz("1.2k"), Some(1_200.0));
        assert_eq!(parse_hz(" 800 "), Some(800.0));
        assert_eq!(parse_hz("loud"), None);
    }
}
