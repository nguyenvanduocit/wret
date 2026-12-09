//! `wret serve`: the offline replica as an HTTP forward proxy, usable from any browser.
//!
//! Plain `http://` requests arrive in absolute form. `CONNECT host:port` is answered
//! with `200` and the tunnel is TLS-terminated with a leaf certificate for that host,
//! signed by a per-archive CA (`ca.pem`, `ca.key.pem` in the archive directory).
//! Every request is answered from the archive with the same matching rules as
//! browser replay; nothing is forwarded to the network.
//!
//! Pure core: [`Replica::answer`], [`response_headers`], [`target_url`].
//! Shell: sockets, TLS, certificate files.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_LENGTH, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PublicKeyData, SerialNumber,
};
use time::{Duration, OffsetDateTime};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use url::Url;

use crate::archive::{
    Archive, ArchiveDir, Exchange, Match, ReplayIndex, RequestKey, parse_range, range_reply,
    request_variant, sha256_hex,
};
use crate::determinism::{inject_script, page_determinism_js, strip_csp_meta};
use crate::stream::{OnMiss, replay_js};

/// The recorded exchanges with their lookup table.
#[derive(Debug)]
pub struct Replica {
    exchanges: Vec<Exchange>,
    index: ReplayIndex,
}

/// What the replica answers to one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Hit {
        status: u16,
        headers: Vec<(String, String)>,
        /// sha256 of the body in `bodies/`; `None` for bodiless responses.
        body: Option<String>,
        matched: Match,
    },
    Miss,
}

impl Replica {
    pub fn new(exchanges: Vec<Exchange>) -> Self {
        let index = ReplayIndex::new(&exchanges);
        Self { exchanges, index }
    }

    /// Every recording of this request regardless of body (byte-range candidates).
    pub fn candidates(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
    ) -> Vec<&Exchange> {
        let key = RequestKey::new(method, url, request_variant(headers), None);
        self.index
            .candidates(&key)
            .iter()
            .filter_map(|&i| self.exchanges.get(i))
            .collect()
    }

    /// Looks the request up like browser replay does: method, URL, representation
    /// variant (Next.js RSC headers) and request body hash.
    pub fn answer(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body_sha256: Option<String>,
    ) -> Answer {
        let key = RequestKey::new(method, url, request_variant(headers), body_sha256);
        let Some(matched) = self.index.lookup(&key) else {
            return Answer::Miss;
        };
        let Some(ex) = self.exchanges.get(matched.index()) else {
            return Answer::Miss;
        };
        Answer::Hit {
            // CDP only reports real HTTP statuses; anything else means a corrupt archive.
            status: u16::try_from(ex.status)
                .ok()
                .filter(|s| (100..=999).contains(s))
                .unwrap_or(502),
            headers: response_headers(&ex.headers),
            body: ex.body.clone(),
            matched,
        }
    }
}

/// Recorded response headers as they can be sent again over HTTP/1.1.
/// The body is served decoded and whole, so encoding and length headers are dropped
/// (the shell sets a fresh `content-length`); hop-by-hop and HTTP/2 pseudo headers
/// do not belong to the response; CDP joins repeated headers (`set-cookie`) with `\n`.
pub fn response_headers(recorded: &[(String, String)]) -> Vec<(String, String)> {
    recorded
        .iter()
        .filter(|(k, _)| {
            !k.starts_with(':')
                && !matches!(
                    k.to_ascii_lowercase().as_str(),
                    "content-encoding"
                        | "content-length"
                        | "transfer-encoding"
                        | "connection"
                        | "keep-alive"
                        | "proxy-connection"
                        | "upgrade"
                        | "trailer"
                        | "te"
                )
        })
        .flat_map(|(k, v)| {
            v.split('\n')
                .filter(|part| !part.is_empty())
                .map(|part| (k.clone(), part.to_string()))
        })
        .collect()
}

/// The full URL a proxied request asks for. Plain HTTP proxy requests carry it
/// (absolute form); inside a CONNECT tunnel only the path arrives and the host is
/// the tunnel's authority. Default ports are dropped, as in the recorded URLs.
pub fn target_url(uri: &Uri, tunnel: Option<&str>) -> Result<String> {
    let raw = if uri.scheme().is_some() {
        uri.to_string()
    } else {
        let authority = tunnel.context(
            "wret serve is an HTTP proxy: point the browser's proxy setting at it instead of opening it directly",
        )?;
        let path = uri.path_and_query().map_or("/", |p| p.as_str());
        format!("https://{authority}{path}")
    };
    Ok(Url::parse(&raw)
        .with_context(|| format!("request URL {raw:?}"))?
        .to_string())
}

