use objc2_app_kit::NSView;
use objc2_foundation::NSRect;
use objc2_quartz_core::CAMetalLayer;
use raw_window_handle::HasWindowHandle;

use crate::{NativeShellError, PanelSize, material, shell};

/// A numeric native rectangle in its owning view's coordinate system, measured in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeometryRect {
    /// Horizontal origin.
    pub x: f64,
    /// Vertical origin, using AppKit's native coordinates.
    pub y: f64,
    /// Horizontal extent.
    pub width: f64,
    /// Vertical extent.
    pub height: f64,
}

/// A native view's parent-relative frame and local bounds, without content or pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewGeometry {
    /// Position and size in the parent view's coordinates.
    pub frame: GeometryRect,
    /// The view's local drawing coordinates.
    pub bounds: GeometryRect,
}

/// A read-only geometry snapshot for diagnosing native view and renderer size mismatches.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelGeometry {
    /// The outer window frame in AppKit screen coordinates.
    pub window_frame: GeometryRect,
    /// The original window content host used by GPUI for its layout size.
    pub content_host: ViewGeometry,
    /// The installed glass or vibrancy view, when present.
    pub material: Option<ViewGeometry>,
    /// The existing GPUI renderer view identified by its safe window handle.
    pub renderer: ViewGeometry,
    /// The renderer backing layer's bounds in points, when layer-backed.
    pub renderer_layer_bounds: Option<GeometryRect>,
    /// The Metal drawable size in physical pixels, when the renderer uses Metal.
    pub metal_drawable_size: Option<PanelSize>,
    /// The window's conversion factor from screen points to physical pixels.
    pub backing_scale_factor: f64,
}

/// Reads panel geometry without forcing layout, resizing views, or reading rendered content.
///
/// This opt-in diagnostic performs no logging. Callers can compare a snapshot
/// immediately after a presentation change with one after the next rendered frame.
///
/// # Errors
///
/// Returns an error for unavailable native windows or content hosts, or when called
/// outside the main thread.
pub fn panel_geometry(handle: &impl HasWindowHandle) -> Result<PanelGeometry, NativeShellError> {
    let renderer = shell::native_view(handle)?;
    let window = renderer
        .window()
        .ok_or(NativeShellError::WindowUnavailable)?;
    let host = window
        .contentView()
        .ok_or(NativeShellError::MaterialUnavailable)?;
    let material = material::material_view(&window);
    let layer = renderer.layer();
    let metal_drawable_size = layer
        .as_ref()
        .and_then(|layer| layer.downcast_ref::<CAMetalLayer>())
        .map(|metal| {
            let size = metal.drawableSize();

            PanelSize {
                width: size.width,
                height: size.height,
            }
        });

    Ok(PanelGeometry {
        window_frame: rect(window.frame()),
        content_host: view_geometry(&host),
        material: material.as_deref().map(view_geometry),
        renderer: view_geometry(&renderer),
        renderer_layer_bounds: layer.as_ref().map(|layer| rect(layer.bounds())),
        metal_drawable_size,
        backing_scale_factor: window.backingScaleFactor(),
    })
}

fn view_geometry(view: &NSView) -> ViewGeometry {
    ViewGeometry {
        frame: rect(view.frame()),
        bounds: rect(view.bounds()),
    }
}

fn rect(rect: NSRect) -> GeometryRect {
    GeometryRect {
        x: rect.origin.x,
        y: rect.origin.y,
        width: rect.size.width,
        height: rect.size.height,
    }
}
