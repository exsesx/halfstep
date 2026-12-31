use std::{error::Error, fmt};

/// Metadata describing one completed screenshot and its encoded dimensions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CaptureMetadata {
    /// Encoded JPEG width in pixels.
    pub width: usize,
    /// Encoded JPEG height in pixels.
    pub height: usize,
}

/// One display screenshot, encoded in memory with Halfstep's windows excluded.
///
/// The JPEG has a maximum edge of 2576 pixels and contains at most 5 MiB.
/// This owned result may cross executor threads. Debug output omits image bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct CapturedImage {
    /// The actual encoded dimensions.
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
