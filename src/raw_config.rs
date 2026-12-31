use std::{
    env,
    num::NonZero,
    path::{Path, PathBuf},
    time::Duration,
};

use color_eyre::eyre::{WrapErr as _, eyre};
use serde::Deserialize as _;

use crate::{
    config::{JsonOutputConfig, ServerConfig, Source, TxtOutputConfig},
    server::filter::Country,
};

const CONFIG_ENV: &str = "PROXY_SCRAPER_CHECKER_CONFIG";
// compose.yaml sets these two, so that its `server` service needs no changes
// to the config.
const MODE_ENV: &str = "PROXY_SCRAPER_CHECKER_MODE";
const HOST_ENV: &str = "PROXY_SCRAPER_CHECKER_HOST";

fn validate_timeout<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let secs = f64::deserialize(deserializer)?;
    if secs <= 0.0_f64 {
        return Err(serde::de::Error::custom("value must be positive"));
    }
    Duration::try_from_secs_f64(secs).map_err(serde::de::Error::custom)
}

fn validate_url<'de, D>(
    deserializer: D,
    allowed_schemes: &[&str],
) -> Result<Option<url::Url>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = compact_str::CompactString::deserialize(deserializer)?;
    if s.trim().is_empty() {
        return Ok(None);
    }
    match url::Url::parse(&s) {
        Ok(url) if allowed_schemes.contains(&url.scheme()) && url.host_str().is_some() => {
            Ok(Some(url))
        }
        _ => Err(serde::de::Error::custom(compact_str::format_compact!(
            "'{s}' is not a valid url with one of these schemes: {}",
            allowed_schemes.join(", ")
        ))),
    }
}

fn validate_proxy_url<'de, D>(deserializer: D) -> Result<Option<url::Url>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    validate_url(deserializer, &["http", "https", "socks4", "socks5"])
}

fn validate_http_url<'de, D>(deserializer: D) -> Result<Option<url::Url>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    validate_url(deserializer, &["http", "https"])
}

pub fn deserialize_countries<'de, D>(deserializer: D) -> Result<Vec<Country>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<compact_str::CompactString>::deserialize(deserializer)?
        .iter()
        .map(|code| code.parse().map_err(serde::de::Error::custom))
        .collect()
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
pub enum SourceConfig {
    Simple(compact_str::CompactString),
    Detailed(Box<Source>),
}

impl From<SourceConfig> for Source {
    fn from(source_config: SourceConfig) -> Self {
        match source_config {
            SourceConfig::Simple(url) => Self { url, basic_auth: None, headers: None },
            SourceConfig::Detailed(source) => *source,
        }
    }
}

#[derive(serde::Deserialize)]
pub struct ScrapingProtocolConfig {
    pub enabled: bool,
    pub urls: Vec<SourceConfig>,
}

#[derive(serde::Deserialize)]
pub struct ScrapingConfig {
    pub max_proxies_per_source: usize,
    #[serde(deserialize_with = "validate_timeout")]
    pub timeout: Duration,
    #[serde(deserialize_with = "validate_timeout")]
    pub connect_timeout: Duration,
    #[serde(deserialize_with = "validate_proxy_url")]
    pub proxy: Option<url::Url>,
    pub user_agent: compact_str::CompactString,

    pub http: ScrapingProtocolConfig,
    pub socks4: ScrapingProtocolConfig,
    pub socks5: ScrapingProtocolConfig,
}

#[derive(serde::Deserialize)]
pub struct CheckingConfig {
    #[serde(deserialize_with = "validate_http_url")]
    pub check_url: Option<url::Url>,
    pub max_concurrent_checks: NonZero<usize>,
    #[serde(deserialize_with = "validate_timeout")]
    pub timeout: Duration,
    #[serde(deserialize_with = "validate_timeout")]
    pub connect_timeout: Duration,
    pub user_agent: compact_str::CompactString,
}

#[derive(serde::Deserialize)]
pub struct OutputConfig {
    pub path: PathBuf,
    pub sort_by_speed: bool,
    pub txt: TxtOutputConfig,
    pub json: JsonOutputConfig,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Once,
    Server,
}

