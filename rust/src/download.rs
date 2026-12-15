//! Native HTTP/1.1(S) downloader. Replaces the external `curl` used by the
//! asset store.
//!
//! Scope is deliberately small: one GET per request, TLS through rustls with
//! the Mozilla root store (webpki-roots), chunked transfer decoding, redirects
//! and a streamed body so multi-hundred-MB assets never sit in RAM.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

// ---- URL parsing -----------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub scheme: String,
    /// Host without IPv6 brackets.
    pub host: String,
    pub port: u16,
    pub path_query: String,
}

impl Url {
    fn default_port(scheme: &str) -> u16 {
        if scheme == "https" {
            443
        } else {
            80
        }
    }

    /// Value for the `Host` header (and for rebuilding absolute URLs).
    fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == Self::default_port(&self.scheme) {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

pub fn parse_url(url: &str) -> Result<Url, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("invalid URL (missing scheme): {url}"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported URL scheme: {scheme}"));
    }
    let end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let mut path_query = &rest[end..];
    if let Some(hash) = path_query.find('#') {
        path_query = &path_query[..hash];
    }
    if path_query.is_empty() {
        path_query = "/";
    }
    // Drop userinfo; the asset URLs do not use it.
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if authority.is_empty() {
        return Err(format!("invalid URL (empty host): {url}"));
    }
    let default_port = Url::default_port(&scheme);
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        // Bracketed IPv6 literal.
        let close = rest
            .find(']')
            .ok_or_else(|| format!("invalid IPv6 host: {authority}"))?;
        let host = rest[..close].to_string();
        let tail = &rest[close + 1..];
        let port = if tail.is_empty() {
            default_port
        } else if let Some(p) = tail.strip_prefix(':') {
            p.parse().map_err(|_| format!("invalid port: {p}"))?
        } else {
            return Err(format!("invalid URL host: {authority}"));
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        // A bare IPv6 address must be bracketed, so the last colon is a port.
        (
            h.to_string(),
            p.parse().map_err(|_| format!("invalid port: {p}"))?,
        )
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() {
        return Err(format!("invalid URL (empty host): {url}"));
    }
    Ok(Url {
        scheme,
        host,
        port,
        path_query: path_query.to_string(),
    })
}

/// Resolve a redirect `Location` (absolute, scheme-relative, absolute-path,
/// relative-path or query-only) against the URL that produced it.
pub fn resolve_url(base: &str, location: &str) -> String {
    if location.contains("://") {
        return location.to_string();
    }
    let b = match parse_url(base) {
        Ok(u) => u,
        Err(_) => return location.to_string(),
    };
    let prefix = format!("{}://{}", b.scheme, b.authority());
    if location.starts_with("//") {
        return format!("{}:{location}", b.scheme);
    }
    if location.starts_with('/') {
        return format!("{prefix}{location}");
    }
    let base_path = b.path_query.split('?').next().unwrap_or("/");
    if location.starts_with('?') {
        return format!("{prefix}{base_path}{location}");
    }
    let dir = match base_path.rfind('/') {
        Some(i) => &base_path[..=i],
        None => "/",
    };
    format!("{prefix}{}", normalize_path(&format!("{dir}{location}")))
}

/// Remove `.`/`..` segments and duplicate slashes, keeping any `?query`.
fn normalize_path(path: &str) -> String {
    let (path_part, query) = match path.find('?') {
        Some(i) => (&path[..i], &path[i..]),
        None => (path, ""),
    };
    let mut segs: Vec<&str> = Vec::new();
    for seg in path_part.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            s => segs.push(s),
        }
    }
    let mut out = String::from("/");
    out.push_str(&segs.join("/"));
    if path_part.ends_with('/') && !out.ends_with('/') {
        out.push('/');
    }
    out.push_str(query);
    out
}

