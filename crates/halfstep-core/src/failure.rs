//! Sanitized failure categories and diagnostics that are safe to persist, export, and log.
//!
//! Nothing here carries provider bodies, URLs, headers, credentials, or conversation text.
//! Provider error codes are reduced to an allowlist before they are stored.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ProviderError;

/// What kind of problem stopped an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum FailureKind {
    /// The provider could not be reached or the connection failed mid-transfer.
    Network,
    /// Credentials were rejected, expired, signed out, or could not be verified.
    Authentication,
    /// The connection is valid but not allowed to use this model or plan feature.
    Permission,
    /// A usage or rate limit was reached.
    UsageLimit,
    /// The selected model or route is unavailable for this connection.
    ModelUnavailable,
    /// The provider rejected the request as invalid.
    InvalidRequest,
    /// The provider reported a temporary server-side failure.
    ProviderUnavailable,
    /// The reply ended before the provider's successful terminator.
    IncompleteResponse,
    /// The provider returned data Halfstep could not read.
    MalformedResponse,
    /// Halfstep could not read or write its own protected credentials.
    Credentials,
    /// A required account, model, or key has not been chosen or saved.
    Configuration,
    /// The conversation exceeded the configured context budget.
    ContextLimit,
    /// The reply exceeded the configured response size limit.
    ResponseLimit,
    /// Local work was interrupted before it finished.
    Interrupted,
    /// Any other failure, including categories written by a newer version.
    #[serde(other)]
    Other,
}

/// The step that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Operation {
    Inference,
    ModelCatalog,
    TokenExchange,
    IdentityVerification,
    SignIn,
    Revocation,
    Keychain,
    #[serde(other)]
    Other,
}

/// Provider error codes Halfstep acts on. Any other code is stored only as `Unrecognized`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ProviderCode {
    SubscriptionSharingUserNotEligible,
    SubscriptionSharingUsageLimitExceeded,
    SubscriptionSharingUsageUnavailable,
    SubscriptionSharingUnsupportedCapability,
    SubscriptionSharingRouteNotSupported,
    SubscriptionSharingInvalidUser,
    ChatpassScopeNotAuthorized,
    ChatpassInvalidAuthorizationContext,
    InvalidGrant,
    InvalidRefreshToken,
    TokenExpired,
    RefreshTokenExpired,
    RefreshTokenInvalidated,
    RefreshTokenReused,
    #[serde(other)]
    Unrecognized,
}

impl ProviderCode {
    /// Reduces a provider-supplied code to the allowlist, discarding unknown text.
    pub fn classify(code: &str) -> Self {
        match code {
            "subscription_sharing_user_not_eligible" => Self::SubscriptionSharingUserNotEligible,
            "subscription_sharing_usage_limit_exceeded" => {
                Self::SubscriptionSharingUsageLimitExceeded
            }
            "subscription_sharing_usage_unavailable" => Self::SubscriptionSharingUsageUnavailable,
            "subscription_sharing_unsupported_capability" => {
                Self::SubscriptionSharingUnsupportedCapability
            }
            "subscription_sharing_route_not_supported" => {
                Self::SubscriptionSharingRouteNotSupported
            }
            "subscription_sharing_invalid_user" => Self::SubscriptionSharingInvalidUser,
            "chatpass_v2_scope_not_authorized" => Self::ChatpassScopeNotAuthorized,
            "chatpass_v2_invalid_authorization_context" => {
                Self::ChatpassInvalidAuthorizationContext
            }
            "invalid_grant" => Self::InvalidGrant,
            "invalid_refresh_token" => Self::InvalidRefreshToken,
            "token_expired" => Self::TokenExpired,
            "refresh_token_expired" => Self::RefreshTokenExpired,
            "refresh_token_invalidated" => Self::RefreshTokenInvalidated,
            "refresh_token_reused" => Self::RefreshTokenReused,
            _ => Self::Unrecognized,
        }
    }

    /// Whether the code means the saved renewable session can never succeed again.
    pub fn ends_session(self) -> bool {
        matches!(
            self,
            Self::InvalidGrant
                | Self::InvalidRefreshToken
                | Self::TokenExpired
                | Self::RefreshTokenExpired
                | Self::RefreshTokenInvalidated
                | Self::RefreshTokenReused
        )
    }
}

