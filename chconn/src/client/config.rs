use std::fmt;
use std::time::Duration;

use percent_encoding::percent_decode_str;
use url::{Host, Url};

use crate::codec::compress::Compression;
use crate::error::{Error, Result};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Where and how to connect: parse a URL with [`from_url`](Config::from_url),
/// or start from [`Config::default`] and set the fields.
///
/// ```
/// let mut cfg = chconn::Config::default();
/// cfg.host = "db.internal".into();
/// cfg.settings.push(("max_threads".into(), "4".into()));
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
    /// Settings sent with every query, before the query's own.
    pub settings: Vec<(String, String)>,
    /// How long the next call on a connection waits for an abandoned query
    /// (a dropped [`Select`](crate::Select), say) to end after cancelling it.
    /// Past it the connection is broken. Default 5 s. It bounds each such
    /// wait (each call that finds an abandoned query), not their total.
    pub drain_timeout: Duration,
    /// Bounds the TCP connect and the handshake together; past it
    /// [`Conn::connect`](crate::Conn::connect) returns [`Error::Timeout`].
    /// Default 10 s.
    pub connect_timeout: Duration,
    /// Bounds a whole query, from sending it to the end of its result,
    /// across every `next()`, `write()` and `finish()` of it; past it the
    /// call in progress returns [`Error::Timeout`]. `None` (the default)
    /// sets no limit. [`Query::timeout`](crate::Query::timeout) overrides it.
    pub query_timeout: Option<Duration>,
    /// How Data blocks travel, both ways. Default [`Compression::None`].
    /// With ZSTD the setting `network_compression_method` is sent as `zstd`
    /// unless [`settings`](Config::settings) or the query set it.
    pub compression: Compression,
    /// Use the HTTP interface of the server, on [`port`](Config::port), in
    /// place of the native protocol; with [`tls`](Config::tls) that is HTTPS.
    /// Needs the `http` feature. [`from_url`](Config::from_url) sets it from
    /// the address: a server that has the native protocol on port 8123 or 8443
    /// needs it set back to `false`.
    pub http: bool,
    /// Where ClickHouse is on an HTTP server, such as `/clickhouse` behind a
    /// proxy. It is used as written, with or without a `/` at its end. Empty
    /// (the default) for the root, and always without [`http`](Config::http).
    pub http_path: String,
    /// Connect over TLS. `None` (the default) is plain TCP.
    #[cfg(feature = "tls")]
    pub tls: Option<TlsConfig>,
}

/// TLS for [`Config::tls`]. The server's certificate must chain to `roots`
/// and name the host it is checked against; there is no way to turn either
/// check off.
///
/// ```
/// let mut tls = chconn::TlsConfig::default();
/// tls.server_name = Some("db.internal".into());
/// ```
#[cfg(feature = "tls")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TlsConfig {
    /// The name the certificate must hold: a DNS name or an IP address.
    /// `None` (the default) checks it against [`Config::host`].
    pub server_name: Option<String>,
    /// The CAs to trust. Default [`TlsRoots::WebPki`].
    pub roots: TlsRoots,
}

/// The CAs a [`TlsConfig`] trusts.
#[cfg(feature = "tls")]
#[derive(Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsRoots {
    /// The Mozilla root program's CAs, built in (`webpki-roots`).
    #[default]
    WebPki,
    /// The CA certificates in this PEM text, alone.
    Pem(Vec<u8>),
}

/// `localhost:9000`, user `default` with an empty password, database
/// `default`, no settings, a 5 s drain timeout, a 10 s connect timeout, no
/// query timeout, no compression, no HTTP and no TLS.
impl Default for Config {
    fn default() -> Self {
        Config {
            host: "localhost".into(),
            port: 9000,
            user: "default".into(),
            password: String::new(),
            database: "default".into(),
            settings: Vec::new(),
            drain_timeout: DRAIN_TIMEOUT,
            connect_timeout: CONNECT_TIMEOUT,
            query_timeout: None,
            compression: Compression::None,
            http: false,
            http_path: String::new(),
            #[cfg(feature = "tls")]
            tls: None,
        }
    }
}

