//! Transport seam and address pinning.
//!
//! [`ReqwestTransport`] is the production sender. Its client resolves hosts
//! only through [`PinnedResolver`], so a connection goes to the address the
//! guard validated for that host (no DNS rebinding between check and connect).
//! Trust roots are the bundled `webpki-roots`.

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
use crate::guard::cookies::PslCookieStore;

/// A boxed future that borrows from `'a`. Keeps [`Transport`] object-safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One GET request. Redirects are never followed by the transport.
#[derive(Debug, Clone)]
pub struct GetRequest {
    /// Address to request.
    pub url: Url,
    /// Value of the `Accept` header.
    pub accept: String,
    /// Whole-request timeout, covering headers and body.
    pub timeout: Duration,
    /// Body bytes read at most; more is dropped and `truncated` is set.
    #[cfg_attr(not(test), allow(dead_code))]
    pub max_body_bytes: u64,
}

/// Status, headers and the capped body of one response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawResponse {
    /// HTTP status code.
    pub status: u16,
    /// Header name (lowercase) and value, in arrival order.
    pub headers: Vec<(String, String)>,
    /// Body bytes, capped at the request's `max_body_bytes`.
    pub body: Vec<u8>,
    /// `true` when the body was longer than the cap and was cut short.
    pub truncated: bool,
}

impl RawResponse {
    /// First header value with this name, compared case-insensitively.
    #[cfg(test)]
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        header_of(&self.headers, name)
    }
}

/// Status and headers of a response, with its body still unread (I5). The
/// caller decides from these whether the body is needed at all.
pub struct Head {
    /// HTTP status code.
    pub status: u16,
    /// Header name (lowercase) and value, in arrival order.
    pub headers: Vec<(String, String)>,
    /// The body, read on demand through [`BodySource`].
    pub body: Box<dyn BodySource>,
}

impl Head {
    /// First header value with this name, compared case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        header_of(&self.headers, name)
    }
}

/// A response body read one chunk at a time.
pub trait BodySource: Send {
    /// The next chunk, or `None` at the end of the body.
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, Error>>;
}

fn header_of<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Reads the body of `head` up to `max_bytes` (decoded bytes). Stops reading
/// at the cap and sets `truncated`; never reads past it.
///
/// # Errors
/// The first error from the body stream.
pub(crate) async fn read_capped(head: Head, max_bytes: u64) -> Result<RawResponse, Error> {
    let Head {
        status,
        headers,
        mut body,
    } = head;
    let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let mut out = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = body.next_chunk().await? {
        let room = cap.saturating_sub(out.len());
        if chunk.len() > room {
            out.extend_from_slice(&chunk[..room]);
            truncated = true;
            break;
        }
        out.extend_from_slice(&chunk);
    }
    Ok(RawResponse {
        status,
        headers,
        body: out,
        truncated,
    })
}

/// Sends requests. Production uses [`ReqwestTransport`]; tests inject canned
/// responses.
pub trait Transport: Send + Sync {
    /// Sends one GET without following redirects. Returns when the status and
    /// headers have arrived; the body is read separately.
    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<Head, Error>>;

    /// Records the validated addresses for `host`. The guard calls this right
    /// before the request to that host is sent.
    fn pin(&self, host: &str, addrs: &[IpAddr]);

