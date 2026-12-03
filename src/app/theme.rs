//! Dark/light visuals: GNOME-flavored dark by default, rounded corners,
//! subtle borders, and readable monospace for code.

use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, Stroke, Visuals};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
}

impl Theme {
    /// Config value -> theme; anything but "light" means dark (the default).
    pub fn from_config(value: &str) -> Self {
        if value.eq_ignore_ascii_case("light") {
            Self::Light
        } else {
            Self::Dark
        }
    }

    /// GNOME blue accent, shared by both themes.
    pub fn accent(self) -> Color32 {
        Color32::from_rgb(0x35, 0x84, 0xe4)
    }

    pub fn muted(self) -> Color32 {
        match self {
            Self::Dark => Color32::from_rgb(0x9a, 0x9a, 0xa2),
            Self::Light => Color32::from_rgb(0x6e, 0x6e, 0x76),
        }
    }

    pub fn danger(self) -> Color32 {
        match self {
            Self::Dark => Color32::from_rgb(0xe0, 0x6c, 0x75),
            Self::Light => Color32::from_rgb(0xc0, 0x39, 0x2b),
        }
    }

    pub fn visuals(self) -> Visuals {
        let mut v = match self {
            Self::Dark => Visuals::dark(),
            Self::Light => Visuals::light(),
        };
        let (panel, input_bg, faint, border) = match self {
            Self::Dark => (
                Color32::from_rgb(0x1e, 0x1e, 0x22),
                Color32::from_rgb(0x17, 0x17, 0x1a),
                Color32::from_rgb(0x26, 0x26, 0x2b),
                Color32::from_rgb(0x3a, 0x3a, 0x42),
            ),
            Self::Light => (
                Color32::from_rgb(0xf6, 0xf6, 0xf8),
                Color32::from_rgb(0xff, 0xff, 0xff),
                Color32::from_rgb(0xec, 0xec, 0xf0),
                Color32::from_rgb(0xd4, 0xd4, 0xdc),
            ),
        };
        v.panel_fill = panel;
        v.window_fill = panel;
        v.faint_bg_color = faint;
        v.extreme_bg_color = input_bg;
        v.code.bg_color = faint;
        v.window_corner_radius = CornerRadius::same(12);
        v.menu_corner_radius = CornerRadius::same(8);
        v.window_stroke = Stroke::new(1.0, border);
        v.hyperlink_color = match self {
            Self::Dark => Color32::from_rgb(0x78, 0xae, 0xed),
            Self::Light => Color32::from_rgb(0x1a, 0x5f, 0xb4),
        };
        v.selection.bg_fill = self.accent();
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);
        v.widgets.noninteractive.corner_radius = CornerRadius::same(8);
        v.widgets.inactive.corner_radius = CornerRadius::same(8);
        v.widgets.hovered.corner_radius = CornerRadius::same(8);
        v.widgets.active.corner_radius = CornerRadius::same(8);
        v.widgets.open.corner_radius = CornerRadius::same(8);
        v
    }

    /// The rounded popup panel drawn over the (transparent) window.
    pub fn panel_frame(self) -> Frame {
        let border = match self {
            Self::Dark => Color32::from_rgb(0x3a, 0x3a, 0x42),
            Self::Light => Color32::from_rgb(0xd4, 0xd4, 0xdc),
        };
        Frame::new()
            .fill(self.visuals().panel_fill)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::same(14))
    }

    /// Bubble behind user prompts.
    pub fn user_frame(self) -> Frame {
        Frame::new()
            .fill(self.visuals().faint_bg_color)
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(10, 8))
    }

    /// Error banner frame.
    pub fn error_frame(self) -> Frame {
        let fill = match self {
            Self::Dark => Color32::from_rgb(0x3a, 0x24, 0x26),
            Self::Light => Color32::from_rgb(0xfa, 0xe6, 0xe4),
        };
        Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, self.danger()))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 6))
    }
}

/// Install the theme on the context (called once at startup).
pub fn apply(ctx: &egui::Context, theme: Theme) {
    ctx.set_visuals(theme.visuals());
    // Show link targets on hover so source URLs are inspectable.
    ctx.global_style_mut(|style| style.url_in_tooltip = true);
}
