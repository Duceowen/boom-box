// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Color themes and the small corner surprises.
//!
//! A theme is a JSON file. An artist can recolor BoomBox by editing those files;
//! the layout stays the same. The surprise in the corner is also data: a few
//! shapes, a motion, and a caption key. Adding a palette does not require a
//! new drawing routine.

use egui::{Color32, CornerRadius, Stroke, Visuals};
use serde::Deserialize;

#[derive(Clone, Debug)]
pub struct Theme {
    pub id: String,
    pub name_key: String,
    pub colors: Colors,
    pub egg: Egg,
}

#[derive(Clone, Debug)]
pub struct Colors {
    pub bg: Color32,
    pub bg_elevated: Color32,
    pub panel: Color32,
    pub text: Color32,
    pub text_muted: Color32,
    pub hairline: Color32,
    pub accent: Color32,
    pub accent_ink: Color32,
    pub game: Color32,
    pub chat: Color32,
    pub media: Color32,
    pub aux: Color32,
    pub mic: Color32,
    pub danger: Color32,
    pub warning: Color32,
    pub ok: Color32,
    pub yellow: Color32,
    pub teal: Color32,
    pub master: Color32,
}

impl Colors {
    pub fn token(&self, name: &str) -> Color32 {
        match name {
            "bg" => self.bg,
            "bg_elevated" => self.bg_elevated,
            "panel" => self.panel,
            "text" => self.text,
            "text_muted" => self.text_muted,
            "hairline" => self.hairline,
            "accent" => self.accent,
            "accent_ink" => self.accent_ink,
            "game" => self.game,
            "chat" => self.chat,
            "media" => self.media,
            "aux" => self.aux,
            "mic" => self.mic,
            "danger" => self.danger,
            "warning" => self.warning,
            "ok" => self.ok,
            "yellow" => self.yellow,
            "teal" => self.teal,
            "master" => self.master,
            _ => self.accent,
        }
    }

