//! The offscreen sRGB bitmap that screenshots and PDF pages are drawn into.

use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    self as graphics, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
};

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

/// An 8-bit sRGB context drawing directly into caller-owned `bgra` pixels in little-endian
/// premultiplied BGRA order (the pixel layout GPUI textures expect).
///
/// # Safety
/// `bgra` must stay pinned and outlive the returned `CGContext` without being accessed
/// concurrently while Core Graphics draws into it.
pub(crate) unsafe fn bgra_context_in(
    bgra: &mut [u8],
    width: usize,
    height: usize,
) -> Option<CFRetained<CGContext>> {
    let stride = width.checked_mul(4)?;
    let required = stride.checked_mul(height)?;
    if bgra.len() < required {
        return None;
    }

    // SAFETY: Core Graphics exports this immutable color-space name for process lifetime.
    let color_space = CGColorSpace::with_name(Some(unsafe { graphics::kCGColorSpaceSRGB }))?;
    let bitmap_info =
        CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0;

    // SAFETY: Caller guarantees `bgra` stays valid and exclusively owned by this context
    // for the context's lifetime, and `bgra.len() >= stride * height`.
    unsafe {
        graphics::CGBitmapContextCreate(
            bgra.as_mut_ptr().cast(),
            width,
            height,
            8,
            stride,
            Some(&color_space),
            bitmap_info,
        )
    }
}
