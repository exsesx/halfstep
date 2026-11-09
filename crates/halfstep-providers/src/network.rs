//! The one HTTP stack behind every request: reqwest on rustls with the ring provider,
//! verifying certificates against the macOS trust store. A root the user trusts, such
//! as a TLS-inspecting proxy's, therefore works for ChatGPT sign-in and API keys alike.

use std::time::Duration;

use reqwest::{Client, ClientBuilder, redirect::Policy};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// Longest silence accepted from a streaming reply. Stream clients have no read
/// timeout, so without this a stalled connection streams until the user stops it.
/// Generous because reasoning models can think for minutes between events.
#[cfg(not(test))]
pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// A builder that follows no redirects, the start of every client in this crate.
#[expect(
    clippy::disallowed_methods,
    reason = "the one place that builds reqwest clients"
)]
pub(crate) fn builder() -> ClientBuilder {
    // reqwest panics when no process-wide rustls provider is installed. An error here
    // means one already is, and ring is the only provider in the build.
    let _ = rustls::crypto::ring::default_provider().install_default();

    Client::builder().redirect(Policy::none())
}

/// Halfstep's own requests: sign-in and API model catalogs.
pub(crate) fn client() -> reqwest::Result<Client> {
    builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
}

/// ChatGPT reply, title, and suggestion streams. No read timeout: reasoning models
/// can stay silent for minutes, so the stream adapter enforces
/// [`STREAM_IDLE_TIMEOUT`] instead.
pub(crate) fn stream_client() -> reqwest::Result<Client> {
    builder().connect_timeout(CONNECT_TIMEOUT).build()
}

/// Rig reply streams, with [`stream_client`]'s timeouts.
pub(crate) fn inference_client() -> reqwest::Result<rig_reqwest::ReqwestClient> {
    Ok(stream_client()?.into())
}

/// Bounds an entire catalog or renewal operation, including trickling responses.
pub(crate) async fn bounded<T>(
    call: impl Future<Output = Result<T, halfstep_core::BackendError>>,
) -> Result<T, halfstep_core::BackendError> {
    bounded_for(call, Duration::from_secs(30)).await
}

async fn bounded_for<T>(
    call: impl Future<Output = Result<T, halfstep_core::BackendError>>,
    limit: Duration,
) -> Result<T, halfstep_core::BackendError> {
    tokio::time::timeout(limit, call)
        .await
        .map_err(|_| crate::unreachable_provider(halfstep_core::Transport::Timeout))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overall_deadline_bounds_pending_work_and_keeps_completed_results() {
        let error = bounded_for(
            std::future::pending::<Result<(), halfstep_core::BackendError>>(),
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.diagnostic().transport,
            Some(halfstep_core::Transport::Timeout)
        );
        assert!(error.is_retryable());
        assert_eq!(
            bounded_for(async { Ok(3) }, Duration::from_millis(20))
                .await
                .unwrap(),
            3
        );
    }
}