    pub fn channel(&self, index: usize) -> Color32 {
        match index {
            0 => self.game,
            1 => self.chat,
            2 => self.media,
            _ => self.aux,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Egg {
    pub clicks: u8,
    pub caption_key: String,
    pub motion: Motion,
    pub shapes: Vec<EggShape>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Float,
    Hop,
    Sway,
    Pulse,
}

#[derive(Clone, Debug)]
pub struct EggShape {
    pub form: Form,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Circle,
    Round,
    Leaf,
}

#[derive(Deserialize)]
struct ThemeFile {
    name_key: String,
    colors: ColorFile,
    egg: EggFile,
}

#[derive(Deserialize)]
struct ColorFile {
    bg: String,
    bg_elevated: String,
    panel: String,
    text: String,
    text_muted: String,
    hairline: String,
    accent: String,
    accent_ink: String,
    game: String,
    chat: String,
    media: String,
    aux: String,
    mic: String,
    danger: String,
    warning: String,
    ok: String,
    yellow: String,
    teal: String,
    #[serde(default = "default_master")]
    master: String,
}

fn default_master() -> String { "#E2E8F0".to_string() }

#[derive(Deserialize)]
struct EggFile {
    clicks: u8,
    caption_key: String,
    motion: String,
    shapes: Vec<ShapeFile>,
}

#[derive(Deserialize)]
struct ShapeFile {
    form: String,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    token: String,
}

pub fn load_themes() -> Vec<Theme> {
    const FILES: &[(&str, &str)] = &[
        (
            "default",
            include_str!("../../../assets/themes/default.json"),
        ),
        (
            "england",
            include_str!("../../../assets/themes/england.json"),
        ),
        (
            "scotland",
            include_str!("../../../assets/themes/scotland.json"),
        ),
        (
            "ireland",
            include_str!("../../../assets/themes/ireland.json"),
        ),
        ("spain", include_str!("../../../assets/themes/spain.json")),
        ("mexico", include_str!("../../../assets/themes/mexico.json")),
        (
            "argentina",
            include_str!("../../../assets/themes/argentina.json"),
        ),
        (
            "finland",
            include_str!("../../../assets/themes/finland.json"),
        ),
        (
            "germany",
            include_str!("../../../assets/themes/germany.json"),
        ),
        (
            "austria",
            include_str!("../../../assets/themes/austria.json"),
        ),
        ("china", include_str!("../../../assets/themes/china.json")),
        (
            "switzerland",
            include_str!("../../../assets/themes/switzerland.json"),
        ),
    ];
    FILES
        .iter()
        .filter_map(|(id, text)| match parse_theme(id, text) {
            Ok(theme) => Some(theme),
            Err(err) => {
                log::error!("theme {id} was skipped: {err}");
                None
            }
        })
        .collect()
}

pub fn parse_theme(id: &str, text: &str) -> Result<Theme, String> {
    let file: ThemeFile = serde_json::from_str(text).map_err(|err| err.to_string())?;
    let colors = Colors {
        bg: hex(&file.colors.bg)?,
        bg_elevated: hex(&file.colors.bg_elevated)?,
        panel: hex(&file.colors.panel)?,
        text: hex(&file.colors.text)?,
        text_muted: hex(&file.colors.text_muted)?,
        hairline: hex(&file.colors.hairline)?,
        accent: hex(&file.colors.accent)?,
        accent_ink: hex(&file.colors.accent_ink)?,
        game: hex(&file.colors.game)?,
        chat: hex(&file.colors.chat)?,
        media: hex(&file.colors.media)?,
        aux: hex(&file.colors.aux)?,
        mic: hex(&file.colors.mic)?,
        danger: hex(&file.colors.danger)?,
        warning: hex(&file.colors.warning)?,
        ok: hex(&file.colors.ok)?,
        yellow: hex(&file.colors.yellow)?,
        teal: hex(&file.colors.teal)?,
        master: hex(&file.colors.master).unwrap_or_else(|_| hex("#E2E8F0").unwrap()),
    };
    let motion = match file.egg.motion.as_str() {
        "hop" => Motion::Hop,
        "sway" => Motion::Sway,
        "pulse" => Motion::Pulse,
        _ => Motion::Float,
    };
    let mut shapes = Vec::new();
    for shape in file.egg.shapes {
        let form = match shape.form.as_str() {
            "round" => Form::Round,
            "leaf" => Form::Leaf,
            _ => Form::Circle,
        };
        shapes.push(EggShape {
            form,
            x: shape.x,
            y: shape.y,
            w: shape.w,
            h: shape.h,
            token: shape.token,
        });
    }
    Ok(Theme {
        id: id.to_string(),
        name_key: file.name_key,
        colors,
        egg: Egg {
            clicks: file.egg.clicks.max(1),
            caption_key: file.egg.caption_key,
            motion,
            shapes,
        },
    })
}

pub fn hex(text: &str) -> Result<Color32, String> {
    let text = text.trim().trim_start_matches('#');
    if text.len() != 6 {
        return Err(format!("color {text} should be #rrggbb"));
    }
    let value = u32::from_str_radix(text, 16).map_err(|err| err.to_string())?;
    Ok(Color32::from_rgb(
        ((value >> 16) & 0xff) as u8,
        ((value >> 8) & 0xff) as u8,
        (value & 0xff) as u8,
    ))
}

/// `a` moved `t` of the way toward `b`, per channel.
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let ch = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(ch(a.r(), b.r()), ch(a.g(), b.g()), ch(a.b(), b.b()))
}

pub fn apply(ctx: &egui::Context, colors: &Colors) {
    let mut visuals = Visuals::dark();
    visuals.window_fill = colors.bg_elevated;
    visuals.panel_fill = colors.bg_elevated;
    visuals.extreme_bg_color = colors.bg;
    visuals.faint_bg_color = colors.panel;
    visuals.widgets.noninteractive.bg_fill = colors.panel;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, colors.text_muted);
    // `bg_fill` is the slider track, slider knob and checkbox box. In the panel
    // color they disappeared into the panel behind them, so they get a lighter
    // tone; buttons and drop-downs keep the panel color (`weak_bg_fill`).
    visuals.widgets.inactive.bg_fill = mix(colors.panel, colors.text_muted, 0.38);
    visuals.widgets.inactive.weak_bg_fill = colors.panel;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, mix(colors.text_muted, colors.text, 0.45));
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(35, 39, 49);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(35, 39, 49);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, colors.text);
    visuals.widgets.active.bg_fill = colors.accent.gamma_multiply(0.35);
    visuals.widgets.active.weak_bg_fill = colors.accent.gamma_multiply(0.35);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, colors.text);
    // Also the filled part of a slider, up to its knob.
    visuals.selection.bg_fill = colors.accent.gamma_multiply(0.55);
    visuals.slider_trailing_fill = true;
    visuals.selection.stroke = Stroke::new(1.0_f32, colors.accent);
    visuals.hyperlink_color = colors.accent;
    visuals.window_stroke = Stroke::new(1.0_f32, colors.hairline);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.override_text_color = Some(colors.text);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.spacing.window_margin = egui::Margin::same(14);
    style.spacing.slider_width = 220.0;
    style.spacing.indent = 14.0;
    style.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(13.5));
    style.text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(12.5));
    style.text_styles.insert(egui::TextStyle::Small, egui::FontId::proportional(11.0));
    style.text_styles.insert(egui::TextStyle::Heading, egui::FontId::proportional(18.0));
    ctx.set_style(style);
}

pub fn by_id<'a>(themes: &'a [Theme], id: &str) -> &'a Theme {
    themes
        .iter()
        .find(|theme| theme.id == id)
        .or_else(|| themes.first())
        .expect("at least the default theme is compiled in")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shipped_theme_parses_and_has_a_surprise() {
        let themes = load_themes();
        assert_eq!(themes.len(), 12);
        let mut ids = themes
            .iter()
            .map(|theme| theme.id.as_str())
            .collect::<Vec<_>>();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 12);
        for theme in &themes {
            assert!(theme.egg.clicks >= 3);
            assert!(!theme.egg.shapes.is_empty(), "{}", theme.id);
            assert!(theme.egg.caption_key.starts_with("egg."));
        }
    }
}
