//! 深/浅主题 — 配色取自 Python `gui/style.py`，映射到 egui 的 `Visuals`。

use eframe::egui::{self, Color32, CornerRadius, Stroke, Theme, ThemePreference};

/// 状态色（两套主题共用）
pub const OK: Color32 = Color32::from_rgb(0x97, 0xC4, 0x59);
pub const WARN: Color32 = Color32::from_rgb(0xEF, 0x9F, 0x27);
pub const ERR: Color32 = Color32::from_rgb(0xF0, 0x95, 0x95);
pub const RUN: Color32 = Color32::from_rgb(0x85, 0xB7, 0xEB);
pub const ACCENT_DOT: Color32 = Color32::from_rgb(0x37, 0x8A, 0xDD);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Dark,
    Light,
}

impl ThemeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
        }
    }

    pub fn from_str(s: &str) -> Self {
        if s == "light" {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        }
    }

    pub fn egui_theme(self) -> Theme {
        match self {
            ThemeMode::Dark => Theme::Dark,
            ThemeMode::Light => Theme::Light,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub panel: Color32,
    pub panel2: Color32,
    pub border: Color32,
    pub border2: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub sel: Color32,
    pub input_bg: Color32,
    pub btn: Color32,
}

impl Palette {
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self {
                bg: Color32::from_rgb(0x1e, 0x1f, 0x23),
                panel: Color32::from_rgb(0x23, 0x25, 0x29),
                panel2: Color32::from_rgb(0x1a, 0x1b, 0x1f),
                border: Color32::from_rgb(0x33, 0x34, 0x3a),
                border2: Color32::from_rgb(0x44, 0x46, 0x4c),
                text: Color32::from_rgb(0xe6, 0xe6, 0xe6),
                muted: Color32::from_rgb(0x9a, 0x9b, 0x9f),
                accent: Color32::from_rgb(0x18, 0x5f, 0xa5),
                sel: Color32::from_rgb(0x23, 0x30, 0x43),
                input_bg: Color32::from_rgb(0x2b, 0x2d, 0x33),
                btn: Color32::from_rgb(0x2b, 0x2d, 0x33),
            },
            ThemeMode::Light => Self {
                bg: Color32::from_rgb(0xf2, 0xf1, 0xee),
                panel: Color32::from_rgb(0xff, 0xff, 0xff),
                panel2: Color32::from_rgb(0xfa, 0xfa, 0xf8),
                border: Color32::from_rgb(0xd9, 0xd8, 0xd2),
                border2: Color32::from_rgb(0xc0, 0xbf, 0xb8),
                text: Color32::from_rgb(0x2c, 0x2c, 0x2a),
                muted: Color32::from_rgb(0x6f, 0x6f, 0x6a),
                accent: Color32::from_rgb(0x18, 0x5f, 0xa5),
                sel: Color32::from_rgb(0xe6, 0xf1, 0xfb),
                input_bg: Color32::from_rgb(0xff, 0xff, 0xff),
                btn: Color32::from_rgb(0xec, 0xeb, 0xe7),
            },
        }
    }

    /// 日志 `Info` 级别文字色：深色主题用浅灰正文色，浅色主题用深灰正文色。
    pub fn info_text(self) -> Color32 {
        self.text
    }
}

/// 把主题应用到 egui（同时设定指定的 Theme，避免跟随系统自动切换）。
pub fn apply(ctx: &egui::Context, mode: ThemeMode) {
    let p = Palette::for_mode(mode);
    let dark = mode == ThemeMode::Dark;
    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.dark_mode = dark;
    v.panel_fill = p.bg;
    v.window_fill = p.panel;
    v.window_stroke = Stroke::new(1.0, p.border2);
    v.extreme_bg_color = p.input_bg;
    v.faint_bg_color = p.panel2;
    v.selection.bg_fill = p.sel;
    v.selection.stroke = Stroke::new(1.0, p.text);
    v.hyperlink_color = p.accent;

    let rad = CornerRadius::same(6);
    v.widgets.noninteractive.bg_fill = p.panel;
    v.widgets.noninteractive.weak_bg_fill = p.panel;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.noninteractive.corner_radius = rad;

    v.widgets.inactive.bg_fill = p.btn;
    v.widgets.inactive.weak_bg_fill = p.btn;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border2);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.inactive.corner_radius = rad;

    v.widgets.hovered.bg_fill = p.sel;
    v.widgets.hovered.weak_bg_fill = p.btn;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.hovered.corner_radius = rad;

    v.widgets.active.bg_fill = p.sel;
    v.widgets.active.weak_bg_fill = p.sel;
    v.widgets.active.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.active.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.active.corner_radius = rad;

    v.widgets.open = v.widgets.active;

    ctx.set_visuals_of(mode.egui_theme(), v);
    ctx.set_theme(ThemePreference::from(mode.egui_theme()));

    ctx.all_styles_mut(|s| {
        use egui::{FontId, TextStyle};
        s.text_styles.insert(TextStyle::Body, FontId::proportional(13.0));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(13.0));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(11.0));
        s.text_styles.insert(TextStyle::Monospace, FontId::monospace(12.0));
        s.text_styles.insert(TextStyle::Heading, FontId::proportional(16.0));
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
    });
}
