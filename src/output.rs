use std::{
    cmp::Ordering,
    io,
    io::Write as _,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use color_eyre::eyre::WrapErr as _;
use compact_str::{CompactString, format_compact};
use serde::ser::SerializeSeq as _;

use crate::{
    config::Config,
    ipdb::{IpDb, IpDbs},
    proxy::{CheckedProxy, PerProxyType, Proxy, ProxyAuth, ProxyType, ProxyTypeSet},
    utils::{grouped, is_container, keep_both_errors, plural, pretty_error},
};

const WRITE_BUFFER_BYTES: usize = 128 * 1024;

// What saving needs from a proxy. Without checking the whole scraped set is
// saved, and turning it into checked proxies would make every one bigger.
pub trait ProxyRecord: Send + Sync + 'static {
    fn proxy(&self) -> &Proxy;
    fn latency(&self) -> Option<Duration>;
    fn exit_ip(&self) -> Option<Ipv4Addr>;
    /// What `sort_by_speed` goes by.
    fn expected_time(&self) -> Option<Duration>;
    /// Known once it was checked many times, which only the server does.
    fn reliability(&self) -> Option<f64>;
}

impl ProxyRecord for Proxy {
    fn proxy(&self) -> &Proxy {
        self
    }

    fn latency(&self) -> Option<Duration> {
        None
    }

    fn exit_ip(&self) -> Option<Ipv4Addr> {
        None
    }

    fn expected_time(&self) -> Option<Duration> {
        None
    }

    fn reliability(&self) -> Option<f64> {
        None
    }
}

impl ProxyRecord for CheckedProxy {
    fn proxy(&self) -> &Proxy {
        &self.proxy
    }

    fn latency(&self) -> Option<Duration> {
        Some(self.latency)
    }

    fn exit_ip(&self) -> Option<Ipv4Addr> {
        self.exit_ip
    }

    fn expected_time(&self) -> Option<Duration> {
        Some(self.latency)
    }

    fn reliability(&self) -> Option<f64> {
        None
    }
}

fn compare_speed<T>(a: &T, b: &T) -> Ordering
where
    T: ProxyRecord,
{
    let (a_proxy, b_proxy) = (a.proxy(), b.proxy());
    a.expected_time()
        .unwrap_or(Duration::MAX)
        .cmp(&b.expected_time().unwrap_or(Duration::MAX))
        .then_with(move || a_proxy.protocol.cmp(&b_proxy.protocol))
        .then_with(move || a_proxy.host.cmp(&b_proxy.host))
        .then_with(move || a_proxy.port.cmp(&b_proxy.port))
        .then_with(move || a_proxy.auth.cmp(&b_proxy.auth))
}

/// IPv4 hosts (`Ok`) sort numerically, before hostnames (`Err`).
type HostSortKey = Result<[u8; 4], CompactString>;

fn natural_sort_key(proxy: &Proxy) -> (ProxyType, HostSortKey, u16, Option<Box<ProxyAuth>>) {
    let host =
        proxy.host.parse::<Ipv4Addr>().map(|ip| ip.octets()).map_err(move |_| proxy.host.clone());
    (proxy.protocol, host, proxy.port, proxy.auth.clone())
}

fn keep_english_name(names: &mut maxminddb::geoip2::Names<'_>) {
    *names = maxminddb::geoip2::Names { english: names.english, ..Default::default() };
}

fn strip_non_english_names(city: &mut maxminddb::geoip2::City<'_>) {
    keep_english_name(&mut city.city.names);
    keep_english_name(&mut city.continent.names);
    keep_english_name(&mut city.country.names);
    keep_english_name(&mut city.registered_country.names);
    keep_english_name(&mut city.represented_country.names);
    for subdivision in &mut city.subdivisions {
        keep_english_name(&mut subdivision.names);
    }
}

// A bad record costs one proxy its ASN or geolocation, not the whole save.
fn lookup<'a, T>(db: &'a IpDb, addr: IpAddr) -> Option<T>
where
    T: serde::Deserialize<'a>,
{
    match db.lookup(addr).and_then(|entry| entry.decode()) {
        Ok(record) => record,
        Err(e) => {
            tracing::warn!("failed to look up {addr} in IP database: {e}");
            None
        }
    }
}

/// What the JSON files and the API have on a proxy.
#[derive(serde::Serialize)]
pub struct ProxyJson<'a> {
    url: CompactString,
    protocol: ProxyType,
    username: Option<&'a str>,
    password: Option<&'a str>,
    host: &'a str,
    port: u16,
    timeout: Option<f64>,
    reliability: Option<f64>,
    exit_ip: Option<Ipv4Addr>,
    asn: Option<maxminddb::geoip2::Asn<'a>>,
    geolocation: Option<maxminddb::geoip2::City<'a>>,
}

impl<'a> ProxyJson<'a> {
    pub fn new<T>(record: &'a T, ip_dbs: &'a IpDbs) -> Self
    where
        T: ProxyRecord,
    {
        let proxy = record.proxy();
        let exit_ip = record.exit_ip();
        let exit_ip_addr = exit_ip.map(IpAddr::V4);
        Self {
            url: proxy.to_compact_string(true),
            protocol: proxy.protocol,
            username: proxy.auth.as_ref().map(|a| a.username.as_str()),
            password: proxy.auth.as_ref().map(|a| a.password.as_str()),
            host: &proxy.host,
            port: proxy.port,
            timeout: record.latency().map(|d| round(d.as_secs_f64())),
            reliability: record.reliability().map(round),
            exit_ip,
            asn: ip_dbs.asn.as_ref().zip(exit_ip_addr).and_then(|(db, addr)| lookup(db, addr)),
            geolocation: ip_dbs
                .geo
                .as_ref()
                .zip(exit_ip_addr)
                .and_then(|(db, addr)| lookup::<maxminddb::geoip2::City<'_>>(db, addr))
                .map(|mut city| {
                    strip_non_english_names(&mut city);
                    city
                }),
        }
    }
}

fn round(number: f64) -> f64 {
    (number * 100.0).round() / 100.0_f64
}

struct ProxyListJson<'a, T> {
    proxies: &'a [T],
    ip_dbs: &'a IpDbs,
}