/// How a network exchange failed before a usable reply arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Transport {
    Connect,
    Timeout,
    Request,
    Body,
    Decode,
    Redirect,
    #[serde(other)]
    Other,
}

/// The class of a JSON failure, matching `serde_json::error::Category`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum JsonCategory {
    Io,
    Syntax,
    Data,
    Eof,
    #[serde(other)]
    Other,
}

/// A JSON failure's class and position, without the input text or the decoder's message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JsonFailure {
    pub category: JsonCategory,
    pub line: u32,
    pub column: u32,
}

impl From<&serde_json::Error> for JsonFailure {
    fn from(error: &serde_json::Error) -> Self {
        let category = match error.classify() {
            serde_json::error::Category::Io => JsonCategory::Io,
            serde_json::error::Category::Syntax => JsonCategory::Syntax,
            serde_json::error::Category::Data => JsonCategory::Data,
            serde_json::error::Category::Eof => JsonCategory::Eof,
        };

        Self {
            category,
            line: u32::try_from(error.line()).unwrap_or(u32::MAX),
            column: u32::try_from(error.column()).unwrap_or(u32::MAX),
        }
    }
}

impl fmt::Display for JsonFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let category = match self.category {
            JsonCategory::Io => "read error",
            JsonCategory::Syntax => "syntax error",
            JsonCategory::Data => "unexpected data",
            JsonCategory::Eof => "unexpected end",
            JsonCategory::Other => "error",
        };

        write!(
            formatter,
            "JSON {category} at line {}, column {}",
            self.line, self.column
        )
    }
}

/// Allowlisted facts about a failure, suitable for logs, exports, and bug reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Diagnostic {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<Operation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<ProviderCode>,
    /// A macOS Security framework `OSStatus`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_status: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json: Option<JsonFailure>,
}

/// A presentable, categorized failure from a [`Backend`](crate::Backend).
///
/// The message is Halfstep's own wording, never provider or transport text.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct BackendError {
    kind: FailureKind,
    message: String,
    retryable: bool,
    diagnostic: Diagnostic,
}

impl BackendError {
    /// Creates a non-retryable failure with an application-written message.
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable: false,
            diagnostic: Diagnostic::default(),
        }
    }

    /// Replaces the wording with a more specific application-written message,
    /// keeping the kind, retry advice, and diagnostic.
    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    /// Marks the same request as reasonable to try again later.
    #[must_use]
    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }

    /// Records the failed step, keeping one set closer to the failure.
    #[must_use]
    pub fn during(mut self, operation: Operation) -> Self {
        self.diagnostic.operation.get_or_insert(operation);
        self
    }

    #[must_use]
    pub fn with_http_status(mut self, status: u16) -> Self {
        self.diagnostic.http_status = Some(status);
        self
    }

    /// Records a provider code after reducing it to [`ProviderCode`]'s allowlist.
    #[must_use]
    pub fn with_provider_code(mut self, code: &str) -> Self {
        self.diagnostic.provider_code = Some(ProviderCode::classify(code));
        self
    }

    #[must_use]
    pub fn with_os_status(mut self, status: i32) -> Self {
        self.diagnostic.os_status = Some(status);
        self
    }

    #[must_use]
    pub fn with_transport(mut self, transport: Transport) -> Self {
        self.diagnostic.transport = Some(transport);
        self
    }

    #[must_use]
    pub fn with_json(mut self, error: &serde_json::Error) -> Self {
        self.diagnostic.json = Some(JsonFailure::from(error));
        self
    }

    pub fn kind(&self) -> FailureKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_retryable(&self) -> bool {
        self.retryable
    }

    pub fn diagnostic(&self) -> &Diagnostic {
        &self.diagnostic
    }

    /// The persisted record of this failure, without its message.
    pub fn failure(&self) -> Failure {
        Failure {
            kind: self.kind,
            retryable: self.retryable,
            diagnostic: self.diagnostic,
        }
    }

    /// Reports this failure's sanitized diagnostic and converts it for presentation.
    #[must_use]
    pub fn report(self) -> ProviderError {
        self.failure().emit_diagnostic();

        self.into()
    }
}