// ---- HTTP response parsing -------------------------------------------------

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    leftover: Vec<u8>,
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn read_response<R: Read>(r: &mut R) -> Result<Response, String> {
    const MAX_HEAD: usize = 64 * 1024;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = find_head_end(&buf) {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err("HTTP response header too large".to_string());
        }
        let n = r
            .read(&mut chunk)
            .map_err(|e| format!("cannot read HTTP response: {e}"))?;
        if n == 0 {
            return Err("connection closed before HTTP response headers".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let leftover = buf[head_end..].to_vec();
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut it = status_line.split_whitespace();
    let proto = it.next().unwrap_or("");
    if !proto.starts_with("HTTP/") {
        return Err(format!("malformed HTTP status line: {status_line}"));
    }
    let status: u16 = it
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("malformed HTTP status line: {status_line}"))?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    Ok(Response {
        status,
        headers,
        leftover,
    })
}

// ---- body readers ----------------------------------------------------------

/// Replays bytes already read past the response headers, then the stream.
struct PrefixedReader<R: Read> {
    prefix: Vec<u8>,
    pos: usize,
    inner: R,
}

impl<R: Read> Read for PrefixedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.prefix.len() {
            let n = (self.prefix.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkState {
    Size,
    Data,
    DataCrlf,
    Trailer,
    Done,
}

/// Decodes `Transfer-Encoding: chunked` incrementally.
pub struct ChunkedReader<R: Read> {
    inner: R,
    state: ChunkState,
    remaining: u64,
}

impl<R: Read> ChunkedReader<R> {
    pub fn new(inner: R) -> ChunkedReader<R> {
        ChunkedReader {
            inner,
            state: ChunkState::Size,
            remaining: 0,
        }
    }

    fn read_line(&mut self) -> io::Result<String> {
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        loop {
            let n = self.inner.read(&mut b)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF in chunked body",
                ));
            }
            if b[0] == b'\n' {
                break;
            }
            line.push(b[0]);
            if line.len() > 8192 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "chunked header line too long",
                ));
            }
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        String::from_utf8(line)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunked header"))
    }
}

impl<R: Read> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            match self.state {
                ChunkState::Size => {
                    let line = self.read_line()?;
                    let hex = line.split(';').next().unwrap_or("").trim();
                    let n = u64::from_str_radix(hex, 16).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid chunk size: {hex}"),
                        )
                    })?;
                    if n == 0 {
                        self.state = ChunkState::Trailer;
                    } else {
                        self.remaining = n;
                        self.state = ChunkState::Data;
                    }
                }
                ChunkState::Data => {
                    let want = usize::try_from(self.remaining)
                        .unwrap_or(usize::MAX)
                        .min(buf.len());
                    let n = self.inner.read(&mut buf[..want])?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated chunked body",
                        ));
                    }
                    self.remaining -= n as u64;
                    if self.remaining == 0 {
                        self.state = ChunkState::DataCrlf;
                    }
                    return Ok(n);
                }
                ChunkState::DataCrlf => {
                    let line = self.read_line()?;
                    if !line.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid chunk terminator",
                        ));
                    }
                    self.state = ChunkState::Size;
                }
                ChunkState::Trailer => loop {
                    let line = self.read_line()?;
                    if line.is_empty() {
                        self.state = ChunkState::Done;
                        break;
                    }
                },
                ChunkState::Done => return Ok(0),
            }
        }
    }
}

// ---- TLS -------------------------------------------------------------------

// rustls 0.23 marks the ring provider deprecated in favour of providers with
// post-quantum support; this crate's dependency set only includes ring.
#[allow(deprecated)]
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let cfg = ClientConfig::builder_with_provider(ring_provider())
                .with_safe_default_protocol_versions()
                .expect("ring provider supports the default protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(cfg)
        })
        .clone()
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

// ---- GET -------------------------------------------------------------------

enum Outcome {
    Done,
    Redirect(String),
}