impl Config {
    /// Parses `clickhouse://user:password@host:port/database?setting=value&…`.
    /// Every query key is a setting, except `connect_timeout_ms` and
    /// `query_timeout_ms` (whole milliseconds), `compress` (`none`, `lz4`
    /// or `zstd`, the latter at level 1; each needs its feature) and `secure`
    /// (`true` or `false`; `true` connects over TLS with the default
    /// `TlsConfig` and needs the `tls` feature). Defaults: port 9000 (9440
    /// with `secure=true`), user `default`, password empty, database
    /// `default`.
    ///
    /// `http://` and `https://` addresses use HTTP, by default on port 8123 and
    /// 8443; `secure` can't be in them. `clickhouse://` with port 8123 is HTTP
    /// too, and with port 8443 it is HTTPS unless `secure=false`. See
    /// [`Config::http`]. For a server behind a path, the key `http_path` sets
    /// [`Config::http_path`]; the path of the URL is always the database.
    pub fn from_url(url: &str) -> Result<Config> {
        let parse =
            |url: &str| Url::parse(url).map_err(|e| Error::Config(format!("invalid URL: {e}")));
        let mut u = parse(url)?;
        // What an HTTP scheme says of TLS.
        let https = match u.scheme() {
            "clickhouse" => None,
            "http" => Some(false),
            "https" => Some(true),
            s => {
                return Err(Error::Config(format!(
                    "URL scheme must be `clickhouse`, `http` or `https`, got `{s}`"
                )));
            }
        };
        if https.is_some() {
            if !cfg!(feature = "http") {
                return Err(Error::Config(format!(
                    "an {}:// URL needs the `http` feature",
                    u.scheme()
                )));
            }
            // Under its own scheme the parser drops port 80 or 443.
            let rest = url.find(':').map_or("", |i| &url[i..]);
            u = parse(&format!("clickhouse{rest}"))?;
        }
        let host = match u.host() {
            Some(Host::Ipv6(a)) => a.to_string(),
            Some(h) => h.to_string(),
            None => return Err(Error::Config("URL has no host".into())),
        };
        let decode = |s: &str, what: &str| {
            percent_decode_str(s)
                .decode_utf8()
                .map(|s| s.into_owned())
                .map_err(|_| Error::Config(format!("{what} is not valid UTF-8")))
        };
        let user = match u.username() {
            "" => "default".to_string(),
            s => decode(s, "user")?,
        };
        let password = decode(u.password().unwrap_or(""), "password")?;
        let http = https.is_some() || matches!(u.port(), Some(8123 | 8443));
        let mut path = u.path().trim_start_matches('/');
        if http {
            path = path.trim_end_matches('/');
            if path.contains('/') {
                return Err(Error::Config(
                    "the path of the URL is the database: use http_path for a server \
                     behind a path"
                        .into(),
                ));
            }
        }
        let database = match path {
            "" => "default".to_string(),
            s => decode(s, "database")?,
        };
        let mut settings = Vec::new();
        let (mut connect_timeout, mut query_timeout) = (CONNECT_TIMEOUT, None);
        let mut compression = Compression::None;
        let (mut secure, mut http_path) = (None, String::new());
        for (k, v) in u.query_pairs() {
            let ms = |v: &str| {
                v.parse::<u64>()
                    .map(Duration::from_millis)
                    .map_err(|_| Error::Config(format!("{k} must be whole milliseconds")))
            };
            match &*k {
                "connect_timeout_ms" => connect_timeout = ms(&v)?,
                "query_timeout_ms" => query_timeout = Some(ms(&v)?),
                "compress" => compression = parse_compression(&v)?,
                "secure" if https.is_some() => {
                    return Err(Error::Config(
                        "secure is for clickhouse:// URLs: use http:// or https://".into(),
                    ));
                }
                "secure" => secure = Some(parse_secure(&v)?),
                "http_path" if !http => {
                    return Err(Error::Config("http_path is for HTTP addresses".into()));
                }
                "http_path" => http_path = v.into_owned(),
                _ => settings.push((k.into_owned(), v.into_owned())),
            }
        }
        let secure = https.or(secure).unwrap_or(http && u.port() == Some(8443));
        #[cfg(not(feature = "tls"))]
        if secure {
            return Err(Error::Config(
                "HTTPS, also that of port 8443, needs the `tls` feature".into(),
            ));
        }
        let default_port = match (http, secure) {
            (false, false) => 9000,
            (false, true) => 9440,
            (true, false) => 8123,
            (true, true) => 8443,
        };
        Ok(Config {
            host,
            port: u.port().unwrap_or(default_port),
            user,
            password,
            database,
            settings,
            drain_timeout: DRAIN_TIMEOUT,
            connect_timeout,
            query_timeout,
            compression,
            http,
            http_path,
            #[cfg(feature = "tls")]
            tls: secure.then(TlsConfig::default),
        })
    }
}

/// The URL's `secure` value.
fn parse_secure(v: &str) -> Result<bool> {
    match v {
        "false" => Ok(false),
        #[cfg(feature = "tls")]
        "true" => Ok(true),
        #[cfg(not(feature = "tls"))]
        "true" => Err(Error::Config("secure=true needs the `tls` feature".into())),
        _ => Err(Error::Config(format!(
            "secure must be true or false, got `{v}`"
        ))),
    }
}