impl<T> serde::Serialize for ProxyListJson<'_, T>
where
    T: ProxyRecord,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.proxies.len()))?;
        for record in self.proxies {
            seq.serialize_element(&ProxyJson::new(record, self.ip_dbs))?;
        }
        seq.end()
    }
}

async fn remove_dir(path: &Path) -> crate::Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).wrap_err_with(move || {
            compact_str::format_compact!("failed to remove directory: {}", path.display())
        }),
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

fn tmp_path(path: &Path) -> PathBuf {
    with_suffix(path, ".tmp")
}

fn stage_json_file<T>(path: &Path, pretty: bool, list: &ProxyListJson<'_, T>) -> crate::Result<()>
where
    T: ProxyRecord,
{
    let tmp = tmp_path(path);
    let file = std::fs::File::create(&tmp).wrap_err_with(|| {
        compact_str::format_compact!("failed to create file: {}", tmp.display())
    })?;
    let mut writer = io::BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);

    let failed = move || compact_str::format_compact!("failed to write to file: {}", tmp.display());

    if pretty {
        serde_json::to_writer_pretty(&mut writer, list)
    } else {
        serde_json::to_writer(&mut writer, list)
    }
    .wrap_err_with(&failed)?;

    writer.flush().wrap_err_with(failed)
}

fn rename_failed(from: &Path, to: &Path) -> CompactString {
    compact_str::format_compact!("failed to rename {} to {}", from.display(), to.display())
}

async fn commit_file(from: &Path, to: &Path) -> crate::Result<()> {
    match tokio::fs::rename(from, to).await {
        Ok(()) => Ok(()),
        // Windows refuses to replace a file that a reader holds open, though
        // it usually allows overwriting it. Unlike a rename, that isn't atomic,
        // so it is only the fallback.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            drop(e);
            tokio::fs::copy(from, to).await.wrap_err_with(move || {
                compact_str::format_compact!(
                    "failed to copy {} to {}",
                    from.display(),
                    to.display()
                )
            })?;
            tokio::fs::remove_file(from).await.wrap_err_with(move || {
                compact_str::format_compact!("failed to remove file: {}", from.display())
            })
        }
        Err(e) => Err(e).wrap_err_with(move || rename_failed(from, to)),
    }
}

// Whatever something still holds stays for a later save to clear, since a
// reader that stays open across runs must not fail them. One at a time, so
// that it doesn't keep the rest here too.
async fn clear_previous(previous: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(previous).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let is_dir = entry.file_type().await.is_ok_and(|kind| kind.is_dir());
        let path = entry.path();
        drop(entry);
        let removed = if is_dir {
            remove_dir(&path).await
        } else {
            tokio::fs::remove_file(&path)
                .await
                .wrap_err_with(move || format_compact!("failed to remove file: {}", path.display()))
        };
        if let Err(e) = removed {
            tracing::warn!("{}", pretty_error(&e));
        }
    }
    drop(entries);
    // It stays only if something in it did, which was just reported.
    drop(tokio::fs::remove_dir(previous).await);
}

async fn move_aside(to: &Path, previous: &Path) -> crate::Result<PathBuf> {
    tokio::fs::create_dir_all(previous).await.wrap_err_with(move || {
        format_compact!("failed to create directory: {}", previous.display())
    })?;
    let stamp =
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let aside = previous.join(format_compact!("{stamp}"));
    tokio::fs::rename(to, &aside).await.wrap_err_with(|| rename_failed(to, &aside))?;
    Ok(aside)
}

// The previous directory is moved aside rather than deleted first: a file
// held open would otherwise fail the deletion halfway through, and a commit
// that fails can still put it back. It goes inside a directory of its own, so
// that one that can't be deleted yet doesn't get in the next one's way.
async fn commit_directory(from: &Path, to: &Path) -> crate::Result<()> {
    // With nothing at `to`, an earlier commit was cut short, and what it moved
    // aside is the last output there is until the new one lands.
    let nothing_there = matches!(
        tokio::fs::symlink_metadata(to).await,
        Err(e) if e.kind() == io::ErrorKind::NotFound
    );
    let previous = with_suffix(to, ".old");
    let aside = if nothing_there {
        None
    } else {
        clear_previous(&previous).await;
        match move_aside(to, &previous).await {
            Ok(aside) => Some(aside),
            Err(e) => {
                clear_previous(&previous).await;
                return Err(e);
            }
        }
    };

    if let Err(e) = tokio::fs::rename(from, to).await {
        let mut failed = rename_failed(from, to);
        if let Some(aside) = aside {
            match tokio::fs::rename(&aside, to).await {
                Ok(()) => {
                    drop(aside);
                    clear_previous(&previous).await;
                }
                Err(restore_error) => {
                    failed = format_compact!(
                        "{failed}; the previous output is in {}: {restore_error}",
                        aside.display()
                    );
                }
            }
        }
        return Err(e).wrap_err(failed);
    }

    drop(aside);
    clear_previous(&previous).await;
    Ok(())
}

