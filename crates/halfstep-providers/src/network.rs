//! The one HTTP stack behind every request: reqwest on rustls with the ring provider,
//! verifying certificates against the macOS trust store. A root the user trusts, such
//! as a TLS-inspecting proxy's, therefore works for ChatGPT sign-in and API keys alike.

use std::time::Duration;

use reqwest::{Client, ClientBuilder, redirect::Policy};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(15);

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
#[expect(
    deprecated,
    reason = "ring lacks post-quantum key exchange; replacing the provider is a separate decision"
)]
pub(crate) fn builder() -> ClientBuilder {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let builder = Client::builder();
    #[cfg(test)]
    let builder = builder.no_proxy().timeout(LOOPBACK_TIMEOUT);

    builder
        .redirect(Policy::none())
        .tcp_keepalive(TCP_KEEPALIVE)
        .http2_keep_alive_interval(HTTP2_KEEPALIVE_INTERVAL)
        .http2_keep_alive_timeout(HTTP2_KEEPALIVE_TIMEOUT)
        .http2_keep_alive_while_idle(true)
}

/// Shared client for catalog, sign-in, and reply streams. Short operations wrap
/// their calls in [`bounded`]; streams enforce [`STREAM_IDLE_TIMEOUT`] instead of
/// a fixed read timeout so reasoning models can think between events, and sharing
/// one pool warms HTTP/2 connections from catalog fetches into the first reply.
pub(crate) fn stream_client() -> reqwest::Result<Client> {
    builder().connect_timeout(CONNECT_TIMEOUT).build()
}

#[cfg(test)]
pub(crate) const LOOPBACK_TIMEOUT: Duration = Duration::from_secs(10);

/// A client can return without reaching its loopback server.
#[cfg(test)]
pub(crate) async fn join_server<T>(server: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(LOOPBACK_TIMEOUT, server)
        .await
        .expect("the loopback server finishes")
        .expect("the loopback server succeeds")
}

#[cfg(test)]
pub(crate) fn client() -> reqwest::Result<Client> {
    stream_client()
}

#[cfg(test)]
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
