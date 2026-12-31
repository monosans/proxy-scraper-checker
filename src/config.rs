use std::{
    net::{IpAddr, Ipv4Addr},
    num::NonZero,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use color_eyre::eyre::{WrapErr as _, eyre};

use crate::{
    HashMap,
    http::BasicAuth,
    proxy::{PerProxyType, ProxyType, ProxyTypeSet},
    raw_config,
    server::filter::Country,
    utils::is_container,
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub url: compact_str::CompactString,
    pub basic_auth: Option<BasicAuth>,
    pub headers: Option<HashMap<compact_str::CompactString, compact_str::CompactString>>,
}

pub struct ScrapingConfig {
    pub max_proxies_per_source: usize,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub proxy: Option<url::Url>,
    pub user_agent: compact_str::CompactString,
    pub sources: PerProxyType<Vec<Arc<Source>>>,
    pub enabled_protocols: ProxyTypeSet,
}

pub struct CheckingConfig {
    pub check_url: Option<url::Url>,
    pub max_concurrent_checks: usize,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub user_agent: compact_str::CompactString,
}

#[derive(serde::Deserialize)]
pub struct TxtOutputConfig {
    pub enabled: bool,
}

#[derive(serde::Deserialize)]
pub struct JsonOutputConfig {
    pub enabled: bool,
    pub include_asn: bool,
    pub include_geolocation: bool,
}

pub struct OutputConfig {
    pub path: PathBuf,
    pub sort_by_speed: bool,
    pub txt: TxtOutputConfig,
    pub json: JsonOutputConfig,
}

#[derive(Clone, serde::Deserialize)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub host: IpAddr,
    /// Empty if there is none.
    pub password: compact_str::CompactString,
    pub api_port: u16,
    pub proxy_port: u16,
    #[serde(deserialize_with = "raw_config::deserialize_countries")]
    pub proxy_countries: Vec<Country>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            password: compact_str::CompactString::const_new(""),
            api_port: 8000,
            proxy_port: 8080,
            proxy_countries: Vec::new(),
        }
    }
}

pub struct Config {
    /// Only in server mode.
    pub server: Option<ServerConfig>,
    pub scraping: ScrapingConfig,
    pub checking: CheckingConfig,
    pub output: OutputConfig,
}

async fn get_output_path(configured: PathBuf) -> crate::Result<PathBuf> {
    let output_path = if is_container().await {
        drop(configured);
        "./out".into()
    } else {
        configured
    };
    tokio::fs::create_dir_all(&output_path).await.wrap_err_with(|| {
        compact_str::format_compact!("failed to create directory: {}", output_path.display())
    })?;
    Ok(output_path)
}

// Left for what isn't a check: the event loop, the terminal, DNS, the output.
const RESERVED_FILE_DESCRIPTORS: usize = 16;

fn get_max_concurrent_checks(requested: NonZero<usize>, has_clients: bool) -> usize {
    let requested = requested.get();
    let Ok(limit) = rlimit::increase_nofile_limit(u64::MAX) else {
        return requested;
    };
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    // The clients of the server need connections too, several for each.
    let for_clients = if has_clients { limit.div_ceil(4) } else { 0 };
    let limit = limit.saturating_sub(for_clients).saturating_sub(RESERVED_FILE_DESCRIPTORS).max(1);

    if requested > limit {
        tracing::warn!(
            "max_concurrent_checks config value is too high for your OS. It will be ignored and \
             {limit} will be used."
        );
        limit
    } else {
        requested
    }
}

impl Config {
    pub const fn exit_ip_enabled(&self) -> bool {
        (self.output.json.enabled || self.server.is_some()) && self.checking.check_url.is_some()
    }

    pub const fn asn_enabled(&self) -> bool {
        self.output.json.enabled && self.exit_ip_enabled() && self.output.json.include_asn
    }

    pub const fn geolocation_enabled(&self) -> bool {
        self.exit_ip_enabled() && self.output.json.include_geolocation
    }

    pub const fn protocol_is_enabled(&self, protocol: ProxyType) -> bool {
        self.scraping.enabled_protocols.contains(protocol)
    }

