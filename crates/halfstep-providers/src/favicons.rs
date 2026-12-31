//! Site icons for the pages a reply cites, from one fixed icon service.
//!
//! Halfstep never contacts a cited site itself. It asks DuckDuckGo's icon service
//! for a host's icon, so a model-written host cannot point a request at this Mac's
//! network, and a site never sees this Mac's address. The service does learn the
//! host names.

use std::time::Duration;

use reqwest::StatusCode;

/// The icon service; a host's icon lives at `{ICON_SERVICE}/{host}.ico`.
const ICON_SERVICE: &str = "https://icons.duckduckgo.com/ip3";

/// Larger answers are dropped unread. Site icons are a few kilobytes.
const MAX_ICON_BYTES: usize = 64 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Top-level names that only resolve on a local network or nowhere at all, so
/// sending them to the service would only leak them. Covers the names home and
/// office networks commonly use; `home.arpa` falls under `arpa`.
const PRIVATE_SUFFIXES: [&str; 13] = [
    "arpa",
    "corp",
    "home",
    "internal",
    "intranet",
    "invalid",
    "lan",
    "local",
    "localdomain",
    "localhost",
    "onion",
    "private",
    "test",
];

/// Fetches site icons. Cheap to clone: clones share one connection pool.
#[derive(Clone)]
pub struct Favicons {
    http: reqwest::Client,
    service: String,
}

impl Favicons {
    /// A fetcher for the icon service, or `None` if the network client cannot start.
    pub fn new() -> Option<Self> {
        let http = client().https_only(true).build().ok()?;

        Some(Self {
            http,
            service: ICON_SERVICE.to_owned(),
        })
    }

    /// The icon's encoded bytes, or `None` when the host is not a public name,
    /// the service has no icon, or the answer is too large or fails.
    ///
    /// Failures carry no detail, so nothing about the host can reach a log.
    pub async fn fetch(&self, host: &str) -> Option<Vec<u8>> {
        if !is_public_host(host) {
            return None;
        }

        let mut response = self
            .http
            .get(format!("{}/{host}.ico", self.service))
            .send()
            .await
            .ok()?;
        if response.status() != StatusCode::OK {
            return None;
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_ICON_BYTES as u64)
        {
            return None;
        }

        let initial = response
            .content_length()
            .and_then(|length| usize::try_from(length).ok())
            .map_or(0, |length| length.min(MAX_ICON_BYTES));
        let mut icon = Vec::with_capacity(initial);
        while let Some(chunk) = response.chunk().await.ok()? {
            if icon.len() + chunk.len() > MAX_ICON_BYTES {
                return None;
            }
            icon.extend_from_slice(&chunk);
        }

        (!icon.is_empty()).then_some(icon)
    }
}

/// No redirects, so every request stays on the service; no cookie store.
fn client() -> reqwest::ClientBuilder {
    crate::network::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
}

/// Whether `host` is a lowercase DNS name under a public top-level domain.
///
/// Rejects IP literals, single-label and local names, and anything that could
/// change the request path, such as `/`, `?`, `%` or `..`.
fn is_public_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }

    let mut count = 0usize;
    let mut top_level = "";
    for label in host.split('.') {
        let valid = (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if !valid {
            return false;
        }
        count += 1;
        top_level = label;
    }

    count >= 2
        && top_level.bytes().all(|byte| byte.is_ascii_lowercase())
        && !PRIVATE_SUFFIXES.contains(&top_level)
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    /// A fetcher for a loopback stand-in of the service.
    fn local(service: String) -> Favicons {
        Favicons {
            http: client().no_proxy().build().unwrap(),
            service,
        }
    }

    /// Serves one reply on loopback and returns the service address and the
    /// request line it received.
    async fn serve_once(head: &str, body: Vec<u8>) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = format!("http://{}/ip3", listener.local_addr().unwrap());
        let reply = format!(
            "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = tokio::time::timeout(REQUEST_TIMEOUT, listener.accept())
                .await
                .expect("the fixture must receive a request")
                .unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            let request = lines.next_line().await.unwrap().expect("request line");

            while let Some(header) = lines.next_line().await.unwrap() {
                if header.is_empty() {
                    break;
                }
            }

            socket.write_all(reply.as_bytes()).await.unwrap();
            let _ = socket.write_all(&body).await;

            request
        });

        (service, server)
    }

    #[test]
    fn only_public_dns_names_are_sent() {
        for public in [
            "github.com",
            "docs.rs",
            "hermes-agent.nousresearch.com",
            "xn--80ak6aa92e.com",
        ] {
            assert!(is_public_host(public), "{public} is public");
        }

        for private in [
            "",
            "localhost",
            "router.local",
            "printer.internal",
            "nas.lan",
            "router.home",
            "wiki.corp",
            "portal.intranet",
            "box.private",
            "host.localdomain",
            "printer.home.arpa",
            "1.1.1.1",
            "192.168.1.1",
            "[::1]",
            "GitHub.com",
            "github.com/../x",
            "github.com?x",
            "github.com%2f",
            "github..com",
            "-github.com",
            "github-.com",
            ".github.com",
            "github.com.",
        ] {
            assert!(!is_public_host(private), "{private:?} is refused");
        }
    }

    const ICON: &[u8] = &[0, 0, 1, 0, 1, 0];

    /// The listener accepts only one request. A forbidden fetch would take this one's place.
    async fn assert_first_fetch(icons: &Favicons, server: tokio::task::JoinHandle<String>) {
        let fetched = icons.fetch("github.com").await;

        assert_eq!(
            crate::network::join_server(server).await,
            "GET /ip3/github.com.ico HTTP/1.1"
        );
        assert_eq!(fetched.as_deref(), Some(ICON));
    }

    #[tokio::test]
    async fn missing_and_oversized_icons_are_dropped() {
        for (head, body) in [
            ("404 Not Found", b"fallback".to_vec()),
            ("200 OK", vec![0; MAX_ICON_BYTES + 1]),
            ("200 OK", Vec::new()),
        ] {
            let (service, server) = serve_once(head, body).await;
            let fetched = local(service).fetch("example.org").await;

            assert_eq!(fetched, None);
            assert_eq!(
                crate::network::join_server(server).await,
                "GET /ip3/example.org.ico HTTP/1.1"
            );
        }
    }

    #[tokio::test]
    async fn redirects_never_reach_the_target() {
        let (target, server) = serve_once("200 OK", ICON.to_vec()).await;
        let redirect = format!("302 Found\r\nLocation: {target}/elsewhere.ico");
        let (service, origin) = serve_once(&redirect, Vec::new()).await;

        let fetched = local(service).fetch("example.org").await;

        assert_eq!(
            crate::network::join_server(origin).await,
            "GET /ip3/example.org.ico HTTP/1.1"
        );
        assert_first_fetch(&local(target), server).await;
        assert_eq!(fetched, None);
    }

    #[tokio::test]
    async fn refused_hosts_never_reach_the_network() {
        let (service, server) = serve_once("200 OK", ICON.to_vec()).await;
        let icons = local(service);

        assert_eq!(icons.fetch("router.local").await, None);
        assert_eq!(icons.fetch("10.0.0.1").await, None);
        assert_first_fetch(&icons, server).await;
    }
}