/// Host part of a CONNECT authority (`example.com:443`, `[::1]:8443`).
fn tunnel_host(authority: &str) -> &str {
    let host = authority
        .rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
        .map_or(authority, |(host, _)| host);
    host.trim_start_matches('[').trim_end_matches(']')
}

/// The archive's certificate authority, generated once and stored next to the recording.
struct Ca {
    issuer: Issuer<'static, KeyPair>,
    der: CertificateDer<'static>,
    cert_path: PathBuf,
}

impl Ca {
    fn load_or_create(archive: &Path) -> Result<Self> {
        let cert_path = archive.join("ca.pem");
        let key_path = archive.join("ca.key.pem");
        if !cert_path.is_file() || !key_path.is_file() {
            create_ca(&cert_path, &key_path)?;
        }
        let key_pem = std::fs::read_to_string(&key_path)
            .with_context(|| format!("read {}", key_path.display()))?;
        let key = KeyPair::from_pem(&key_pem).context("parse CA key")?;
        let der = CertificateDer::from_pem_file(&cert_path)
            .map_err(|e| anyhow!("read {}: {e}", cert_path.display()))?;
        let issuer = Issuer::from_ca_cert_der(&der, key).context("parse CA certificate")?;
        Ok(Self {
            issuer,
            der,
            cert_path,
        })
    }

    /// base64 SHA-256 of the CA's SubjectPublicKeyInfo, for Chromium's
    /// `--ignore-certificate-errors-spki-list`.
    fn spki_sha256(&self) -> String {
        let spki = self.issuer.key().subject_public_key_info();
        BASE64_STANDARD.encode(sha2_digest(&spki))
    }
}

fn sha2_digest(bytes: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).to_vec()
}

fn create_ca(cert_path: &Path, key_path: &Path) -> Result<()> {
    let key = KeyPair::generate().context("generate CA key")?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "wret replay CA");
    dn.push(DnType::OrganizationName, "wret");
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(3650);
    let cert = params.self_signed(&key).context("sign CA certificate")?;
    write_private(key_path, key.serialize_pem().as_bytes())?;
    std::fs::write(cert_path, cert.pem()).with_context(|| format!("write {}", cert_path.display()))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    f.write_all(bytes)
        .with_context(|| format!("write {}", path.display()))
}

/// TLS server configs per intercepted host, all signed by the archive CA.
struct Certs {
    ca: Ca,
    /// One leaf key for every host of this run.
    leaf_key: KeyPair,
    by_host: Mutex<HashMap<String, Arc<ServerConfig>>>,
}

impl Certs {
    fn new(ca: Ca) -> Result<Self> {
        Ok(Self {
            ca,
            leaf_key: KeyPair::generate().context("generate leaf key")?,
            by_host: Mutex::default(),
        })
    }

    fn config_for(&self, host: &str) -> Result<Arc<ServerConfig>> {
        let mut cache = self
            .by_host
            .lock()
            .map_err(|_| anyhow!("certificate cache poisoned"))?;
        if let Some(cfg) = cache.get(host) {
            return Ok(cfg.clone());
        }
        let cfg = Arc::new(self.issue(host)?);
        cache.insert(host.to_string(), cfg.clone());
        Ok(cfg)
    }

    fn issue(&self, host: &str) -> Result<ServerConfig> {
        let mut params = CertificateParams::new(vec![host.to_string()])
            .with_context(|| format!("certificate name {host:?}"))?;
        params.distinguished_name.push(DnType::CommonName, host);
        let now = OffsetDateTime::now_utc();
        // Apple platforms reject TLS leaf certificates valid for more than 825 days.
        params.not_before = now - Duration::days(1);
        params.not_after = now + Duration::days(365);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        // The leaf key is shared, so the default serial (a hash of the key) would repeat;
        // browsers reject two different certificates with the same issuer and serial.
        let mut serial = sha2_digest(format!("{host} {}", now.unix_timestamp_nanos()).as_bytes());
        serial.truncate(16);
        if let Some(b) = serial.first_mut() {
            *b &= 0x7f;
        }
        params.serial_number = Some(SerialNumber::from(serial));
        let leaf = params
            .signed_by(&self.leaf_key, &self.ca.issuer)
            .with_context(|| format!("sign certificate for {host}"))?;
        let chain = vec![leaf.der().clone(), self.ca.der.clone()];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.leaf_key.serialize_der()));
        let mut cfg = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(chain, key)?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(cfg)
    }
}

