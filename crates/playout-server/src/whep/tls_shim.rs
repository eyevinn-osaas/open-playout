//! `turns:` support through a loopback TLS shim (M4.md D6, confirmed by spike S0).
//!
//! libnice 0.1.24 sends plaintext STUN on a `turns` connection (no TLS handshake), so `turns:` is
//! never given to `webrtcbin`. Instead each configured `turns:` URL gets a loopback-only plain TCP
//! listener; every accepted connection opens its own upstream TCP connection to the real TURN host,
//! performs a verified TLS handshake (webpki roots plus `WHEP_TURN_CA_FILE`, SNI = host) and then
//! copies bytes both ways (TURN over TCP is a framed byte stream, so the shim is transparent).
//! Under relay policy plain `turn:...transport=tcp` URLs get the same loopback forwarder without TLS
//! (libnice then only ever reaches 127.0.0.1). A failed handshake closes the downstream socket: there is never a plaintext fallback, and
//! `webrtcbin` simply sees no relay candidates (reported as `ice_gather_timeout`).
//!
//! Buffers are bounded (8 KiB per direction per connection, at most [`MAX_CONNS`] connections per
//! shim). The shim stops with the server: dropping [`TlsShims`] ends the listeners and connections.

use anyhow::{anyhow, bail, Context, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio_rustls::TlsConnector;

/// Concurrent upstream connections per shim (one per viewer session plus slack).
const MAX_CONNS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_TLS_PORT: u16 = 5349;
const DEFAULT_PLAIN_PORT: u16 = 3478;

/// Running shims, one loopback listener per configured `turns:` URL.
#[derive(Default)]
pub struct TlsShims {
    /// `turns:` URL as configured -> `turn:127.0.0.1:<port>?transport=tcp`.
    map: HashMap<String, String>,
    /// Dropping this sender stops every listener and connection task.
    _stop: Option<watch::Sender<bool>>,
}

impl std::fmt::Debug for TlsShims {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsShims")
            .field("shims", &self.map.len())
            .finish()
    }
}

/// Host and port of a `turns:host[:port][?transport=tcp]` URL (IPv6 in brackets).
fn parse_turns(url: &str) -> Result<(String, u16)> {
    let (rest, default_port) = match (url.strip_prefix("turns:"), url.strip_prefix("turn:")) {
        (Some(r), _) => (r, DEFAULT_TLS_PORT),
        (_, Some(r)) => (r, DEFAULT_PLAIN_PORT),
        _ => bail!("not a turn:/turns: URL"),
    };
    let hostport = rest.split('?').next().unwrap_or("");
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && !p.ends_with(']') => (
            h,
            p.parse::<u16>()
                .map_err(|_| anyhow!("invalid port in turns: URL"))?,
        ),
        _ => (hostport, default_port),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        bail!("turns: URL has no host");
    }
    Ok((host.to_string(), port))
}