    pub async fn from_raw_config(raw_config: raw_config::RawConfig) -> crate::Result<Self> {
        if !raw_config.output.json.enabled && !raw_config.output.txt.enabled {
            return Err(eyre!(
                "at least one of 'output.json' or 'output.txt' must be enabled in config"
            ));
        }

        let server = match raw_config.mode {
            raw_config::Mode::Once => None,
            raw_config::Mode::Server => Some(raw_config.server),
        };
        if server.is_some() && raw_config.checking.check_url.is_none() {
            return Err(eyre!(
                "mode = \"server\" only gives out proxies that work, so it needs \
                 'checking.check_url' in config"
            ));
        }

        // Programs name the site they want, which not every SOCKS4 proxy can
        // look up, and a check that goes to an address doesn't find that out.
        if server.is_some()
            && raw_config.scraping.socks4.enabled
            && raw_config.checking.check_url.as_ref().is_some_and(|url| url.domain().is_none())
        {
            return Err(eyre!(
                "in config, mode = \"server\" needs a 'checking.check_url' with a name instead of \
                 an IP address, or 'scraping.socks4' disabled"
            ));
        }

        if let Some(server) = &server
            && !server.proxy_countries.is_empty()
            && !raw_config.output.json.include_geolocation
        {
            return Err(eyre!(
                "'server.proxy_countries' needs 'output.json.include_geolocation' in config"
            ));
        }

        // SOCKS5 has one byte for the length.
        if server.as_ref().is_some_and(|server| server.password.len() > u8::MAX.into()) {
            return Err(eyre!("'server.password' in config is longer than 255 bytes"));
        }

        // Every check builds its own client, so this would fail each of them,
        // and failed checks are only logged in debug mode.
        reqwest::header::HeaderValue::from_bytes(raw_config.checking.user_agent.as_bytes())
            .wrap_err("invalid 'checking.user_agent' in config")?;

        let output_path = get_output_path(raw_config.output.path).await?;
        let max_concurrent_checks =
            get_max_concurrent_checks(raw_config.checking.max_concurrent_checks, server.is_some());

        let mut sources = PerProxyType::<Vec<Arc<Source>>>::default();
        let mut enabled_protocols = ProxyTypeSet::default();
        for (proxy_type, section) in [
            (ProxyType::Http, raw_config.scraping.http),
            (ProxyType::Socks4, raw_config.scraping.socks4),
            (ProxyType::Socks5, raw_config.scraping.socks5),
        ] {
            if section.enabled {
                enabled_protocols.insert(proxy_type);
                *sources.get_mut(proxy_type) =
                    section.urls.into_iter().map(Into::into).map(Arc::new).collect();
            }
        }

        Ok(Self {
            server,
            scraping: ScrapingConfig {
                max_proxies_per_source: raw_config.scraping.max_proxies_per_source,
                timeout: raw_config.scraping.timeout,
                connect_timeout: raw_config.scraping.connect_timeout,
                proxy: raw_config.scraping.proxy,
                user_agent: raw_config.scraping.user_agent,
                sources,
                enabled_protocols,
            },
            checking: CheckingConfig {
                check_url: raw_config.checking.check_url,
                max_concurrent_checks,
                timeout: raw_config.checking.timeout,
                connect_timeout: raw_config.checking.connect_timeout,
                user_agent: raw_config.checking.user_agent,
            },
            output: OutputConfig {
                path: output_path,
                sort_by_speed: raw_config.output.sort_by_speed,
                txt: raw_config.output.txt,
                json: raw_config.output.json,
            },
        })
    }
}

#[cfg(test)]
pub mod tests {
    use std::{num::NonZero, path::PathBuf};

    use super::{Config, get_max_concurrent_checks};
    use crate::{
        raw_config::{Mode, RawConfig},
        utils::{
            is_container,
            tests::{capture_logs, listen_everywhere},
        },
    };

    pub async fn test_config(edit: impl FnOnce(&mut RawConfig)) -> Config {
        listen_everywhere();
        let mut raw_config: RawConfig = toml::from_str(include_str!("../config.toml")).unwrap();
        raw_config.output.path = PathBuf::from("target");
        edit(&mut raw_config);
        Config::from_raw_config(raw_config).await.unwrap()
    }