/// Everything a connection needs, shared across connection tasks.
struct Proxy {
    /// Stdout is taken (`--json` document, MCP transport): request logs go to stderr.
    logs_to_stderr: bool,
    /// Injected into replayed HTML: the determinism script and, for archives
    /// that record streams, the stream replay script.
    page_script: String,
    dir: ArchiveDir,
    replica: Replica,
    certs: Certs,
}

impl Proxy {
    fn log(&self, line: String) {
        if self.logs_to_stderr {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
}

/// Port `wret serve` and the MCP `serve_start` tool listen on by default.
pub const DEFAULT_PORT: u16 = 8899;
/// Address `wret serve` and the MCP `serve_start` tool listen on by default.
pub const DEFAULT_BIND: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// Chromium switches that route a browser through the replica proxy at `proxy`
/// (the caller adds its own `--user-data-dir`).
fn chromium_args(proxy: SocketAddr, spki: &str) -> Vec<String> {
    vec![
        format!("--proxy-server=http://{proxy}"),
        "--proxy-bypass-list=<-loopback>".to_string(),
        format!("--ignore-certificate-errors-spki-list={spki}"),
    ]
}

/// Where the proxy listens and how a browser uses it: what `wret serve --json`
/// prints once and what the MCP `serve_start` tool returns.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Listening {
    pub listen: String,
    pub ca_cert: String,
    pub ca_spki_sha256: String,
    pub chromium_args: Vec<String>,
}

/// A proxy accepting connections in the background.
pub struct Running {
    pub listening: Listening,
    /// The archive's root URL and exchange count, for the text banner.
    root_url: String,
    exchanges: usize,
    accept: JoinHandle<Result<()>>,
}

impl Running {
    /// Stops accepting connections and frees the port.
    pub fn stop(self) -> Listening {
        self.accept.abort();
        self.listening
    }
}

/// Binds `addr` and serves the archive in the background until [`Running::stop`].
/// `logs_to_stderr`: stdout belongs to someone else, so request logs go to stderr.
pub async fn start(archive: &Path, addr: SocketAddr, logs_to_stderr: bool) -> Result<Running> {
    let dir = ArchiveDir::open(archive)?;
    let (recorded, _) = dir.load()?;
    let ca = Ca::load_or_create(archive)?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("listen on {addr}"))?;
    let local = listener.local_addr()?;
    let spki = ca.spki_sha256();
    let listening = Listening {
        listen: local.to_string(),
        ca_cert: ca.cert_path.display().to_string(),
        ca_spki_sha256: spki.clone(),
        chromium_args: chromium_args(local, &spki),
    };
    let root_url = recorded.root_url.clone();
    let exchanges = recorded.exchanges.len();
    let proxy = Arc::new(Proxy {
        logs_to_stderr,
        page_script: page_script(&recorded),
        dir,
        replica: Replica::new(recorded.exchanges),
        certs: Certs::new(ca)?,
    });
    let accept = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await?;
            tokio::spawn(serve_plain(proxy.clone(), stream));
        }
    });
    Ok(Running {
        listening,
        root_url,
        exchanges,
        accept,
    })
}

