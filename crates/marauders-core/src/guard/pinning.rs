//! Transport seam (PLAN 4.9.5) and address pinning (4.9.3).
//!
//! [`ReqwestTransport`] is the production sender. Its client resolves hosts
//! only through [`PinnedResolver`], so a connection goes to the address the
//! guard validated for that host (no DNS rebinding between check and connect).

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::Url;

use crate::config::{Config, SsrfMode};
use crate::error::Error;

/// A boxed future that borrows from `'a`. Keeps [`Transport`] object-safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One GET request. Redirects are never followed by the transport.
#[derive(Debug, Clone)]
pub struct GetRequest {
    pub url: Url,
    /// Value of the `Accept` header.
    pub accept: String,
    /// Whole-request timeout, covering headers and body.
    pub timeout: Duration,
    /// Body bytes read at most; more is dropped and `truncated` is set.
    pub max_body_bytes: u64,
}

/// Status, headers and the capped body of one response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawResponse {
    pub status: u16,
    /// Header name (lowercase) and value, in arrival order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub truncated: bool,
}

impl RawResponse {
    /// First header value with this name, compared case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Sends requests. Production uses [`ReqwestTransport`]; tests inject canned
/// responses (4.9.5).
pub trait Transport: Send + Sync {
    /// Sends one GET without following redirects.
    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<RawResponse, Error>>;

    /// Records the validated addresses for `host`. The guard calls this right
    /// before the request to that host is sent.
    fn pin(&self, host: &str, addrs: &[IpAddr]);
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Validated addresses keyed by host name. Holds only validated lists.
#[derive(Debug, Default)]
pub(crate) struct PinTable {
    entries: Mutex<HashMap<String, Vec<IpAddr>>>,
}

impl PinTable {
    pub(crate) fn set(&self, host: &str, addrs: &[IpAddr]) {
        lock(&self.entries).insert(host.to_ascii_lowercase(), addrs.to_vec());
    }

    pub(crate) fn get(&self, host: &str) -> Option<Vec<IpAddr>> {
        lock(&self.entries).get(&host.to_ascii_lowercase()).cloned()
    }
}

/// DNS resolver for the reqwest client (4.9.3). Returns the pinned list. A host
/// with no pin is refused, unless SSRF checking is off, in which case it uses
/// normal system resolution so that `ssrf = allow` keeps working.
pub(crate) struct PinnedResolver {
    table: Arc<PinTable>,
    allow_unpinned: bool,
}

impl Resolve for PinnedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let table = Arc::clone(&self.table);
        let allow_unpinned = self.allow_unpinned;
        Box::pin(async move {
            if let Some(addrs) = table.get(&host) {
                let iter: Addrs = Box::new(
                    addrs
                        .into_iter()
                        .map(|ip| SocketAddr::new(ip, 0))
                        .collect::<Vec<_>>()
                        .into_iter(),
                );
                return Ok(iter);
            }
            if !allow_unpinned {
                let msg = format!("address for {host} was not validated");
                return Err(
                    Box::new(io::Error::new(io::ErrorKind::PermissionDenied, msg))
                        as Box<dyn std::error::Error + Send + Sync>,
                );
            }
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let iter: Addrs = Box::new(found.into_iter());
            Ok(iter)
        })
    }
}

/// Production transport: one reqwest client per run (4.9.3, Section 3).
pub struct ReqwestTransport {
    client: reqwest::Client,
    table: Arc<PinTable>,
    pinning: bool,
}

impl ReqwestTransport {
    /// Builds the client for `cfg`. Environment proxies are never read; the
    /// only proxy is `cfg.proxy`.
    ///
    /// # Errors
    /// [`Error::Config`] if the proxy cannot be used, [`Error::Internal`] if
    /// the client cannot be built.
    pub fn new(cfg: &Config) -> Result<Self, Error> {
        let table = Arc::new(PinTable::default());
        let resolver = PinnedResolver {
            table: Arc::clone(&table),
            allow_unpinned: cfg.ssrf == SsrfMode::Allow,
        };
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(resolver)
            .connect_timeout(cfg.connect_timeout)
            .read_timeout(cfg.read_idle_timeout)
            .user_agent(cfg.user_agent.clone());
        if let Some(proxy) = &cfg.proxy {
            let p = reqwest::Proxy::all(proxy.as_str())
                .map_err(|e| Error::Config(format!("proxy rejected: {e}")))?;
            builder = builder.proxy(p);
        }
        let client = builder
            .build()
            .map_err(|e| Error::Internal(format!("http client: {e}")))?;
        Ok(Self {
            client,
            table,
            pinning: cfg.proxy.is_none(),
        })
    }
}

