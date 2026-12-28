//! TLS through an in-process proxy: it terminates TLS with a certificate
//! issued at test time by a test CA, and forwards to the plaintext server
//! named by `CHCONN_TEST_URL`. Skipped when it is unset.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chconn::codec::column::{Num, Str};
use chconn::{Config, Conn, Error, TlsConfig, TlsRoots};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rustls::ServerConfig;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;

struct Proxy {
    /// The plaintext server's config, for the client to start from.
    cfg: Config,
    addr: SocketAddr,
    /// The test CA, PEM.
    ca: Vec<u8>,
    /// Connections opened to the plaintext server.
    upstream: Arc<AtomicUsize>,
    /// Each accepted connection's handshake outcome.
    handshakes: mpsc::UnboundedReceiver<bool>,
}

/// Starts a proxy whose certificate, issued by a fresh test CA, names `name`.
async fn proxy(name: &str) -> Option<Proxy> {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return None;
    };
    let cfg = Config::from_url(&url).expect("CHCONN_TEST_URL");

    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec![name.to_string()])
        .unwrap()
        .signed_by(&leaf_key, &ca)
        .unwrap();
    let server = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    )
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Arc::new(AtomicUsize::new(0));
    let (tx, handshakes) = mpsc::unbounded_channel();
    let (host, port, opened) = (cfg.host.clone(), cfg.port, upstream.clone());
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, host, opened, tx) =
                (acceptor.clone(), host.clone(), opened.clone(), tx.clone());
            tokio::spawn(async move {
                let tls = acceptor.accept(sock).await;
                let _ = tx.send(tls.is_ok());
                let Ok(mut tls) = tls else {
                    return;
                };
                opened.fetch_add(1, Ordering::SeqCst);
                let mut up = TcpStream::connect((host.as_str(), port)).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut tls, &mut up).await;
            });
        }
    });
    Some(Proxy {
        cfg,
        addr,
        ca: ca.pem().into_bytes(),
        upstream,
        handshakes,
    })
}

impl Proxy {
    /// The plaintext server's config, pointed at the proxy over TLS.
    fn client(&self, server_name: &str, roots: TlsRoots) -> Config {
        let mut cfg = self.cfg.clone();
        cfg.host = self.addr.ip().to_string();
        cfg.port = self.addr.port();
        let mut tls = TlsConfig::default();
        tls.server_name = Some(server_name.into());
        tls.roots = roots;
        cfg.tls = Some(tls);
        cfg
    }

    /// The handshake failed and nothing reached the plaintext server.
    async fn assert_refused(&mut self) {
        assert_eq!(self.handshakes.recv().await, Some(false));
        assert_eq!(self.upstream.load(Ordering::SeqCst), 0);
    }
}

/// `SELECT 1`, then 10,000 rows inserted into `table` and checked.
async fn round_trip(conn: &mut Conn, table: &str) {
    let mut one = Num::<u8>::new();
    let mut s = conn.query("SELECT 1").select((&mut one,)).await.unwrap();
    assert!(s.next().await.unwrap());
    assert_eq!(s.columns().0.values(), &[1]);
    assert!(!s.next().await.unwrap());
    drop(s);

    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    conn.exec(&format!(
        "CREATE TABLE {table} (id UInt64, s String) ENGINE = Memory"
    ))
    .await
    .unwrap();
    const N: u64 = 10_000;
    let (mut id, mut s) = (Num::<u64>::new(), Str::new());
    for i in 0..N {
        id.push(i);
        s.push_str(&i.to_string());
    }
    let mut ins = conn
        .query(&format!("INSERT INTO {table}"))
        .insert()
        .await
        .unwrap();
    ins.write(&(&mut id, &mut s)).await.unwrap();
    ins.finish().await.unwrap();

    let (mut count, mut sum) = (Num::<u64>::new(), Num::<u64>::new());
    let mut sel = conn
        .query(&format!(
            "SELECT count(), sum(id) FROM {table} WHERE s = toString(id)"
        ))
        .select((&mut count, &mut sum))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[N]);
    assert_eq!(sel.columns().1.values(), &[N * (N - 1) / 2]);
    assert!(!sel.next().await.unwrap());
    drop(sel);
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