/// Runs the proxy until Ctrl-C.
pub async fn run(archive: &Path, addr: SocketAddr, json: bool) -> Result<()> {
    let mut running = start(archive, addr, json).await?;
    let l = &running.listening;
    if json {
        println!("{}", serde_json::to_string(l)?);
    } else {
        println!(
            "serving {} ({} recorded exchanges) as an HTTP proxy on http://{}",
            running.root_url, running.exchanges, l.listen
        );
        println!("CA certificate: {}", l.ca_cert);
        println!("CA SPKI sha256: {}", l.ca_spki_sha256);
        // Chromium honours the SPKI list only with its own --user-data-dir, and sends
        // localhost traffic past the proxy unless "<-loopback>" is in the bypass list.
        println!("Chromium:");
        println!(
            "  chromium --user-data-dir=$(mktemp -d) --proxy-server=http://{} --proxy-bypass-list='<-loopback>' --ignore-certificate-errors-spki-list={} {}",
            l.listen, l.ca_spki_sha256, running.root_url
        );
        println!(
            "Other browsers: set the HTTP and HTTPS proxy to {} and trust {} as a certificate authority.",
            l.listen, l.ca_cert
        );
        println!("Ctrl-C to stop.");
    }
    tokio::select! {
        accepted = &mut running.accept => accepted.context("proxy task")?,
        _ = tokio::signal::ctrl_c() => {
            running.stop();
            Ok(())
        }
    }
}

async fn serve_plain(proxy: Arc<Proxy>, stream: TcpStream) {
    let service = service_fn(move |req| plain_request(proxy.clone(), req));
    if let Err(e) = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await
    {
        eprintln!("connection: {e}");
    }
}

async fn plain_request(
    proxy: Arc<Proxy>,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    if req.method() == Method::CONNECT {
        return Ok(connect(proxy, req));
    }
    Ok(replay(&proxy, req, None).await)
}

/// Accepts a CONNECT and intercepts the tunnel with TLS for the requested host.
fn connect(proxy: Arc<Proxy>, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let Some(authority) = req.uri().authority().map(|a| a.to_string()) else {
        return text(StatusCode::BAD_REQUEST, "CONNECT needs host:port");
    };
    let config = match proxy.certs.config_for(tunnel_host(&authority)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("certificate for {authority}: {e:#}");
            return text(StatusCode::BAD_GATEWAY, &format!("{e:#}"));
        }
    };
    tokio::spawn(async move {
        if let Err(e) = serve_tunnel(proxy, req, config, &authority).await {
            eprintln!("tunnel {authority}: {e:#}");
        }
    });
    Response::new(Full::default())
}

async fn serve_tunnel(
    proxy: Arc<Proxy>,
    req: Request<Incoming>,
    config: Arc<ServerConfig>,
    authority: &str,
) -> Result<()> {
    let upgraded = hyper::upgrade::on(req).await?;
    let tls = TlsAcceptor::from(config)
        .accept(TokioIo::new(upgraded))
        .await?;
    let tunnel = authority.to_string();
    let service = service_fn(move |req| {
        let proxy = proxy.clone();
        let tunnel = tunnel.clone();
        async move { Ok::<_, Infallible>(replay(&proxy, req, Some(&tunnel)).await) }
    });
    http1::Builder::new()
        .serve_connection(TokioIo::new(tls), service)
        .await?;
    Ok(())
}

async fn replay(
    proxy: &Proxy,
    req: Request<Incoming>,
    tunnel: Option<&str>,
) -> Response<Full<Bytes>> {
    let method = req.method().to_string();
    let url = match target_url(req.uri(), tunnel) {
        Ok(u) => u,
        Err(e) => return text(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    };
    match answer(proxy, req, &method, &url).await {
        Ok(resp) => resp,
        Err(e) => {
            eprintln!("ERROR {method} {url}: {e:#}");
            text(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}"))
        }
    }
}

async fn answer(
    proxy: &Proxy,
    req: Request<Incoming>,
    method: &str,
    url: &str,
) -> Result<Response<Full<Bytes>>> {
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let body = req.into_body().collect().await?.to_bytes();
    let body_sha = (!body.is_empty()).then(|| sha256_hex(&body));
    // HEAD is GET without the body (RFC 9110): answer it from the recorded GET;
    // hyper leaves the body out of HEAD responses.
    let lookup_method = if method == "HEAD" { "GET" } else { method };
    let range = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("range"))
        .and_then(|(_, v)| parse_range(v));
    if let Some(range) = range {
        for ex in proxy.replica.candidates(lookup_method, url, &headers) {
            let Some(hash) = &ex.body else { continue };
            if let Some(part) = range_reply(range, ex, &proxy.dir.body(hash)?) {
                proxy.log(format!("206 {method} {url}"));
                return build_response(
                    StatusCode::PARTIAL_CONTENT,
                    &response_headers(&part.headers),
                    part.body,
                    url,
                );
            }
        }
    }
    match proxy.replica.answer(lookup_method, url, &headers, body_sha) {
        Answer::Miss => {
            proxy.log(format!("MISS {method} {url}"));
            let mut resp = text(
                StatusCode::NOT_FOUND,
                &format!("not recorded: {method} {url}\n"),
            );
            resp.headers_mut()
                .insert("x-wret", HeaderValue::from_static("not-recorded"));
            Ok(resp)
        }
        Answer::Hit {
            status,
            headers,
            body,
            matched,
        } => {
            let note = match matched {
                Match::Exact(_) => "",
                Match::BodyDiffers(_) => " (request body differs, served the first recording)",
            };
            proxy.log(format!("{status} {method} {url}{note}"));
            let bytes = match &body {
                Some(hash) => proxy.dir.body(hash)?,
                None => Vec::new(),
            };
            let (headers, bytes) = if is_html(&headers) {
                replayed_html(headers, &bytes, &proxy.page_script)
            } else {
                (headers, bytes)
            };
            build_response(StatusCode::from_u16(status)?, &headers, bytes, url)
        }
    }
}