fn http_get_once(url: &str, dest: &Path, connect: Option<IpAddr>) -> Result<Outcome, String> {
    let u = parse_url(url)?;
    // A pinned address only changes where the socket goes: the Host header
    // and the TLS ServerName below still use the real hostname, so a server
    // that is not really that host fails certificate verification.
    let mut sock = match connect {
        Some(addr) => TcpStream::connect((addr, u.port))
            .map_err(|e| format!("cannot connect to {}:{} via {addr}: {e}", u.host, u.port))?,
        None => TcpStream::connect((u.host.as_str(), u.port))
            .map_err(|e| format!("cannot connect to {}:{}: {e}", u.host, u.port))?,
    };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(60)));
    let mut stream: Box<dyn ReadWrite> = if u.scheme == "https" {
        let config = tls_config();
        let name = ServerName::try_from(u.host.clone())
            .map_err(|_| format!("invalid server name: {}", u.host))?;
        let mut conn = ClientConnection::new(config, name)
            .map_err(|e| format!("TLS setup failed: {e}"))?;
        while conn.is_handshaking() {
            conn.complete_io(&mut sock)
                .map_err(|e| format!("TLS handshake failed: {e}"))?;
        }
        Box::new(StreamOwned::new(conn, sock))
    } else {
        Box::new(sock)
    };

    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: uml4t/{}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        u.path_query,
        u.authority(),
        env!("CARGO_PKG_VERSION")
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("cannot send HTTP request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("cannot send HTTP request: {e}"))?;

    let resp = read_response(&mut stream)?;
    if (300..400).contains(&resp.status) {
        return match header(&resp.headers, "location") {
            Some(loc) => Ok(Outcome::Redirect(loc.to_string())),
            None => Err(format!("HTTP {} redirect without Location", resp.status)),
        };
    }
    if !(200..300).contains(&resp.status) {
        return Err(format!("HTTP status {} for {url}", resp.status));
    }
    let chunked = header(&resp.headers, "transfer-encoding")
        .map(|v| {
            v.to_ascii_lowercase()
                .split(',')
                .any(|t| t.trim() == "chunked")
        })
        .unwrap_or(false);
    let content_length = header(&resp.headers, "content-length")
        .and_then(|v| v.trim().parse::<u64>().ok());
    let body = PrefixedReader {
        prefix: resp.leftover,
        pos: 0,
        inner: &mut *stream,
    };
    if chunked {
        copy_body(ChunkedReader::new(body), None, dest)?;
    } else if let Some(len) = content_length {
        copy_body(body.take(len), Some(len), dest)?;
    } else {
        copy_body(body, None, dest)?;
    }
    Ok(Outcome::Done)
}

/// Stream a body to `dest` in 64 KiB chunks, reporting progress on stderr when
/// the total size is known.
fn copy_body<R: Read>(mut body: R, total: Option<u64>, dest: &Path) -> Result<(), String> {
    let mut f =
        File::create(dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;
    let mut last_pct: i64 = -1;
    let mut last_bytes: u64 = 0;
    let mut shown = false;
    loop {
        let n = body
            .read(&mut buf)
            .map_err(|e| format!("download read failed: {e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        written += n as u64;
        if let Some(total) = total.filter(|t| *t > 0) {
            let pct = (written.saturating_mul(100) / total).min(100) as i64;
            if pct - last_pct >= 5 || written - last_bytes >= 1024 * 1024 || written == total {
                eprint!("\r{}% {:.1} MiB", pct, written as f64 / (1024.0 * 1024.0));
                let _ = io::stderr().flush();
                last_pct = pct;
                last_bytes = written;
                shown = true;
            }
        }
    }
    if shown {
        eprintln!();
    }
    if let Some(total) = total {
        if written != total {
            return Err(format!(
                "truncated download: got {written} of {total} bytes"
            ));
        }
    }
    f.flush()
        .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
    Ok(())
}

const MAX_REDIRECTS: usize = 10;

/// Resolve a redirect and enforce the transport policy: every hop must stay
/// on https, so a server cannot downgrade the download to plain http.
fn redirect_target(current: &str, location: &str) -> Result<String, String> {
    let next = resolve_url(current, location);
    let url = parse_url(&next)?;
    if url.scheme != "https" {
        return Err(format!("refusing insecure redirect to {next}"));
    }
    Ok(next)
}

/// Download `url` to `dest`, following up to 10 redirects. The destination is
/// only created once a 2xx response arrives; the body is streamed, never held
/// whole in memory.
#[allow(dead_code)] // kept for callers/tests that do not need a fetch policy
pub fn http_get_to_file(url: &str, dest: &Path) -> Result<(), String> {
    http_get_to_file_pinned(url, dest, None)
}

/// Address to connect to for a hop to `host`: the pinned address only for
/// GitHub hosts (github.com, *.githubusercontent.com, …) when a pin was
/// given. Every other host resolves normally.
fn hop_connect(addr: Option<IpAddr>, host: &str) -> Option<IpAddr> {
    match addr {
        Some(addr) if is_github_host(host) => Some(addr),
        _ => None,
    }
}

/// Like [`http_get_to_file`], but connects to `addr` instead of resolving the
/// host. The hostname is still used for the `Host` header and TLS SNI, so a
/// hijacked server with the wrong certificate fails instead of being trusted.
/// The pin applies to every GitHub hop, including redirect targets such as
/// objects.githubusercontent.com (GitHub release assets 302 there). If the
/// pinned attempt for a hop fails, the hop is retried once through normal
/// DNS; non-GitHub hosts always resolve normally.
pub fn http_get_to_file_pinned(
    url: &str,
    dest: &Path,
    addr: Option<IpAddr>,
) -> Result<(), String> {
    let mut current = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let host = parse_url(&current)?.host;
        let outcome = match hop_connect(addr, &host) {
            Some(pin) => {
                let existed = dest.exists();
                match http_get_once(&current, dest, Some(pin)) {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        // http_get_once only creates `dest` on a 2xx, so a
                        // file that appeared during the failed pinned attempt
                        // is incomplete: drop it before retrying over DNS.
                        if !existed {
                            let _ = std::fs::remove_file(dest);
                        }
                        http_get_once(&current, dest, None)?
                    }
                }
            }
            None => http_get_once(&current, dest, None)?,
        };
        match outcome {
            Outcome::Done => return Ok(()),
            Outcome::Redirect(loc) => current = redirect_target(&current, &loc)?,
        }
    }
    Err(format!("too many redirects: {url}"))
}

// ---- fetch sources ---------------------------------------------------------

/// github.com edge addresses from the `140.82.112.0/20` range. GitHub rotates
/// its edge regularly, so these can go stale; override them with
/// `UML4T_GITHUB_IP` (comma-separated) or `--github-ip`.
pub const GITHUB_IP_POOL: &[&str] = &["140.82.112.3", "140.82.113.3", "140.82.114.3"];

/// Prefix used by a bare `--github-proxy` (and `UML4T_GITHUB_PROXY=1`).
pub const DEFAULT_GITHUB_PROXY: &str = "https://githubproxy.cc/";

/// True for github.com and githubusercontent.com and their subdomains.
/// Lookalikes such as `github.com.evil.tld` do not match.
pub fn is_github_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h == "github.com"
        || h.ends_with(".github.com")
        || h == "githubusercontent.com"
        || h.ends_with(".githubusercontent.com")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchTier {
    Direct,
    Ip,
    Proxy,
}

/// One concrete fetch attempt: `url`, optionally pinned to `connect`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchAttempt {
    pub tier: FetchTier,
    pub url: String,
    pub connect: Option<IpAddr>,
}