impl From<BackendError> for ProviderError {
    fn from(error: BackendError) -> Self {
        Self {
            message: error.message,
        }
    }
}

/// The sanitized cause of a failed run or blocked request, saved with its history.
///
/// The presentable text stays in the neighboring `error` or `last_error` string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub kind: FailureKind,
    pub retryable: bool,
    #[serde(default)]
    pub diagnostic: Diagnostic,
}

impl Failure {
    /// Emit only typed facts at the boundary that handles this failure.
    pub(crate) fn emit_diagnostic(&self) {
        let diagnostic = self.diagnostic;
        tracing::warn!(
            target: "halfstep::diagnostics",
            parent: None,
            kind = ?self.kind,
            retryable = self.retryable,
            operation = diagnostic.operation.map(tracing::field::debug),
            http_status = diagnostic.http_status,
            provider_code = diagnostic.provider_code.map(tracing::field::debug),
            os_status = diagnostic.os_status,
            transport = diagnostic.transport.map(tracing::field::debug),
            json_category = diagnostic.json.map(|json| tracing::field::debug(json.category)),
            json_line = diagnostic.json.map(|json| json.line),
            json_column = diagnostic.json.map(|json| json.column),
        );
    }

    pub(crate) fn local(kind: FailureKind) -> Self {
        Self {
            kind,
            retryable: false,
            diagnostic: Diagnostic::default(),
        }
    }
}

/// A SQLite failure reduced to its numeric result code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StorageFailure {
    sqlite_code: Option<i32>,
}

impl StorageFailure {
    /// Whether SQLite ran out of disk space (`SQLITE_FULL`).
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.sqlite_code.is_some_and(|code| code & 0xff == 13)
    }
}

impl From<&rusqlite::Error> for StorageFailure {
    fn from(error: &rusqlite::Error) -> Self {
        Self {
            sqlite_code: error.sqlite_error().map(|error| error.extended_code.get()),
        }
    }
}

impl fmt::Display for StorageFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.sqlite_code {
            Some(code) => write!(formatter, "SQLite code {code}"),
            None => formatter.write_str("unexpected database result"),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use super::*;

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("capture lock")
                .extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Keep two dispatchers registered so a thread without a subscriber cannot
    /// cache a shared diagnostic callsite as disabled during capture.
    pub(crate) fn capture(operation: impl FnOnce()) -> String {
        let _unsubscribed = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = Capture(Arc::clone(&bytes));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, operation);
        let output = bytes.lock().expect("capture lock").clone();

