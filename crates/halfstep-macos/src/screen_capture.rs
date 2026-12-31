use std::process;

use async_channel::Sender;
use block2::RcBlock;
use objc2::{AllocAnyThread, MainThreadMarker, rc::autoreleasepool};
use objc2_app_kit::{NSEvent, NSScreen};
use objc2_core_foundation::{
    CFData, CFDictionary, CFMutableData, CFNumber, CFRetained, CFString, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{self as graphics, CGContext, CGImage, CGInterpolationQuality};
use objc2_foundation::{NSArray, NSError, NSNumber, NSPoint, NSRect, ns_string};
use objc2_image_io::{CGImageDestination, kCGImageDestinationLossyCompressionQuality};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCStreamErrorCode, SCStreamErrorDomain,
};

use raw_window_handle::HasWindowHandle;

use crate::{CaptureError, CaptureMetadata, CapturedImage};

const MAX_IMAGE_EDGE: usize = 2576;
const MAX_JPEG_BYTES: usize = 5 * 1024 * 1024;
const JPEG_QUALITY: f64 = 0.85;

type CaptureResult = Result<CapturedImage, CaptureError>;

/// Captures the display with this Core Graphics identifier once after an explicit
/// user action and returns an owned JPEG.
///
/// Polling this future may trigger the macOS Screen Recording consent dialog. Call it
/// only from a user-requested capture action. All windows owned by this process are
/// excluded. The native completion handler resizes and encodes the image in memory
/// before returning owned bytes. The maximum edge is 2576 pixels, JPEG quality is
/// 0.85, and output larger than 5 MiB is rejected. This function does not save or
/// upload the image, and no capture stream is started.
///
/// Requires macOS 15 or later. The caller supplies its executor; this function does
/// not create threads or a Tokio runtime. Dropping an already-polled future discards
/// its result but does not cancel the native request already submitted to macOS.
///
/// # Errors
///
/// Returns a typed error for denied permission, unavailable display or application,
/// missing native output, failed encoding, oversized output or other ScreenCaptureKit
/// failures. [`CaptureError::DisplayUnavailable`] means the display is not connected.
pub async fn capture_display(display_id: u32) -> Result<CapturedImage, CaptureError> {
    let (sender, receiver) = async_channel::bounded(1);
    start_capture(display_id, sender);

    receiver
        .recv()
        .await
        .map_err(|_| CaptureError::CompletionDropped)?
}

/// The Core Graphics identifier of the display under the mouse pointer.
///
/// Falls back to the main display when called off the main thread or when no
/// screen contains the pointer. Reads only the pointer location and screen frames;
/// it needs no permission and captures nothing.
#[must_use]
pub fn display_under_pointer() -> u32 {
    let Some(main_thread) = MainThreadMarker::new() else {
        return graphics::CGMainDisplayID();
    };

    let pointer = NSEvent::mouseLocation();
    NSScreen::screens(main_thread)
        .iter()
        .find(|screen| contains(screen.frame(), pointer))
        .and_then(|screen| {
            screen
                .deviceDescription()
                .objectForKey(ns_string!("NSScreenNumber"))
        })
        .and_then(|number| number.downcast::<NSNumber>().ok())
        .map_or_else(
            || graphics::CGMainDisplayID(),
            |number| number.unsignedIntValue(),
        )
}

/// The Core Graphics identifier of the display showing most of `handle`'s window,
/// or the main display when that cannot be read, such as off the main thread.
/// It needs no permission and captures nothing.
#[must_use]
pub fn display_of_window(handle: &impl HasWindowHandle) -> u32 {
    crate::shell::native_window(handle)
        .ok()
        .and_then(|window| window.screen())
        .and_then(|screen| {
            screen
                .deviceDescription()
                .objectForKey(ns_string!("NSScreenNumber"))
        })
        .and_then(|number| number.downcast::<NSNumber>().ok())
        .map_or_else(
            || graphics::CGMainDisplayID(),
            |number| number.unsignedIntValue(),
        )
}

/// Half-open on the far edges, so a pointer on a shared border picks one display.
pub(super) fn contains(frame: NSRect, point: NSPoint) -> bool {
    point.x >= frame.origin.x
        && point.x < frame.origin.x + frame.size.width
        && point.y >= frame.origin.y
        && point.y < frame.origin.y + frame.size.height
}