/// How to reach GitHub assets: tier order, pinned-IP pool and proxy prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchPolicy {
    tiers: Vec<FetchTier>,
    ip_pool: Vec<IpAddr>,
    proxy_prefix: Option<String>,
}

impl Default for FetchPolicy {
    fn default() -> FetchPolicy {
        FetchPolicy::from_options(None, None)
    }
}

fn bundled_ip_pool() -> Vec<IpAddr> {
    GITHUB_IP_POOL
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect()
}

/// The `  • …` info line for fetch notes, which are intentionally lowercase
/// (`fetching via …`) and must not be capitalized.
fn fetch_info(msg: &str) {
    println!(
        "  {} {}",
        crate::util::grey(if crate::util::unicode() { "•" } else { "-" }),
        msg
    );
}

fn env_ip_pool(env_ip: Option<&str>) -> Vec<IpAddr> {
    let raw = env_ip.unwrap_or("").trim();
    if raw.is_empty() {
        return bundled_ip_pool();
    }
    let mut out = Vec::new();
    for part in raw.split(',') {
        if let Ok(addr) = part.trim().parse::<IpAddr>() {
            out.push(addr);
        }
    }
    if out.is_empty() {
        bundled_ip_pool()
    } else {
        out
    }
}

/// Normalise a proxy prefix: `1` selects the default and a missing trailing
/// slash is added so the original URL can simply be appended.
pub fn normalize_proxy_prefix(value: &str) -> String {
    let v = value.trim();
    if v == "1" {
        return DEFAULT_GITHUB_PROXY.to_string();
    }
    if v.ends_with('/') {
        v.to_string()
    } else {
        format!("{v}/")
    }
}

impl FetchPolicy {
    /// Policy from the `--github-ip` / `--github-proxy` flags (`None` = flag
    /// absent, `Some(None)` = bare flag) and the `UML4T_GITHUB_*` env vars.
    pub fn from_options(
        github_ip: Option<Option<IpAddr>>,
        github_proxy: Option<Option<String>>,
    ) -> FetchPolicy {
        let env_ip = std::env::var("UML4T_GITHUB_IP").ok();
        let env_proxy = std::env::var("UML4T_GITHUB_PROXY").ok();
        FetchPolicy::from_options_env(
            github_ip,
            github_proxy,
            env_ip.as_deref(),
            env_proxy.as_deref(),
        )
    }