/// The URL's `compress` value.
fn parse_compression(v: &str) -> Result<Compression> {
    #[cfg(not(all(feature = "lz4", feature = "zstd")))]
    let needs = |feature: &str| {
        Err(Error::Config(format!(
            "compress={feature} needs the `{feature}` feature"
        )))
    };
    match v {
        "none" => Ok(Compression::None),
        #[cfg(feature = "lz4")]
        "lz4" => Ok(Compression::Lz4),
        #[cfg(not(feature = "lz4"))]
        "lz4" => needs("lz4"),
        #[cfg(feature = "zstd")]
        "zstd" => Ok(Compression::Zstd { level: 1 }),
        #[cfg(not(feature = "zstd"))]
        "zstd" => needs("zstd"),
        _ => Err(Error::Config(format!(
            "compress must be none, lz4 or zstd, got `{v}`"
        ))),
    }
}

#[cfg(feature = "tls")]
impl fmt::Debug for TlsRoots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TlsRoots::WebPki => f.write_str("WebPki"),
            TlsRoots::Pem(pem) => write!(f, "Pem(<{} bytes>)", pem.len()),
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("Config");
        d.field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .field("database", &self.database)
            .field("settings", &self.settings)
            .field("drain_timeout", &self.drain_timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("query_timeout", &self.query_timeout)
            .field("compression", &self.compression)
            .field("http", &self.http)
            .field("http_path", &self.http_path);
        #[cfg(feature = "tls")]
        d.field("tls", &self.tls);
        d.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_timeout_keys_are_not_settings() {
        let c = Config::from_url(
            "clickhouse://h/db?connect_timeout_ms=500&max_threads=2&query_timeout_ms=1500",
        )
        .unwrap();
        assert_eq!(c.connect_timeout, Duration::from_millis(500));
        assert_eq!(c.query_timeout, Some(Duration::from_millis(1500)));
        assert_eq!(c.settings, [("max_threads".to_string(), "2".to_string())]);

        let c = Config::from_url("clickhouse://h").unwrap();
        assert_eq!(c.connect_timeout, CONNECT_TIMEOUT);
        assert_eq!(c.query_timeout, None);

        assert!(matches!(
            Config::from_url("clickhouse://h?connect_timeout_ms=soon"),
            Err(Error::Config(_))
        ));
    }

    #[test]
    fn url_compress_key() {
        let c = Config::from_url("clickhouse://h?compress=none&max_threads=2").unwrap();
        assert_eq!(c.compression, Compression::None);
        assert_eq!(c.settings, [("max_threads".to_string(), "2".to_string())]);
        assert_eq!(
            Config::from_url("clickhouse://h").unwrap().compression,
            Compression::None
        );
        #[cfg(feature = "lz4")]
        assert_eq!(
            Config::from_url("clickhouse://h?compress=lz4")
                .unwrap()
                .compression,
            Compression::Lz4
        );
        #[cfg(feature = "zstd")]
        assert_eq!(
            Config::from_url("clickhouse://h?compress=zstd")
                .unwrap()
                .compression,
            Compression::Zstd { level: 1 }
        );
        let bad = ["gzip", "LZ4", ""];
        for v in bad {
            let e = Config::from_url(&format!("clickhouse://h?compress={v}")).unwrap_err();
            assert!(
                matches!(&e, Error::Config(m) if m.contains("compress")),
                "{v}: {e:?}"
            );
        }
        #[cfg(not(feature = "lz4"))]
        assert!(matches!(
            Config::from_url("clickhouse://h?compress=lz4"),
            Err(Error::Config(m)) if m.contains("`lz4` feature")
        ));
    }

    #[test]
    fn url_secure_key() {
        let c = Config::from_url("clickhouse://h?secure=false&max_threads=2").unwrap();
        assert_eq!(c.port, 9000);
        assert_eq!(c.settings, [("max_threads".to_string(), "2".to_string())]);
        #[cfg(feature = "tls")]
        {
            assert_eq!(c.tls, None);
            let c = Config::from_url("clickhouse://h?secure=true&max_threads=2").unwrap();
            assert_eq!(c.tls, Some(TlsConfig::default()));
            assert_eq!(c.tls.unwrap().roots, TlsRoots::WebPki);
            assert_eq!(c.port, 9440);
            assert_eq!(c.settings, [("max_threads".to_string(), "2".to_string())]);
            let c = Config::from_url("clickhouse://h:9000?secure=true").unwrap();
            assert_eq!(c.port, 9000);
            assert!(c.tls.is_some());
            assert_eq!(Config::from_url("clickhouse://h").unwrap().tls, None);
            assert_eq!(
                format!("{:?}", TlsRoots::Pem(b"0123".to_vec())),
                "Pem(<4 bytes>)"
            );
        }
        #[cfg(not(feature = "tls"))]
        assert!(matches!(
            Config::from_url("clickhouse://h?secure=true"),
            Err(Error::Config(m)) if m.contains("`tls` feature")
        ));
        for v in ["yes", "1", "TRUE", ""] {
            let e = Config::from_url(&format!("clickhouse://h?secure={v}")).unwrap_err();
            assert!(
                matches!(&e, Error::Config(m) if m.contains("secure")),
                "{v}: {e:?}"
            );
        }
    }
}
