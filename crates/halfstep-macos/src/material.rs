use objc2::{MainThreadMarker, MainThreadOnly, rc::Retained, runtime::AnyClass};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    NSAutoresizingMaskOptions, NSGlassEffectView, NSGlassEffectViewStyle,
    NSUserInterfaceItemIdentification, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindow, NSWorkspace,
};
use objc2_foundation::{NSPoint, NSRect, ns_string};
use raw_window_handle::HasWindowHandle;

use crate::{NativeShellError, PanelPresentation, shell};

// The expanded panel keeps a stable corner radius while the compact pill scales.
const EXPANDED_CORNER_RADIUS: f64 = 18.0;

/// The native material installed behind the panel's renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelMaterial {
    /// AppKit's public Liquid Glass material on macOS 26 and later.
    LiquidGlass,
    /// AppKit visual-effect material on earlier supported macOS versions.
    Vibrancy,
}

/// The native appearance inherited by the panel's material and other AppKit views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelAppearance {
    /// Follow the system appearance without a window-specific override.
    #[default]
    System,
    /// Use Aqua for a light panel.
    Light,
    /// Use Dark Aqua for a dark panel.
    Dark,
}

/// Installs one native material around the existing renderer without replacing its window.
///
/// The caller must enable a transparent rendering surface and avoid opaque root
/// backgrounds. On macOS 26+, the existing renderer becomes the glass view's
/// `contentView`, as required for AppKit's content treatment. Earlier systems use
/// an `NSVisualEffectView`. Both materials follow Reduce Transparency automatically.
/// The original window content host retains the material, and repeated calls reuse it.
///
/// # Errors
///
/// Returns an error off the main thread or when the native window or content host
/// is unavailable. The caller can retain a solid background if installation fails.
pub fn install_panel_material(
    handle: &impl HasWindowHandle,
) -> Result<PanelMaterial, NativeShellError> {
    let main_thread = MainThreadMarker::new().ok_or(NativeShellError::NotMainThread)?;
    let renderer = shell::native_view(handle)?;
    let window = renderer
        .window()
        .ok_or(NativeShellError::WindowUnavailable)?;

    if let Some(material) = material_view(&window) {
        return Ok(material_kind(&material));
    }

    let host = window
        .contentView()
        .ok_or(NativeShellError::MaterialUnavailable)?;
    let first_responder_was_renderer = window.firstResponder().is_some_and(|responder| {
        Retained::as_ptr(&responder).cast::<NSView>() == Retained::as_ptr(&renderer)
    });
    let autoresize =
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable;
    let material = if glass_available() {
        let glass =
            NSGlassEffectView::initWithFrame(NSGlassEffectView::alloc(main_thread), host.bounds());
        glass.setIdentifier(Some(ns_string!("dev.exsesx.halfstep.material")));
        glass.setAutoresizingMask(autoresize);
        glass.setStyle(NSGlassEffectViewStyle::Regular);
        glass.setCornerRadius(EXPANDED_CORNER_RADIUS);
        host.addSubview(&glass);
        glass.setContentView(Some(&renderer));

        PanelMaterial::LiquidGlass
    } else {
        let vibrancy = NSVisualEffectView::initWithFrame(
            NSVisualEffectView::alloc(main_thread),
            host.bounds(),
        );
        vibrancy.setIdentifier(Some(ns_string!("dev.exsesx.halfstep.material")));
        vibrancy.setAutoresizingMask(autoresize);
        vibrancy.setMaterial(NSVisualEffectMaterial::HUDWindow);
        vibrancy.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        vibrancy.setState(NSVisualEffectState::Active);
        vibrancy.setWantsLayer(true);

        if let Some(layer) = vibrancy.layer() {
            layer.setCornerRadius(EXPANDED_CORNER_RADIUS);
            layer.setMasksToBounds(true);
        }

        host.addSubview(&vibrancy);
        vibrancy.addSubview(&renderer);
        renderer.setFrame(NSRect::new(NSPoint::ZERO, vibrancy.bounds().size));
        renderer.setAutoresizingMask(autoresize);

        PanelMaterial::Vibrancy
    };

    if first_responder_was_renderer {
        window.makeFirstResponder(Some(&renderer));
    }

    Ok(material)
}

/// Keeps the native material aligned with the panel's selected light or dark theme.
///
/// System clears the window's appearance override so AppKit follows future system
/// changes. This does not change the UI framework's theme; the caller updates both.
///
/// # Errors
///
/// Returns an error for unavailable windows, non-main-thread calls, or a missing
/// named AppKit appearance.
pub fn set_panel_appearance(
    handle: &impl HasWindowHandle,
    appearance: PanelAppearance,
) -> Result<(), NativeShellError> {
    let window = shell::native_window(handle)?;
    let appearance = match appearance {
        PanelAppearance::System => None,
        PanelAppearance::Light | PanelAppearance::Dark => {
            // SAFETY: These immutable appearance names are exported by AppKit and
            // have existed since before the application's macOS 15 minimum.
            let name = unsafe {
                match appearance {
                    PanelAppearance::Light => NSAppearanceNameAqua,
                    _ => NSAppearanceNameDarkAqua,
                }
            };

            Some(
                NSAppearance::appearanceNamed(name)
                    .ok_or(NativeShellError::AppearanceUnavailable)?,
            )
        }
    };
    window.setAppearance(appearance.as_deref());

    Ok(())
}

/// Reads whether the user prefers opaque surfaces in macOS accessibility settings.
///
/// # Errors
///
/// Returns an error when called outside the main thread.
pub fn prefers_reduced_transparency() -> Result<bool, NativeShellError> {
    let _main_thread = MainThreadMarker::new().ok_or(NativeShellError::NotMainThread)?;

    Ok(NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceTransparency())
}

pub(super) fn set_material_presentation(window: &NSWindow, presentation: PanelPresentation) {
    let Some(material) = material_view(window) else {
        return;
    };
    let radius = match presentation {
        PanelPresentation::Expanded => EXPANDED_CORNER_RADIUS,
        PanelPresentation::Collapsed => {
            let size = material.bounds().size;

            size.width.min(size.height) / 2.0
        }
    };

    if glass_available()
        && let Some(glass) = material.downcast_ref::<NSGlassEffectView>()
    {
        glass.setCornerRadius(radius);
    } else if let Some(layer) = material.layer() {
        layer.setCornerRadius(radius);
    }
}

fn glass_available() -> bool {
    AnyClass::get(c"NSGlassEffectView").is_some()
}

pub(super) fn material_view(window: &NSWindow) -> Option<Retained<NSView>> {
    window.contentView()?.subviews().iter().find(|view| {
        view.identifier().as_deref() == Some(ns_string!("dev.exsesx.halfstep.material"))
    })
}

fn material_kind(view: &NSView) -> PanelMaterial {
    if glass_available() && view.downcast_ref::<NSGlassEffectView>().is_some() {
        PanelMaterial::LiquidGlass
    } else {
        PanelMaterial::Vibrancy
    }
}