    /// Explicit-env form of [`FetchPolicy::from_options`], so tests do not
    /// depend on the process environment.
    pub fn from_options_env(
        github_ip: Option<Option<IpAddr>>,
        github_proxy: Option<Option<String>>,
        env_ip: Option<&str>,
        env_proxy: Option<&str>,
    ) -> FetchPolicy {
        let tiers = match (github_ip.is_some(), github_proxy.is_some()) {
            (false, false) => vec![FetchTier::Direct, FetchTier::Ip, FetchTier::Proxy],
            (true, false) => vec![FetchTier::Ip, FetchTier::Direct, FetchTier::Proxy],
            (false, true) => vec![FetchTier::Proxy, FetchTier::Direct, FetchTier::Ip],
            (true, true) => vec![FetchTier::Proxy, FetchTier::Ip, FetchTier::Direct],
        };
        let ip_pool = match github_ip {
            Some(Some(addr)) => vec![addr],
            // A bare flag uses the bundled pool, overridable by the env var.
            _ => env_ip_pool(env_ip),
        };
        let proxy_prefix = match github_proxy {
            Some(Some(value)) => Some(normalize_proxy_prefix(&value)),
            Some(None) => Some(DEFAULT_GITHUB_PROXY.to_string()),
            None => env_proxy
                .filter(|v| !v.trim().is_empty())
                .map(normalize_proxy_prefix),
        };
        FetchPolicy {
            tiers,
            ip_pool,
            proxy_prefix,
        }
    }

    #[allow(dead_code)] // accessors used by tests and callers outside this crate
    pub fn tiers(&self) -> &[FetchTier] {
        &self.tiers
    }

    #[allow(dead_code)] // accessors used by tests and callers outside this crate
    pub fn ip_pool(&self) -> &[IpAddr] {
        &self.ip_pool
    }

    #[allow(dead_code)] // accessors used by tests and callers outside this crate
    pub fn proxy_prefix(&self) -> Option<&str> {
        self.proxy_prefix.as_deref()
    }

    /// Candidate attempts for `url`, in tier order. The IP tier is limited to
    /// GitHub hosts; the proxy tier to https github.com and
    /// raw.githubusercontent.com URLs.
    pub fn candidates(&self, url: &str) -> Vec<FetchAttempt> {
        let parsed = parse_url(url).ok();
        let mut out = Vec::new();
        for tier in &self.tiers {
            match *tier {
                FetchTier::Direct => out.push(FetchAttempt {
                    tier: *tier,
                    url: url.to_string(),
                    connect: None,
                }),
                FetchTier::Ip => {
                    if let Some(u) = &parsed {
                        if is_github_host(&u.host) {
                            for addr in &self.ip_pool {
                                out.push(FetchAttempt {
                                    tier: *tier,
                                    url: url.to_string(),
                                    connect: Some(*addr),
                                });
                            }
                        }
                    }
                }
                FetchTier::Proxy => {
                    if let (Some(prefix), Some(u)) = (&self.proxy_prefix, &parsed) {
                        if u.scheme == "https"
                            && matches!(u.host.as_str(), "github.com" | "raw.githubusercontent.com")
                        {
                            out.push(FetchAttempt {
                                tier: *tier,
                                url: format!("{prefix}{url}"),
                                connect: None,
                            });
                        }
                    }
                }
            }
        }
        out
    }

