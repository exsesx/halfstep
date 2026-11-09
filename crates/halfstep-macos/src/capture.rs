use std::{error::Error, fmt, time::SystemTime};

/// Metadata describing one completed screenshot and its encoded dimensions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CaptureMetadata {
    /// Encoded JPEG width in pixels.
    pub width: usize,
    /// Encoded JPEG height in pixels.
    pub height: usize,
    /// Core Graphics identifier of the display this capture shows.
    pub display_id: u32,
    /// Local time when ScreenCaptureKit delivered the image, not its presentation timestamp.
    pub captured_at: SystemTime,
    /// Process excluded by the application filter, including all of its windows.
    pub excluded_application_pid: u32,
}

/// One display screenshot, encoded in memory with Halfstep's windows excluded.
///
/// The JPEG has a maximum edge of 2576 pixels and contains at most 5 MiB.
/// This owned result may cross executor threads. Debug output omits image bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct CapturedImage {
    /// Capture provenance and the actual encoded dimensions.
    pub metadata: CaptureMetadata,
    /// Encoded `image/jpeg` bytes, ready for an explicit attachment action.
    pub jpeg: Vec<u8>,
}

impl fmt::Debug for CapturedImage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CapturedImage")
            .field("metadata", &self.metadata)
            .field("jpeg_bytes", &self.jpeg.len())
            .finish()
    }
}

/// Failure to obtain one screenshot with the application's windows excluded.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CaptureError {
    /// This probe is only implemented on macOS.
    UnsupportedPlatform,
    /// macOS declined Screen Recording access.
    PermissionDenied,
    /// The requested display was absent from the shareable content returned by macOS.
    DisplayUnavailable,
    /// The current application could not be identified for exclusion.
    ApplicationUnavailable,
    /// ScreenCaptureKit returned neither the requested content nor an error.
    MissingContent,
    /// The native completion handler was released without delivering a result.
    CompletionDropped,
    /// The capture did not finish in the time the caller allowed.
    TimedOut,
    /// The native image could not be resized or encoded as a nonempty JPEG.
    ImageEncodingFailed,
    /// The encoded image exceeded the attachment's 5 MiB limit.
    ImageTooLarge {
        /// Number of bytes produced by the encoder.
        bytes: usize,
    },
    /// A native failure, preserved as an owned diagnostic rather than an Objective-C object.
    Native {
        /// The NSError domain reported by macOS.
        domain: String,
        /// The NSError code reported by macOS.
        code: isize,
        /// The localized explanation reported by macOS.
        message: String,
    },
}

impl fmt::Display for CaptureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => formatter.write_str("screen capture requires macOS"),
            Self::PermissionDenied => formatter.write_str(
                "screen recording permission denied; enable Halfstep in System Settings > Privacy & Security > Screen & System Audio Recording, then retry",
            ),
            Self::DisplayUnavailable => formatter.write_str("display is unavailable for capture"),
            Self::ApplicationUnavailable => formatter.write_str(
                "cannot identify Halfstep for exclusion; keep its window open and retry",
            ),
            Self::MissingContent => formatter.write_str("screen capture returned no content"),
            Self::CompletionDropped => formatter.write_str("screen capture ended without a result"),
            Self::TimedOut => formatter.write_str("screen capture took too long; try again"),
            Self::ImageEncodingFailed => formatter.write_str("could not encode the screenshot as JPEG"),
            Self::ImageTooLarge { bytes } => write!(
                formatter,
                "encoded screenshot is too large ({bytes} bytes; maximum is 5 MiB)"
            ),
            Self::Native { domain, code, message } => {
                write!(formatter, "screen capture failed ({domain}, {code}): {message}")
            }
        }
    }
}

impl Error for CaptureError {}

/// Captures the main display once after an explicit user action and returns an owned JPEG.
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
/// missing native output, failed encoding, oversized output, unsupported platforms,
/// or other ScreenCaptureKit failures.
pub async fn capture_main_display() -> Result<CapturedImage, CaptureError> {
    #[cfg(target_os = "macos")]
    {
        crate::screen_capture::capture_main_display().await
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err(CaptureError::UnsupportedPlatform)
    }
}

/// Captures the display with this Core Graphics identifier once, like
/// [`capture_main_display`], with the same limits, exclusions, and consent rules.
///
/// # Errors
///
/// Returns the same typed errors as [`capture_main_display`];
/// [`CaptureError::DisplayUnavailable`] means the display is not connected.
pub async fn capture_display(display_id: u32) -> Result<CapturedImage, CaptureError> {
    #[cfg(target_os = "macos")]
    {
        crate::screen_capture::capture_display(display_id).await
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;

        Err(CaptureError::UnsupportedPlatform)
    }
}

/// The Core Graphics identifier of the display under the mouse pointer.
///
/// Falls back to the main display when called off the main thread or when no
/// screen contains the pointer. Reads only the pointer location and screen frames;
/// it needs no permission and captures nothing.
#[must_use]
pub fn display_under_pointer() -> u32 {
    #[cfg(target_os = "macos")]
    {
        crate::screen_capture::display_under_pointer()
    }

    #[cfg(not(target_os = "macos"))]
    {
        0
    }
}
