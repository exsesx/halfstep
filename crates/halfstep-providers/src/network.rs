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