fn start_capture(display_id: u32, sender: Sender<CaptureResult>) {
    let completion = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            autoreleasepool(|_| {
                // SAFETY: ScreenCaptureKit supplies either null or live objects for the
                // duration of this completion handler. Neither reference escapes it.
                let (content, error) = unsafe { (content.as_ref(), error.as_ref()) };
                let result = match (content, error) {
                    (_, Some(error)) => Err(native_error(error)),
                    (Some(content), None) => capture_content(content, display_id, &sender),
                    (None, None) => Err(CaptureError::MissingContent),
                };

                if let Err(error) = result {
                    let _ = sender.try_send(Err(error));
                }
            });
        },
    );

    // SAFETY: The completion block owns its Send + Sync channel sender, borrows no
    // stack state, and ScreenCaptureKit copies it for its asynchronous invocation.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true,
            false,
            &completion,
        );
    }
}

fn capture_content(
    content: &SCShareableContent,
    display_id: u32,
    sender: &Sender<CaptureResult>,
) -> Result<(), CaptureError> {
    let process_id = process::id();

    // SAFETY: The content is borrowed from a live ScreenCaptureKit completion.
    // These read-only accessors return retained immutable arrays.
    let (displays, applications) = unsafe { (content.displays(), content.applications()) };
    let display = displays
        .iter()
        .find(|display| {
            // SAFETY: Each display is retained by the array during this accessor call.
            unsafe { display.displayID() == display_id }
        })
        .ok_or(CaptureError::DisplayUnavailable)?;
    let application = applications
        .iter()
        .find(|application| {
            // SAFETY: Each application is retained by the array during this accessor call.
            u32::try_from(unsafe { application.processID() }) == Ok(process_id)
        })
        .ok_or(CaptureError::ApplicationUnavailable)?;
    let excluded_applications = NSArray::from_slice(&[&*application]);
    let excepting_windows = NSArray::new();

    // SAFETY: All inputs are retained objects from the same shareable-content
    // snapshot. The empty exception list excludes every window owned by our process.
    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
            SCContentFilter::alloc(),
            &display,
            &excluded_applications,
            &excepting_windows,
        )
    };

    // SAFETY: These setters affect only this newly created configuration. The
    // filter's point rectangle and scale describe the selected display in pixels.
    let configuration = unsafe {
        let configuration = SCStreamConfiguration::new();
        let size = filter.contentRect().size;
        let scale = f64::from(filter.pointPixelScale());
        let (width, height) = bounded_dimensions(
            (size.width * scale) as usize,
            (size.height * scale) as usize,
        )?;
        configuration.setWidth(width);
        configuration.setHeight(height);
        configuration.setShowsCursor(false);
        configuration.setCapturesAudio(false);
        configuration.setColorSpaceName(graphics::kCGColorSpaceSRGB);

        configuration
    };

    let sender = sender.clone();
    let completion = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        autoreleasepool(|_| {
            // SAFETY: ScreenCaptureKit owns these nullable objects throughout this
            // callback. Encoding finishes synchronously before its owned bytes leave it.
            let (image, error) = unsafe { (image.as_ref(), error.as_ref()) };
            let result = capture_result(image, error);
            let _ = sender.try_send(result);
        });
    });

    // SAFETY: The native API retains the filter/configuration and copies the block
    // for the one-shot request. The block captures owned thread-safe Rust data only.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            &filter,
            &configuration,
            Some(&completion),
        );
    }

    Ok(())
}

fn capture_result(image: Option<&CGImage>, error: Option<&NSError>) -> CaptureResult {
    if let Some(error) = error {
        return Err(native_error(error));
    }

    let image = image.ok_or(CaptureError::MissingContent)?;
    let (raw_width, raw_height) = (CGImage::width(Some(image)), CGImage::height(Some(image)));
    let (target_width, target_height) = bounded_dimensions(raw_width, raw_height)?;
    let already_ready = raw_width == target_width
        && raw_height == target_height
        && matches!(
            CGImage::alpha_info(Some(image)),
            graphics::CGImageAlphaInfo::None
                | graphics::CGImageAlphaInfo::NoneSkipFirst
                | graphics::CGImageAlphaInfo::NoneSkipLast
        );
    let (jpeg, width, height) = if already_ready {
        (encode_jpeg(image)?, raw_width, raw_height)
    } else {
        let (resized, width, height) = resized_image(image)?;

        (encode_jpeg(&resized)?, width, height)
    };

    Ok(CapturedImage {
        metadata: CaptureMetadata { width, height },
        jpeg,
    })
}

fn bounded_dimensions(width: usize, height: usize) -> Result<(usize, usize), CaptureError> {
    if width == 0 || height == 0 {
        return Err(CaptureError::ImageEncodingFailed);
    }

    let longest = width.max(height);
    if longest <= MAX_IMAGE_EDGE {
        return Ok((width, height));
    }

    let scale = MAX_IMAGE_EDGE as f64 / longest as f64;

    Ok((
        ((width as f64 * scale).round() as usize).max(1),
        ((height as f64 * scale).round() as usize).max(1),
    ))
}

