use gpui_kit::component::{Size, Theme, ThemeMode};
use gpui_kit::{App, Global, Pixels, Window, px, rgb};

use crate::settings::{Appearance, Density, KeyLabels};

#[derive(Clone, Copy, Debug)]
pub(crate) struct UiMetrics {
    pub density: Density,
    pub body_font_size: f32,
    pub body_line_height: f32,
    pub increase_contrast: bool,
    pub key_labels: KeyLabels,
}

impl Default for UiMetrics {
    fn default() -> Self {
        Self {
            density: Density::Comfortable,
            body_font_size: 14.,
            body_line_height: 21.,
            increase_contrast: false,
            key_labels: KeyLabels::Symbols,
        }
    }
}

impl Global for UiMetrics {}

impl UiMetrics {
    pub fn read(cx: &App) -> Self {
        *cx.global::<Self>()
    }

    pub fn control_size(self) -> Size {
        match self.density {
            Density::Comfortable => Size::Medium,
            Density::Compact => Size::Small,
        }
    }

    /// The panel's side margin, shared by the header, the chat toolbar and the
    /// composer, so their controls line up under the header's.
    pub fn panel_gutter(self) -> Pixels {
        self.spacing(16.)
    }

    pub fn spacing(self, comfortable: f32) -> Pixels {
        let density = match self.density {
            Density::Comfortable => 1.,
            Density::Compact => 0.75,
        };

        // Kit spacing utilities use quarter-rem steps with a 16-point reference.
        px(comfortable * density * self.body_font_size / 16.)
    }

    pub fn text(self, base_size: f32) -> Pixels {
        px(base_size * self.text_scale())
    }

    pub fn text_scale(self) -> f32 {
        self.body_font_size / 14.
    }

    pub fn update_accessibility(&mut self, preferences: halfstep_macos::AccessibilityPreferences) {
        let size = preferences.preferred_body_font_size;
        self.body_font_size = if size.is_finite() {
            size.clamp(14., 32.) as f32
        } else {
            14.
        };
        let line_height = preferences.preferred_body_line_height;
        let minimum_line_height = self.body_font_size * 1.5;
        self.body_line_height = if line_height.is_finite() {
            (line_height as f32).clamp(minimum_line_height, self.body_font_size * 2.)
        } else {
            minimum_line_height
        };
        self.increase_contrast = preferences.increase_contrast;
    }
}

