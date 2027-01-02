use std::{
    hash::{Hash, Hasher},
    net::{Ipv4Addr, SocketAddr},
    str::FromStr,
    time::{Duration, Instant},
};

use color_eyre::eyre::eyre;

use crate::{config::Config, parsers::parse_exit_ip};

// An exit IP is a few bytes, and with an http:// check_url the proxy itself
// writes this body, as long as it likes.
const MAX_EXIT_IP_BODY: usize = 64 * 1024;

#[repr(u8)]
#[derive(
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    serde::Deserialize,
    serde::Serialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum ProxyType {
    Http = 1 << 0_u8,
    Socks4 = 1 << 1_u8,
    Socks5 = 1 << 2_u8,
}

impl ProxyType {
    const ALL: [Self; 3] = [Self::Http, Self::Socks4, Self::Socks5];

    const fn as_proxy_url_scheme(self, force_remote_dns: bool) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Socks4 => {
                if force_remote_dns {
                    "socks4a"
                } else {
                    "socks4"
                }
            }
            Self::Socks5 => "socks5h",
        }
    }

    pub const fn as_str_lowercase(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Socks4 => "socks4",
            Self::Socks5 => "socks5",
        }
    }

    pub const fn as_str_uppercase(self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::Socks4 => "SOCKS4",
            Self::Socks5 => "SOCKS5",
        }
    }
}