fn map_err(e: &reqwest::Error, timeout: Duration) -> Error {
    if e.is_timeout() {
        Error::Timeout(timeout)
    } else {
        Error::Network(e.to_string())
    }
}

impl Transport for ReqwestTransport {
    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<RawResponse, Error>> {
        Box::pin(async move {
            let timeout = req.timeout;
            let mut resp = self
                .client
                .get(req.url.as_str())
                .header(reqwest::header::ACCEPT, req.accept.as_str())
                .timeout(timeout)
                .send()
                .await
                .map_err(|e| map_err(&e, timeout))?;
            let status = resp.status().as_u16();
            let headers = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|v| (k.as_str().to_ascii_lowercase(), v.to_owned()))
                })
                .collect();
            let mut body = Vec::new();
            let mut truncated = false;
            while let Some(chunk) = resp.chunk().await.map_err(|e| map_err(&e, timeout))? {
                let used = u64::try_from(body.len()).unwrap_or(u64::MAX);
                let room = req.max_body_bytes.saturating_sub(used);
                let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                if chunk_len > room {
                    let take = usize::try_from(room).unwrap_or(0);
                    body.extend_from_slice(&chunk[..take]);
                    truncated = true;
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(RawResponse {
                status,
                headers,
                body,
                truncated,
            })
        })
    }

    fn pin(&self, host: &str, addrs: &[IpAddr]) {
        if self.pinning {
            self.table.set(host, addrs);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    use url::Url;

    use super::{GetRequest, ReqwestTransport, Transport};
    use crate::config::Config;
    use crate::runtime::block_on;

    /// Serves one canned response per accepted connection, on 127.0.0.1.
    fn serve(responses: Vec<Vec<u8>>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for resp in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let mut seen = Vec::new();
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = stream.write_all(&resp);
                let _ = stream.flush();
            }
        });
        port
    }

    /// Block-mode transport with `host` pinned to `addr`, as the guard would.
    fn pinned_transport(host: &str, addr: &str) -> ReqwestTransport {
        let transport = ReqwestTransport::new(&Config::default()).unwrap();
        transport.pin(host, &[addr.parse().unwrap()]);
        transport
    }

    fn get_req(url: &str, max: u64) -> GetRequest {
        GetRequest {
            url: Url::parse(url).unwrap(),
            accept: "text/plain".to_owned(),
            timeout: Duration::from_secs(5),
            max_body_bytes: max,
        }
    }

    #[test]
    fn reqwest_transport_does_not_follow_redirects() {
        let port = serve(vec![
            b"HTTP/1.1 302 Found\r\nLocation: http://elsewhere.test/robots.txt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let transport = pinned_transport("pinned.test", "127.0.0.1");
        let url = format!("http://pinned.test:{port}/robots.txt");
        let resp = block_on(transport.get(get_req(&url, 1024)))
            .unwrap()
            .unwrap();
        assert_eq!(resp.status, 302);
        assert_eq!(
            resp.header("Location"),
            Some("http://elsewhere.test/robots.txt")
        );
    }

    #[test]
    fn reqwest_transport_caps_body_at_request_limit() {
        let body = vec![b'a'; 600 * 1024];
        let mut resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        resp.extend_from_slice(&body);
        let port = serve(vec![resp]);
        let transport = pinned_transport("capped.test", "127.0.0.1");
        let url = format!("http://capped.test:{port}/");
        let got = block_on(transport.get(get_req(&url, 500 * 1024)))
            .unwrap()
            .unwrap();
        assert_eq!(got.status, 200);
        assert_eq!(got.body.len(), 500 * 1024);
        assert!(got.truncated);
    }

    #[test]
    fn reqwest_unpinned_host_is_refused_in_block_mode() {
        let transport = ReqwestTransport::new(&Config::default()).unwrap();
        let result = block_on(transport.get(get_req("http://unpinned.test:9/", 1024))).unwrap();
        assert!(matches!(result, Err(crate::error::Error::Network(_))));
    }

    #[test]
    fn pinned_address_is_used_for_the_connection() {
        let port = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
        ]);
        let transport = pinned_transport("pinned.test", "127.0.0.1");
        let url = format!("http://pinned.test:{port}/");
        let got = block_on(transport.get(get_req(&url, 1024)))
            .unwrap()
            .unwrap();
        assert_eq!(got.body, b"ok");
    }
}