    pub fn temp_directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir()
            .join(format!("proxy-scraper-checker-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&path));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[tokio::test]
    async fn at_least_one_output_is_required() {
        let mut raw_config: RawConfig = toml::from_str(include_str!("../config.toml")).unwrap();
        raw_config.output.json.enabled = false;
        raw_config.output.txt.enabled = false;
        assert!(Config::from_raw_config(raw_config).await.is_err());
    }

    #[tokio::test]
    async fn a_check_user_agent_that_cannot_be_sent_is_refused() {
        let mut raw_config: RawConfig = toml::from_str(include_str!("../config.toml")).unwrap();
        raw_config.checking.user_agent = "a\nb".into();
        assert!(Config::from_raw_config(raw_config).await.is_err());
    }

    #[tokio::test]
    async fn an_output_directory_that_cannot_be_made_is_reported() {
        // A container saves to ./out whatever the config says.
        if is_container().await {
            return;
        }
        let directory = temp_directory("output-under-a-file");
        let file = directory.join("file");
        std::fs::write(&file, "").unwrap();
        let output = file.join("out");
        let mut raw_config: RawConfig = toml::from_str(include_str!("../config.toml")).unwrap();
        raw_config.output.path.clone_from(&output);

        let error = Config::from_raw_config(raw_config).await.err().unwrap();

        assert_eq!(error.to_string(), format!("failed to create directory: {}", output.display()));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn more_checks_than_the_os_has_files_for_are_cut_to_fit() {
        // With no limit to raise there is nothing to cut to.
        if rlimit::increase_nofile_limit(u64::MAX).is_err() {
            return;
        }
        let logs = capture_logs();
        let limit = get_max_concurrent_checks(NonZero::<usize>::MAX, false);
        assert!(limit < usize::MAX);
        let text = logs.text();
        drop(logs);
        assert!(
            text.contains(&format!(
                "max_concurrent_checks config value is too high for your OS. It will be ignored \
                 and {limit} will be used."
            )),
            "{text}"
        );

        let logs = capture_logs();
        assert_eq!(get_max_concurrent_checks(NonZero::new(limit).unwrap(), false), limit);
        assert_eq!(logs.text(), "");
        drop(logs);

        assert!(get_max_concurrent_checks(NonZero::<usize>::MAX, true) < limit);
    }

    #[tokio::test]
    async fn the_server_needs_to_know_which_proxies_work() {
        let mut raw_config: RawConfig = toml::from_str(include_str!("../config.toml")).unwrap();
        raw_config.mode = Mode::Server;
        raw_config.checking.check_url = None;
        let error = Config::from_raw_config(raw_config).await.err().unwrap();
        assert!(error.to_string().contains("'checking.check_url'"), "{error}");
    }

    #[tokio::test]
    async fn the_server_checks_that_socks4_proxies_look_up_names() {
        let load = |socks4_enabled| {
            let mut raw_config: RawConfig = toml::from_str(include_str!("../config.toml")).unwrap();
            raw_config.mode = Mode::Server;
            raw_config.output.path = PathBuf::from("target");
            raw_config.checking.check_url = Some("https://192.0.2.1/".parse().unwrap());
            raw_config.scraping.socks4.enabled = socks4_enabled;
            Config::from_raw_config(raw_config)
        };
        let error = load(true).await.err().unwrap();
        assert!(error.to_string().contains("'scraping.socks4' disabled"), "{error}");
        load(false).await.unwrap();
    }

    #[tokio::test]
    async fn choosing_countries_needs_geolocation() {
        let mut raw_config: RawConfig = toml::from_str(include_str!("../config.toml")).unwrap();
        raw_config.mode = Mode::Server;
        raw_config.server.proxy_countries = vec!["US".parse().unwrap()];
        raw_config.output.json.include_geolocation = false;
        let error = Config::from_raw_config(raw_config).await.err().unwrap();
        assert!(error.to_string().contains("'output.json.include_geolocation'"), "{error}");
    }

    #[tokio::test]
    async fn a_password_no_socks5_client_could_send_is_refused() {
        let mut raw_config: RawConfig = toml::from_str(include_str!("../config.toml")).unwrap();
        raw_config.mode = Mode::Server;
        raw_config.server.password = "x".repeat(256).into();
        let error = Config::from_raw_config(raw_config).await.err().unwrap();
        assert!(error.to_string().contains("'server.password'"), "{error}");
    }

    #[tokio::test]
    async fn the_server_finds_out_countries_without_json_output() {
        let config = test_config(|raw| {
            raw.mode = Mode::Server;
            raw.output.json.enabled = false;
        })
        .await;
        assert!(config.server.is_some());
        assert!(config.geolocation_enabled());
        assert!(!config.asn_enabled());
    }

    #[tokio::test]
    async fn disabled_protocols_get_no_sources() {
        let config = test_config(|raw| {
            raw.scraping.http.enabled = true;
            raw.scraping.socks4.enabled = false;
            raw.scraping.socks5.enabled = true;
        })
        .await;

        assert_eq!(config.scraping.enabled_protocols.iter().count(), 2);
        assert!(!config.scraping.sources.get(crate::proxy::ProxyType::Http).is_empty());
        assert!(config.scraping.sources.get(crate::proxy::ProxyType::Socks4).is_empty());
    }

    #[tokio::test]
    async fn exit_ip_data_needs_json_and_checking() {
        let enabled = |config: &Config| {
            (config.exit_ip_enabled(), config.asn_enabled(), config.geolocation_enabled())
        };

        let config = test_config(|raw| {
            raw.output.json.include_asn = true;
            raw.output.json.include_geolocation = false;
        })
        .await;
        assert_eq!(enabled(&config), (true, true, false));
        drop(config);

        let config = test_config(|raw| {
            raw.output.json.include_asn = true;
            raw.checking.check_url = None;
        })
        .await;
        assert_eq!(enabled(&config), (false, false, false));
        drop(config);

        let config = test_config(|raw| {
            raw.output.json.enabled = false;
            raw.output.json.include_geolocation = true;
        })
        .await;
        assert_eq!(enabled(&config), (false, false, false));
    }
}