fn write_proxy_list_to_file<'a, I>(
    path: &Path,
    proxies: I,
    include_protocol: bool,
    buf: &mut String,
) -> crate::Result<()>
where
    I: IntoIterator<Item = &'a Proxy>,
{
    let mut file = std::fs::File::create(path).wrap_err_with(move || {
        compact_str::format_compact!("failed to create file: {}", path.display())
    })?;

    let write = move |file: &mut std::fs::File, buf: &str| {
        file.write_all(buf.as_bytes()).wrap_err_with(move || {
            compact_str::format_compact!("failed to write to file: {}", path.display())
        })
    };

    buf.clear();
    let mut first = true;
    for proxy in proxies {
        if first {
            first = false;
        } else {
            buf.push('\n');
        }
        proxy.write_to(buf, include_protocol);

        if buf.len() >= WRITE_BUFFER_BYTES {
            write(&mut file, buf)?;
            buf.clear();
        }
    }

    if !buf.is_empty() {
        write(&mut file, buf)?;
        buf.clear();
    }

    Ok(())
}

#[expect(clippy::rc_buffer, reason = "Arc<[T]> would copy every proxy out of the Vec")]
async fn stage_json<T>(
    proxies: &Arc<Vec<T>>,
    config: &Config,
    paths: &[(PathBuf, bool); 2],
) -> crate::Result<()>
where
    T: ProxyRecord,
{
    let ip_dbs = IpDbs::open(config).await;

    let tasks = paths.each_ref().map(move |entry| {
        let proxies = Arc::clone(proxies);
        let ip_dbs = ip_dbs.clone();
        let (path, pretty) = (entry.0.clone(), entry.1);
        tokio::task::spawn_blocking(move || {
            let list = ProxyListJson { proxies: &proxies, ip_dbs: &ip_dbs };
            stage_json_file(&path, pretty, &list)
        })
    });

    for task in tasks {
        task.await??;
    }

    Ok(())
}

#[expect(clippy::rc_buffer, reason = "Arc<[T]> would copy every proxy out of the Vec")]
async fn stage_txt<T>(
    proxies: Arc<Vec<T>>,
    enabled_protocols: ProxyTypeSet,
    staging_path: PathBuf,
) -> crate::Result<()>
where
    T: ProxyRecord,
{
    remove_dir(&staging_path).await?;
    tokio::fs::create_dir_all(&staging_path).await.wrap_err_with(|| {
        compact_str::format_compact!("failed to create directory: {}", staging_path.display())
    })?;

    tokio::task::spawn_blocking(move || {
        let mut buf = String::with_capacity(WRITE_BUFFER_BYTES);

        write_proxy_list_to_file(
            &staging_path.join("all.txt"),
            proxies.iter().map(ProxyRecord::proxy),
            true,
            &mut buf,
        )?;

        for proto in enabled_protocols.iter() {
            let mut file_path = staging_path.join(proto.as_str_lowercase());
            file_path.set_extension("txt");
            write_proxy_list_to_file(
                &file_path,
                proxies.iter().map(ProxyRecord::proxy).filter(move |p| p.protocol == proto),
                false,
                &mut buf,
            )?;
        }

        crate::Result::Ok(())
    })
    .await?
}

// Returns where the proxies went, for the summary of the run.
pub async fn save_proxies<T>(
    config: Arc<Config>,
    mut proxies: Vec<T>,
) -> crate::Result<CompactString>
where
    T: ProxyRecord,
{
    if config.output.sort_by_speed {
        proxies.sort_unstable_by(compare_speed);
    } else {
        proxies.sort_by_cached_key(move |record| natural_sort_key(record.proxy()));
    }
    let proxies = Arc::new(proxies);

    let json_paths = config.output.json.enabled.then(|| {
        [
            (config.output.path.join("proxies.json"), false),
            (config.output.path.join("proxies_pretty.json"), true),
        ]
    });
    let txt_paths = config.output.txt.enabled.then(|| {
        let directory_path = config.output.path.join("proxies");
        let staging_path = tmp_path(&directory_path);
        (directory_path, staging_path)
    });

    tokio::try_join!(
        async {
            if let Some(paths) = &json_paths {
                stage_json(&proxies, &config, paths).await
            } else {
                Ok(())
            }
        },
        async {
            if let Some((_, staging_path)) = &txt_paths {
                stage_txt(
                    Arc::clone(&proxies),
                    config.scraping.enabled_protocols,
                    staging_path.clone(),
                )
                .await
            } else {
                Ok(())
            }
        }
    )?;

    drop(proxies);

    // A file held open somewhere must not cost the formats that can be saved.
    // proxies_pretty.json goes last, so that a program can wait for it to change
    // and find everything else in place.
    let mut committed = Ok(());
    if let Some((directory_path, staging_path)) = txt_paths {
        committed =
            keep_both_errors(committed, commit_directory(&staging_path, &directory_path).await);
    }
    if let Some(paths) = json_paths {
        for (path, _) in paths {
            committed = keep_both_errors(committed, commit_file(&tmp_path(&path), &path).await);
        }
    }
    committed?;

    let path = std::path::absolute(&config.output.path)
        .unwrap_or_else(move |_| config.output.path.clone());
    Ok(if is_container().await {
        format_compact!("./out ({} in container)", path.display())
    } else {
        format_compact!("{}", path.display())
    })
}

pub fn count_by_protocol<T>(proxies: &[T]) -> PerProxyType<usize>
where
    T: ProxyRecord,
{
    let mut counts = PerProxyType::<usize>::default();
    for record in proxies {
        let count = counts.get_mut(record.proxy().protocol);
        *count = count.saturating_add(1);
    }
    counts
}

pub const NOTHING_TO_SAVE: &str = "No proxies to save - previous results left untouched";

