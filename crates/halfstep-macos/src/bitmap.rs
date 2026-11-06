//! The offscreen sRGB bitmap that screenshots and PDF pages are drawn into.

use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{self as graphics, CGColorSpace, CGContext, CGImageAlphaInfo};

/// An 8-bit sRGB context without alpha, owning its own pixel buffer.
pub(crate) fn rgb_context(width: usize, height: usize) -> Option<CFRetained<CGContext>> {
    // SAFETY: Core Graphics exports this immutable color-space name for process lifetime.
    let color_space = CGColorSpace::with_name(Some(unsafe { graphics::kCGColorSpaceSRGB }))?;

    // SAFETY: A null data pointer makes Core Graphics allocate and own the buffer.
    // The 8-bit RGB/skip-alpha layout is supported, and a zero row stride lets the
    // framework choose its required alignment. No Rust buffer is borrowed by it.
    unsafe {
        graphics::CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            0,
            Some(&color_space),
            CGImageAlphaInfo::NoneSkipLast.0,
        )
    }
}