    /// `true` if a request to `url` sent now would carry a cookie. Such a
    /// response belongs to one session and is never cached or served from it.
    fn sends_cookies(&self, _url: &Url) -> bool {
        false
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Host key for pins: lowercase, no trailing dot, so `host.` and `host` agree.
pub(crate) fn host_key(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// `true` when pins are needed: the target is resolved locally. With an HTTP
/// or HTTPS proxy the proxy resolves it, so pinning cannot apply. A
/// SOCKS5 proxy receives an address we resolved, so pinning still applies (I2).
#[must_use]
pub(crate) fn proxy_pins(cfg: &Config) -> bool {
    !cfg.proxy
        .as_ref()
        .is_some_and(|p| matches!(p.scheme(), "http" | "https"))
}

/// Validated addresses keyed by host name. Holds only validated lists.
#[derive(Debug, Default)]
pub(crate) struct PinTable {
    entries: Mutex<HashMap<String, Vec<IpAddr>>>,
}

impl PinTable {
    pub(crate) fn set(&self, host: &str, addrs: &[IpAddr]) {
        lock(&self.entries).insert(host_key(host), addrs.to_vec());
    }

    pub(crate) fn get(&self, host: &str) -> Option<Vec<IpAddr>> {
        lock(&self.entries).get(&host_key(host)).cloned()
    }
}

/// DNS resolver for the reqwest client.
///
/// A pinned host gets its validated list. An unpinned host is refused, except:
/// with `ssrf = allow`, which uses system resolution, and the configured proxy
/// host, which may be system-resolved so that a proxy given by name works
/// (I1). Every system lookup is bounded by `lookup_timeout`.
pub(crate) struct PinnedResolver {
    table: Arc<PinTable>,
    allow_unpinned: bool,
    system_host: Option<String>,
    lookup_timeout: Duration,
}

impl Resolve for PinnedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let table = Arc::clone(&self.table);
        let allow_unpinned = self.allow_unpinned;
        let is_proxy = self
            .system_host
            .as_deref()
            .is_some_and(|p| p == host_key(&host));
        let lookup_timeout = self.lookup_timeout;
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
            if !allow_unpinned && !is_proxy {
                let msg = format!("address for {host} was not validated");
                return Err(
                    Box::new(io::Error::new(io::ErrorKind::PermissionDenied, msg))
                        as Box<dyn std::error::Error + Send + Sync>,
                );
            }
            let lookup = tokio::net::lookup_host((host.as_str(), 0));
            let found: Vec<SocketAddr> = match tokio::time::timeout(lookup_timeout, lookup).await {
                Ok(Ok(addrs)) => addrs.collect(),
                Ok(Err(e)) => return Err(Box::new(e)),
                Err(_) => {
                    let msg = format!("dns lookup for {host} timed out");
                    return Err(Box::new(io::Error::new(io::ErrorKind::TimedOut, msg)));
                }
            };
            let iter: Addrs = Box::new(found.into_iter());
            Ok(iter)
        })
    }
}

/// Trust roots: the bundled `webpki-roots` only.
pub(crate) fn root_store() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

/// rustls client config: `aws-lc-rs` provider (the one reqwest's `rustls`
/// feature uses), safe default protocol versions, webpki roots, ALPN h2 and
/// http/1.1.
///
/// # Errors
/// [`Error::Internal`] if the provider rejects the default protocol versions.
pub(crate) fn tls_config() -> Result<rustls::ClientConfig, Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Internal(format!("tls protocol versions: {e}")))?
        .with_root_certificates(root_store())
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

/// Production transport: one reqwest client per run .
pub struct ReqwestTransport {
    client: reqwest::Client,
    table: Arc<PinTable>,
    pinning: bool,
    jar: Option<Arc<PslCookieStore>>,
}

impl ReqwestTransport {
    /// Builds the client for `cfg`. Environment proxies are never read; the
    /// only proxy is `cfg.proxy`.
    ///
    /// # Errors
    /// [`Error::Config`] if the proxy cannot be used, [`Error::Internal`] if
    /// the TLS config or client cannot be built.
    pub fn new(cfg: &Config) -> Result<Self, Error> {
        let table = Arc::new(PinTable::default());
        let resolver = PinnedResolver {
            table: Arc::clone(&table),
            allow_unpinned: cfg.ssrf == SsrfMode::Allow,
            system_host: cfg.proxy.as_ref().and_then(|p| p.host_str()).map(host_key),
            lookup_timeout: cfg.connect_timeout,
        };
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(resolver)
            .tls_backend_preconfigured(tls_config()?)
            .connect_timeout(cfg.connect_timeout)
            .read_timeout(cfg.read_idle_timeout)
            .user_agent(cfg.user_agent.clone());
        let jar = if cfg.cookies {
            Some(Arc::new(PslCookieStore::new()?))
        } else {
            None
        };
        if let Some(jar) = &jar {
            builder = builder.cookie_provider(Arc::clone(jar));
        }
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
            pinning: proxy_pins(cfg),
            jar,
        })
    }
}