pub fn summary(
    config: &Config,
    found: &PerProxyType<usize>,
    saved: &PerProxyType<usize>,
    location: &str,
    stopped: bool,
) -> CompactString {
    let protocols = config.scraping.enabled_protocols;
    let total = move |counts: &PerProxyType<usize>| -> usize {
        protocols.iter().map(move |protocol| *counts.get(protocol)).sum()
    };

    let saved_total = total(saved);
    let found_total = total(found);
    let mut text = if stopped {
        // Out of everything found, the rest would read as having failed.
        format_compact!(
            "Saved {} {} found before the stop to {location}",
            grouped(saved_total),
            plural(saved_total, "proxy", "proxies")
        )
    } else if config.checking.check_url.is_some() {
        format_compact!(
            "Saved {} of {} {} to {location}",
            grouped(saved_total),
            grouped(found_total),
            plural(found_total, "proxy", "proxies")
        )
    } else {
        format_compact!(
            "Saved {} {} to {location}",
            grouped(saved_total),
            plural(saved_total, "proxy", "proxies")
        )
    };

    if protocols.iter().nth(1).is_some() {
        let breakdown: Vec<_> = protocols
            .iter()
            .map(move |protocol| {
                format_compact!("{} {}", protocol.as_str_uppercase(), grouped(*saved.get(protocol)))
            })
            .collect();
        text.push_str(" (");
        text.push_str(&breakdown.join(", "));
        text.push(')');
    }
    text
}

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr},
        path::PathBuf,
        sync::Arc,
        time::Duration,
    };

    use compact_str::CompactString;

    use super::{
        CheckedProxy, Config, Proxy, ProxyAuth, ProxyListJson, ProxyType, WRITE_BUFFER_BYTES,
        commit_directory, compare_speed, count_by_protocol, lookup, natural_sort_key, save_proxies,
        summary, write_proxy_list_to_file,
    };
    use crate::{
        config::tests::{temp_directory, test_config},
        ipdb::{self, IpDbs, tests::cache},
        utils::tests::capture_logs,
    };

    fn proxy(host: &str, port: u16) -> Proxy {
        Proxy { protocol: ProxyType::Http, host: CompactString::new(host), port, auth: None }
    }

    fn checked(proxy: Proxy, latency: Duration) -> CheckedProxy {
        CheckedProxy { proxy, latency, exit_ip: None }
    }

    fn typed(protocol: ProxyType) -> Proxy {
        Proxy { protocol, ..proxy("1.1.1.1", 80) }
    }

    #[tokio::test]
    async fn the_summary_counts_what_was_saved_out_of_what_was_found() {
        let config = test_config(|_| {}).await;
        let found = count_by_protocol(&[
            typed(ProxyType::Http),
            typed(ProxyType::Http),
            typed(ProxyType::Socks5),
        ]);
        let saved = count_by_protocol(&[typed(ProxyType::Http)]);

        assert_eq!(
            summary(&config, &found, &saved, "./out", false),
            "Saved 1 of 3 proxies to ./out (HTTP 1, SOCKS4 0, SOCKS5 0)"
        );
        assert_eq!(
            summary(&config, &found, &saved, "./out", true),
            "Saved 1 proxy found before the stop to ./out (HTTP 1, SOCKS4 0, SOCKS5 0)"
        );
    }

    #[tokio::test]
    async fn the_summary_drops_what_means_nothing_in_this_run() {
        let config = test_config(|raw| {
            raw.checking.check_url = None;
            raw.scraping.socks4.enabled = false;
            raw.scraping.socks5.enabled = false;
        })
        .await;
        let saved = count_by_protocol(&[typed(ProxyType::Http)]);

        assert_eq!(summary(&config, &saved, &saved, "./out", false), "Saved 1 proxy to ./out");
    }

    fn sorted_naturally(mut proxies: Vec<Proxy>) -> Vec<CompactString> {
        proxies.sort_by_cached_key(natural_sort_key);
        proxies.iter().map(|p| p.to_compact_string(false)).collect()
    }

    #[test]
    fn addresses_sort_numerically_not_lexicographically() {
        assert_eq!(
            sorted_naturally(vec![
                proxy("1.2.3.10", 80),
                proxy("1.2.3.9", 8080),
                proxy("1.2.3.9", 80),
            ]),
            ["1.2.3.9:80", "1.2.3.9:8080", "1.2.3.10:80"]
        );
    }

    #[test]
    fn hostnames_sort_after_addresses() {
        assert_eq!(
            sorted_naturally(vec![proxy("1proxy.example.com", 80), proxy("255.255.255.255", 80),]),
            ["255.255.255.255:80", "1proxy.example.com:80"]
        );
    }

    #[test]
    fn speed_order_puts_the_fastest_first() {
        let mut proxies = [
            checked(proxy("1.1.1.1", 80), Duration::from_millis(1_500)),
            checked(proxy("2.2.2.2", 80), Duration::from_millis(900)),
            checked(proxy("3.3.3.3", 80), Duration::from_millis(100)),
        ];
        proxies.sort_unstable_by(compare_speed);

        let hosts: Vec<_> = proxies.iter().map(|p| p.proxy.host.as_str()).collect();
        assert_eq!(hosts, ["3.3.3.3", "2.2.2.2", "1.1.1.1"]);
    }

    // Unchecked proxies have no latency, so they all tie.
    #[test]
    fn speed_ties_are_broken_by_identity() {
        let mut proxies = [proxy("2.2.2.2", 80), proxy("1.1.1.1", 8080), proxy("1.1.1.1", 80)];
        proxies.sort_unstable_by(compare_speed);

        let order: Vec<_> = proxies.iter().map(|p| p.to_compact_string(false)).collect();
        assert_eq!(order, ["1.1.1.1:80", "1.1.1.1:8080", "2.2.2.2:80"]);
    }

    #[test]
    fn natural_order_breaks_ties_on_credentials() {
        let mut with_auth = proxy("1.1.1.1", 80);
        with_auth.auth = Some(Box::new(ProxyAuth {
            username: CompactString::const_new("user"),
            password: CompactString::const_new("pass"),
        }));

        assert_eq!(
            sorted_naturally(vec![with_auth, proxy("1.1.1.1", 80)]),
            ["1.1.1.1:80", "user:pass@1.1.1.1:80"]
        );
    }

    #[test]
    fn the_json_names_the_credentials_apart() {
        let with_auth = Proxy {
            auth: Some(Box::new(ProxyAuth {
                username: CompactString::const_new("user"),
                password: CompactString::const_new("pass"),
            })),
            ..proxy("1.1.1.1", 80)
        };
        let proxies = [checked(with_auth, Duration::from_millis(1_234))];
        let list = ProxyListJson { proxies: &proxies, ip_dbs: &IpDbs::default() };

        let json = serde_json::to_value(&list).unwrap();

        assert_eq!(json.pointer("/0/url").unwrap(), "http://user:pass@1.1.1.1:80");
        assert_eq!(json.pointer("/0/username").unwrap(), "user");
        assert_eq!(json.pointer("/0/password").unwrap(), "pass");
        assert_eq!(json.pointer("/0/timeout").unwrap(), 1.23_f64);
        assert!(json.pointer("/0/reliability").unwrap().is_null());
    }

    #[test]
    fn without_the_databases_a_proxy_keeps_its_exit_ip() {
        let proxies = exit_at(Ipv4Addr::new(5, 6, 7, 8));
        let list = ProxyListJson { proxies: &proxies, ip_dbs: &IpDbs::default() };

        let json = serde_json::to_value(&list).unwrap();

        assert_eq!(json.pointer("/0/exit_ip").unwrap(), "5.6.7.8");
        assert!(json.pointer("/0/asn").unwrap().is_null());
        assert!(json.pointer("/0/geolocation").unwrap().is_null());
    }

    async fn unchecked_config(path: PathBuf) -> Arc<Config> {
        let mut config = test_config(|raw| {
            raw.checking.check_url = None;
            raw.output.sort_by_speed = false;
            raw.scraping.http.enabled = true;
            raw.scraping.socks4.enabled = false;
            raw.scraping.socks5.enabled = false;
        })
        .await;
        config.output.path = path;
        Arc::new(config)
    }

    #[tokio::test]
    async fn saving_replaces_the_previous_output() {
        let directory = temp_directory("replace");
        let stale = directory.join("proxies").join("socks4.txt");
        std::fs::create_dir_all(directory.join("proxies")).unwrap();
        std::fs::write(&stale, "stale").unwrap();
        std::fs::write(directory.join("proxies.json"), "stale").unwrap();

        let config = unchecked_config(directory.clone()).await;
        save_proxies(config, vec![proxy("1.1.1.1", 80)]).await.unwrap();

        assert!(!stale.exists());
        drop(stale);
        assert_eq!(
            std::fs::read_to_string(directory.join("proxies/all.txt")).unwrap(),
            "http://1.1.1.1:80"
        );
        assert_eq!(
            std::fs::read_to_string(directory.join("proxies/http.txt")).unwrap(),
            "1.1.1.1:80"
        );
        for name in ["proxies.json", "proxies_pretty.json"] {
            let json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(directory.join(name)).unwrap())
                    .unwrap();
            assert_eq!(json.pointer("/0/host").unwrap(), "1.1.1.1");
            assert!(json.pointer("/0/timeout").unwrap().is_null());
            assert!(json.pointer("/0/exit_ip").unwrap().is_null());
        }

        let leftovers = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_reader_holding_the_output_open_does_not_fail_the_save() {
        use std::os::windows::fs::OpenOptionsExt as _;

        const FILE_SHARE_READ_WRITE: u32 = 1 | 2;

        let directory = temp_directory("held");
        let path = directory.join("proxies.json");
        std::fs::write(&path, "stale").unwrap();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .open(&path)
            .unwrap();

        let config = unchecked_config(directory.clone()).await;
        save_proxies(config, vec![proxy("1.1.1.1", 80)]).await.unwrap();
        drop(reader);

        assert!(std::fs::read_to_string(&path).unwrap().contains("1.1.1.1"));
        drop(path);
        assert!(!directory.join("proxies.json.tmp").exists());

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_held_file_leaves_the_previous_directory_whole() {
        use std::os::windows::fs::OpenOptionsExt as _;

        const FILE_SHARE_READ: u32 = 1;

        let directory = temp_directory("whole");
        let proxies = directory.join("proxies");
        std::fs::create_dir_all(&proxies).unwrap();
        std::fs::write(proxies.join("all.txt"), "old").unwrap();
        std::fs::write(proxies.join("http.txt"), "old").unwrap();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(proxies.join("http.txt"))
            .unwrap();

        let config = unchecked_config(directory.clone()).await;
        let result = save_proxies(config, vec![proxy("1.1.1.1", 80)]).await;
        drop(reader);

        drop(result.unwrap_err());
        for name in ["all.txt", "http.txt"] {
            assert_eq!(std::fs::read_to_string(proxies.join(name)).unwrap(), "old");
        }
        drop(proxies);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn one_failed_commit_does_not_hold_back_the_others() {
        let directory = temp_directory("partial");
        std::fs::create_dir_all(directory.join("proxies.json/taken")).unwrap();

        let config = unchecked_config(directory.clone()).await;
        let result = save_proxies(config, vec![proxy("1.1.1.1", 80)]).await;

        drop(result.unwrap_err());
        assert!(directory.join("proxies_pretty.json").is_file());
        assert_eq!(
            std::fs::read_to_string(directory.join("proxies/all.txt")).unwrap(),
            "http://1.1.1.1:80"
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_failed_commit_puts_the_previous_directory_back() {
        let directory = temp_directory("restore");
        let proxies = directory.join("proxies");
        std::fs::create_dir_all(&proxies).unwrap();
        std::fs::write(proxies.join("all.txt"), "old").unwrap();

        let result = commit_directory(&directory.join("missing"), &proxies).await;

        drop(result.unwrap_err());
        assert_eq!(std::fs::read_to_string(proxies.join("all.txt")).unwrap(), "old");
        drop(proxies);
        assert!(!directory.join("proxies.old").exists());

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_commit_cut_short_keeps_what_it_moved_aside() {
        let directory = temp_directory("cut-short");
        let proxies = directory.join("proxies");
        let staged = directory.join("proxies.tmp");
        let previous = directory.join("proxies.old");
        let aside = previous.join("1");
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::write(aside.join("all.txt"), "old").unwrap();

        let result = commit_directory(&staged, &proxies).await;

        drop(result.unwrap_err());
        assert_eq!(std::fs::read_to_string(aside.join("all.txt")).unwrap(), "old");
        drop(aside);

        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("all.txt"), "new").unwrap();
        commit_directory(&staged, &proxies).await.unwrap();
        drop(staged);

        assert_eq!(std::fs::read_to_string(proxies.join("all.txt")).unwrap(), "new");
        drop(proxies);
        assert!(!previous.exists());
        drop(previous);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_file_where_the_directory_goes_is_replaced_and_cleared() {
        let directory = temp_directory("file-in-the-way");
        let proxies = directory.join("proxies");
        let staged = directory.join("proxies.tmp");
        std::fs::write(&proxies, "not a directory").unwrap();
        std::fs::create_dir_all(&staged).unwrap();

        commit_directory(&staged, &proxies).await.unwrap();
        drop(staged);

        assert!(proxies.is_dir());
        drop(proxies);
        assert!(!directory.join("proxies.old").exists());

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_backup_beside_the_output_is_left_alone() {
        let directory = temp_directory("backup");
        let proxies = directory.join("proxies");
        let staged = directory.join("proxies.tmp");
        let backup = directory.join("proxies.old1");
        std::fs::create_dir_all(&proxies).unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join("mine.txt"), "mine").unwrap();

        commit_directory(&staged, &proxies).await.unwrap();
        drop(staged);
        drop(proxies);

        assert!(backup.join("mine.txt").is_file());
        drop(backup);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dangling_link_where_the_directory_goes_is_replaced() {
        let directory = temp_directory("dangling");
        let proxies = directory.join("proxies");
        let staged = directory.join("proxies.tmp");
        std::os::unix::fs::symlink(directory.join("gone"), &proxies).unwrap();
        std::fs::create_dir_all(&staged).unwrap();

        commit_directory(&staged, &proxies).await.unwrap();
        drop(staged);

        assert!(proxies.is_dir());
        drop(proxies);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn every_failed_commit_is_reported() {
        let directory = temp_directory("every-failure");
        std::fs::create_dir_all(directory.join("proxies.json/taken")).unwrap();
        std::fs::create_dir_all(directory.join("proxies_pretty.json/taken")).unwrap();

        let config = unchecked_config(directory.clone()).await;
        let error = save_proxies(config, vec![proxy("1.1.1.1", 80)]).await.unwrap_err().to_string();

        assert!(error.contains("proxies.json.tmp"), "{error}");
        assert!(error.contains("proxies_pretty.json.tmp"), "{error}");
        drop(error);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_held_previous_directory_does_not_fail_the_next_saves() {
        use std::os::windows::fs::OpenOptionsExt as _;

        const FILE_SHARE_READ: u32 = 1;

        let directory = temp_directory("held-old");
        let proxies = directory.join("proxies");
        let previous = directory.join("proxies.old");
        let held = previous.join("1");
        std::fs::create_dir_all(&proxies).unwrap();
        std::fs::create_dir_all(&held).unwrap();
        std::fs::write(proxies.join("all.txt"), "old").unwrap();
        std::fs::write(held.join("all.txt"), "older").unwrap();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(held.join("all.txt"))
            .unwrap();
        drop(held);

        let config = unchecked_config(directory.clone()).await;
        save_proxies(Arc::clone(&config), vec![proxy("1.1.1.1", 80)]).await.unwrap();
        save_proxies(Arc::clone(&config), vec![proxy("2.2.2.2", 80)]).await.unwrap();
        assert_eq!(std::fs::read_to_string(proxies.join("all.txt")).unwrap(), "http://2.2.2.2:80");
        drop(proxies);
        assert_eq!(std::fs::read_dir(&previous).unwrap().count(), 1);

        drop(reader);
        save_proxies(config, vec![proxy("3.3.3.3", 80)]).await.unwrap();
        assert!(!previous.exists());
        drop(previous);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn failed_staging_keeps_the_previous_output() {
        let directory = temp_directory("keep");
        std::fs::create_dir_all(directory.join("proxies")).unwrap();
        std::fs::write(directory.join("proxies/all.txt"), "old").unwrap();
        std::fs::write(directory.join("proxies.json"), "old").unwrap();
        std::fs::create_dir_all(directory.join("proxies.json.tmp")).unwrap();

        let config = unchecked_config(directory.clone()).await;
        let result = save_proxies(config, vec![proxy("1.1.1.1", 80)]).await;

        drop(result.unwrap_err());
        for path in ["proxies.json", "proxies/all.txt"] {
            assert_eq!(std::fs::read_to_string(directory.join(path)).unwrap(), "old");
        }

        // Failing staging leaves the other format's task still writing here.
        drop(std::fs::remove_dir_all(directory));
    }

    async fn config_in(
        path: PathBuf,
        edit: impl FnOnce(&mut crate::raw_config::RawConfig),
    ) -> Arc<Config> {
        let mut config = test_config(edit).await;
        config.output.path = path;
        Arc::new(config)
    }

    fn proxies_on_ports(count: u16) -> Vec<Proxy> {
        (1..=count).map(|port| proxy("255.255.255.255", port)).collect()
    }

    #[test]
    fn speed_ties_end_on_the_credentials() {
        let latency = Duration::from_secs(1);
        let mut with_auth = proxy("1.1.1.1", 80);
        with_auth.auth = Some(Box::new(ProxyAuth {
            username: CompactString::const_new("user"),
            password: CompactString::const_new("pass"),
        }));
        let mut proxies = [checked(with_auth, latency), checked(proxy("1.1.1.1", 80), latency)];
        proxies.sort_unstable_by(compare_speed);

        let order: Vec<_> = proxies.iter().map(|p| p.proxy.to_compact_string(false)).collect();
        assert_eq!(order, ["1.1.1.1:80", "user:pass@1.1.1.1:80"]);
    }

    fn exit_at(exit_ip: Ipv4Addr) -> [CheckedProxy; 1] {
        [CheckedProxy { exit_ip: Some(exit_ip), ..checked(proxy("1.1.1.1", 80), Duration::ZERO) }]
    }

    #[tokio::test]
    async fn geolocation_names_are_kept_in_english_only() {
        let _cache = cache::take().await;
        let path = cache::database_path(ipdb::DbType::Geo).await;
        std::fs::write(path, cache::city_database()).unwrap();
        let geo = Some(Arc::new(ipdb::DbType::Geo.open_mmap().await.unwrap()));

        let proxies = exit_at(Ipv4Addr::new(5, 6, 7, 8));
        let list = ProxyListJson { proxies: &proxies, ip_dbs: &IpDbs { asn: None, geo } };
        let json = serde_json::to_value(&list).unwrap();

        assert_eq!(
            json.pointer("/0/geolocation").unwrap(),
            &serde_json::json!({
                "city": { "names": { "en": "Munich" } },
                "subdivisions": [{ "names": { "en": "Bavaria" } }],
            })
        );
    }

    #[tokio::test]
    async fn a_record_that_does_not_decode_costs_only_its_own_data() {
        let _cache = cache::take().await;
        let path = cache::database_path(ipdb::DbType::Asn).await;
        std::fs::write(path, cache::damaged_database()).unwrap();
        let asn_db = Arc::new(ipdb::DbType::Asn.open_mmap().await.unwrap());
        let logs = capture_logs();

        let address = IpAddr::V4(Ipv4Addr::new(5, 6, 7, 8));
        assert!(lookup::<maxminddb::geoip2::Asn<'_>>(&asn_db, address).is_none());
        let text = logs.text();
        assert!(text.contains("failed to look up 5.6.7.8 in IP database: "), "{text}");

        let proxies = exit_at(Ipv4Addr::new(5, 6, 7, 8));
        let list =
            ProxyListJson { proxies: &proxies, ip_dbs: &IpDbs { asn: Some(asn_db), geo: None } };
        let json = serde_json::to_value(&list).unwrap();
        assert!(json.pointer("/0/asn").unwrap().is_null());
        assert_eq!(json.pointer("/0/exit_ip").unwrap(), "5.6.7.8");
    }

    #[tokio::test]
    async fn missing_databases_only_leave_their_data_out() {
        let _cache = cache::take().await;
        let logs = capture_logs();
        let directory = temp_directory("missing-databases");
        let config = config_in(directory.clone(), |raw| {
            raw.output.txt.enabled = false;
        })
        .await;

        let proxies = exit_at(Ipv4Addr::new(5, 6, 7, 8)).into();
        save_proxies(config, proxies).await.unwrap();

        let text = logs.text();
        drop(logs);
        for name in ["ASN", "geolocation"] {
            assert!(
                text.contains(&format!("{name} data will be missing from the output: ")),
                "{text}"
            );
        }
        drop(text);
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(directory.join("proxies.json")).unwrap())
                .unwrap();
        assert_eq!(json.pointer("/0/exit_ip").unwrap(), "5.6.7.8");
        assert!(json.pointer("/0/asn").unwrap().is_null());
        drop(json);
        assert!(!directory.join("proxies").exists());

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn without_json_output_only_the_lists_are_saved() {
        let directory = temp_directory("lists-only");
        let config = config_in(directory.clone(), |raw| raw.output.json.enabled = false).await;

        save_proxies(config, vec![proxy("1.1.1.1", 80)]).await.unwrap();

        for (name, expected) in [
            ("all.txt", "http://1.1.1.1:80"),
            ("http.txt", "1.1.1.1:80"),
            ("socks4.txt", ""),
            ("socks5.txt", ""),
        ] {
            let path = directory.join("proxies").join(name);
            assert_eq!(std::fs::read_to_string(path).unwrap(), expected);
        }
        assert!(!directory.join("proxies.json").exists());

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_long_list_is_written_whole() {
        let directory = temp_directory("long-list");
        let path = directory.join("list.txt");
        let proxies = proxies_on_ports(10_000);

        let mut buf = String::new();
        write_proxy_list_to_file(&path, &proxies, false, &mut buf).unwrap();
        assert_eq!(buf, "");
        drop(buf);

        let expected =
            proxies.iter().map(|p| p.to_compact_string(false)).collect::<Vec<_>>().join("\n");
        drop(proxies);
        assert!(expected.len() > WRITE_BUFFER_BYTES);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        drop(expected);
        drop(path);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_list_file_that_cannot_be_created_is_an_error() {
        let directory = temp_directory("list-nowhere");
        let path = directory.join("missing").join("list.txt");

        let error = write_proxy_list_to_file(&path, [], true, &mut String::new()).unwrap_err();
        drop(path);

        assert!(error.to_string().starts_with("failed to create file: "), "{error}");
        drop(error);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_file_where_the_lists_are_staged_fails_the_save() {
        let directory = temp_directory("staged-file");
        std::fs::write(directory.join("proxies.tmp"), "in the way").unwrap();
        let config = config_in(directory.clone(), |raw| raw.output.json.enabled = false).await;

        let error = save_proxies(config, vec![proxy("1.1.1.1", 80)]).await.unwrap_err();

        assert!(error.to_string().starts_with("failed to remove directory: "), "{error}");
        drop(error);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_file_where_the_previous_output_goes_fails_only_the_commit() {
        let directory = temp_directory("previous-file");
        let proxies = directory.join("proxies");
        let staged = directory.join("proxies.tmp");
        std::fs::create_dir_all(&proxies).unwrap();
        std::fs::write(proxies.join("all.txt"), "old").unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(directory.join("proxies.old"), "in the way").unwrap();

        let error = commit_directory(&staged, &proxies).await.unwrap_err();

        assert!(error.to_string().starts_with("failed to create directory: "), "{error}");
        drop(error);
        assert_eq!(std::fs::read_to_string(proxies.join("all.txt")).unwrap(), "old");
        drop(proxies);
        assert!(staged.is_dir());
        drop(staged);
        std::fs::remove_dir_all(directory).unwrap();
    }

    // Only Linux has a device that is always full.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_full_disk_fails_the_save() {
        let directory = temp_directory("full-disk");
        std::os::unix::fs::symlink("/dev/full", directory.join("proxies.json.tmp")).unwrap();
        let config = config_in(directory.clone(), |raw| {
            raw.output.txt.enabled = false;
            raw.output.json.include_asn = false;
            raw.output.json.include_geolocation = false;
        })
        .await;

        // Enough to fill the write buffer before the end.
        let error = save_proxies(config, proxies_on_ports(2_000)).await.unwrap_err();

        assert!(error.to_string().starts_with("failed to write to file: "), "{error}");
        drop(error);
        assert!(!directory.join("proxies.json").exists());

        let error = write_proxy_list_to_file(
            std::path::Path::new("/dev/full"),
            &proxies_on_ports(1),
            true,
            &mut String::new(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "failed to write to file: /dev/full");
        drop(error);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    fn set_mode(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_rename_falls_back_on_copying() {
        let directory = temp_directory("refused-rename");
        let staging = directory.join("staging");
        let output = directory.join("output");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        let from = staging.join("proxies.json.tmp");
        let to = output.join("proxies.json");
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();

        set_mode(&output, 0o555);
        super::commit_file(&from, &to).await.unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
        assert!(!from.exists());

        std::fs::write(&from, "newer").unwrap();
        set_mode(&to, 0o444);
        let error = super::commit_file(&from, &to).await.unwrap_err();
        assert!(error.to_string().starts_with("failed to copy "), "{error}");
        drop(error);
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
        set_mode(&to, 0o644);
        set_mode(&output, 0o755);
        drop(output);

        set_mode(&staging, 0o555);
        let error = super::commit_file(&from, &to).await.unwrap_err();
        drop(from);
        assert!(error.to_string().starts_with("failed to remove file: "), "{error}");
        drop(error);
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "newer");
        drop(to);
        set_mode(&staging, 0o755);
        drop(staging);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_previous_output_that_cannot_be_cleared_fails_only_the_commit() {
        let logs = capture_logs();
        let directory = temp_directory("uncleared");
        let proxies = directory.join("proxies");
        let staged = directory.join("proxies.tmp");
        let previous = directory.join("proxies.old");
        std::fs::create_dir_all(&proxies).unwrap();
        std::fs::write(proxies.join("all.txt"), "old").unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::create_dir_all(&previous).unwrap();
        std::fs::write(previous.join("held.txt"), "older").unwrap();
        set_mode(&previous, 0o555);

        let error = commit_directory(&staged, &proxies).await.unwrap_err();

        set_mode(&previous, 0o755);
        drop(previous);
        assert!(error.to_string().starts_with("failed to rename "), "{error}");
        drop(error);
        let text = logs.text();
        drop(logs);
        assert!(text.contains("failed to remove file: "), "{text}");
        assert!(text.contains("held.txt"), "{text}");
        drop(text);
        assert_eq!(std::fs::read_to_string(proxies.join("all.txt")).unwrap(), "old");
        drop(proxies);
        assert!(staged.is_dir());
        drop(staged);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_output_directory_that_cannot_be_written_fails_the_save() {
        let directory = temp_directory("read-only-output");
        let config = config_in(directory.clone(), |raw| raw.output.json.enabled = false).await;
        set_mode(&directory, 0o555);

        let error = save_proxies(config, vec![proxy("1.1.1.1", 80)]).await.unwrap_err();

        set_mode(&directory, 0o755);
        assert!(error.to_string().starts_with("failed to create directory: "), "{error}");
        drop(error);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
