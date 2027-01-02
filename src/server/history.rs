//! Which proxies of the sources are worth a check.
//!
//! Most of what public lists have is dead and stays dead: over four days three
//! out of four proxies never worked once. The others work now and then, and one
//! that did within a day is likely to again.

use std::{
    hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher},
    io,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use color_eyre::eyre::WrapErr as _;

use crate::{
    HashMap, config::CheckingConfig, ipdb::get_cache_path, proxy::Proxy, utils::pretty_error,
};

// How long a proxy that worked is checked every time.
const GOOD_FOR: Duration = Duration::from_hours(24);
// As many chances any other one gets in a row.
const MAX_FAILURES: u8 = 3;
// After that it's checked about every sixth time.
const CHECK_ONE_IN: u8 = 6;

#[derive(Clone, Copy, Default, serde::Deserialize, serde::Serialize)]
struct Record {
    failures: u8,
    worked: Option<SystemTime>,
}

// The same in every run, unlike the hashes of a map.
fn hash(value: impl std::hash::Hash) -> u64 {
    BuildHasherDefault::<DefaultHasher>::default().hash_one(value)
}

async fn file_path() -> crate::Result<PathBuf> {
    Ok(get_cache_path().await?.join("server_history.json"))
}

/// Keeps a hash in place of each proxy, as there are many.
pub struct History {
    records: HashMap<u64, Record>,
    // A proxy that failed one check may well pass another.
    check: u64,
}

impl History {
    pub fn new(checking: &CheckingConfig) -> Self {
        let check = hash((&checking.check_url, checking.timeout, checking.connect_timeout));
        Self { records: HashMap::default(), check }
    }

    /// Goes on from where the last run was.
    pub async fn load(checking: &CheckingConfig) -> Self {
        let mut history = Self::new(checking);
        let read = async {
            match tokio::fs::read(file_path().await?).await {
                Ok(json) => history.restore(&json),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            }
        };
        if let Err(e) = read.await {
            tracing::warn!("failed to read which proxies kept failing: {}", pretty_error(&e));
        }
        history
    }

    fn restore(&mut self, json: &[u8]) -> crate::Result<()> {
        self.records = serde_json::from_slice(json)?;
        Ok(())
    }

    pub fn to_json(&self) -> crate::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&self.records)?)
    }

    fn key(&self, proxy: &Proxy) -> u64 {
        hash((self.check, proxy))
    }

    /// Takes out and returns the proxies that aren't due for a check, and forgets
    /// those the sources no longer have. Each one left counts as failed until
    /// `worked` says otherwise.
    pub fn pass_over(&mut self, proxies: &mut Vec<Proxy>) -> Vec<Proxy> {
        let now = SystemTime::now();
        let mut records = HashMap::with_capacity_and_hasher(proxies.len(), *self.records.hasher());
        let passed_over = proxies
            .extract_if(.., |proxy| {
                let key = self.key(proxy);
                let mut record = self.records.get(&key).copied().unwrap_or_default();
                // The clock may have been set back since.
                let worked_lately = record.worked.is_some_and(|worked| {
                    now.duration_since(worked).unwrap_or_default() < GOOD_FOR
                });
                let is_due = worked_lately
                    || record.failures < MAX_FAILURES
                    || fastrand::u8(..CHECK_ONE_IN) == 0;
                if is_due {
                    record.failures = record.failures.saturating_add(1);
                }
                records.insert(key, record);
                !is_due
            })
            .collect();
        self.records = records;
        passed_over
    }

    pub fn worked(&mut self, proxy: &Proxy) {
        let record = Record { failures: 0, worked: Some(SystemTime::now()) };
        self.records.insert(self.key(proxy), record);
    }

    /// For when the failures say nothing about the proxies.
    pub fn clear(&mut self) {
        self.records.clear();
    }
}

pub async fn save(json: Vec<u8>) -> crate::Result<()> {
    let path = file_path().await?;
    let tmp_path = path.with_extension("json.tmp");
    tokio::fs::write(&tmp_path, json)
        .await
        .wrap_err_with(|| format!("failed to write to file: {}", tmp_path.display()))?;
    tokio::fs::rename(&tmp_path, &path)
        .await
        .wrap_err_with(|| format!("failed to rename {} to {}", tmp_path.display(), path.display()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{GOOD_FOR, History, MAX_FAILURES};
    use crate::{
        config::tests::test_config,
        proxy::{Proxy, ProxyType},
    };

    async fn history() -> History {
        History::new(&test_config(|_| {}).await.checking)
    }

    fn proxies(ports: std::ops::Range<u16>) -> Vec<Proxy> {
        let host = compact_str::CompactString::const_new("192.0.2.1");
        ports
            .map(|port| Proxy { protocol: ProxyType::Http, host: host.clone(), port, auth: None })
            .collect()
    }

    // How many of them are checked, and how many are passed over.
    fn go_through(history: &mut History, ports: std::ops::Range<u16>) -> (usize, usize) {
        let mut due = proxies(ports);
        let passed_over = history.pass_over(&mut due).len();
        (due.len(), passed_over)
    }

    #[tokio::test]
    async fn proxies_that_keep_failing_are_checked_less_often() {
        let mut history = history().await;
        for _ in 0..MAX_FAILURES {
            assert_eq!(go_through(&mut history, 0..6_000), (6_000, 0));
        }
        let (due, passed_over) = go_through(&mut history, 0..6_000);
        assert_eq!(due.saturating_add(passed_over), 6_000);
        assert!((700..1_300).contains(&due), "{due}");

        // A new one among them isn't taken for one of them.
        let (with_new, _) = go_through(&mut history, 0..7_000);
        assert!((1_700..2_300).contains(&with_new), "{with_new}");
    }

    #[tokio::test]
    async fn a_proxy_that_worked_is_checked_every_time_for_a_day() {
        let mut history = history().await;
        for proxy in proxies(0..1_000) {
            history.worked(&proxy);
        }
        for _ in 0..10_u8 {
            assert_eq!(go_through(&mut history, 0..1_000), (1_000, 0));
        }
        for record in history.records.values_mut() {
            record.worked = record.worked.and_then(|worked| worked.checked_sub(GOOD_FOR));
        }
        assert_ne!(go_through(&mut history, 0..1_000).1, 0);
    }

    #[tokio::test]
    async fn what_the_sources_dropped_or_an_outage_hid_starts_over() {
        let mut history = history().await;
        let forget: [fn(&mut History); 2] =
            [|history| drop(history.pass_over(&mut Vec::new())), History::clear];
        for forget in forget {
            for _ in 0..10_u8 {
                go_through(&mut history, 0..1_000);
            }
            forget(&mut history);
            assert_eq!(go_through(&mut history, 0..1_000), (1_000, 0));
        }
    }

    #[tokio::test]
    async fn a_restart_goes_on_from_there_if_the_check_is_the_same() {
        let mut first = history().await;
        for _ in 0..MAX_FAILURES {
            go_through(&mut first, 0..1_000);
        }
        for proxy in proxies(0..500) {
            first.worked(&proxy);
        }
        let saved = first.to_json().unwrap();

        let mut second = history().await;
        second.restore(&saved).unwrap();
        assert_eq!(go_through(&mut second, 0..500), (500, 0));
        second.restore(&saved).unwrap();
        assert!(go_through(&mut second, 500..1_000).1 > 300);

        let patient = test_config(|raw| raw.checking.timeout = Duration::from_secs(99)).await;
        let mut other = History::new(&patient.checking);
        other.restore(&saved).unwrap();
        assert_eq!(go_through(&mut other, 0..1_000), (1_000, 0));
    }
}