        String::from_utf8(output).expect("UTF-8 diagnostic")
    }

    #[test]
    fn storage_failures_keep_the_extended_sqlite_code_without_private_details() {
        use rusqlite::{Error, ffi};

        for (code, full) in [
            (ffi::SQLITE_FULL, true),
            (ffi::SQLITE_CONSTRAINT_UNIQUE, false),
        ] {
            let source = Error::SqliteFailure(ffi::Error::new(code), Some("private marker".into()));
            let failure = StorageFailure::from(&source);

            assert_eq!(failure.is_full(), full);
            assert_eq!(failure.to_string(), format!("SQLite code {code}"));
            assert!(!format!("{failure:?}").contains("private marker"));
        }

        let missing = StorageFailure::from(&Error::QueryReturnedNoRows);
        assert!(!missing.is_full());
        assert_eq!(missing.to_string(), "unexpected database result");
    }

    #[test]
    fn connection_error_boundary_emits_only_typed_facts_without_enclosing_span_data() {
        let marker = "sk-secret-marker private-user-text https://private.invalid/token";
        let json_error = serde_json::from_str::<u64>(&format!("\"{marker}\""))
            .expect_err("synthetic text must fail integer decoding");
        let error = BackendError::new(FailureKind::Credentials, marker)
            .retryable()
            .during(Operation::Keychain)
            .with_http_status(401)
            .with_os_status(-25293)
            .with_provider_code(marker)
            .with_transport(Transport::Timeout)
            .with_json(&json_error);

        let construction = capture(|| {
            let _ = BackendError::new(FailureKind::Other, marker)
                .with_provider_code(marker)
                .failure();
        });
        let conversion = capture(|| {
            let _ = ProviderError::from(
                BackendError::new(FailureKind::Credentials, marker).with_http_status(401),
            );
        });
        let output = capture(|| {
            std::thread::spawn(|| {
                let _ = BackendError::new(FailureKind::Other, "unsubscribed").report();
            })
            .join()
            .expect("unsubscribed fixture thread");

            let span = tracing::warn_span!("provider_request", payload = marker);
            let _guard = span.enter();
            let presented = error.report();
            assert_eq!(
                presented.message, marker,
                "only diagnostic emission is under test"
            );
        });

        assert!(
            construction.is_empty(),
            "constructing errors must not emit events"
        );
        assert!(
            conversion.is_empty(),
            "converting errors must not emit events"
        );
        assert_eq!(
            output.lines().count(),
            1,
            "one event at the connection boundary"
        );
        for expected in [
            "WARN",
            "halfstep::diagnostics",
            "kind=Credentials",
            "retryable=true",
            "operation=Keychain",
            "http_status=401",
            "os_status=-25293",
            "provider_code=Unrecognized",
            "transport=Timeout",
            "json_category=Data",
            "json_line=1",
            "json_column=",
        ] {
            assert!(output.contains(expected), "missing {expected}: {output}");
        }
        for prohibited in [
            "sk-secret-marker",
            "private-user-text",
            "private.invalid",
            "provider_request",
            "payload=",
            "message=",
            "source=",
            "body=",
            "url=",
        ] {
            assert!(
                !output.contains(prohibited),
                "diagnostics exposed {prohibited}: {output}"
            );
        }
    }

    #[test]
    fn diagnostics_list_only_present_fields() {
        let output = capture(|| {
            let _ = BackendError::new(FailureKind::Configuration, "not logged").report();
        });

        assert!(output.contains("kind=Configuration retryable=false"));
        assert!(!output.contains("not logged"));
        assert!(!output.contains("None"));
        assert!(!output.contains("operation="));
        assert!(!output.contains("http_status="));

        let error = BackendError::new(FailureKind::Credentials, "Keychain access was denied.")
            .during(Operation::Keychain)
            .during(Operation::Inference)
            .with_os_status(-25293);

        assert_eq!(
            serde_json::to_value(error.diagnostic()).unwrap(),
            serde_json::json!({"operation": "Keychain", "os_status": -25293}),
            "the first operation is kept and absent fields are left out"
        );
        assert_eq!(
            serde_json::to_value(Diagnostic::default()).unwrap(),
            serde_json::json!({})
        );
    }

    #[test]
    fn unknown_codes_and_future_categories_never_keep_their_text() {
        assert_eq!(
            ProviderCode::classify("sk-secret-echo"),
            ProviderCode::Unrecognized
        );
        let error = BackendError::new(FailureKind::UsageLimit, "Limit reached.")
            .with_provider_code("contains sk-secret-echo");
        assert!(!format!("{error:?} {error}").contains("secret"));
        assert!(
            !serde_json::to_string(error.diagnostic())
                .unwrap()
                .contains("secret")
        );

        let future: Failure = serde_json::from_str(
            r#"{"kind":"QuotaSomething","retryable":true,"diagnostic":{"operation":"Teleport","transport":"Pigeon","provider_code":"new_code"}}"#,
        )
        .expect("newer categories stay readable");
        assert_eq!(future.kind, FailureKind::Other);
        assert_eq!(future.diagnostic.operation, Some(Operation::Other));
        assert_eq!(future.diagnostic.transport, Some(Transport::Other));
        assert_eq!(
            future.diagnostic.provider_code,
            Some(ProviderCode::Unrecognized)
        );
    }

    #[test]
    fn json_failures_keep_position_but_not_input() {
        let error = serde_json::from_str::<u64>(r#""sk-secret-echo""#).expect_err("type mismatch");
        assert!(
            error.to_string().contains("sk-secret-echo"),
            "serde echoes input"
        );

        let failure = JsonFailure::from(&error);
        assert_eq!(failure.category, JsonCategory::Data);
        assert!(!format!("{failure} {failure:?}").contains("secret"));
    }
}