/// ring provider (no aws-lc); its `default_provider` is deprecated only for lacking post-quantum KX.
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn client_config(ca: Option<&Path>) -> Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = ca {
        let mut added = 0;
        for cert in CertificateDer::pem_file_iter(path)
            .with_context(|| format!("reading WHEP_TURN_CA_FILE {}", path.display()))?
        {
            let cert = cert.context("parsing WHEP_TURN_CA_FILE")?;
            roots
                .add(cert)
                .context("WHEP_TURN_CA_FILE contains an invalid certificate")?;
            added += 1;
        }
        if added == 0 {
            bail!("WHEP_TURN_CA_FILE contains no certificate");
        }
    }
    Ok(rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .context("TLS protocol versions")?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

impl TlsShims {
    /// No shim running: nothing is mapped.
    pub fn none() -> Self {
        Self::default()
    }

    /// Starts one shim per distinct `turns:` URL in `urls` (others ignored); see [`Self::start_with`].
    #[allow(dead_code)] // tests and callers that only need TLS
    pub async fn start(urls: &[String], ca: Option<&Path>) -> Result<Self> {
        Self::start_with(urls, ca, false).await
    }

    /// Starts one loopback forwarder per distinct URL: `turns:` -> TLS upstream (verified), and, when
    /// `forward_plain` (relay policy: libnice only reaches loopback), `turn:...transport=tcp` -> plain
    /// TCP upstream. UDP `turn:` URLs are never forwarded. Needs a tokio runtime. Fails fast on an
    /// unreadable/empty CA file, an unparsable URL or a bind error.
    pub async fn start_with(
        urls: &[String],
        ca: Option<&Path>,
        forward_plain: bool,
    ) -> Result<Self> {
        let wanted: Vec<(&String, bool)> = urls
            .iter()
            .filter_map(|u| {
                if u.starts_with("turns:") {
                    Some((u, true))
                } else if forward_plain && u.starts_with("turn:") && u.contains("transport=tcp") {
                    Some((u, false))
                } else {
                    None
                }
            })
            .collect();
        if wanted.is_empty() {
            return Ok(Self::none());
        }
        let config = if wanted.iter().any(|(_, tls)| *tls) {
            Some(Arc::new(client_config(ca)?))
        } else {
            None
        };
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut map = HashMap::new();
        for (url, tls) in wanted {
            if map.contains_key(url.as_str()) {
                continue;
            }
            let (host, port) = parse_turns(url)?;
            let upstream = match (&config, tls) {
                (Some(cfg), true) => {
                    let name = ServerName::try_from(host.clone())
                        .map_err(|_| anyhow!("turns: host is not a valid TLS server name"))?;
                    Some((name, TlsConnector::from(cfg.clone())))
                }
                _ => None,
            };
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .context("binding the loopback TURN forwarder")?;
            let local = listener.local_addr()?.port();
            tokio::spawn(accept_loop(listener, host, port, upstream, stop_rx.clone()));
            map.insert(url.clone(), format!("turn:127.0.0.1:{local}?transport=tcp"));
        }
        Ok(Self {
            map,
            _stop: Some(stop_tx),
        })
    }

    /// `turns:` URL -> `turn:127.0.0.1:<port>?transport=tcp`, `None` if no shim serves it.
    pub fn map(&self, turns_url: &str) -> Option<String> {
        self.map.get(turns_url).cloned()
    }
}

async fn accept_loop(
    listener: TcpListener,
    host: String,
    port: u16,
    upstream: Option<(ServerName<'static>, TlsConnector)>,
    mut stop: watch::Receiver<bool>,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONNS));
    loop {
        let (down, _) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(target: "whep", error = %e, "tls shim accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = stop.changed() => return,
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            drop(down); // over the bound: refuse
            continue;
        };
        let (host, upstream, mut stop) = (host.clone(), upstream.clone(), stop.clone());
        tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                r = proxy(down, &host, port, upstream) => {
                    if let Err(e) = r {
                        // Only the TURN host and the error class: never credentials.
                        tracing::warn!(target: "whep", turn_host = %host, error = %e, "turns: shim connection failed");
                    }
                }
                _ = stop.changed() => {}
            }
        });
    }
}