#[tokio::test]
async fn tls_select_insert_through_proxy() {
    let Some(p) = proxy("localhost").await else {
        return;
    };
    let mut conn = Conn::connect(&p.client("localhost", TlsRoots::Pem(p.ca.clone())))
        .await
        .unwrap();
    round_trip(&mut conn, "chconn_test_tls").await;
    assert_eq!(p.upstream.load(Ordering::SeqCst), 1);
}

/// Compression, and a query timeout's drain and reuse, over TLS.
#[tokio::test]
async fn tls_compressed_and_timeout_reuse() {
    let Some(p) = proxy("localhost").await else {
        return;
    };
    #[allow(unused_mut)]
    let mut cfg = p.client("localhost", TlsRoots::Pem(p.ca.clone()));
    #[cfg(feature = "lz4")]
    {
        cfg.compression = chconn::Compression::Lz4;
    }
    let mut conn = Conn::connect(&cfg).await.unwrap();
    #[cfg(feature = "lz4")]
    round_trip(&mut conn, "chconn_test_tls_lz4").await;

    let mut n = Num::<u8>::new();
    // The header may arrive before the sleep ends, so the timeout can
    // fire in `select` or in the first `next`.
    let e = match conn
        .query("SELECT sleep(2)")
        .timeout(Duration::from_millis(200))
        .select((&mut n,))
        .await
    {
        Err(e) => e,
        Ok(mut sel) => sel.next().await.unwrap_err(),
    };
    assert!(matches!(&e, Error::Timeout { what: "query", .. }), "{e:?}");
    assert!(!conn.is_broken());
    // The next query drains the abandoned one, then runs.
    let mut s = conn.query("SELECT 42").select((&mut n,)).await.unwrap();
    assert!(s.next().await.unwrap());
    assert_eq!(s.columns().0.values(), &[42]);
    assert!(!s.next().await.unwrap());
    drop(s);
    assert!(!conn.is_broken());
    // HTTP closes the connection of the abandoned query instead.
    let opened = if cfg.http { 2 } else { 1 };
    assert_eq!(p.upstream.load(Ordering::SeqCst), opened);
}

#[tokio::test]
async fn tls_wrong_hostname_fails() {
    let Some(mut p) = proxy("other.test").await else {
        return;
    };
    let e = Conn::connect(&p.client("localhost", TlsRoots::Pem(p.ca.clone())))
        .await
        .err()
        .expect("connect succeeded with a certificate for another name");
    assert!(matches!(&e, Error::Io(_)), "{e:?}");
    assert!(e.to_string().contains("not valid for name"), "{e}");
    p.assert_refused().await;
}

#[tokio::test]
async fn tls_unknown_ca_fails() {
    let Some(mut p) = proxy("localhost").await else {
        return;
    };
    let e = Conn::connect(&p.client("localhost", TlsRoots::WebPki))
        .await
        .err()
        .expect("connect succeeded with a certificate from an unknown CA");
    assert!(matches!(&e, Error::Io(_)), "{e:?}");
    assert!(e.to_string().contains("UnknownIssuer"), "{e}");
    p.assert_refused().await;
}

/// A bad TLS config fails the pool up front, not each `get`.
#[test]
fn pool_rejects_bad_tls_config() {
    let mut tls = TlsConfig::default();
    tls.roots = TlsRoots::Pem(b"no PEM here".to_vec());
    let mut cfg = Config::default();
    cfg.tls = Some(tls);
    let e = chconn::Pool::new(cfg, chconn::PoolOptions::default())
        .err()
        .expect("accepted");
    assert!(
        matches!(&e, Error::Config(m) if m.contains("no certificate")),
        "{e:?}"
    );
}