/// What a replay browser runs before page scripts: the determinism script (with
/// the capture's clock) and the stream replay script. A connection to an
/// unrecorded stream URL opens for real, so it reaches the proxy and is logged as MISS.
fn page_script(archive: &Archive) -> String {
    let determinism = page_determinism_js(archive.clock_ms);
    match archive.recorded_streams() {
        Some(streams) => format!("{determinism};{}", replay_js(streams, OnMiss::Native)),
        None => determinism,
    }
}

fn is_html(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("content-type")
            && v.trim_start()
                .get(..9)
                .is_some_and(|p| p.eq_ignore_ascii_case("text/html"))
    })
}

/// A replayed HTML page runs the determinism script first, as in a replay browser,
/// so ids and dates it builds match the recording. Its CSP (header and meta) goes:
/// the injected inline script would be blocked by it, and the replica is local.
fn replayed_html(
    headers: Vec<(String, String)>,
    html: &[u8],
    script: &str,
) -> (Vec<(String, String)>, Vec<u8>) {
    let headers = headers
        .into_iter()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("content-security-policy")
                && !k.eq_ignore_ascii_case("content-security-policy-report-only")
        })
        .collect();
    (headers, inject_script(&strip_csp_meta(html), script))
}

fn build_response(
    status: StatusCode,
    headers: &[(String, String)],
    bytes: Vec<u8>,
    url: &str,
) -> Result<Response<Full<Bytes>>> {
    let mut resp = Response::builder().status(status);
    for (k, v) in headers {
        match (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            (Ok(name), Ok(value)) => resp = resp.header(name, value),
            _ => eprintln!("skipping unsendable header {k:?} on {url}"),
        }
    }
    if !(status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED)
    {
        resp = resp.header(CONTENT_LENGTH, bytes.len());
    }
    resp.body(Full::new(Bytes::from(bytes)))
        .map_err(|e| anyhow!("build response: {e}"))
}