pub(crate) fn apply(appearance: Appearance, window: &mut Window, cx: &mut App) {
    let metrics = UiMetrics::read(cx);
    let mode = match appearance {
        Appearance::System => ThemeMode::from(window.appearance()),
        Appearance::Light => ThemeMode::Light,
        Appearance::Dark => ThemeMode::Dark,
    };
    Theme::change(mode, Some(window), cx);
    // Neutral grays, like macOS's own materials and controls: no hue, so the panel,
    // the collapsed overlay and the native glass read as one system surface.
    Theme::update(cx, |theme| {
        let dark = mode.is_dark();
        let background = rgb(if dark { 0x131313 } else { 0xEFEFEF }).into();
        let surface = rgb(if dark { 0x1E1E1E } else { 0xFBFBFB }).into();
        let foreground = rgb(if dark { 0xF2F2F2 } else { 0x242424 }).into();
        let muted = rgb(match (dark, metrics.increase_contrast) {
            (true, true) => 0xD9D9D9,
            (false, true) => 0x3A3A3A,
            (true, false) => 0xA6A6A6,
            (false, false) => 0x666666,
        })
        .into();
        let border = rgb(match (dark, metrics.increase_contrast) {
            (true, true) => 0x8E8E8E,
            (false, true) => 0x737373,
            (true, false) => 0x383838,
            (false, false) => 0xD9D9D9,
        })
        .into();
        let accent = rgb(if dark { 0xD9D9D9 } else { 0x3A3A3A }).into();
        let accent_surface = rgb(if dark { 0x2C2C2C } else { 0xE3E3E3 }).into();
        let pressed_surface = rgb(if dark { 0x3A3A3A } else { 0xCFCFCF }).into();
        let accent_text = rgb(if dark { 0x1A1A1A } else { 0xFBFBFB }).into();
        let accent_hover = rgb(if dark { 0xF2F2F2 } else { 0x262626 }).into();
        let accent_pressed = rgb(if dark { 0xC4C4C4 } else { 0x1A1A1A }).into();
        let selection = rgb(if dark { 0x464646 } else { 0xCCCCCC }).into();
        let switch_track = rgb(if dark { 0x6E6E6E } else { 0x858585 }).into();

        theme.font_size = px(metrics.body_font_size);
        theme.mono_font_size = metrics.text(12.);
        // Softer than Kit's 6 and 8, like macOS 26 controls; icon buttons are circles.
        theme.radius = px(10.);
        theme.radius_lg = px(14.);
        theme.colors.background = background;
        theme.colors.foreground = foreground;
        theme.colors.border = border;
        theme.colors.input = border;
        theme.colors.muted = accent_surface;
        theme.colors.muted_foreground = muted;
        theme.colors.accent = accent_surface;
        theme.colors.accent_foreground = foreground;
        theme.colors.primary = accent;
        theme.colors.primary_foreground = accent_text;
        theme.colors.primary_hover = accent_hover;
        theme.colors.primary_active = accent_pressed;
        theme.colors.button = surface;
        theme.colors.button_foreground = foreground;
        theme.colors.button_hover = accent_surface;
        theme.colors.button_active = pressed_surface;
        theme.colors.button_primary = accent;
        theme.colors.button_primary_foreground = accent_text;
        theme.colors.button_primary_hover = accent_hover;
        theme.colors.button_primary_active = accent_pressed;
        theme.colors.button_secondary = surface;
        theme.colors.button_secondary_foreground = foreground;
        theme.colors.button_secondary_hover = accent_surface;
        theme.colors.button_secondary_active = pressed_surface;
        theme.colors.secondary = surface;
        theme.colors.secondary_foreground = foreground;
        theme.colors.secondary_hover = accent_surface;
        theme.colors.secondary_active = pressed_surface;
        theme.colors.popover = surface;
        theme.colors.popover_foreground = foreground;
        theme.colors.list = background;
        theme.colors.list_active = accent_surface;
        theme.colors.list_active_border = border;
        theme.colors.list_hover = accent_surface;
        theme.colors.link = accent;
        theme.colors.link_hover = accent_hover;
        theme.colors.link_active = accent_pressed;
        theme.colors.table = surface;
        theme.colors.table_head = accent_surface;
        theme.colors.table_head_foreground = foreground;
        theme.colors.table_row_border = border;
        theme.colors.switch = switch_track;
        theme.colors.switch_thumb = accent_text;
        theme.colors.slider_bar = accent;
        theme.colors.slider_thumb = foreground;
        theme.colors.ring = accent;
        theme.colors.caret = accent;
        theme.colors.selection = selection;
    });
    // Stop blinking an idle caret after 10 seconds so a focused, quiet panel
    // stops waking the window twice a second forever.
    gpui_kit::base::Theme::global_mut(cx).cursor_blink =
        gpui_kit::base::input::CursorBlink::blinking(std::time::Duration::from_millis(500))
            .with_idle_timeout(std::time::Duration::from_secs(10));
}

#[cfg(test)]
mod tests {
    use halfstep_macos::AccessibilityPreferences;

    use super::*;

    fn preferences(size: f64, line_height: f64) -> AccessibilityPreferences {
        AccessibilityPreferences {
            reduce_transparency: false,
            reduce_motion: false,
            increase_contrast: true,
            preferred_body_font_size: size,
            preferred_body_line_height: line_height,
        }
    }

    #[test]
    fn native_font_metrics_scale_text_and_spacing_without_density_shrinking_text() {
        let default = UiMetrics::default();
        let mut metrics = default;
        metrics.update_accessibility(preferences(21., 33.));
        let comfortable_spacing = metrics.spacing(16.);
        let comfortable_text = metrics.text(12.);

        assert!(comfortable_text > default.text(12.));
        assert!(comfortable_spacing > default.spacing(16.));

        metrics.density = Density::Compact;

        assert_eq!(metrics.text(12.), comfortable_text);
        assert!(metrics.spacing(16.) < comfortable_spacing);
    }

    #[test]
    fn invalid_and_extreme_native_metrics_stay_finite_and_readable() {
        for size in [f64::NAN, f64::NEG_INFINITY, f64::INFINITY, -1., 0., 10.] {
            let mut metrics = UiMetrics::default();
            metrics.update_accessibility(preferences(size, f64::NAN));

            assert_eq!(metrics.body_font_size, 14.);
            assert_eq!(metrics.body_line_height, 21.);
        }

        let mut metrics = UiMetrics::default();
        metrics.update_accessibility(preferences(f64::MAX, f64::MAX));

        assert_eq!(metrics.body_font_size, 32.);
        assert_eq!(metrics.body_line_height, 64.);
    }
}
