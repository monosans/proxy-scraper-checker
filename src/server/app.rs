//! Keeps a pool of working proxies up to date and gives them out: one by one
//! through the API, or behind a single address through the gateway.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use color_eyre::eyre::{OptionExt as _, WrapErr as _};
use rustls::ClientConfig;
use tokio::{net::TcpListener, task::JoinSet, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{api, filter::Filter, gateway, pool::Pool};
use crate::{
    checker::check_each,
    config::{Config, ServerConfig},
    http, ipdb, output,
    proxy::{CheckedProxy, Proxy},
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
        proxies.retain(|proxy| !self.pool.contains(proxy) && !is_ours(proxy, &self.settings));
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
            move |checked| server.admit(checked),
            token,
            #[cfg(feature = "tui")]
            tokio::sync::mpsc::unbounded_channel().0,
        )
        .await
    }

    // Without a password, the check of a proxy that is this server works too, and
    // it would then send its clients in circles.
    fn admit(self: &Arc<Self>, checked: CheckedProxy) {
        let settings = &self.settings;
        if checked.proxy.port != settings.proxy_port
            || settings.host.is_loopback()
            || !settings.password.is_empty()
        {
            self.pool.add(checked);
            return;
        }
        let server = Arc::clone(self);
        tokio::spawn(async move {
            let patience = server.config.checking.connect_timeout;
            if !gateway::leads_back(&checked.proxy, server.instance, patience).await {
                server.pool.add(checked);
            }
        });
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
        loop {
            self.pool.wait_for_due().await;
            let mut checks = JoinSet::new();
            for proxy in self.pool.take_due(self.recheck_workers()) {
                let config = Arc::clone(&self.config);
                let check_url = Arc::clone(&check_url);
                let tls_backend = tls_backend.clone();
                checks.spawn(async move {
                    let result = proxy.check(&check_url, &config, &[], tls_backend).await;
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

// Lists have proxies on local addresses too, and one of them could be the
// gateway itself.
fn is_ours(proxy: &Proxy, server: &ServerConfig) -> bool {
    proxy.port == server.proxy_port
        && (proxy.host == "localhost"
            || proxy.host.parse::<Ipv4Addr>().is_ok_and(|ip| {
                ip.is_loopback() || ip.is_unspecified() || IpAddr::V4(ip) == server.host
            }))
}

async fn listen(host: IpAddr, port: u16, option: &str) -> crate::Result<TcpListener> {
    let address = SocketAddr::new(host, port);
    TcpListener::bind(address).await.wrap_err_with(|| {
        format!(
            "failed to listen on {address}. If another program uses this port, change '{option}' \
             in config"
        )
    })
}

pub async fn run(config: Arc<Config>, token: CancellationToken) -> crate::Result<()> {
    let settings = config.server.clone().ok_or_eyre("not in server mode")?;
    let host = settings.host;
    let (api, gateway) = tokio::try_join!(
        listen(host, settings.api_port, "server.api_port"),
        listen(host, settings.proxy_port, "server.proxy_port"),
    )?;
    // What a person can open, even if it listens everywhere.
    let shown = |listener: &TcpListener| -> crate::Result<SocketAddr> {
        let mut address = listener.local_addr()?;
        if address.ip().is_unspecified() {
            address.set_ip(if address.is_ipv4() {
                Ipv4Addr::LOCALHOST.into()
            } else {
                Ipv6Addr::LOCALHOST.into()
            });
        }
        Ok(address)
    };
    tracing::info!("API: http://{}/docs", shown(&api)?);
    tracing::info!("Rotating proxy: http://{0} or socks5://{0}", shown(&gateway)?);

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
        result = api::serve(api, Arc::clone(&server)) => result,
        never = gateway::serve(gateway, Arc::clone(&server)) => never,
        never = server.keep_checked(check_url, tls_backend) => never,
        result = Arc::clone(&server).keep_updated(token) => result,
    }
}

#[cfg(test)]
pub mod tests {
    use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

    use compact_str::ToCompactString as _;
    use tokio::time::{Instant, sleep, timeout};
    use tokio_util::sync::CancellationToken;

    use super::{
        LastUpdate, MAX_UPDATE_INTERVAL, MIN_RETRY_INTERVAL, MIN_UPDATE_INTERVAL, Pool, Server,
        ServerConfig, gateway, is_ours, listen,
    };
    use crate::{
        config::tests::{temp_directory, test_config},
        http::tests::serve,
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

    #[test]
    fn the_gateway_is_not_its_own_proxy() {
        let server = ServerConfig { host: "192.0.2.1".parse().unwrap(), ..ServerConfig::default() };
        let is_ours = |host: &str, port| {
            let proxy = Proxy { protocol: ProxyType::Http, host: host.into(), port, auth: None };
            is_ours(&proxy, &server)
        };
        for host in ["127.0.0.1", "localhost", "0.0.0.0", "192.0.2.1"] {
            assert!(is_ours(host, server.proxy_port), "{host}");
            assert!(!is_ours(host, 3128), "{host}");
        }
        assert!(!is_ours("192.0.2.2", server.proxy_port));
    }

    #[tokio::test]
    async fn the_gateway_stays_out_of_its_own_pool() {
        let open_server = async |port| {
            let mut server = empty_server(|_| {}).await;
            let settings = &mut Arc::get_mut(&mut server).unwrap().settings;
            settings.host = "0.0.0.0".parse().unwrap();
            settings.proxy_port = port;
            server
        };
        let admit = |server: &Arc<Server>, address| {
            let proxy = http_proxy(address);
            server.admit(CheckedProxy { proxy, latency: Duration::ZERO, exit_ip: None });
        };

        let listener = listen("127.0.0.1".parse().unwrap(), 0, "").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = open_server(address.port()).await;
        tokio::spawn(gateway::serve(listener, Arc::clone(&server)));
        admit(&server, address);
        let (stranger, _) = serve(vec![EXIT_IP_REPLY]).await;
        let other = open_server(stranger.port()).await;
        admit(&other, stranger);
        timeout(Duration::from_secs(20), async {
            while other.pool.len() == 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        sleep(Duration::from_millis(100)).await;
        assert_eq!(server.pool.len(), 0);
    }

    #[tokio::test]
    async fn a_port_in_use_is_explained() {
        let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = taken.local_addr().unwrap();
        let error = listen(address.ip(), address.port(), "server.api_port").await.unwrap_err();
        assert!(error.to_string().contains("change 'server.api_port' in config"), "{error}");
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
        // The port of the gateway may have changed to one that was saved.
        let mut third = updating_server(output.clone(), source.to_str().unwrap().into()).await;
        Arc::get_mut(&mut third).unwrap().settings.proxy_port = proxy.port();
        third.restore(CancellationToken::new()).await.unwrap();
        assert_eq!(third.pool.len(), 0);

        second.restore(CancellationToken::new()).await.unwrap();
        assert!(second.pool.contains(&http_proxy(proxy)));
        assert!(second.is_starting());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