fn text(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    let mut resp = Response::new(Full::new(Bytes::from(msg.to_string())));
    *resp.status_mut() = status;
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chromium_args_route_through_the_proxy() {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 8899));
        let args = super::chromium_args(addr, "abc=");
        assert_eq!(
            args,
            [
                "--proxy-server=http://127.0.0.1:8899",
                "--proxy-bypass-list=<-loopback>",
                "--ignore-certificate-errors-spki-list=abc=",
            ]
        );
    }

    fn exchange(method: &str, url: &str, status: i64, headers: &[(&str, &str)]) -> Exchange {
        Exchange {
            method: method.into(),
            url: url.into(),
            resource_type: "Document".into(),
            variant: None,
            request_body: None,
            request_headers: vec![],
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Some("h".into()),
        }
    }

    #[test]
    fn answers_recorded_request_and_misses_others() {
        let replica = Replica::new(vec![exchange(
            "GET",
            "https://a.com/x?b=2&a=1",
            200,
            &[("Content-Type", "text/html"), ("Content-Encoding", "br")],
        )]);
        assert_eq!(
            replica.answer("GET", "https://a.com/x?a=1&b=2", &[], None),
            Answer::Hit {
                status: 200,
                headers: vec![("Content-Type".into(), "text/html".into())],
                body: Some("h".into()),
                matched: Match::Exact(0),
            }
        );
        assert_eq!(
            replica.answer("GET", "https://a.com/y", &[], None),
            Answer::Miss
        );
        assert_eq!(
            replica.answer("POST", "https://a.com/x?a=1&b=2", &[], None),
            Answer::Miss
        );
    }

    #[test]
    fn rsc_header_selects_the_rsc_recording() -> Result<()> {
        let mut rsc = exchange("GET", "https://a.com/p", 200, &[]);
        rsc.variant = Some("rsc".into());
        rsc.body = Some("payload".into());
        let replica = Replica::new(vec![exchange("GET", "https://a.com/p", 200, &[]), rsc]);
        let headers = [("rsc".to_string(), "1".to_string())];
        let Answer::Hit { body, .. } = replica.answer("GET", "https://a.com/p", &headers, None)
        else {
            anyhow::bail!("expected a hit");
        };
        assert_eq!(body.as_deref(), Some("payload"));
        Ok(())
    }

    #[test]
    fn response_headers_drop_framing_and_split_joined_values() {
        let recorded = [
            ("content-length".to_string(), "10".to_string()),
            ("Transfer-Encoding".to_string(), "chunked".to_string()),
            (":status".to_string(), "200".to_string()),
            ("Connection".to_string(), "keep-alive".to_string()),
            ("set-cookie".to_string(), "a=1\nb=2".to_string()),
            ("Location".to_string(), "/next".to_string()),
        ];
        assert_eq!(
            response_headers(&recorded),
            vec![
                ("set-cookie".to_string(), "a=1".to_string()),
                ("set-cookie".to_string(), "b=2".to_string()),
                ("Location".to_string(), "/next".to_string()),
            ]
        );
    }

    #[test]
    fn html_replies_get_the_script_and_lose_csp() {
        let headers = vec![
            (
                "Content-Type".to_string(),
                "Text/HTML; charset=utf-8".to_string(),
            ),
            (
                "Content-Security-Policy".to_string(),
                "connect-src 'self'".to_string(),
            ),
            (
                "content-security-policy-report-only".to_string(),
                "x".to_string(),
            ),
            ("x-keep".to_string(), "1".to_string()),
        ];
        assert!(is_html(&headers));
        let (headers, html) = replayed_html(
            headers,
            br#"<head><meta http-equiv="Content-Security-Policy" content="a"></head>"#,
            "S",
        );
        assert_eq!(
            headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["Content-Type", "x-keep"]
        );
        assert_eq!(html, b"<head><script>S</script></head>");
        assert!(!is_html(&[(
            "content-type".to_string(),
            "application/json".to_string()
        )]));
        assert!(is_html(&[(
            "content-type".to_string(),
            "text/html".to_string()
        )]));
    }

    #[test]
    fn target_url_from_absolute_form_or_tunnel() -> Result<()> {
        let abs: Uri = "http://127.0.0.1:8000/a?b=1".parse()?;
        assert_eq!(target_url(&abs, None)?, "http://127.0.0.1:8000/a?b=1");
        let origin: Uri = "/a?b=1".parse()?;
        assert_eq!(
            target_url(&origin, Some("example.com:443"))?,
            "https://example.com/a?b=1"
        );
        assert!(
            target_url(&origin, None).is_err(),
            "direct requests are not proxy requests"
        );
        Ok(())
    }

    #[test]
    fn tunnel_host_strips_port_and_brackets() {
        assert_eq!(tunnel_host("example.com:443"), "example.com");
        assert_eq!(tunnel_host("[::1]:8443"), "::1");
        assert_eq!(tunnel_host("example.com"), "example.com");
    }

    #[test]
    fn ca_is_created_once_and_signs_leaves() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("wret-ca-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let first = Ca::load_or_create(&dir)?;
        let again = Ca::load_or_create(&dir)?;
        assert_eq!(first.der, again.der, "the CA is reused, not regenerated");
        assert_eq!(first.spki_sha256(), again.spki_sha256());
        let certs = Certs::new(again)?;
        let a = certs.config_for("example.com")?;
        let b = certs.config_for("example.com")?;
        assert!(Arc::ptr_eq(&a, &b), "leaf configs are cached per host");
        certs.config_for("127.0.0.1")?;
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