fn resized_image(image: &CGImage) -> Result<(CFRetained<CGImage>, usize, usize), CaptureError> {
    let (width, height) =
        bounded_dimensions(CGImage::width(Some(image)), CGImage::height(Some(image)))?;
    let context = rgb_context(width, height)?;
    let bounds = CGRect::new(CGPoint::ZERO, CGSize::new(width as f64, height as f64));
    CGContext::set_rgb_fill_color(Some(&context), 1., 1., 1., 1.);
    CGContext::fill_rect(Some(&context), bounds);
    CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::High);
    CGContext::draw_image(Some(&context), bounds, Some(image));
    let image = graphics::CGBitmapContextCreateImage(Some(&context))
        .ok_or(CaptureError::ImageEncodingFailed)?;

    Ok((image, width, height))
}

fn rgb_context(width: usize, height: usize) -> Result<CFRetained<CGContext>, CaptureError> {
    crate::bitmap::rgb_context(width, height).ok_or(CaptureError::ImageEncodingFailed)
}

fn encode_jpeg(image: &CGImage) -> Result<Vec<u8>, CaptureError> {
    let data = CFMutableData::new(None, 0).ok_or(CaptureError::ImageEncodingFailed)?;
    let image_type = CFString::from_static_str("public.jpeg");
    // SAFETY: The destination writes to retained mutable data, the image type is
    // the standard JPEG UTI, and no untyped options dictionary is passed.
    let destination = unsafe { CGImageDestination::with_data(&data, &image_type, 1, None) }
        .ok_or(CaptureError::ImageEncodingFailed)?;
    let quality = CFNumber::new_f64(JPEG_QUALITY);
    // SAFETY: ImageIO exports this immutable key; its value is a CFNumber in 0..=1.
    let properties = CFDictionary::from_slices(
        &[unsafe { kCGImageDestinationLossyCompressionQuality }],
        &[&*quality],
    );
    // SAFETY: The only dictionary entry has ImageIO's documented key/value types.
    unsafe { destination.add_image(image, Some(properties.as_ref())) };

    // SAFETY: Exactly the declared one image has been added. The destination and
    // its data remain retained here and are not accessed concurrently.
    if !unsafe { destination.finalize() } {
        return Err(CaptureError::ImageEncodingFailed);
    }

    jpeg_bytes(&data)
}

fn jpeg_bytes(data: &CFData) -> Result<Vec<u8>, CaptureError> {
    if data.is_empty() {
        return Err(CaptureError::ImageEncodingFailed);
    }

    if data.len() > MAX_JPEG_BYTES {
        return Err(CaptureError::ImageTooLarge { bytes: data.len() });
    }

    Ok(data.to_vec())
}

