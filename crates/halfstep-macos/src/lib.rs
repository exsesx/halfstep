//! Native macOS panel controls, menu bar access, and on-demand screenshot attachments.
//!
//! A small AppKit adapter over GPUI's nonactivating `NSPanel`, built on `objc2` and
//! `raw-window-handle` without a GPUI dependency or fork. It uses no private AppKit or
//! WindowServer API, and it never stores raw window pointers or closes the
//! framework-owned window: each call borrows the live `NSView` on the main thread.
//!
//! # Panel
//!
//! [`configure_panel`] keeps GPUI's resizable, nonactivating style, adds a full-size
//! content view, hides the native title and traffic lights (the title stays
//! "Halfstep" for window identification), and turns off `hidesOnDeactivate`.
//! [`set_panel_presentation`] switches the same window between the compact overlay,
//! [`PanelSize::COLLAPSED`] scaled with text size, and the saved expanded size of at
//! least [`PanelSize::EXPANDED_MINIMUM`], keeping the top edge in place so expanding
//! follows a moved overlay. [`make_panel_key`] makes the panel key without activating
//! the app, so the frontmost app keeps the menu bar, and [`release_panel_key`] hands
//! the keyboard back to that app. [`set_panel_opacity`] sets the
//! whole window's alpha and rejects values outside `0..=1`.
//!
//! [`install_panel_material`] puts the renderer inside an `NSGlassEffectView` on macOS
//! 26 and later, following Apple's content hierarchy, and falls back to a behind-window
//! `NSVisualEffectView` (vibrancy, not Liquid Glass) on macOS 15. The expanded corner
//! radius is 18 points; the overlay is a capsule. [`set_panel_appearance`] overrides
//! Aqua or Dark Aqua for an explicit theme. Accessibility display options and the
//! preferred Body font metrics are observed through a notification, not polled.
//! [`set_hidden_from_screen_sharing`] asks other processes not to capture Halfstep's
//! windows; macOS treats it as best effort.
//!
//! # Menu bar, activation, and shortcuts
//!
//! [`MenuBar`] owns a status item whose attached menu (Open or Collapse Halfstep,
//! Settings, Quit) opens on every kind of click and accessibility activation. Its icon
//! is an 18-point template image rendered from the shared vector mark. The menu checks
//! `NSApplication.isHidden` when it opens, so an app hidden by Hide Others always
//! offers Open. [`MenuBar::set_status_item_visible`] hides the item without dropping
//! the value, which keeps the shortcuts and relaunch handling working. Halfstep always
//! runs as an accessory app: `LSUIElement` in the bundle, and a headless GPUI start
//! that applies the policy before the run loop (setting it later lets GPUI flash a
//! Dock icon). Check `lsappinfo front` rather than the menu bar to see whether it is
//! active.
//!
//! The global shortcuts start unset. [`MenuBar::set_toggle_shortcut`] registers a
//! replacement before removing the old binding, so invalid or conflicting input keeps
//! the working one. Ordinary keys need Command, Control, or Option; F1 to F20 may stand
//! alone; media keys are refused because `global-hotkey` would need an event tap.
//! Registration uses Carbon hot keys and needs no Accessibility access. Shortcut
//! callbacks send actions through a bounded channel to the UI's executor without
//! threads, polling, or timers, and AppKit values never leave the main thread.
//!
//! # System information
//!
//! [`system_version`] reads the macOS release and build from `NSProcessInfo`, and
//! [`architecture`] names the processor family this build runs on, for the version
//! text a user can copy from Settings.
//!
//! # Screen capture
//!
//! [`capture_display`] runs only from the composer's capture button, with
//! [`display_of_window`], and from the Ask about screen shortcut, with
//! [`display_under_pointer`]. Each capture takes one ScreenCaptureKit image, excludes Halfstep's own windows
//! with an `SCContentFilter`, and returns owned JPEG bytes: at most 2576 pixels on the
//! long edge, sRGB, quality 0.85, and 5 MiB. Nothing is written to disk or sent
//! anywhere, no `SCStream` starts, no audio is captured, and an unpolled future makes
//! no native calls. Dropping a polled future discards its result but cannot cancel a
//! request already submitted. The exclusion covers Halfstep's own request only, not
//! what another recorder or screen-sharing app captures.
//!
//! The first capture can trigger the Screen Recording prompt; a denial becomes
//! [`CaptureError::PermissionDenied`], and other errors keep their domain and code.
//! [`PermissionGuide`] checks the grant every 250 ms while open. Its card tracks
//! the Settings window while System Settings or Halfstep is frontmost. Tests
//! build native errors and synthetic images but never request permission or capture a
//! screen, so the permission flow and exclusion are checked by hand in the packaged
//! app.

#[cfg(target_os = "macos")]
mod capture;

#[cfg(target_os = "macos")]
mod bitmap;

#[cfg(target_os = "macos")]
mod clock;

#[cfg(target_os = "macos")]
mod instance;

#[cfg(target_os = "macos")]
mod startup;

#[cfg(target_os = "macos")]
mod screen_capture;

#[cfg(target_os = "macos")]
mod material;

#[cfg(target_os = "macos")]
mod pdf;

#[cfg(target_os = "macos")]
mod permission_guide;

#[cfg(target_os = "macos")]
mod preferences;

#[cfg(target_os = "macos")]
mod shell;

#[cfg(target_os = "macos")]
mod system;

#[cfg(target_os = "macos")]
pub use capture::{CaptureError, CaptureMetadata, CapturedImage};

#[cfg(target_os = "macos")]
pub use screen_capture::{capture_display, display_of_window, display_under_pointer};

#[cfg(target_os = "macos")]
pub use clock::{LocalTime, local_time, uses_24_hour_clock};

#[cfg(target_os = "macos")]
pub use instance::{InstanceGuard, request_existing_instance_open};

#[cfg(target_os = "macos")]
pub use startup::show_startup_error;

#[cfg(target_os = "macos")]
pub use shell::{
    MenuBar, MenuBarAction, NativeShellError, PanelPresentation, PanelSize, PanelTextInput,
    WindowVisibility, configure_panel, fade_in_panel, make_panel_key, release_panel_key,
    set_expanded_panel_scale, set_hidden_from_screen_sharing, set_panel_lowered_for_system_panel,
    set_panel_opacity, set_panel_presentation, show_panel_without_activation,
};

#[cfg(target_os = "macos")]
pub use material::{PanelAppearance, PanelMaterial, install_panel_material, set_panel_appearance};

#[cfg(target_os = "macos")]
pub use pdf::{PdfError, PdfPageImage, pdf_page_count, pdf_page_image};

#[cfg(target_os = "macos")]
pub use permission_guide::{
    GuideEvent, PermissionGuide, PermissionGuideError, declares_speech_recognition_use,
    open_speech_recognition_settings, reset_screen_recording_grant,
};

#[cfg(target_os = "macos")]
pub use preferences::{AccessibilityPreferences, accessibility_preferences};

#[cfg(target_os = "macos")]
pub use system::{SystemVersion, architecture, system_version};