fn map_err(e: reqwest::Error, timeout: Duration) -> Error {
    if e.is_timeout() {
        Error::Timeout(timeout)
    } else {
        // The URL carries the query and any userinfo; keep it out of messages.
        Error::Network(e.without_url().to_string())
    }
}

/// Header bytes as text. Bytes outside printable ASCII are percent-encoded
/// (I-round1 minor: a non-ASCII `Location` is encoded, never dropped).
fn header_text(value: &reqwest::header::HeaderValue) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii() && !b.is_ascii_control() {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The body of a reqwest response, read on demand.
struct ReqwestBody {
    resp: reqwest::Response,
    timeout: Duration,
}

impl BodySource for ReqwestBody {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, Error>> {
        Box::pin(async move {
            let chunk = self
                .resp
                .chunk()
                .await
                .map_err(|e| map_err(e, self.timeout))?;
            Ok(chunk.map(|c| c.to_vec()))
        })
    }
}

impl Transport for ReqwestTransport {
    fn sends_cookies(&self, url: &Url) -> bool {
        self.jar
            .as_ref()
            .is_some_and(|jar| reqwest::cookie::CookieStore::cookies(jar.as_ref(), url).is_some())
    }

    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<Head, Error>> {
        Box::pin(async move {
            let timeout = req.timeout;
            let resp = self
                .client
                .get(req.url.as_str())
                .header(reqwest::header::ACCEPT, req.accept.as_str())
                .timeout(timeout)
                .send()
                .await
                .map_err(|e| map_err(e, timeout))?;
            let status = resp.status().as_u16();
            let headers = resp
                .headers()
                .iter()
                .map(|(k, v)| (k.as_str().to_ascii_lowercase(), header_text(v)))
                .collect();
            Ok(Head {
                status,
                headers,
                body: Box::new(ReqwestBody { resp, timeout }),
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

    use super::{GetRequest, RawResponse, ReqwestTransport, Transport, read_capped};
    use crate::config::Config;
    use crate::error::Error;
    use crate::runtime::block_on;

    async fn get_raw(t: &ReqwestTransport, req: GetRequest) -> Result<RawResponse, Error> {
        let max = req.max_body_bytes;
        let head = t.get(req).await?;
        read_capped(head, max).await
    }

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
    fn non_ascii_header_bytes_are_percent_encoded() {
        let value = reqwest::header::HeaderValue::from_bytes(b"/caf\xC3\xA9").unwrap();
        assert_eq!(super::header_text(&value), "/caf%C3%A9");
    }

    #[test]
    fn reqwest_transport_does_not_follow_redirects() {
        let port = serve(vec![
            b"HTTP/1.1 302 Found\r\nLocation: http://elsewhere.test/robots.txt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let transport = pinned_transport("pinned.test", "127.0.0.1");
        let url = format!("http://pinned.test:{port}/robots.txt");
        let resp = block_on(get_raw(&transport, get_req(&url, 1024)))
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
        let got = block_on(get_raw(&transport, get_req(&url, 500 * 1024)))
            .unwrap()
            .unwrap();
        assert_eq!(got.status, 200);
        assert_eq!(got.body.len(), 500 * 1024);
        assert!(got.truncated);
    }

    #[test]
    fn reqwest_unpinned_host_is_refused_in_block_mode() {
        let transport = ReqwestTransport::new(&Config::default()).unwrap();
        let result = block_on(get_raw(
            &transport,
            get_req("http://unpinned.test:9/", 1024),
        ))
        .unwrap();
        assert!(matches!(result, Err(crate::error::Error::Network(_))));
    }

    #[test]
    fn pinned_address_used_for_connection() {
        // The guard validates a test address through a resolver mock and pins
        // it. The connect-time resolver then answers with that pinned list and
        // never consults the system resolver, which cannot resolve this name.
        use std::str::FromStr;
        use std::sync::Arc;

        use reqwest::dns::{Name, Resolve};

        use super::PinnedResolver;
        use crate::guard::RunGuard;
        use crate::guard::pinning::Transport;
        use crate::resolver::Resolver;
        use crate::test_support::MapResolver;

        let cfg = Config::builder()
            .robots(crate::config::RobotsMode::Ignore)
            .build()
            .unwrap();
        let transport = Arc::new(ReqwestTransport::new(&cfg).unwrap());
        let resolver: Arc<dyn Resolver> =
            Arc::new(MapResolver::default().with("pinned.test", &["93.184.216.34"]));
        let guard = RunGuard::new(cfg, resolver, Arc::clone(&transport) as Arc<dyn Transport>);
        let url = Url::parse("https://pinned.test/").unwrap();
        let decision = block_on(guard.check(&url)).unwrap().unwrap();
        assert_eq!(decision.stop, None);

        let connect = PinnedResolver {
            table: Arc::clone(&transport.table),
            allow_unpinned: false,
            system_host: None,
            lookup_timeout: Duration::from_secs(1),
        };
        let name = Name::from_str("pinned.test").unwrap();
        let addrs: Vec<std::net::SocketAddr> =
            block_on(connect.resolve(name)).unwrap().unwrap().collect();
        assert_eq!(
            addrs,
            vec![std::net::SocketAddr::new(
                "93.184.216.34".parse().unwrap(),
                0
            )]
        );
    }

    #[test]
    fn dns_rebinding_second_lookup_ignored() {
        // The first lookup validates a public address. The second answer for
        // the same name is private. The fetch must send to the pinned address
        // and must not look the name up again.
        use std::sync::Arc;

        use crate::config::RobotsMode;
        use crate::fetch::{TokioPause, fetch_with};
        use crate::guard::RunGuard;
        use crate::guard::pinning::Transport;
        use crate::resolver::Resolver;
        use crate::test_support::{FakeTransport, SequenceResolver};
        use crate::types::{FetchPlan, StopReason};

        let resolver = Arc::new(SequenceResolver::new(&[&["93.184.216.34"], &["10.0.0.5"]]));
        let transport = Arc::new(FakeTransport::default());
        let cfg = Config::builder()
            .robots(RobotsMode::Ignore)
            .build()
            .unwrap();
        let guard = RunGuard::new(
            cfg,
            Arc::clone(&resolver) as Arc<dyn Resolver>,
            Arc::clone(&transport) as Arc<dyn Transport>,
        );
        transport.reply(
            "https://rebind.test/page",
            200,
            &[("Content-Type", "text/html")],
            b"<html><body><p>ok</p></body></html>",
        );
        let url = Url::parse("https://rebind.test/page").unwrap();
        let got = block_on(fetch_with(&guard, &TokioPause, &url))
            .unwrap()
            .unwrap();
        assert_ne!(
            got.plan,
            FetchPlan::StopAndReport {
                reason: StopReason::SsrfBlocked {
                    address: "10.0.0.5".to_owned()
                }
            }
        );
        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].pinned, Some(vec!["93.184.216.34".parse().unwrap()]));
        assert_eq!(resolver.calls(), 1, "the second lookup must not happen");
    }

    #[test]
    fn pinned_address_is_used_for_the_connection() {
        let port = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
        ]);
        let transport = pinned_transport("pinned.test", "127.0.0.1");
        let url = format!("http://pinned.test:{port}/");
        let got = block_on(get_raw(&transport, get_req(&url, 1024)))
            .unwrap()
            .unwrap();
        assert_eq!(got.body, b"ok");
    }
}

#[cfg(test)]
mod proxy_tests {
    use std::io::{self, Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use url::Url;

    use super::{GetRequest, RawResponse, ReqwestTransport, Transport, read_capped, tls_config};
    use crate::config::Config;
    use crate::error::Error;
    use crate::runtime::block_on;

    async fn get_raw(t: &ReqwestTransport, req: GetRequest) -> Result<RawResponse, Error> {
        let max = req.max_body_bytes;
        let head = t.get(req).await?;
        read_capped(head, max).await
    }

    fn get_req(url: &str) -> GetRequest {
        GetRequest {
            url: Url::parse(url).unwrap(),
            accept: "text/plain".to_owned(),
            timeout: Duration::from_secs(5),
            max_body_bytes: 1024,
        }
    }

    /// One HTTP response on 127.0.0.1, then close.
    fn serve_http(body: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        port
    }

    /// Minimal SOCKS5 server (no auth). Reports the requested address type,
    /// address and port, then relays the connection to the real destination.
    fn serve_socks() -> (u16, mpsc::Receiver<(u8, Vec<u8>, u16)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let Ok((mut client, _)) = listener.accept() else {
                return;
            };
            let _ = socks_session(&mut client, &tx);
        });
        (port, rx)
    }

    fn socks_session(
        client: &mut TcpStream,
        tx: &mpsc::Sender<(u8, Vec<u8>, u16)>,
    ) -> io::Result<()> {
        let mut hdr = [0u8; 2];
        client.read_exact(&mut hdr)?;
        let mut methods = vec![0u8; usize::from(hdr[1])];
        client.read_exact(&mut methods)?;
        client.write_all(&[5, 0])?;
        let mut req = [0u8; 4];
        client.read_exact(&mut req)?;
        let addr = match req[3] {
            1 => {
                let mut a = [0u8; 4];
                client.read_exact(&mut a)?;
                a.to_vec()
            }
            3 => {
                let mut len = [0u8; 1];
                client.read_exact(&mut len)?;
                let mut d = vec![0u8; usize::from(len[0])];
                client.read_exact(&mut d)?;
                d
            }
            _ => return Ok(()),
        };
        let mut p = [0u8; 2];
        client.read_exact(&mut p)?;
        let port = u16::from_be_bytes(p);
        let _ = tx.send((req[3], addr.clone(), port));
        let dest = if req[3] == 1 {
            Ipv4Addr::new(addr[0], addr[1], addr[2], addr[3]).to_string()
        } else {
            "127.0.0.1".to_owned()
        };
        let mut upstream = TcpStream::connect((dest.as_str(), port))?;
        client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])?;
        let mut up_read = upstream.try_clone()?;
        let mut client_read = client.try_clone()?;
        thread::spawn(move || {
            let _ = io::copy(&mut client_read, &mut upstream);
        });
        let _ = io::copy(&mut up_read, client);
        Ok(())
    }

    #[test]
    fn tls_config_trusts_webpki_roots_and_offers_h2() {
        let config = tls_config().unwrap();
        assert_eq!(
            config.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );
        assert_eq!(
            super::root_store().roots.len(),
            webpki_roots::TLS_SERVER_ROOTS.len()
        );
        assert!(!super::root_store().roots.is_empty());
    }

    #[test]
    fn http_proxy_given_by_hostname_resolves_only_the_proxy_host() {
        let port = serve_http("via-proxy");
        let cfg = Config::builder()
            .proxy(Some(
                Url::parse(&format!("http://localhost:{port}")).unwrap(),
            ))
            .build()
            .unwrap();
        let transport = ReqwestTransport::new(&cfg).unwrap();
        // The target name is never pinned and never resolved by us: the
        // request goes to the proxy, which is the only host we may resolve.
        let got = block_on(get_raw(&transport, get_req("http://target.test/x")))
            .unwrap()
            .unwrap();
        assert_eq!(got.body, b"via-proxy");
    }

    #[test]
    fn socks5_target_is_sent_by_pinned_address() {
        let (socks_port, seen) = serve_socks();
        let http_port = serve_http("socks-ok");
        let cfg = Config::builder()
            .proxy(Some(
                Url::parse(&format!("socks5://localhost:{socks_port}")).unwrap(),
            ))
            .build()
            .unwrap();
        let transport = ReqwestTransport::new(&cfg).unwrap();
        // With a SOCKS5 proxy the client resolves the target itself, so the pin applies.
        transport.pin("pinned.test", &[Ipv4Addr::LOCALHOST.into()]);
        let got = block_on(get_raw(
            &transport,
            get_req(&format!("http://pinned.test:{http_port}/")),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(got.body, b"socks-ok");
        let (atyp, addr, port) = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(atyp, 1, "target must be sent as the pinned IPv4 address");
        assert_eq!(addr, vec![127, 0, 0, 1]);
        assert_eq!(port, http_port);
    }

    #[test]
    fn socks5_unpinned_target_is_refused_before_connecting() {
        let cfg = Config::builder()
            .proxy(Some(Url::parse("socks5://localhost:1").unwrap()))
            .build()
            .unwrap();
        let transport = ReqwestTransport::new(&cfg).unwrap();
        let result = block_on(get_raw(&transport, get_req("http://unpinned.test:9/"))).unwrap();
        assert!(matches!(result, Err(crate::error::Error::Network(_))));
    }
}