    /// Try each tier in order, up to `attempts` tries per tier with the
    /// store's 500 ms backoff. The first tier that succeeds wins; a failed
    /// tier falls through to the next one. With several pooled addresses the
    /// tries rotate through them in order.
    pub fn fetch_to_file(&self, url: &str, dest: &Path, attempts: usize) -> Result<(), String> {
        let attempts = attempts.max(1);
        let cands = self.candidates(url);
        let mut last_err = format!("no fetch source for {url}");
        let mut i = 0;
        while i < cands.len() {
            let tier = cands[i].tier;
            let end = cands[i..]
                .iter()
                .position(|c| c.tier != tier)
                .map(|n| i + n)
                .unwrap_or(cands.len());
            let group = &cands[i..end];
            for try_no in 0..attempts {
                if try_no > 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
                let attempt = &group[try_no % group.len()];
                match http_get_to_file_pinned(&attempt.url, dest, attempt.connect) {
                    Ok(()) => {
                        match attempt.tier {
                            FetchTier::Direct => {}
                            FetchTier::Ip => fetch_info(&format!(
                                "fetching via github ip {}",
                                attempt.connect.expect("IP tier always has an address")
                            )),
                            FetchTier::Proxy => fetch_info(&format!(
                                "fetching via proxy {}",
                                self.proxy_prefix.as_deref().unwrap_or("")
                            )),
                        }
                        return Ok(());
                    }
                    Err(e) => {
                        last_err = e;
                        let _ = std::fs::remove_file(dest);
                    }
                }
            }
            i = end;
        }
        Err(last_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn url_parsing() {
        let u = parse_url("https://example.com/a/b?q=1").unwrap();
        assert_eq!(u.scheme, "https");
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path_query, "/a/b?q=1");
        assert_eq!(u.authority(), "example.com");

        let u = parse_url("http://example.com:8080").unwrap();
        assert_eq!(u.scheme, "http");
        assert_eq!(u.port, 8080);
        assert_eq!(u.path_query, "/");
        assert_eq!(u.authority(), "example.com:8080");

        let u = parse_url("https://[2001:db8::1]:8443/x?y#frag").unwrap();
        assert_eq!(u.host, "2001:db8::1");
        assert_eq!(u.port, 8443);
        assert_eq!(u.path_query, "/x?y");
        assert_eq!(u.authority(), "[2001:db8::1]:8443");

        assert!(parse_url("ftp://example.com/x").is_err());
        assert!(parse_url("example.com/x").is_err());
        assert!(parse_url("https://example.com:bad/").is_err());
        assert!(parse_url("https:///x").is_err());
    }

    #[test]
    fn redirect_resolution() {
        let base = "https://h.example/a/b/file?x=1";
        assert_eq!(resolve_url(base, "c"), "https://h.example/a/b/c");
        assert_eq!(resolve_url(base, "../d"), "https://h.example/a/d");
        assert_eq!(resolve_url(base, "./e"), "https://h.example/a/b/e");
        assert_eq!(resolve_url(base, "/f"), "https://h.example/f");
        assert_eq!(
            resolve_url(base, "//other.example/g"),
            "https://other.example/g"
        );
        assert_eq!(
            resolve_url(base, "http://plain.example/z"),
            "http://plain.example/z"
        );
        assert_eq!(resolve_url(base, "?y=2"), "https://h.example/a/b/file?y=2");
        assert_eq!(
            resolve_url("https://h.example", "rel"),
            "https://h.example/rel"
        );
    }

    #[test]
    fn redirect_policy_requires_https() {
        let base = "https://h.example/a/file";
        assert_eq!(
            redirect_target(base, "b").unwrap(),
            "https://h.example/a/b"
        );
        assert_eq!(
            redirect_target(base, "//cdn.example/x").unwrap(),
            "https://cdn.example/x"
        );
        assert_eq!(
            redirect_target(base, "https://cdn.example/y").unwrap(),
            "https://cdn.example/y"
        );
        let err = redirect_target(base, "http://cdn.example/y").unwrap_err();
        assert!(err.contains("insecure redirect"), "{err}");
    }

    #[test]
    fn response_head_parsing() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\nhello";
        let mut c = Cursor::new(raw.to_vec());
        let r = read_response(&mut c).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(header(&r.headers, "content-length"), Some("5"));
        assert_eq!(header(&r.headers, "transfer-encoding"), Some("chunked"));
        assert_eq!(r.leftover, b"hello");

        let mut c = Cursor::new(b"HTTP/1.1 404 Not Found\r\n\r\n".to_vec());
        assert_eq!(read_response(&mut c).unwrap().status, 404);
        let mut c = Cursor::new(b"garbage\r\n\r\n".to_vec());
        assert!(read_response(&mut c).is_err());
    }

    #[test]
    fn chunked_decoding() {
        let data = b"4\r\nWiki\r\n5;ext=1\r\npedia\r\n0\r\nX-Trailer: yes\r\n\r\n";
        let mut out = Vec::new();
        ChunkedReader::new(Cursor::new(data.to_vec()))
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, b"Wikipedia");

