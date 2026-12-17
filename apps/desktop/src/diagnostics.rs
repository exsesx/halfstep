use tracing::{Level, Metadata, Subscriber, level_filters::LevelFilter};
use tracing_subscriber::{Layer as _, layer::Context, layer::Filter, layer::SubscriberExt as _};

const TARGET: &str = "halfstep::diagnostics";

/// Exact-target filter with an explicit `INFO` max-level hint so `tracing` short-circuits
/// `DEBUG`/`TRACE` callsites in dependencies without invoking the filter closure.
struct DiagnosticFilter;

impl<S: Subscriber> Filter<S> for DiagnosticFilter {
    fn enabled(&self, metadata: &Metadata<'_>, _: &Context<'_, S>) -> bool {
        // Dependency traces can contain entire requests. This boundary is deliberately
        // independent of RUST_LOG and admits only Halfstep's sanitized events: failures
        // and reply token counts.
        metadata.target() == TARGET && *metadata.level() <= Level::INFO
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::INFO)
    }
}

fn filter() -> DiagnosticFilter {
    DiagnosticFilter
}

pub(crate) fn init() {
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .with_filter(filter()),
    );

    if tracing::subscriber::set_global_default(subscriber).is_err() {
        eprintln!("Halfstep diagnostic logging could not be initialized.");
    }
}

#[cfg(test)]
mod tests {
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
                .expect("diagnostic test capture lock poisoned")
                .extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn subscriber_keeps_sanitized_failures_and_excludes_dependency_payloads() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = Capture(Arc::clone(&bytes));
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_writer(move || writer.clone())
                .with_filter(filter()),
        );

        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(target: "rig::providers", body = "private-prompt-marker");
            tracing::warn!(target: "reqwest", error = "fake-token-marker");
            tracing::warn!(
                target: "halfstep::diagnostics::unapproved",
                body = "nested-target-marker"
            );
            tracing::warn!(
                target: "halfstep::diagnostics",
                kind = "Credentials",
                os_status = -25293,
                "operation failed"
            );
            tracing::info!(
                target: "halfstep::diagnostics",
                cached_input_tokens = 1_234,
                "reply usage"
            );
            tracing::debug!(target: "halfstep::diagnostics", body = "debug-detail-marker");
        });

        let output = bytes.lock().expect("diagnostic test capture lock poisoned");
        let output = String::from_utf8(output.clone()).expect("diagnostics are UTF-8");
        assert!(output.contains("Credentials"));
        assert!(output.contains("-25293"));
        assert!(output.contains("cached_input_tokens=1234"));
        assert!(!output.contains("debug-detail-marker"));
        assert!(!output.contains("private-prompt-marker"));
        assert!(!output.contains("fake-token-marker"));
        assert!(!output.contains("nested-target-marker"));
    }
}