impl FromStr for ProxyType {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https") {
            Ok(Self::Http)
        } else if s.eq_ignore_ascii_case("socks4") || s.eq_ignore_ascii_case("socks4a") {
            Ok(Self::Socks4)
        } else if s.eq_ignore_ascii_case("socks5") || s.eq_ignore_ascii_case("socks5h") {
            Ok(Self::Socks5)
        } else {
            Err(eyre!("failed to convert {s} to ProxyType"))
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct ProxyTypeSet(u8);

impl ProxyTypeSet {
    pub const fn contains(self, proxy_type: ProxyType) -> bool {
        self.0 & proxy_type as u8 != 0
    }

    pub const fn insert(&mut self, proxy_type: ProxyType) {
        self.0 |= proxy_type as u8;
    }

    pub fn iter(self) -> impl Iterator<Item = ProxyType> {
        ProxyType::ALL.into_iter().filter(move |&proxy_type| self.contains(proxy_type))
    }
}

#[derive(Clone, Copy, Default)]
pub struct PerProxyType<T> {
    http: T,
    socks4: T,
    socks5: T,
}

impl<T> PerProxyType<T> {
    pub const fn get(&self, proxy_type: ProxyType) -> &T {
        match proxy_type {
            ProxyType::Http => &self.http,
            ProxyType::Socks4 => &self.socks4,
            ProxyType::Socks5 => &self.socks5,
        }
    }

    pub const fn get_mut(&mut self, proxy_type: ProxyType) -> &mut T {
        match proxy_type {
            ProxyType::Http => &mut self.http,
            ProxyType::Socks4 => &mut self.socks4,
            ProxyType::Socks5 => &mut self.socks5,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProxyAuth {
    pub username: compact_str::CompactString,
    pub password: compact_str::CompactString,
}

#[derive(Eq)]
pub struct Proxy {
    pub protocol: ProxyType,
    pub host: compact_str::CompactString,
    pub port: u16,
    pub auth: Option<Box<ProxyAuth>>,
}

// Every scraped proxy is held until the save, often hundreds of thousands of
// them, so this size is most of the peak memory.
const _: () = assert!(size_of::<Proxy>() <= 40, "Proxy grew past 40 bytes");

// Only working proxies carry what checking measured.
pub struct CheckedProxy {
    pub proxy: Proxy,
    pub latency: Duration,
    pub exit_ip: Option<Ipv4Addr>,
}

impl Proxy {
    fn as_reqwest_proxy(&self, force_remote_dns: bool) -> reqwest::Result<reqwest::Proxy> {
        let proxy = reqwest::Proxy::all(
            compact_str::format_compact!(
                "{}://{}:{}",
                self.protocol.as_proxy_url_scheme(force_remote_dns),
                self.host,
                self.port
            )
            .as_str(),
        )?;

        if let Some(auth) = self.auth.as_ref() {
            Ok(proxy.basic_auth(&auth.username, &auth.password))
        } else {
            Ok(proxy)
        }
    }

    // Returns the latency and, if the output needs it, the exit IP.
    pub async fn check(
        &self,
        check_url: &url::Url,
        config: &Config,
        check_url_addrs: &[SocketAddr],
        tls_backend: rustls::ClientConfig,
    ) -> reqwest::Result<(Duration, Option<Ipv4Addr>)> {
        let force_remote_dns = check_url_addrs.is_empty();

        let mut builder = reqwest::ClientBuilder::new()
            .user_agent(config.checking.user_agent.as_bytes())
            .proxy(self.as_reqwest_proxy(force_remote_dns)?)
            .timeout(config.checking.timeout)
            .connect_timeout(config.checking.connect_timeout)
            .pool_idle_timeout(Duration::ZERO)
            .pool_max_idle_per_host(0)
            .http1_only()
            // A compressed reply could unpack without end and take up the CPU
            // until the timeout.
            .no_decompression()
            // The reply has been read by the time the connection closes, so a
            // reset loses nothing and frees the local port at once. Windows and
            // macOS have only 16384 of them.
            .tcp_linger(Duration::ZERO)
            .tcp_keepalive(None)
            .tcp_keepalive_interval(None)
            .tcp_keepalive_retries(None)
            .tls_backend_preconfigured(tls_backend);

        if !force_remote_dns && let Some(host) = check_url.host_str() {
            builder = builder.resolve_to_addrs(host, check_url_addrs);
        }

        let request = builder.build()?.get(check_url.clone());

        let start = Instant::now();
        let mut response = request.send().await?.error_for_status()?;

        let mut body = config.exit_ip_enabled().then(Vec::new);
        while let Some(chunk) = response.chunk().await? {
            if let Some(kept) = &mut body {
                if chunk.len() > MAX_EXIT_IP_BODY.saturating_sub(kept.len()) {
                    body = None;
                } else {
                    kept.extend_from_slice(&chunk);
                }
            }
        }
        let latency = start.elapsed();
        drop(response);

        let exit_ip = body.and_then(|body| parse_exit_ip(&String::from_utf8_lossy(&body)));

        Ok((latency, exit_ip))
    }

    pub fn write_to(&self, buf: &mut String, include_protocol: bool) {
        if include_protocol {
            buf.push_str(self.protocol.as_str_lowercase());
            buf.push_str("://");
        }

        if let Some(auth) = &self.auth {
            buf.push_str(&auth.username);
            buf.push(':');
            buf.push_str(&auth.password);
            buf.push('@');
        }

        buf.push_str(&self.host);
        buf.push(':');
        buf.push_str(itoa::Buffer::new().format(self.port));
    }

    pub fn to_compact_string(&self, include_protocol: bool) -> compact_str::CompactString {
        let mut buf = String::new();
        self.write_to(&mut buf, include_protocol);
        buf.into()
    }

    /// For the log, without the password: people attach it to bug reports.
    pub fn shown(&self) -> compact_str::CompactString {
        let Self { protocol, host, port, .. } = self;
        compact_str::format_compact!("{}://{host}:{port}", protocol.as_str_lowercase())
    }
}

#[expect(clippy::missing_trait_methods, reason = "ne is the negation of eq")]
impl PartialEq for Proxy {
    fn eq(&self, other: &Self) -> bool {
        self.protocol == other.protocol
            && self.host == other.host
            && self.port == other.port
            && self.auth == other.auth
    }
}

#[expect(clippy::missing_trait_methods, reason = "hash_slice hashes each element with hash")]
impl Hash for Proxy {
    fn hash<H>(&self, state: &mut H)
    where
        H: Hasher,
    {
        self.protocol.hash(state);
        self.host.hash(state);
        self.port.hash(state);
        self.auth.hash(state);
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use compact_str::{CompactString, ToCompactString as _};
    use tokio::{io::AsyncReadExt as _, net::TcpSocket};

    use super::{Duration, MAX_EXIT_IP_BODY, Proxy, ProxyAuth, ProxyType, ProxyTypeSet};
    use crate::{
        config::tests::test_config,
        http::{
            TlsProfile, build_rustls_config,
            tests::{serve, serve_then_stall},
        },
        raw_config::RawConfig,
    };

    const EXIT_IP_REPLY: &str =
        "HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n5.6.7.8\n";
    const KEPT_ALIVE_REPLY: &str = "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n5.6.7.8\n";
    const NOT_GZIP_REPLY: &str = "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: \
                                  8\r\nConnection: close\r\n\r\n5.6.7.8\n";
    const FAILED_REPLY: &str =
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const STALLED_REPLY: &str = "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n5.6";

    async fn check(
        address: SocketAddr,
        edit: impl FnOnce(&mut RawConfig),
    ) -> reqwest::Result<(Duration, Option<Ipv4Addr>)> {
        let config = test_config(move |raw| {
            raw.checking.timeout = Duration::from_millis(300);
            edit(raw);
        })
        .await;
        let proxy = Proxy {
            protocol: ProxyType::Http,
            host: address.ip().to_compact_string(),
            port: address.port(),
            auth: None,
        };
        let tls = build_rustls_config(TlsProfile::Checking).await.unwrap();
        proxy.check(&check_url(), &config, &[], tls).await
    }

    fn check_url() -> url::Url {
        "http://check.test/".parse().unwrap()
    }

    fn proxy(auth: Option<ProxyAuth>) -> Proxy {
        Proxy {
            protocol: ProxyType::Socks5,
            host: CompactString::const_new("1.2.3.4"),
            port: 1080,
            auth: auth.map(Box::new),
        }
    }

    fn auth() -> ProxyAuth {
        ProxyAuth {
            username: CompactString::const_new("user"),
            password: CompactString::const_new("pass"),
        }
    }

    #[tokio::test]
    async fn a_working_proxy_gets_its_exit_ip() {
        let (address, _) = serve(vec![EXIT_IP_REPLY]).await;
        let (_, exit_ip) = check(address, |_| {}).await.unwrap();
        assert_eq!(exit_ip, Some(Ipv4Addr::new(5, 6, 7, 8)));
    }

    #[tokio::test]
    async fn without_json_output_the_body_is_only_read_through() {
        let (address, _) = serve(vec![EXIT_IP_REPLY]).await;
        let (_, exit_ip) = check(address, |raw| raw.output.json.enabled = false).await.unwrap();
        assert_eq!(exit_ip, None);
    }

    #[tokio::test]
    async fn a_huge_reply_passes_the_check_without_being_kept() {
        let padding = " ".repeat(MAX_EXIT_IP_BODY.saturating_sub(7));
        let bodies = [
            format!(r#"{{"origin": "5.6.7.8"{padding}}}"#),
            // Cut at the limit, this would read as 1.2.3.4.
            format!("{padding}1.2.3.45"),
        ];
        drop(padding);
        for body in bodies {
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            drop(body);
            let (address, _) = serve(vec![reply.leak()]).await;
            let (_, exit_ip) = check(address, |_| {}).await.unwrap();
            assert_eq!(exit_ip, None);
        }
    }

    #[tokio::test]
    async fn an_error_status_fails_the_check() {
        let (address, _) = serve(vec![FAILED_REPLY]).await;
        drop(check(address, |_| {}).await.unwrap_err());
    }

    #[tokio::test]
    async fn a_proxy_that_stalls_after_connecting_fails_the_check() {
        let (address, _held) = serve_then_stall(STALLED_REPLY).await;
        drop(check(address, |_| {}).await.unwrap_err());
    }

    #[tokio::test]
    async fn a_proxy_gets_its_credentials_and_only_the_check_url() {
        let (address, requests) = serve(vec![EXIT_IP_REPLY]).await;
        let config = test_config(|_| {}).await;
        let proxy = Proxy {
            protocol: ProxyType::Http,
            host: address.ip().to_compact_string(),
            port: address.port(),
            auth: Some(Box::new(auth())),
        };
        let tls = build_rustls_config(TlsProfile::Checking).await.unwrap();

        proxy.check(&check_url(), &config, &[], tls).await.unwrap();

        let request = requests.lock().pop().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get http://check.test/ http/1.1\r\n"), "{request}");
        // user:pass
        assert!(request.contains("\r\nproxy-authorization: basic dxnlcjpwyxnz\r\n"), "{request}");
    }

    #[tokio::test]
    async fn a_reply_is_neither_asked_for_compressed_nor_unpacked() {
        let (address, requests) = serve(vec![NOT_GZIP_REPLY]).await;
        let (_, exit_ip) = check(address, |_| {}).await.unwrap();
        assert_eq!(exit_ip, Some(Ipv4Addr::new(5, 6, 7, 8)));

        let request = requests.lock().pop().unwrap().to_ascii_lowercase();
        assert!(!request.contains("\r\naccept-encoding:"), "{request}");
    }

    #[tokio::test]
    async fn a_finished_check_frees_its_local_port() {
        let (address, held) = serve_then_stall(KEPT_ALIVE_REPLY).await;
        check(address, |_| {}).await.unwrap();

        let mut socket = held.await.unwrap();
        let client = socket.peer_addr().unwrap();
        // Either the end of the stream or the reset, whichever comes first.
        drop(socket.read(&mut [0_u8; 1]).await);
        drop(socket);

        // A port in TIME_WAIT can't be bound for at least 30 seconds.
        tokio::time::timeout(Duration::from_secs(5), async {
            while TcpSocket::new_v4().unwrap().bind(client).is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn socks4_resolves_the_host_itself_only_with_addresses_to_use() {
        for (proxy_type, scheme, without_addresses) in [
            (ProxyType::Http, "http", "http"),
            (ProxyType::Socks4, "socks4", "socks4a"),
            (ProxyType::Socks5, "socks5h", "socks5h"),
        ] {
            assert_eq!(proxy_type.as_proxy_url_scheme(false), scheme);
            assert_eq!(proxy_type.as_proxy_url_scheme(true), without_addresses);
        }
    }

    #[test]
    fn scheme_aliases_collapse_to_one_protocol() {
        for (input, expected) in [
            ("http", "http"),
            ("HTTPS", "http"),
            ("socks4", "socks4"),
            ("Socks4a", "socks4"),
            ("socks5", "socks5"),
            ("SOCKS5H", "socks5"),
        ] {
            assert_eq!(input.parse::<ProxyType>().unwrap().as_str_lowercase(), expected);
        }
        assert!("ftp".parse::<ProxyType>().is_err());
    }

    #[test]
    fn proxy_type_set_iterates_in_protocol_order() {
        let mut set = ProxyTypeSet::default();
        set.insert(ProxyType::Socks5);
        set.insert(ProxyType::Http);

        let names: Vec<_> = set.iter().map(ProxyType::as_str_lowercase).collect();
        assert_eq!(names, ["http", "socks5"]);
        assert!(set.contains(ProxyType::Http));
        assert!(!set.contains(ProxyType::Socks4));
    }

    #[test]
    fn text_output_matches_documented_format() {
        assert_eq!(proxy(None).to_compact_string(false), "1.2.3.4:1080");
        assert_eq!(proxy(None).to_compact_string(true), "socks5://1.2.3.4:1080");
        assert_eq!(proxy(Some(auth())).to_compact_string(false), "user:pass@1.2.3.4:1080");
        assert_eq!(proxy(Some(auth())).to_compact_string(true), "socks5://user:pass@1.2.3.4:1080");
    }

    #[test]
    fn deduplication_tells_credentials_apart() {
        let mut seen = crate::HashSet::default();
        assert!(seen.insert(proxy(None)));
        assert!(!seen.insert(proxy(None)));
        assert!(seen.insert(proxy(Some(auth()))));
    }
}