async fn proxy(
    mut down: TcpStream,
    host: &str,
    port: u16,
    upstream: Option<(ServerName<'static>, TlsConnector)>,
) -> Result<()> {
    let _ = down.set_nodelay(true);
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| anyhow!("connect timeout"))?
        .context("connect")?;
    let _ = tcp.set_nodelay(true);
    // 8 KiB buffers per direction: bounded memory per connection.
    match upstream {
        Some((name, connector)) => {
            let mut up = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, tcp))
                .await
                .map_err(|_| anyhow!("TLS handshake timeout"))?
                .context("TLS handshake (certificate not trusted?)")?;
            tokio::io::copy_bidirectional_with_sizes(&mut down, &mut up, 8192, 8192).await?;
        }
        None => {
            let mut up = tcp;
            tokio::io::copy_bidirectional_with_sizes(&mut down, &mut up, 8192, 8192).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
    use rustls::pki_types::PrivateKeyDer;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct Pki {
        ca_pem: String,
        server_cert: CertificateDer<'static>,
        server_key: Vec<u8>,
    }

    fn make_pki(cn: &str) -> Pki {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        ca_params
            .distinguished_name
            .push(DnType::CommonName, format!("{cn} test CA"));
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        let cert = params.signed_by(&key, &ca, &ca_key).unwrap();
        Pki {
            ca_pem: ca.pem(),
            server_cert: cert.der().clone(),
            server_key: key.serialize_der(),
        }
    }

    /// TLS echo server on 127.0.0.1; returns its port.
    async fn echo_server(pki: &Pki) -> u16 {
        let key = PrivateKeyDer::try_from(pki.server_key.clone()).unwrap();
        let cfg = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pki.server_cert.clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((s, _)) = l.accept().await else {
                    return;
                };
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls) = acc.accept(s).await {
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = tls.read(&mut buf).await {
                            if n == 0 || tls.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                });
            }
        });
        port
    }

    struct TempPem(std::path::PathBuf);
    impl TempPem {
        fn new(pem: &str) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "whep-shim-test-{}-{}.pem",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&p, pem).unwrap();
            Self(p)
        }
    }
    impl Drop for TempPem {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn shim_port(shims: &TlsShims, url: &str) -> u16 {
        let m = shims.map(url).expect("mapped");
        assert!(
            m.starts_with("turn:127.0.0.1:") && m.ends_with("?transport=tcp"),
            "{m}"
        );
        m["turn:127.0.0.1:".len()..m.find('?').unwrap()]
            .parse()
            .unwrap()
    }

    #[tokio::test]
    async fn echoes_through_verified_tls() {
        let pki = make_pki("good");
        let upstream = echo_server(&pki).await;
        let ca = TempPem::new(&pki.ca_pem);
        let url = format!("turns:localhost:{upstream}?transport=tcp");
        let shims = TlsShims::start(&[url.clone(), "turn:x:1".into()], Some(&ca.0))
            .await
            .unwrap();
        let port = shim_port(&shims, &url);
        assert!(shims.map("turn:x:1").is_none());
        // independent connections, each with its own upstream
        for payload in [&b"hello turn"[..], &[7u8; 20_000][..]] {
            let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            c.write_all(payload).await.unwrap();
            let mut got = vec![0u8; payload.len()];
            tokio::time::timeout(Duration::from_secs(5), c.read_exact(&mut got))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(got, payload);
        }
    }

    #[tokio::test]
    async fn wrong_ca_fails_and_never_falls_back_to_plaintext() {
        let server_pki = make_pki("server");
        let other_pki = make_pki("other");
        let upstream = echo_server(&server_pki).await;
        let ca = TempPem::new(&other_pki.ca_pem); // does not sign the server cert
        let url = format!("turns:localhost:{upstream}?transport=tcp");
        let shims = TlsShims::start(std::slice::from_ref(&url), Some(&ca.0))
            .await
            .unwrap();
        let port = shim_port(&shims, &url);
        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let _ = c.write_all(b"plaintext that must not be echoed").await;
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut buf))
            .await
            .expect("shim closes the connection")
            .unwrap_or(0);
        assert_eq!(n, 0, "no data may come back when verification fails");
    }

    #[tokio::test]
    async fn plain_forwarder_for_tcp_turn_under_relay() {
        // plain TCP echo upstream
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut b = [0u8; 4096];
                    while let Ok(n) = s.read(&mut b).await {
                        if n == 0 || s.write_all(&b[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let tcp = format!("turn:127.0.0.1:{up}?transport=tcp");
        let udp = format!("turn:127.0.0.1:{up}?transport=udp");
        let urls = [tcp.clone(), udp.clone()];
        // without relay forwarding nothing is mapped
        assert!(TlsShims::start_with(&urls, None, false)
            .await
            .unwrap()
            .map(&tcp)
            .is_none());
        let shims = TlsShims::start_with(&urls, None, true).await.unwrap();
        assert!(shims.map(&udp).is_none(), "UDP URLs are never forwarded");
        let port = shim_port(&shims, &tcp);
        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(b"stun bytes").await.unwrap();
        let mut got = [0u8; 10];
        tokio::time::timeout(Duration::from_secs(5), c.read_exact(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got, b"stun bytes");
        // upstream unreachable: the downstream is closed, nothing hangs
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dp = dead.local_addr().unwrap().port();
        drop(dead);
        let url = format!("turn:127.0.0.1:{dp}?transport=tcp");
        let shims = TlsShims::start_with(std::slice::from_ref(&url), None, true)
            .await
            .unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", shim_port(&shims, &url)))
            .await
            .unwrap();
        let mut b = [0u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut b))
            .await
            .unwrap()
            .unwrap_or(0);
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn shutdown_with_the_shims() {
        let pki = make_pki("good");
        let upstream = echo_server(&pki).await;
        let ca = TempPem::new(&pki.ca_pem);
        let url = format!("turns:localhost:{upstream}");
        let shims = TlsShims::start(std::slice::from_ref(&url), Some(&ca.0))
            .await
            .unwrap();
        let port = shim_port(&shims, &url);
        drop(shims);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let r = tokio::time::timeout(
            Duration::from_secs(2),
            TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        .unwrap();
        assert!(r.is_err(), "listener must be gone");
    }

    #[tokio::test]
    async fn startup_errors() {
        let missing = Path::new("/nonexistent/ca.pem");
        assert!(TlsShims::start(&["turns:h:5349".into()], Some(missing))
            .await
            .is_err());
        let empty = TempPem::new("not a pem\n");
        assert!(TlsShims::start(&["turns:h:5349".into()], Some(&empty.0))
            .await
            .is_err());
        assert!(TlsShims::start(&["turns::5349".into()], None)
            .await
            .is_err());
        // no turns: URL -> no shim, no CA needed
        let s = TlsShims::start(&["turn:h:3478".into()], Some(missing))
            .await
            .unwrap();
        assert!(s.map.is_empty());
    }

    #[test]
    fn turns_url_parsing() {
        assert_eq!(
            parse_turns("turns:h.example:5349?transport=tcp").unwrap(),
            ("h.example".into(), 5349)
        );
        assert_eq!(
            parse_turns("turns:h.example").unwrap(),
            ("h.example".into(), 5349)
        );
        assert_eq!(parse_turns("turns:[::1]:443").unwrap(), ("::1".into(), 443));
        assert!(parse_turns("turns:h:x").is_err());
        assert_eq!(
            parse_turns("turn:h?transport=tcp").unwrap(),
            ("h".into(), 3478)
        );
        assert!(parse_turns("stun:h:1").is_err());
    }
}