fn native_error(error: &NSError) -> CaptureError {
    let domain = error.domain();
    let code = error.code();

    // SAFETY: ScreenCaptureKit exports this immutable NSString for the process lifetime.
    if &*domain == unsafe { SCStreamErrorDomain } && code == SCStreamErrorCode::UserDeclined.0 {
        return CaptureError::PermissionDenied;
    }

    CaptureError::Native {
        domain: domain.to_string(),
        code,
        message: error.localizedDescription().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use objc2_foundation::NSString;
    use objc2_image_io::CGImageSource;

    use super::*;

    fn synthetic_image(width: usize, height: usize) -> CFRetained<CGImage> {
        let context = rgb_context(width, height).expect("synthetic RGB context");
        let width = width as f64;
        let height = height as f64;
        CGContext::set_rgb_fill_color(Some(&context), 1., 0., 0., 1.);
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(CGPoint::ZERO, CGSize::new(width / 2., height)),
        );
        CGContext::set_rgb_fill_color(Some(&context), 0., 0., 1., 1.);
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(
                CGPoint::new(width / 2., 0.),
                CGSize::new(width / 2., height),
            ),
        );

        graphics::CGBitmapContextCreateImage(Some(&context)).expect("synthetic image")
    }

    #[test]
    fn encoded_capture_is_a_decodable_bounded_jpeg_with_preserved_image_content() {
        let original = synthetic_image(4096, 1024);

        let captured = capture_result(Some(&original), None).expect("encoded capture");
        let data = CFData::from_bytes(&captured.jpeg);
        // SAFETY: The input is immutable owned data and no options are supplied.
        let source = unsafe { CGImageSource::with_data(&data, None) }.expect("JPEG source");
        // SAFETY: The source contains exactly one image and no options are supplied.
        let decoded = unsafe { source.image_at_index(0, None) }.expect("decoded JPEG");

        // SAFETY: This is a live source created from the encoded owned data above.
        let image_type = unsafe { source.r#type() };

        assert_eq!(
            image_type.as_deref(),
            Some(&*CFString::from_static_str("public.jpeg"))
        );
        assert_eq!(CGImage::width(Some(&decoded)), 2576);
        assert_eq!(CGImage::height(Some(&decoded)), 644);
        assert_eq!(captured.metadata.width, 2576);
        assert_eq!(captured.metadata.height, 644);
        assert!(captured.jpeg.len() <= MAX_JPEG_BYTES);
        assert!(captured.jpeg.starts_with(&[0xff, 0xd8, 0xff]));

        // Decode into a known 8-bit RGB layout to catch blank or lost pixel content.
        let context = rgb_context(2, 1).expect("pixel-check context");
        CGContext::draw_image(
            Some(&context),
            CGRect::new(CGPoint::ZERO, CGSize::new(2., 1.)),
            Some(&decoded),
        );
        let pixels = graphics::CGBitmapContextGetData(Some(&context)).cast::<u8>();
        assert!(!pixels.is_null());
        // SAFETY: The live context owns at least two 4-byte pixels, and no drawing
        // or mutation occurs while this test borrows their first eight bytes.
        let pixels = unsafe { std::slice::from_raw_parts(pixels, 8) };

        assert!(pixels[0] > 200 && pixels[2] < 30, "left side remains red");
        assert!(pixels[4] < 30 && pixels[6] > 200, "right side remains blue");
    }

    #[test]
    fn dimensions_preserve_portrait_and_small_images_without_upscaling() {
        assert_eq!(bounded_dimensions(1024, 4096), Ok((644, 2576)));
        assert_eq!(bounded_dimensions(320, 180), Ok((320, 180)));
        assert_eq!(bounded_dimensions(1, 8192), Ok((1, 2576)));
        assert_eq!(
            bounded_dimensions(0, 100),
            Err(CaptureError::ImageEncodingFailed)
        );

        let original = synthetic_image(64, 32);
        let captured = capture_result(Some(&original), None).expect("small capture");

        assert_eq!(
            (captured.metadata.width, captured.metadata.height),
            (64, 32)
        );
        assert!(!format!("{captured:?}").contains("[255,"));
    }

    #[test]
    fn empty_and_oversized_encoded_results_are_explicit_errors() {
        let data = CFMutableData::new(None, 0).expect("empty encoding output");

        assert_eq!(jpeg_bytes(&data), Err(CaptureError::ImageEncodingFailed));

        CFMutableData::set_length(Some(&data), (MAX_JPEG_BYTES + 1) as isize);

        assert_eq!(
            jpeg_bytes(&data),
            Err(CaptureError::ImageTooLarge {
                bytes: MAX_JPEG_BYTES + 1
            })
        );
    }

    #[test]
    fn only_screen_capture_denials_read_as_permission_denied() {
        // SAFETY: The framework error domain is static; no user-info dictionary is supplied.
        let denied = unsafe {
            NSError::errorWithDomain_code_userInfo(
                SCStreamErrorDomain,
                SCStreamErrorCode::UserDeclined.0,
                None,
            )
        };

        assert_eq!(
            capture_result(None, Some(&denied)),
            Err(CaptureError::PermissionDenied)
        );

        let domain = NSString::from_str("test.other-domain");
        // SAFETY: The domain is live for the call; no user-info dictionary is supplied.
        let error = unsafe {
            NSError::errorWithDomain_code_userInfo(&domain, SCStreamErrorCode::UserDeclined.0, None)
        };

        let result = capture_result(None, Some(&error));

        assert!(
            matches!(result, Err(CaptureError::Native { domain, code: -3801, .. }) if domain == "test.other-domain")
        );
        assert_eq!(
            capture_result(None, None),
            Err(CaptureError::MissingContent)
        );
    }

    #[test]
    fn a_pointer_on_a_shared_display_edge_belongs_to_one_display() {
        let left = NSRect::new(
            NSPoint::new(0., 0.),
            objc2_foundation::NSSize::new(1440., 900.),
        );
        let right = NSRect::new(
            NSPoint::new(1440., 0.),
            objc2_foundation::NSSize::new(1920., 1080.),
        );
        let border = NSPoint::new(1440., 450.);

        assert!(contains(left, NSPoint::new(0., 0.)));
        assert!(!contains(left, border));
        assert!(contains(right, border));
        assert!(!contains(right, NSPoint::new(3360., 500.)));
    }

    #[test]
    fn capture_future_and_results_can_cross_executor_threads() {
        fn assert_send<T: Send>(_: T) {}
        fn assert_send_sync<T: Send + Sync>() {}

        // Constructing and dropping the unpolled future performs no native calls.
        assert_send(crate::capture_display(1));
        assert_send_sync::<CapturedImage>();
        assert_send_sync::<CaptureMetadata>();
        assert_send_sync::<CaptureError>();
    }
}
