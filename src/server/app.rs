//! Keeps a pool of working proxies up to date and gives them out: one by one
//! through the API, or behind a single address through the gateway.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use color_eyre::eyre::{OptionExt as _, WrapErr as _};
use rustls::ClientConfig;
use tokio::{
    net::TcpListener,
    task::JoinSet,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

use super::{filter::Filter, gateway, pool::Pool};
use crate::{
    checker::{check_each, resolve_check_url},
    config::{Config, ServerConfig},
    http, ipdb, output,
    proxy::{CheckedProxy, Proxy, ProxyType},
    scraper::parse_saved,
    utils::{grouped, is_container, plural, pretty_error},
};

// How old the pool may get before the sources are gone through again.
const MAX_UPDATE_INTERVAL: Duration = Duration::from_hours(1);
// It's done sooner when half of the proxies are gone, but not without a rest
// for the sources and the network.
const MIN_UPDATE_INTERVAL: Duration = Duration::from_mins(10);
// With nothing to give out, there is nothing to wait for but the network.
const MIN_RETRY_INTERVAL: Duration = Duration::from_mins(1);

/// When the sources were last gone through.
#[derive(Clone, Copy)]
pub struct LastUpdate {
    pub finished: Instant,
    pub proxies_then: usize,
    // How many updates in a row left the pool empty.
    pub fruitless: u32,
}

impl LastUpdate {
    fn next_is_due(self, proxies_now: usize, offline: bool, now: Instant) -> bool {
        let interval = if proxies_now == 0 {
            MIN_RETRY_INTERVAL
                .saturating_mul(2_u32.saturating_pow(self.fruitless))
                .min(MIN_UPDATE_INTERVAL)
        } else if offline || proxies_now < self.proxies_then.div_ceil(2) {
            MIN_UPDATE_INTERVAL
        } else {
            MAX_UPDATE_INTERVAL
        };
        now.saturating_duration_since(self.finished) >= interval
    }
}

pub struct Server {
    pub config: Arc<Config>,
    pub settings: ServerConfig,
    pub pool: Pool,
    /// Any number, another one in every server.
    pub instance: u64,
    pub last_update: parking_lot::Mutex<Option<LastUpdate>>,
}

impl Server {
    /// The first time through the sources, which is when a client that finds
    /// nothing should wait rather than give up.
    pub fn is_starting(&self) -> bool {
        self.last_update.lock().is_none()
    }

    // The rest of the checks allowed at once goes to the ones that keep the
    // pool fresh.
    fn recheck_workers(&self) -> usize {
        self.config.checking.max_concurrent_checks.div_ceil(4)
    }

    async fn check(
        self: &Arc<Self>,
        mut proxies: Vec<Proxy>,
        token: CancellationToken,
    ) -> crate::Result<()> {
        proxies.retain(|proxy| !self.pool.contains(proxy));
        let max_workers = self
            .config
            .checking
            .max_concurrent_checks
            .saturating_sub(self.recheck_workers())
            .max(1);
        let server = Arc::clone(self);
        check_each(
            Arc::clone(&self.config),
            self.check_url()?,
            proxies,
            max_workers,
            move |checked| {
                let server = Arc::clone(&server);
                async move { server.admit(checked).await }
            },
            token,
            #[cfg(feature = "tui")]
            tokio::sync::mpsc::unbounded_channel().0,
        )
        .await
    }

    // The check of a proxy that is this server can work too, and it would then send
    // its clients in circles. On a loopback address no router can give it another
    // port.
    async fn admit(&self, checked: CheckedProxy) {
        let may_be_us =
            !self.settings.host.is_loopback() || checked.proxy.port == self.settings.port;
        let patience = self.config.checking.connect_timeout;
        if !(may_be_us && gateway::leads_back(&checked.proxy, self.instance, patience).await) {
            self.pool.add(checked);
        }
    }

    fn check_url(&self) -> crate::Result<url::Url> {
        self.config.checking.check_url.clone().ok_or_eyre("no check_url")
    }

    // The proxies of the last run are ready within seconds, long before the
    // sources are gone through.
    async fn restore(self: &Arc<Self>, token: CancellationToken) -> crate::Result<()> {
        let path = self.config.output.path.join("proxies").join("all.txt");
        let Ok(saved) = tokio::fs::read_to_string(&path).await else {
            return Ok(());
        };
        let proxies: Vec<_> = parse_saved(&saved)
            .into_iter()
            .filter(|proxy| self.config.protocol_is_enabled(proxy.protocol))
            .collect();
        drop(saved);
        if proxies.is_empty() {
            return Ok(());
        }
        tracing::info!("Starting with the proxies saved in {}", path.display());
        self.open_geo_db().await;
        self.check(proxies, token).await
    }

    async fn open_geo_db(&self) {
        if !self.config.geolocation_enabled() {
            return;
        }
        match ipdb::DbType::Geo.open_mmap().await {
            Ok(db) => self.pool.set_geo_db(Some(db)),
            Err(e) => tracing::debug!("no countries: {}", pretty_error(&e)),
        }
    }

    async fn update(self: &Arc<Self>, token: CancellationToken) -> crate::Result<()> {
        // Windows can't replace a database that is open.
        self.pool.set_geo_db(None);
        let collected = crate::collect(
            Arc::clone(&self.config),
            token.clone(),
            #[cfg(feature = "tui")]
            tokio::sync::mpsc::unbounded_channel().0,
        )
        .await;
        self.open_geo_db().await;

        self.check(collected?, token).await?;
        self.save().await
    }

    async fn save(&self) -> crate::Result<()> {
        let proxies = self.pool.list(&Filter::default());
        if proxies.is_empty() {
            return Ok(());
        }
        let count = proxies.len();
        let location = output::save_proxies(Arc::clone(&self.config), proxies).await?;
        tracing::info!(
            "Saved {} working {} to {location}",
            grouped(count),
            plural(count, "proxy", "proxies")
        );
        Ok(())
    }

    // Ends when the token is cancelled, with everything saved.
    async fn keep_updated(self: Arc<Self>, token: CancellationToken) -> crate::Result<()> {
        if let Err(e) = self.restore(token.clone()).await {
            tracing::warn!("failed to use the saved proxies: {}", pretty_error(&e));
        }
        if token.is_cancelled() {
            // The pool has only some of the proxies that are already saved.
            return Ok(());
        }

        let mut fruitless = 0;
        loop {
            if let Err(e) = self.update(token.clone()).await {
                tracing::error!("Update failed: {}", pretty_error(&e));
            }
            if token.is_cancelled() {
                return Ok(());
            }

            let proxies_then = self.pool.len();
            let last_update = LastUpdate { finished: Instant::now(), proxies_then, fruitless };
            *self.last_update.lock() = Some(last_update);
            fruitless = if proxies_then == 0 { fruitless.saturating_add(1) } else { 0 };

            while !last_update.next_is_due(self.pool.len(), self.pool.is_offline(), Instant::now())
            {
                tokio::select! {
                    biased;
                    () = token.cancelled() => return self.save().await,
                    () = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        }
    }

    async fn keep_checked(&self, check_url: Arc<url::Url>, tls_backend: ClientConfig) -> ! {
        let mut check_url_addrs = Arc::new(Vec::new());
        loop {
            self.pool.wait_for_due().await;
            let due = self.pool.take_due(self.recheck_workers());
            if due.iter().any(|proxy| proxy.protocol == ProxyType::Socks4) {
                let lookup = resolve_check_url(&check_url);
                let patience = self.config.checking.connect_timeout;
                if let Ok(found) = timeout(patience, lookup).await
                    && !found.is_empty()
                {
                    check_url_addrs = Arc::new(found);
                }
            }
            let mut checks = JoinSet::new();
            for proxy in due {
                let check_url_addrs = Arc::clone(&check_url_addrs);
                let config = Arc::clone(&self.config);
                let check_url = Arc::clone(&check_url);
                let tls_backend = tls_backend.clone();
                checks.spawn(async move {
                    let result =
                        proxy.check(&check_url, &config, &check_url_addrs, tls_backend).await;
                    (proxy, result.ok())
                });
            }
            let mut results = Vec::with_capacity(checks.len());
            while let Some(result) = checks.join_next().await {
                match result {
                    Ok(result) => results.push(result),
                    Err(e) => {
                        tracing::error!("Proxy check panicked: {}", pretty_error(&e.into()));
                    }
                }
            }
            self.pool.finish_round(results);
        }
    }
}

async fn listen(host: IpAddr, port: u16) -> crate::Result<TcpListener> {
    let address = SocketAddr::new(host, port);
    TcpListener::bind(address).await.wrap_err_with(|| {
        format!(
            "failed to listen on {address}. If another program uses this port, change \
             'server.port' in config"
        )
    })
}

pub async fn run(config: Arc<Config>, token: CancellationToken) -> crate::Result<()> {
    let settings = config.server.clone().ok_or_eyre("not in server mode")?;
    let host = settings.host;
    let listener = listen(host, settings.port).await?;
    // What a person can open, even if it listens everywhere.
    let mut address = listener.local_addr()?;
    if address.ip().is_unspecified() {
        address.set_ip(if address.is_ipv4() {
            Ipv4Addr::LOCALHOST.into()
        } else {
            Ipv6Addr::LOCALHOST.into()
        });
    }
    tracing::info!("Rotating proxy: http://{address} or socks5://{address}");
    tracing::info!("API: http://{address}/docs");

    // In a container, who can connect is up to the ports it's given.
    if settings.password.is_empty() && !host.is_loopback() && !is_container().await {
        tracing::warn!(
            "There is no password, so everyone who can reach this computer can use the proxies. \
             Set 'server.password' in config"
        );
    }

    let server = Arc::new(Server {
        config,
        settings,
        pool: Pool::default(),
        instance: fastrand::u64(..),
        last_update: parking_lot::Mutex::default(),
    });

    let check_url = Arc::new(server.check_url()?);
    let tls_backend = http::build_rustls_config(http::TlsProfile::Checking).await?;

    tokio::select! {
        never = gateway::serve(listener, Arc::clone(&server)) => never,
        never = server.keep_checked(check_url, tls_backend) => never,
        result = Arc::clone(&server).keep_updated(token) => result,
    }
}

#[cfg(test)]
pub mod tests {
    use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

    use compact_str::ToCompactString as _;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
        time::{Instant, sleep, timeout},
    };
    use tokio_util::sync::CancellationToken;

    use super::{
        Filter, LastUpdate, MAX_UPDATE_INTERVAL, MIN_RETRY_INTERVAL, MIN_UPDATE_INTERVAL, Pool,
        Server, gateway, listen,
    };
    use crate::{
        config::tests::{temp_directory, test_config},
        http::{
            self,
            tests::{serve, serve_then_stall},
        },
        proxy::{CheckedProxy, Proxy, ProxyType},
        raw_config::{Mode, RawConfig, SourceConfig},
        utils::is_container,
    };

    const EXIT_IP_REPLY: &str =
        "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n192.0.2.1";

    pub fn http_proxy(address: SocketAddr) -> Proxy {
        Proxy {
            protocol: ProxyType::Http,
            host: address.ip().to_compact_string(),
            port: address.port(),
            auth: None,
        }
    }

    /// A SOCKS4 proxy that, like most of them, takes no names. It answers every
    /// request itself, and returns the addresses it was asked for.
    pub async fn socks4_proxy() -> (Proxy, Arc<parking_lot::Mutex<Vec<SocketAddr>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked_for = Arc::<parking_lot::Mutex<Vec<_>>>::default();
        let received = Arc::clone(&asked_for);
        tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let mut request = [0; 9];
                client.read_exact(&mut request).await.unwrap();
                let [4, 1, 0, port, ip @ .., 0] = request else { continue };
                // It would name the site after this address.
                if ip.starts_with(&[0, 0, 0]) {
                    continue;
                }
                received.lock().push((ip, u16::from(port)).into());
                client.write_all(&[0, 90, 0, 0, 0, 0, 0, 0]).await.unwrap();
                let mut head = [0; 1024];
                assert_ne!(client.read(&mut head).await.unwrap(), 0);
                client.write_all(EXIT_IP_REPLY.as_bytes()).await.unwrap();
            }
        });
        let host = "127.0.0.1".into();
        (Proxy { protocol: ProxyType::Socks4, host, port, auth: None }, asked_for)
    }

    pub async fn empty_server(edit: impl FnOnce(&mut RawConfig)) -> Arc<Server> {
        let config = test_config(|raw| {
            raw.mode = Mode::Server;
            edit(raw);
        })
        .await;
        Arc::new(Server {
            settings: config.server.clone().unwrap(),
            config: Arc::new(config),
            pool: Pool::default(),
            instance: fastrand::u64(..),
            last_update: parking_lot::Mutex::default(),
        })
    }

    /// A server that is done starting and has these proxies, the first of them
    /// the fastest.
    pub async fn server_with(proxies: Vec<Proxy>) -> Arc<Server> {
        let server = empty_server(|_| {}).await;
        let proxies_then = proxies.len();
        let mut latency = Duration::ZERO;
        for proxy in proxies {
            latency = latency.saturating_add(Duration::from_millis(100));
            server.pool.add(CheckedProxy { proxy, latency, exit_ip: None });
        }
        *server.last_update.lock() =
            Some(LastUpdate { finished: Instant::now(), proxies_then, fruitless: 0 });
        server
    }

    #[tokio::test]
    async fn the_sources_are_gone_through_when_it_is_worth_it() {
        let start = Instant::now();
        let due = |update: LastUpdate, proxies_now, offline| {
            let is_due_after = |wait: Duration| {
                update.next_is_due(proxies_now, offline, start.checked_add(wait).unwrap())
            };
            [MIN_RETRY_INTERVAL, MIN_UPDATE_INTERVAL, MAX_UPDATE_INTERVAL].map(is_due_after)
        };
        let update = LastUpdate { finished: start, proxies_then: 100, fruitless: 0 };
        assert_eq!(due(update, 100, false), [false, false, true]);
        assert_eq!(due(update, 50, false), [false, false, true]);
        assert_eq!(due(update, 49, false), [false, true, true]);
        assert_eq!(due(update, 100, true), [false, true, true]);
        assert_eq!(due(update, 0, false), [true, true, true]);
        // A source that has nothing isn't asked every minute forever.
        let fruitless = LastUpdate { proxies_then: 0, fruitless: 9, ..update };
        assert_eq!(due(fruitless, 0, false), [false, true, true]);
    }

    #[tokio::test]
    async fn the_server_stays_out_of_its_own_pool() {
        for (host, password) in [("127.0.0.1", ""), ("0.0.0.0", ""), ("127.0.0.1", "secret")] {
            let mut server = empty_server(|_| {}).await;
            let listener = listen("127.0.0.1".parse().unwrap(), 0).await.unwrap();
            let address = listener.local_addr().unwrap();
            // It has this name in some lists.
            let alias = Proxy { host: "LOCALHOST".into(), ..http_proxy(address) };
            let settings = &mut Arc::get_mut(&mut server).unwrap().settings;
            settings.host = host.parse().unwrap();
            settings.port = address.port();
            settings.password = password.into();
            tokio::spawn(gateway::serve(listener, Arc::clone(&server)));
            let (stranger, _) = serve(vec![EXIT_IP_REPLY]).await;

            for proxy in [http_proxy(address), alias, http_proxy(stranger)] {
                server.admit(CheckedProxy { proxy, latency: Duration::ZERO, exit_ip: None }).await;
            }

            assert_eq!(server.pool.len(), 1, "{host} {password}");
            assert!(server.pool.contains(&http_proxy(stranger)), "{host} {password}");
        }
    }

    #[tokio::test]
    async fn nobody_gets_a_proxy_before_it_is_clear_whose_it_is() {
        let mut server = empty_server(|_| {}).await;
        Arc::get_mut(&mut server).unwrap().settings.host = "0.0.0.0".parse().unwrap();
        let (silent, _held) = serve_then_stall("").await;
        let proxy = http_proxy(silent);
        let admission =
            server.admit(CheckedProxy { proxy, latency: Duration::ZERO, exit_ip: None });
        assert!(timeout(Duration::from_millis(100), admission).await.is_err());
        assert_eq!(server.pool.len(), 0);
    }

    #[tokio::test]
    async fn socks4_proxies_are_checked_by_address() {
        let check_url: url::Url = "http://localhost:81/".parse().unwrap();
        let server = empty_server(|raw| raw.checking.check_url = Some(check_url.clone())).await;
        let (proxy, asked_for) = socks4_proxy().await;

        server.check(vec![proxy], CancellationToken::new()).await.unwrap();
        let found = server.pool.list(&Filter::default()).pop().unwrap();

        // The checks that keep it in the pool do the same.
        server.pool.doubt(&found.proxy);
        let tls_backend = http::build_rustls_config(http::TlsProfile::Checking).await.unwrap();
        let checked_again = async {
            while asked_for.lock().len() < 2 {
                sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            never = server.keep_checked(Arc::new(check_url), tls_backend) => never,
            result = timeout(Duration::from_secs(20), checked_again) => result.unwrap(),
        }
        assert_eq!(*asked_for.lock(), ["127.0.0.1:81".parse().unwrap(); 2]);
    }

    #[tokio::test]
    async fn a_port_in_use_is_explained() {
        let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = taken.local_addr().unwrap();
        let error = listen(address.ip(), address.port()).await.unwrap_err();
        assert!(error.to_string().contains("change 'server.port' in config"), "{error}");
    }

    async fn updating_server(output: PathBuf, source: String) -> Arc<Server> {
        empty_server(move |raw| {
            // An address, so that nothing waits for DNS.
            raw.checking.check_url = Some("http://127.0.0.1:9/".parse().unwrap());
            raw.output.path = output;
            // Without them no database is downloaded.
            raw.output.json.include_asn = false;
            raw.output.json.include_geolocation = false;
            raw.scraping.http.urls = vec![SourceConfig::Simple(source.into())];
            raw.scraping.socks4.enabled = false;
            raw.scraping.socks5.enabled = false;
        })
        .await
    }

    async fn first_proxy(server: &Server) {
        timeout(Duration::from_secs(20), async {
            while server.pool.len() == 0 || server.is_starting() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_restart_begins_with_the_proxies_saved_at_the_end() {
        // A container saves to ./out whatever the config says.
        if is_container().await {
            return;
        }
        let directory = temp_directory("server-restart");
        let (proxy, _) = serve(vec![EXIT_IP_REPLY, EXIT_IP_REPLY]).await;
        let source = directory.join("source.txt");
        std::fs::write(&source, format!("{proxy}\n")).unwrap();
        let output = directory.join("out");

        let first = updating_server(output.clone(), source.to_str().unwrap().into()).await;
        let token = CancellationToken::new();
        let running = tokio::spawn(Arc::clone(&first).keep_updated(token.clone()));
        first_proxy(&first).await;
        std::fs::remove_dir_all(output.join("proxies")).unwrap();
        token.cancel();
        timeout(Duration::from_secs(20), running).await.unwrap().unwrap().unwrap();
        let saved = std::fs::read_to_string(output.join("proxies").join("all.txt")).unwrap();
        assert_eq!(saved.trim_end(), format!("http://{proxy}"));

        let second = updating_server(output.clone(), source.to_str().unwrap().into()).await;
        second.restore(CancellationToken::new()).await.unwrap();
        assert!(second.pool.contains(&http_proxy(proxy)));
        assert!(second.is_starting());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
