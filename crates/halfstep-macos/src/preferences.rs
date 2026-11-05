use objc2::MainThreadMarker;
use objc2_app_kit::{NSFont, NSFontTextStyleBody, NSWorkspace};
use objc2_foundation::NSDictionary;

use crate::NativeShellError;

/// The current macOS display accessibility choices and preferred body-font metrics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AccessibilityPreferences {
    /// Use opaque surfaces instead of translucent backgrounds.
    pub reduce_transparency: bool,
    /// Avoid substantial motion and animated transitions.
    pub reduce_motion: bool,
    /// Strengthen text, control outlines, and other visual distinctions.
    pub increase_contrast: bool,
    /// The AppKit preferred Body font's point size, in macOS screen points.
    pub preferred_body_font_size: f64,
    /// The preferred Body font's ascent, descent, and leading combined, in points.
    pub preferred_body_line_height: f64,
}

/// Reads public accessibility preferences and the metrics of AppKit's preferred Body font.
///
/// Read this at startup and after [`crate::MenuBarAction::AccessibilityChanged`].
/// That notification covers the three display accessibility choices. The returned
/// font metrics describe AppKit's current preferred text style; they are not an
/// iOS-style global Dynamic Type category or a promise that every macOS text-size
/// preference changes AppKit fonts. No user-defaults keys or system settings are
/// modified or inferred.
///
/// # Errors
///
/// Returns an error when called outside the main thread.
pub fn accessibility_preferences() -> Result<AccessibilityPreferences, NativeShellError> {
    let _main_thread = MainThreadMarker::new().ok_or(NativeShellError::NotMainThread)?;
    let workspace = NSWorkspace::sharedWorkspace();
    let options = NSDictionary::new();
    // SAFETY: NSFontTextStyleBody is an immutable AppKit constant available since
    // macOS 11. The empty options dictionary contains no incorrectly typed values.
    let body = unsafe { NSFont::preferredFontForTextStyle_options(NSFontTextStyleBody, &options) };

    Ok(AccessibilityPreferences {
        reduce_transparency: workspace.accessibilityDisplayShouldReduceTransparency(),
        reduce_motion: workspace.accessibilityDisplayShouldReduceMotion(),
        increase_contrast: workspace.accessibilityDisplayShouldIncreaseContrast(),
        preferred_body_font_size: body.pointSize(),
        preferred_body_line_height: body.ascender() - body.descender() + body.leading(),
    })
}