#[derive(serde::Deserialize)]
pub struct RawConfig {
    // Configs written before there was a server have neither of the two.
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub server: ServerConfig,
    pub debug: bool,
    pub scraping: ScrapingConfig,
    pub checking: CheckingConfig,
    pub output: OutputConfig,
}

pub fn get_config_path() -> PathBuf {
    env::var_os(CONFIG_ENV).map_or_else(|| PathBuf::from("config.toml"), PathBuf::from)
}

fn apply_environment(
    raw_config: &mut RawConfig,
    variable: impl Fn(&str) -> Option<String>,
) -> crate::Result<()> {
    if let Some(mode) = variable(MODE_ENV) {
        raw_config.mode = match mode.as_str() {
            "once" => Mode::Once,
            "server" => Mode::Server,
            _ => return Err(eyre!("{MODE_ENV} must be 'once' or 'server', not '{mode}'")),
        };
    }
    if let Some(host) = variable(HOST_ENV) {
        raw_config.server.host =
            host.parse().wrap_err_with(|| format!("{HOST_ENV} must be an IP, not '{host}'"))?;
    }
    Ok(())
}

pub async fn read_config(path: &Path) -> crate::Result<RawConfig> {
    let raw_config = tokio::fs::read_to_string(path).await.wrap_err_with(move || {
        compact_str::format_compact!("failed to read file to string: {}", path.display())
    })?;
    let mut raw_config = toml::from_str(&raw_config).wrap_err_with(move || {
        compact_str::format_compact!("failed to parse TOML config file: {}", path.display())
    })?;
    apply_environment(&mut raw_config, |name| env::var(name).ok().filter(|v| !v.is_empty()))?;
    Ok(raw_config)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        CONFIG_ENV, HOST_ENV, MODE_ENV, Mode, RawConfig, SourceConfig, apply_environment,
        get_config_path, read_config,
    };
    use crate::config::{ServerConfig, Source, tests::temp_directory};

    const SHIPPED_CONFIG: &str = include_str!("../config.toml");

    #[derive(serde::Deserialize)]
    struct Wrapper {
        source: SourceConfig,
    }

    fn source(toml: &str) -> Source {
        toml::from_str::<Wrapper>(toml).unwrap().source.into()
    }

    #[test]
    fn shipped_config_parses() {
        let config: RawConfig = toml::from_str(SHIPPED_CONFIG).unwrap();
        assert_eq!(config.scraping.timeout, Duration::from_secs(10));
        assert!(config.checking.check_url.is_some());
    }

    #[test]
    fn a_config_from_before_the_server_still_works() {
        let (before, rest) = SHIPPED_CONFIG.split_once("\n[server]").unwrap();
        let (_, after) = rest.split_once("\n[checking]").unwrap();
        let old = format!("{}\n[checking]{after}", before.replace("mode = \"once\"", ""));
        assert!(!old.contains("\nmode = "));

        let old: RawConfig = toml::from_str(&old).unwrap();

        let shipped: RawConfig = toml::from_str(SHIPPED_CONFIG).unwrap();
        assert!(old.mode == Mode::Once && shipped.mode == Mode::Once);
        assert_eq!(old.server, ServerConfig::default());
        assert_eq!(shipped.server, ServerConfig::default());
    }

    #[test]
    fn a_server_on_any_free_port_is_an_error() {
        let config = SHIPPED_CONFIG.replace("port = 8833", "port = 0");
        assert!(toml::from_str::<RawConfig>(&config).is_err());
    }

    #[test]
    fn a_mistyped_server_option_is_an_error() {
        let config = SHIPPED_CONFIG.replace("proxy_countries", "proxy_contries");
        assert!(toml::from_str::<RawConfig>(&config).is_err());
    }

    #[test]
    fn the_environment_overrides_the_mode_and_the_host() {
        let mut config: RawConfig = toml::from_str(SHIPPED_CONFIG).unwrap();
        apply_environment(&mut config, |_| None).unwrap();
        assert!(config.mode == Mode::Once);

        apply_environment(&mut config, |name| {
            [(MODE_ENV, "server"), (HOST_ENV, "0.0.0.0")]
                .into_iter()
                .find_map(|(known, value)| (known == name).then(|| value.to_owned()))
        })
        .unwrap();
        assert!(config.mode == Mode::Server);
        assert!(config.server.host.is_unspecified());

        for wrong in [MODE_ENV, HOST_ENV] {
            let error = apply_environment(&mut config, |name| {
                (name == wrong).then(|| String::from("sever"))
            })
            .unwrap_err();
            assert!(error.to_string().starts_with(wrong), "{error}");
        }
    }

    #[test]
    fn source_can_be_a_bare_url() {
        let source = source(r#"source = "https://example.com/proxies.txt""#);
        assert_eq!(source.url, "https://example.com/proxies.txt");
        assert!(source.basic_auth.is_none());
        assert!(source.headers.is_none());
    }

    #[test]
    fn source_table_needs_only_a_url() {
        let source = source(r#"source = { url = "proxies.txt" }"#);
        assert_eq!(source.url, "proxies.txt");
        assert!(source.basic_auth.is_none());
        assert!(source.headers.is_none());
    }

    #[test]
    fn source_password_is_optional() {
        let source = source(
            r#"
            [source]
            url = "https://example.com/proxies.txt"
            basic_auth = { username = "user" }
            headers = { Authorization = "Bearer token" }
            "#,
        );
        let auth = source.basic_auth.unwrap();
        assert_eq!(auth.username, "user");
        assert!(auth.password.is_none());
        assert_eq!(
            source.headers.unwrap().get("Authorization").map(compact_str::CompactString::as_str),
            Some("Bearer token")
        );
    }

    #[test]
    fn a_mistyped_source_option_is_an_error() {
        for toml in [
            r#"source = { url = "a", header = { Authorization = "b" } }"#,
            r#"source = { url = "a", basic_auth = { user = "b" } }"#,
        ] {
            assert!(toml::from_str::<Wrapper>(toml).is_err());
        }
    }

    #[test]
    fn empty_check_url_disables_checking() {
        let config: RawConfig = toml::from_str(
            &SHIPPED_CONFIG
                .replace(r#"check_url = "https://ipv4.icanhazip.com""#, r#"check_url = """#),
        )
        .unwrap();
        assert!(config.checking.check_url.is_none());
    }

    #[test]
    fn timeouts_must_be_positive() {
        let config = SHIPPED_CONFIG.replace("timeout = 10.0", "timeout = 0.0");
        assert!(toml::from_str::<RawConfig>(&config).is_err());
    }

    #[test]
    fn a_check_url_needs_an_http_scheme_and_a_host() {
        for check_url in ["socks5://1.2.3.4:1080", "http://", "not a url"] {
            let error = toml::from_str::<RawConfig>(&SHIPPED_CONFIG.replace(
                r#"check_url = "https://ipv4.icanhazip.com""#,
                &format!("check_url = {check_url:?}"),
            ))
            .err()
            .unwrap()
            .to_string();
            assert!(
                error.contains(&format!(
                    "'{check_url}' is not a valid url with one of these schemes: http, https"
                )),
                "{error}"
            );
        }
    }

    #[test]
    fn the_scraping_proxy_may_also_be_socks() {
        let config: RawConfig = toml::from_str(
            &SHIPPED_CONFIG.replace(r#"proxy = """#, r#"proxy = "socks5://127.0.0.1:1080""#),
        )
        .unwrap();
        assert_eq!(config.scraping.proxy.unwrap().as_str(), "socks5://127.0.0.1:1080");
    }

    #[tokio::test]
    async fn a_config_file_is_read_or_says_why_not() {
        let directory = temp_directory("config-file");
        let path = directory.join("config.toml");

        let error = read_config(&path).await.err().unwrap();
        assert!(error.to_string().starts_with("failed to read file to string: "), "{error}");
        drop(error);

        std::fs::write(&path, "debug = ").unwrap();
        let error = read_config(&path).await.err().unwrap();
        assert!(error.to_string().starts_with("failed to parse TOML config file: "), "{error}");
        drop(error);

        std::fs::write(&path, SHIPPED_CONFIG).unwrap();
        assert!(!read_config(&path).await.unwrap().debug);
        drop(path);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn the_config_is_found_through_the_environment() {
        assert_eq!(
            get_config_path(),
            std::env::var_os(CONFIG_ENV)
                .map_or_else(|| "config.toml".into(), std::path::PathBuf::from)
        );
    }
}