        // Truncated chunk must be an error, not a silent short read.
        let bad = b"5\r\nabc";
        let mut out = Vec::new();
        assert!(ChunkedReader::new(Cursor::new(bad.to_vec()))
            .read_to_end(&mut out)
            .is_err());
    }

    #[test]
    fn copy_body_writes_and_checks_length() {
        let dir = std::env::temp_dir().join(format!("uml4t-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("body.bin");
        copy_body(Cursor::new(b"hello".to_vec()), Some(5), &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
        assert!(copy_body(Cursor::new(b"hi".to_vec()), Some(5), &dest).is_err());
        assert!(copy_body(Cursor::new(b"hi".to_vec()), None, &dest).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn policy(ip: Option<Option<IpAddr>>, proxy: Option<Option<String>>) -> FetchPolicy {
        FetchPolicy::from_options_env(ip, proxy, None, None)
    }

    fn tier_sequence(p: &FetchPolicy, url: &str) -> Vec<FetchTier> {
        let mut out: Vec<FetchTier> = Vec::new();
        for c in p.candidates(url) {
            if out.last() != Some(&c.tier) {
                out.push(c.tier);
            }
        }
        out
    }

    #[test]
    fn fetch_tier_order_for_flag_combinations() {
        let url = "https://github.com/ProSteve123GH/uml4t/releases/download/runtime-assets/SHA256SUMS";
        // No flags: the proxy tier is present when a prefix comes from the env.
        let none = FetchPolicy::from_options_env(None, None, None, Some("https://ghproxy.net/"));
        assert_eq!(
            tier_sequence(&none, url),
            vec![FetchTier::Direct, FetchTier::Ip, FetchTier::Proxy]
        );
        let ip_only =
            FetchPolicy::from_options_env(Some(None), None, None, Some("https://ghproxy.net/"));
        assert_eq!(
            tier_sequence(&ip_only, url),
            vec![FetchTier::Ip, FetchTier::Direct, FetchTier::Proxy]
        );
        assert_eq!(
            tier_sequence(&policy(None, Some(None)), url),
            vec![FetchTier::Proxy, FetchTier::Direct, FetchTier::Ip]
        );
        assert_eq!(
            tier_sequence(&policy(Some(None), Some(None)), url),
            vec![FetchTier::Proxy, FetchTier::Ip, FetchTier::Direct]
        );
        // No proxy prefix configured: the proxy tier has no candidate.
        assert_eq!(
            tier_sequence(&policy(None, None), url),
            vec![FetchTier::Direct, FetchTier::Ip]
        );
    }

    #[test]
    fn proxy_url_join_and_normalisation() {
        assert_eq!(
            normalize_proxy_prefix("https://ghproxy.net"),
            "https://ghproxy.net/"
        );
        assert_eq!(
            normalize_proxy_prefix("https://ghproxy.net/"),
            "https://ghproxy.net/"
        );
        assert_eq!(normalize_proxy_prefix(" 1 "), DEFAULT_GITHUB_PROXY);
        let p = policy(None, Some(Some("https://ghproxy.net".to_string())));
        let proxy: Vec<FetchAttempt> = p
            .candidates("https://github.com/a/b?c=1")
            .into_iter()
            .filter(|c| c.tier == FetchTier::Proxy)
            .collect();
        assert_eq!(proxy.len(), 1);
        assert_eq!(proxy[0].url, "https://ghproxy.net/https://github.com/a/b?c=1");
        assert_eq!(proxy[0].connect, None);
    }

    #[test]
    fn proxy_tier_only_for_github_https() {
        let p = policy(None, Some(None));
        for skipped in [
            "https://example.com/x",
            "https://github.com.evil.tld/x",
            "http://github.com/x",
            "https://archive.ubuntu.com/ubuntu/pool/main/s/systemd/x.deb",
        ] {
            assert!(
                p.candidates(skipped).iter().all(|c| c.tier != FetchTier::Proxy),
                "{skipped}"
            );
        }
        assert!(p
            .candidates("https://raw.githubusercontent.com/a/b")
            .iter()
            .any(|c| c.tier == FetchTier::Proxy));
    }

    #[test]
    fn ip_tier_only_for_github_hosts() {
        let p = policy(Some(None), None);
        let ubuntu = p.candidates("https://archive.ubuntu.com/ubuntu/pool/main/s/systemd/x.deb");
        assert!(ubuntu.iter().all(|c| c.tier != FetchTier::Ip), "{ubuntu:?}");
        assert!(ubuntu.iter().any(|c| c.tier == FetchTier::Direct));

        let gh = p.candidates("https://objects.githubusercontent.com/x");
        let pinned: Vec<&FetchAttempt> = gh.iter().filter(|c| c.tier == FetchTier::Ip).collect();
        assert_eq!(pinned.len(), GITHUB_IP_POOL.len());
        // The pinned attempts keep the real URL: Host header and SNI must
        // still name the host, not the address.
        assert!(pinned.iter().all(|c| c.url
            == "https://objects.githubusercontent.com/x"
            && c.connect.is_some()));
    }

    #[test]
    fn github_host_detection() {
        for good in [
            "github.com",
            "api.github.com",
            "githubusercontent.com",
            "objects.githubusercontent.com",
            "GitHub.com",
        ] {
            assert!(is_github_host(good), "{good}");
        }
        for bad in [
            "github.com.evil.tld",
            "evilgithub.com",
            "example.com",
            "archive.ubuntu.com",
            "",
        ] {
            assert!(!is_github_host(bad), "{bad}");
        }
    }

    #[test]
    fn hop_connect_pins_only_github_hosts() {
        let pin: IpAddr = "140.82.112.3".parse().unwrap();
        let plan = |url: &str| hop_connect(Some(pin), &parse_url(url).unwrap().host);
        // The release URL and its githubusercontent redirect target both get
        // the pin; unrelated hosts and lookalikes never do.
        assert_eq!(
            plan("https://github.com/ProSteve123GH/uml4t/releases/download/runtime-assets/SHA256SUMS"),
            Some(pin)
        );
        assert_eq!(
            plan("https://objects.githubusercontent.com/github-production-release-asset/1"),
            Some(pin)
        );
        assert_eq!(
            plan("https://archive.ubuntu.com/ubuntu/pool/main/s/systemd/x.deb"),
            None
        );
        assert_eq!(plan("https://github.com.evil.tld/x"), None);
        // Without a pin every hop resolves normally.
        assert_eq!(
            hop_connect(None, &parse_url("https://github.com/x").unwrap().host),
            None
        );
    }

    #[test]
    fn fetch_env_fallbacks() {
        // The env is process-wide; save, use and restore it.
        let old_ip = std::env::var_os("UML4T_GITHUB_IP");
        let old_proxy = std::env::var_os("UML4T_GITHUB_PROXY");

        std::env::set_var("UML4T_GITHUB_IP", " 1.2.3.4 , 5.6.7.8 ");
        std::env::set_var("UML4T_GITHUB_PROXY", "https://proxy.example");
        let p = FetchPolicy::from_options(None, None);
        assert_eq!(
            p.ip_pool().to_vec(),
            vec![
                "1.2.3.4".parse::<IpAddr>().unwrap(),
                "5.6.7.8".parse::<IpAddr>().unwrap()
            ]
        );
        assert_eq!(p.proxy_prefix(), Some("https://proxy.example/"));

        // A bare IP flag still lets the env pool override the bundled one; a
        // bare proxy flag means the built-in default.
        let p = FetchPolicy::from_options(Some(None), Some(None));
        assert_eq!(p.ip_pool().len(), 2);
        assert_eq!(p.proxy_prefix(), Some(DEFAULT_GITHUB_PROXY));

        // An explicit address wins over the env list.
        let p = FetchPolicy::from_options(Some(Some("9.9.9.9".parse().unwrap())), None);
        assert_eq!(
            p.ip_pool().to_vec(),
            vec!["9.9.9.9".parse::<IpAddr>().unwrap()]
        );

        // "1" selects the default proxy; invalid IP entries are ignored.
        std::env::set_var("UML4T_GITHUB_PROXY", "1");
        std::env::set_var("UML4T_GITHUB_IP", "nope");
        let p = FetchPolicy::from_options(None, None);
        assert_eq!(p.proxy_prefix(), Some(DEFAULT_GITHUB_PROXY));
        assert_eq!(p.ip_pool().len(), GITHUB_IP_POOL.len());

        match old_ip {
            Some(v) => std::env::set_var("UML4T_GITHUB_IP", v),
            None => std::env::remove_var("UML4T_GITHUB_IP"),
        }
        match old_proxy {
            Some(v) => std::env::set_var("UML4T_GITHUB_PROXY", v),
            None => std::env::remove_var("UML4T_GITHUB_PROXY"),
        }
    }
}
