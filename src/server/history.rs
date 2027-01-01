//! Which proxies of the sources are worth a check.
//!
//! Most of what public lists have is dead and stays dead: over four days three
//! out of four proxies never worked once. The others work now and then, and one
//! that did within a day is likely to again.

use std::{hash::BuildHasher as _, time::Duration};

use tokio::time::Instant;

use crate::{HashMap, proxy::Proxy};

// How long a proxy that worked is checked every time.
const GOOD_FOR: Duration = Duration::from_hours(24);
// As many chances any other one gets in a row.
const MAX_FAILURES: u8 = 3;
// After that it's checked about every sixth time.
const CHECK_ONE_IN: u8 = 6;

#[derive(Clone, Copy, Default)]
struct Record {
    failures: u8,
    worked: Option<Instant>,
}

/// Keeps a hash in place of each proxy, as there are many.
#[derive(Default)]
pub struct History {
    records: HashMap<u64, Record>,
}

impl History {
    fn key(&self, proxy: &Proxy) -> u64 {
        self.records.hasher().hash_one(proxy)
    }

    /// Takes out and returns the proxies that aren't due for a check, and forgets
    /// those the sources no longer have. Each one left counts as failed until
    /// `worked` says otherwise.
    pub fn pass_over(&mut self, proxies: &mut Vec<Proxy>) -> Vec<Proxy> {
        let now = Instant::now();
        let mut records = HashMap::with_capacity_and_hasher(proxies.len(), *self.records.hasher());
        let passed_over = proxies
            .extract_if(.., |proxy| {
                let key = self.key(proxy);
                let mut record = self.records.get(&key).copied().unwrap_or_default();
                let worked_lately =
                    record.worked.is_some_and(|worked| now.duration_since(worked) < GOOD_FOR);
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
        let record = Record { failures: 0, worked: Some(Instant::now()) };
        self.records.insert(self.key(proxy), record);
    }

    /// For when the failures say nothing about the proxies.
    pub fn clear(&mut self) {
        self.records.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::advance;

    use super::{GOOD_FOR, History, MAX_FAILURES};
    use crate::proxy::{Proxy, ProxyType};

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

    #[tokio::test(start_paused = true)]
    async fn proxies_that_keep_failing_are_checked_less_often() {
        let mut history = History::default();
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

    #[tokio::test(start_paused = true)]
    async fn a_proxy_that_worked_is_checked_every_time_for_a_day() {
        let mut history = History::default();
        for proxy in proxies(0..1_000) {
            history.worked(&proxy);
        }
        for _ in 0..10_u8 {
            assert_eq!(go_through(&mut history, 0..1_000), (1_000, 0));
        }
        advance(GOOD_FOR.saturating_add(Duration::from_secs(1))).await;
        assert_ne!(go_through(&mut history, 0..1_000).1, 0);
    }

    #[test]
    fn what_the_sources_dropped_or_an_outage_hid_starts_over() {
        let mut history = History::default();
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
}
