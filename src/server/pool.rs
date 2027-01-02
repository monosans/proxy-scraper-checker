//! The working proxies, and how well each of them has been working.
//!
//! A free proxy isn't simply alive or dead: most work now and then, and one that
//! has just passed a check fails the next one more often than not. A few work
//! nearly always. So every result moves the reliability of a proxy, which
//! decides how often it is given out and when it is dropped.

use std::{
    cmp::Ordering,
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::Duration,
};

use tokio::{sync::Notify, time::Instant};

use super::filter::{Country, Filter};
use crate::{
    HashMap,
    ipdb::IpDbs,
    output::ProxyRecord,
    proxy::{CheckedProxy, PerProxyType, Proxy},
};

// How much the last result weighs against all the ones before it.
const LEARNING_RATE: f64 = 0.2;
// How often a proxy that passed its first check passes the next ones.
pub const NEW_PROXY_RELIABILITY: f64 = 0.3;
// Three failures in a row for a new proxy, nine for one that never failed.
const MIN_RELIABILITY: f64 = 0.16;

// The more is known about a proxy, the less often it's checked.
const MIN_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const MAX_CHECK_INTERVAL: Duration = Duration::from_mins(10);
// A failure is no news from a proxy worse than this. A better one may have died,
// and clients are getting it.
const GOOD_RELIABILITY: f64 = 0.5;

// What a failed try costs, next to the latency of the one that works.
const FAILURE_COST_SECONDS: f64 = 5.0;

// The best quarter is given out in turn, or this many if the quarter is smaller.
const ROTATION_ONE_IN: usize = 4;
const MIN_ROTATION: usize = 10;

// Checks that all fail are put down to our own network once it's less likely
// than this to be the proxies.
const OUTAGE_CHANCE: f64 = 1.0e-6;
// Nothing is certain to work, whatever it did so far.
const MAX_CERTAINTY: f64 = 0.95;

struct Entry {
    latency: Duration,
    exit_ip: Option<Ipv4Addr>,
    country: Option<Country>,
    reliability: f64,
    last_worked: Instant,
    // It failed too often to be given out or checked any more, and is only kept
    // for having worked recently.
    dropped: bool,
    // How many successes there had been, with any proxy, when this one started
    // to fail.
    failing_since: Option<u64>,
    // It failed a client, and only a check can tell whose fault that was.
    doubted: bool,
    // The turn it was last given out in.
    last_turn: u64,
    check_interval: Duration,
    next_check: Instant,
}

// The time a client can expect to spend until the proxy works.
const fn cost(latency: Duration, reliability: f64) -> f64 {
    let tries_wasted = 1.0_f64.algebraic_sub(reliability).algebraic_div(reliability);
    tries_wasted.mul_add(FAILURE_COST_SECONDS, latency.as_secs_f64())
}

impl Entry {
    const fn cost(&self) -> f64 {
        if self.doubted { f64::INFINITY } else { cost(self.latency, self.reliability) }
    }

    fn learn(&mut self, worked: bool, successes: u64) {
        let target = if worked { 1.0_f64 } else { 0.0_f64 };
        self.reliability += target.algebraic_sub(self.reliability).algebraic_mul(LEARNING_RATE);
        self.doubted = false;
        self.failing_since = if worked {
            self.last_worked = Instant::now();
            None
        } else {
            Some(self.failing_since.unwrap_or(successes))
        };
    }

    fn check_after(&mut self, delay: Duration, now: Instant) {
        // Spread out, so that proxies found together aren't checked together.
        let jitter = 0.5_f64.mul_add(fastrand::f64(), 0.75_f64);
        self.next_check = now.checked_add(delay.mul_f64(jitter)).unwrap_or(now);
    }
}

struct State {
    entries: HashMap<Arc<Proxy>, Entry>,
    turn: u64,
    // How many times a proxy worked, whichever it was.
    successes: u64,
    ip_dbs: IpDbs,
    // How likely the proxies are to have failed this many times in a row on
    // their own. Any that works starts the row over.
    failing_chance: f64,
    offline: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            entries: HashMap::default(),
            turn: 0,
            successes: 0,
            ip_dbs: IpDbs::default(),
            failing_chance: 1.0,
            offline: false,
        }
    }
}

impl State {
    fn active(&self) -> impl Iterator<Item = (&Arc<Proxy>, &Entry)> {
        self.entries.iter().filter(|(_, entry)| !entry.dropped)
    }

    fn get_mut(&mut self, proxy: &Proxy) -> Option<&mut Entry> {
        self.entries.get_mut(proxy).filter(|entry| !entry.dropped)
    }

    fn went_offline(&mut self) {
        if !self.offline {
            self.offline = true;
            tracing::warn!(
                "Every proxy fails, so this computer is probably offline. Keeping them until one \
                 works again"
            );
        }
    }

    fn went_online(&mut self) {
        self.successes = self.successes.saturating_add(1);
        self.failing_chance = 1.0_f64;
        if self.offline {
            self.offline = false;
            tracing::info!("Proxies answer again");
        }
    }

    fn country_of(&self, exit_ip: Option<Ipv4Addr>) -> Option<Country> {
        let entry = self.ip_dbs.geo.as_ref()?.lookup(IpAddr::V4(exit_ip?)).ok()?;
        entry.decode_path::<&str>(&maxminddb::path!["country", "iso_code"]).ok()??.parse().ok()
    }
}

/// What a check found out: the latency and the exit IP of a proxy that works.
pub type CheckResult = Option<(Duration, Option<Ipv4Addr>)>;

/// A copy of what is known about a proxy.
pub struct PooledProxy {
    pub proxy: Arc<Proxy>,
    pub latency: Duration,
    pub exit_ip: Option<Ipv4Addr>,
    #[cfg(feature = "tui")]
    pub country: Option<Country>,
    pub reliability: f64,
}

impl PooledProxy {
    fn new(proxy: &Arc<Proxy>, entry: &Entry) -> Self {
        Self {
            proxy: Arc::clone(proxy),
            latency: entry.latency,
            exit_ip: entry.exit_ip,
            #[cfg(feature = "tui")]
            country: entry.country,
            reliability: entry.reliability,
        }
    }
}

impl ProxyRecord for PooledProxy {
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
        Some(
            Duration::try_from_secs_f64(cost(self.latency, self.reliability))
                .unwrap_or(Duration::MAX),
        )
    }

    fn reliability(&self) -> Option<f64> {
        Some(self.reliability)
    }
}

#[derive(Default)]
pub struct Pool {
    state: parking_lot::Mutex<State>,
    check_sooner: Notify,
}

impl Pool {
    pub fn len(&self) -> usize {
        self.state.lock().active().count()
    }

    pub fn contains(&self, proxy: &Proxy) -> bool {
        self.state.lock().get_mut(proxy).is_some()
    }

    pub fn is_offline(&self) -> bool {
        self.state.lock().offline
    }

    pub fn count_by_protocol(&self) -> PerProxyType<usize> {
        let mut counts = PerProxyType::<usize>::default();
        for (proxy, _) in self.state.lock().active() {
            let count = counts.get_mut(proxy.protocol);
            *count = count.saturating_add(1);
        }
        counts
    }

    /// The most common ones first.
    #[cfg(feature = "tui")]
    pub fn count_by_country(&self) -> Vec<(Country, usize)> {
        let mut counts = std::collections::BTreeMap::<Country, usize>::new();
        for country in self.state.lock().active().filter_map(|(_, entry)| entry.country) {
            let count = counts.entry(country).or_default();
            *count = count.saturating_add(1);
        }
        let mut counts: Vec<_> = counts.into_iter().collect();
        counts.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
        counts
    }

    /// Takes in a proxy that has just passed a check.
    pub fn add(&self, checked: CheckedProxy) {
        let CheckedProxy { proxy, latency, exit_ip } = checked;
        let now = Instant::now();
        let mut state = self.state.lock();
        let mut entry = Entry {
            latency,
            exit_ip,
            country: state.country_of(exit_ip),
            reliability: NEW_PROXY_RELIABILITY,
            last_worked: now,
            dropped: false,
            failing_since: None,
            doubted: false,
            last_turn: 0,
            check_interval: MIN_CHECK_INTERVAL,
            next_check: now,
        };
        entry.check_after(MIN_CHECK_INTERVAL, now);
        if state.get_mut(&proxy).is_none() {
            state.entries.insert(Arc::new(proxy), entry);
        }
        state.went_online();
        drop(state);
        self.check_sooner.notify_one();
    }

    /// Everything that matches, the best first.
    pub fn list(&self, filter: &Filter) -> Vec<PooledProxy> {
        let state = self.state.lock();
        let mut matching: Vec<_> = matching(&state, filter).collect();
        matching.sort_unstable_by(|(_, a), (_, b)| compare_cost(a, b));
        let list =
            matching.into_iter().map(|(proxy, entry)| PooledProxy::new(proxy, entry)).collect();
        drop(state);
        list
    }

    /// Every proxy that worked within this time, the dropped ones included.
    /// Forgets those dropped before.
    pub fn take_recent(&self, within: Duration) -> Vec<PooledProxy> {
        let now = Instant::now();
        let is_recent = |entry: &Entry| now.duration_since(entry.last_worked) <= within;
        let mut state = self.state.lock();
        state.entries.retain(|_, entry| !entry.dropped || is_recent(entry));
        let recent = state
            .entries
            .iter()
            .filter(|(_, entry)| is_recent(entry))
            .map(|(proxy, entry)| PooledProxy::new(proxy, entry))
            .collect();
        drop(state);
        recent
    }

    pub fn has(&self, filter: &Filter) -> bool {
        matching(&self.state.lock(), filter).next().is_some()
    }

    /// This very proxy, if it's still here and matches.
    pub fn get(&self, proxy: &Arc<Proxy>, filter: &Filter) -> Option<PooledProxy> {
        let state = self.state.lock();
        let found = state
            .entries
            .get(proxy)
            .filter(|entry| !entry.dropped)
            .filter(|entry| filter.allows(proxy.protocol, entry.country, entry.latency))
            .map(|entry| PooledProxy::new(proxy, entry));
        drop(state);
        found
    }

    /// The next proxy to use: out of the best quarter of those that match, the
    /// one that has gone unused for the longest.
    pub fn next(&self, filter: &Filter, except: &[Arc<Proxy>]) -> Option<PooledProxy> {
        let mut state = self.state.lock();
        let turn = state.turn.saturating_add(1);
        state.turn = turn;

        let mut candidates: Vec<_> =
            matching(&state, filter).filter(|(proxy, _)| !except.contains(proxy)).collect();
        let rotation = candidates.len().div_ceil(ROTATION_ONE_IN).max(MIN_ROTATION);
        if rotation < candidates.len() {
            candidates.select_nth_unstable_by(rotation, |(_, a), (_, b)| compare_cost(a, b));
            candidates.truncate(rotation);
        }
        let (proxy, _) = candidates.into_iter().min_by(|(_, a), (_, b)| {
            a.doubted
                .cmp(&b.doubted)
                .then(a.last_turn.cmp(&b.last_turn))
                .then_with(|| compare_cost(a, b))
        })?;
        let proxy = Arc::clone(proxy);

        let entry = state.entries.get_mut(&proxy)?;
        entry.last_turn = turn;
        let next = PooledProxy::new(&proxy, entry);
        drop(state);
        Some(next)
    }

    /// Up to `limit` proxies that are due for a check. They aren't due again
    /// until the results are in.
    pub fn take_due(&self, limit: usize) -> Vec<Arc<Proxy>> {
        let now = Instant::now();
        let mut state = self.state.lock();
        let mut due: Vec<_> = state
            .entries
            .iter_mut()
            .filter(|(_, entry)| !entry.dropped && entry.next_check <= now)
            .collect();
        due.sort_unstable_by_key(|(_, entry)| entry.next_check);
        due.truncate(limit);
        let due = due
            .into_iter()
            .map(|(proxy, entry)| {
                entry.check_after(MAX_CHECK_INTERVAL, now);
                Arc::clone(proxy)
            })
            .collect();
        drop(state);
        due
    }

    /// Returns when a proxy may have become due.
    pub async fn wait_for_due(&self) {
        let next_check = self.state.lock().active().map(|(_, entry)| entry.next_check).min();
        let sleep = async {
            match next_check {
                Some(next_check) => tokio::time::sleep_until(next_check).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = sleep => {}
            () = self.check_sooner.notified() => {}
        }
    }

    /// Learns from a round of checks, unless it says more about our own network
    /// than about the proxies.
    pub fn finish_round(&self, results: Vec<(Arc<Proxy>, CheckResult)>) {
        let mut state = self.state.lock();
        let now = Instant::now();

        if results.iter().any(|(_, result)| result.is_some()) {
            state.went_online();
        } else {
            let chance: f64 = results
                .iter()
                .filter_map(|(proxy, _)| state.entries.get(proxy))
                .map(|entry| 1.0_f64.algebraic_sub(entry.reliability.min(MAX_CERTAINTY)))
                .product();
            state.failing_chance *= chance;
            if state.failing_chance < OUTAGE_CHANCE {
                state.went_offline();
            }
        }

        let offline = state.offline;
        let successes = state.successes;
        for (proxy, result) in results {
            let country = result.and_then(|(_, exit_ip)| state.country_of(exit_ip));
            let Some(entry) = state.get_mut(&proxy) else {
                continue;
            };
            if offline {
                entry.check_after(MIN_CHECK_INTERVAL, now);
                continue;
            }
            // It failed a client during the check, which may have missed that.
            let is_due_again = entry.next_check <= now;
            let is_doubted = is_due_again && entry.doubted;
            entry.learn(result.is_some(), successes);
            entry.doubted = is_doubted;
            entry.check_interval = if result.is_none() && entry.reliability >= GOOD_RELIABILITY {
                MIN_CHECK_INTERVAL
            } else {
                entry.check_interval.saturating_mul(2).min(MAX_CHECK_INTERVAL)
            };
            if !is_due_again {
                entry.check_after(entry.check_interval, now);
            }
            if let Some((latency, exit_ip)) = result {
                entry.latency = entry
                    .latency
                    .mul_f64(1.0_f64.algebraic_sub(LEARNING_RATE))
                    .saturating_add(latency.mul_f64(LEARNING_RATE));
                entry.exit_ip = exit_ip;
                entry.country = country;
            }
            // With no success since, it may not be the proxy that fails.
            if entry.reliability < MIN_RELIABILITY
                && entry.failing_since.is_some_and(|since| since < successes)
            {
                entry.dropped = true;
            }
        }

        // A few proxies can't fail often enough for `OUTAGE_CHANCE`.
        if state.active().all(|(_, entry)| entry.failing_since.is_some())
            && state.active().any(|(_, entry)| entry.reliability < MIN_RELIABILITY)
        {
            state.went_offline();
        }
    }

    /// Learns from what happened when a client used the proxy. It still gets its
    /// checks, as they find out more than that, and at once if it failed.
    pub fn report(&self, proxy: &Proxy, worked: bool) {
        let mut state = self.state.lock();
        if worked {
            state.went_online();
        }
        let successes = state.successes;
        if let Some(entry) = state.get_mut(proxy) {
            entry.learn(worked, successes);
            if !worked {
                entry.next_check = Instant::now();
            }
            entry.dropped = entry.reliability < MIN_RELIABILITY;
        }
        drop(state);
        if !worked {
            self.check_sooner.notify_one();
        }
    }

    /// Gives the proxy out last until a check shows whether it still works.
    pub fn doubt(&self, proxy: &Proxy) {
        let mut state = self.state.lock();
        if let Some(entry) = state.get_mut(proxy) {
            entry.doubted = true;
            entry.next_check = Instant::now();
        }
        drop(state);
        self.check_sooner.notify_one();
    }

    /// What to look exit IPs up in.
    pub fn ip_dbs(&self) -> IpDbs {
        self.state.lock().ip_dbs.clone()
    }

    /// Every proxy gets the country the new database has for it. One that couldn't
    /// be opened doesn't take the place of the one in use.
    pub fn set_ip_dbs(&self, IpDbs { asn, geo }: IpDbs) {
        let mut state = self.state.lock();
        state.ip_dbs.asn = asn.or_else(|| state.ip_dbs.asn.take());
        state.ip_dbs.geo = geo.or_else(|| state.ip_dbs.geo.take());
        let countries: Vec<_> = state
            .entries
            .iter()
            .map(|(proxy, entry)| (Arc::clone(proxy), state.country_of(entry.exit_ip)))
            .collect();
        for (proxy, country) in countries {
            if let Some(entry) = state.entries.get_mut(&proxy) {
                entry.country = country;
            }
        }
    }
}

fn matching<'a>(
    state: &'a State,
    filter: &Filter,
) -> impl Iterator<Item = (&'a Arc<Proxy>, &'a Entry)> {
    state
        .active()
        .filter(|(proxy, entry)| filter.allows(proxy.protocol, entry.country, entry.latency))
}

fn compare_cost(a: &Entry, b: &Entry) -> Ordering {
    a.cost().total_cmp(&b.cost())
}

#[cfg(test)]
mod tests {
    use std::{iter::repeat_with, net::Ipv4Addr, sync::Arc, time::Duration};

    use compact_str::format_compact;
    use tokio::time::{advance, timeout};

    use super::{Filter, MAX_CHECK_INTERVAL, MIN_CHECK_INTERVAL, MIN_ROTATION, Pool};
    use crate::{
        ipdb::{DbType, IpDbs, tests::cache},
        proxy::{CheckedProxy, Proxy, ProxyType},
        utils::tests::capture_logs,
    };

    const LATENCY: Duration = Duration::from_millis(100);

    fn any() -> Filter {
        Filter::default()
    }

    fn proxy(port: u16) -> Proxy {
        Proxy { protocol: ProxyType::Http, host: format_compact!("192.0.2.1"), port, auth: None }
    }

    // The higher the port, the slower the proxy.
    fn pool_of(ports: std::ops::RangeInclusive<u16>) -> Pool {
        let pool = Pool::default();
        for port in ports {
            pool.add(CheckedProxy {
                proxy: proxy(port),
                latency: LATENCY.saturating_mul(port.into()),
                exit_ip: Some(Ipv4Addr::new(5, 6, 7, 8)),
            });
        }
        pool
    }

    fn next_port(pool: &Pool) -> u16 {
        pool.next(&any(), &[]).unwrap().proxy.port
    }

    fn ports(pool: &Pool) -> Vec<u16> {
        pool.list(&any()).iter().map(|pooled| pooled.proxy.port).collect()
    }

    fn check_all(pool: &Pool, worked: bool) {
        let results = pool
            .list(&any())
            .into_iter()
            .map(|pooled| (pooled.proxy, worked.then_some((pooled.latency, pooled.exit_ip))))
            .collect();
        pool.finish_round(results);
    }

    // The wait may also end early.
    async fn wait_until_due(pool: &Pool) {
        while pool.take_due(10).is_empty() {
            pool.wait_for_due().await;
            // The timer is a millisecond coarse.
            advance(Duration::from_millis(1)).await;
        }
    }

    #[test]
    fn proxies_take_turns() {
        let pool = pool_of(1..=4);
        let twice: Vec<_> = repeat_with(|| next_port(&pool)).take(8).collect();
        assert_eq!(twice, [1, 2, 3, 4, 1, 2, 3, 4]);
    }

    #[test]
    fn only_the_best_quarter_is_in_use() {
        let pool = pool_of(1..=60);
        let mut used: Vec<_> = repeat_with(|| next_port(&pool)).take(60).collect();
        used.sort_unstable();
        used.dedup();
        assert_eq!(used, (1..=15).collect::<Vec<_>>());

        let small = pool_of(1..=12);
        let mut used: Vec<_> = repeat_with(|| next_port(&small)).take(60).collect();
        used.sort_unstable();
        used.dedup();
        assert_eq!(used.len(), MIN_ROTATION);
    }

    #[test]
    fn a_proxy_that_was_tried_is_not_given_again() {
        let pool = pool_of(1..=2);
        let first = pool.next(&any(), &[]).unwrap().proxy;
        let second = pool.next(&any(), &[Arc::clone(&first)]).unwrap().proxy;
        assert_ne!(first.port, second.port);
        assert!(pool.next(&any(), &[first, second]).is_none());
    }

    #[test]
    fn a_reliable_proxy_goes_before_a_faster_one() {
        let pool = pool_of(1..=2);
        pool.report(&proxy(1), false);
        pool.report(&proxy(2), true);
        assert_eq!(ports(&pool), [2, 1]);
    }

    #[test]
    fn a_proxy_that_keeps_failing_is_dropped() {
        let pool = pool_of(1..=1);
        for _ in 0..2_u8 {
            pool.report(&proxy(1), false);
        }
        assert!(pool.contains(&proxy(1)));
        pool.report(&proxy(1), false);
        assert!(!pool.contains(&proxy(1)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_proxy_still_counts_as_recent_for_a_while() {
        let window = Duration::from_mins(60);
        let recent = |pool: &Pool| {
            let mut ports: Vec<_> =
                pool.take_recent(window).iter().map(|pooled| pooled.proxy.port).collect();
            ports.sort_unstable();
            ports
        };
        let pool = pool_of(1..=2);
        for _ in 0..3_u8 {
            pool.report(&proxy(1), false);
        }
        assert_eq!((pool.len(), ports(&pool)), (1, vec![2]));
        assert_eq!(recent(&pool), [1, 2]);

        advance(Duration::from_mins(30)).await;
        pool.report(&proxy(2), true);
        assert!(pool.take_due(10).iter().all(|proxy| proxy.port == 2));
        advance(Duration::from_mins(31)).await;
        assert_eq!(recent(&pool), [2]);

        // It's as good as new once a check finds it working again.
        while pool.contains(&proxy(2)) {
            pool.report(&proxy(2), false);
        }
        assert_eq!(pool.len(), 0);
        pool.add(CheckedProxy { proxy: proxy(2), latency: LATENCY, exit_ip: None });
        assert_eq!(ports(&pool), [2]);
    }

    #[test]
    fn a_proxy_that_works_half_of_the_time_stays() {
        let pool = pool_of(1..=1);
        for round in 0..100_u8 {
            pool.report(&proxy(1), round.is_multiple_of(2));
        }
        assert!(pool.contains(&proxy(1)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_during_a_check_asks_for_another_one() {
        let failures: [fn(&Pool); 2] =
            [|pool| pool.doubt(&proxy(1)), |pool| pool.report(&proxy(1), false)];
        for fail in failures {
            let pool = pool_of(1..=2);
            advance(MIN_CHECK_INTERVAL.saturating_mul(2)).await;
            assert_eq!(pool.take_due(10).len(), 2);
            fail(&pool);
            check_all(&pool, true);
            let due = pool.take_due(10);
            assert_eq!(due.iter().map(|proxy| proxy.port).collect::<Vec<_>>(), [1]);

            check_all(&pool, true);
            assert!(pool.take_due(10).is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_doubted_proxy_goes_last_and_is_checked_at_once() {
        let pool = pool_of(1..=3);
        assert!(pool.take_due(10).is_empty());
        pool.doubt(&proxy(1));

        assert_eq!([(); 2].map(|()| next_port(&pool)), [2, 3]);
        assert_eq!(next_port(&pool), 2);
        assert_eq!(ports(&pool), [2, 3, 1]);
        timeout(Duration::from_millis(1), pool.wait_for_due()).await.unwrap();
        let due = pool.take_due(10);
        assert_eq!(due.iter().map(|proxy| proxy.port).collect::<Vec<_>>(), [1]);

        pool.finish_round(vec![(Arc::new(proxy(1)), Some((LATENCY, None)))]);
        assert_eq!(ports(&pool), [1, 2, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_is_checked_less_and_less() {
        let pool = pool_of(1..=1);
        let mut waits = Vec::new();
        // A failure doesn't change that while it's no surprise.
        for worked in [false, true, true, false, true, true, true] {
            let started = tokio::time::Instant::now();
            wait_until_due(&pool).await;
            assert!(pool.take_due(10).is_empty());
            check_all(&pool, worked);
            waits.push(started.elapsed());
        }
        // Each is up to a quarter longer or shorter.
        let first = waits.first().unwrap();
        assert!(*first < MIN_CHECK_INTERVAL.mul_f64(1.3), "{waits:?}");
        let last = waits.last().unwrap();
        assert!(*last > MAX_CHECK_INTERVAL.mul_f64(0.7), "{waits:?}");
        assert!(*last < MAX_CHECK_INTERVAL.mul_f64(1.3), "{waits:?}");

        check_all(&pool, false);
        let failed = tokio::time::Instant::now();
        wait_until_due(&pool).await;
        assert!(failed.elapsed() < MIN_CHECK_INTERVAL.mul_f64(1.3));
    }

    #[tokio::test(start_paused = true)]
    async fn clients_do_not_put_off_the_checks() {
        let pool = pool_of(1..=1);
        for _ in 0..8_u8 {
            advance(Duration::from_secs(5)).await;
            pool.report(&proxy(1), true);
        }
        assert_eq!(pool.take_due(10).len(), 1);

        check_all(&pool, true);
        assert!(pool.take_due(10).is_empty());
        pool.report(&proxy(1), false);
        timeout(Duration::from_millis(1), pool.wait_for_due()).await.unwrap();
        assert_eq!(pool.take_due(10).len(), 1);
    }

    #[test]
    fn an_outage_costs_no_proxies() {
        let logs = capture_logs();
        let pool = pool_of(1..=50);
        for _ in 0..20_u8 {
            check_all(&pool, false);
        }
        assert_eq!(pool.len(), 50);
        assert!(pool.is_offline());

        check_all(&pool, true);
        assert!(!pool.is_offline());
        let text = logs.text();
        drop(logs);
        assert_eq!(text.matches("this computer is probably offline").count(), 1, "{text}");
        assert_eq!(text.matches("Proxies answer again").count(), 1, "{text}");
    }

    #[test]
    fn an_outage_costs_a_small_pool_nothing_either() {
        for size in 1..=8 {
            let pool = pool_of(1..=size);
            check_all(&pool, true);
            // Not all of them are due at the same time.
            for round in 0..40_u16 {
                let port = round.checked_rem(size).unwrap().saturating_add(1);
                pool.finish_round(vec![(Arc::new(proxy(port)), None)]);
            }
            assert_eq!(pool.len(), usize::from(size));
            assert!(pool.is_offline());
        }
    }

    #[test]
    fn a_dead_proxy_waiting_for_the_others_is_no_outage() {
        let pool = pool_of(1..=2);
        for _ in 0..20_u8 {
            pool.finish_round(vec![(Arc::new(proxy(1)), None)]);
        }
        assert!(!pool.is_offline());
        pool.finish_round(vec![(Arc::new(proxy(2)), Some((LATENCY, None)))]);
        pool.finish_round(vec![(Arc::new(proxy(1)), None)]);
        assert_eq!(ports(&pool), [2]);
    }

    #[test]
    fn a_dead_proxy_is_only_kept_until_another_one_works() {
        let pool = pool_of(1..=1);
        for _ in 0..20_u8 {
            check_all(&pool, false);
        }
        assert!(pool.is_offline());

        pool.add(CheckedProxy { proxy: proxy(2), latency: LATENCY, exit_ip: None });
        assert!(!pool.is_offline());
        check_all(&pool, false);
        assert_eq!(ports(&pool), [2]);
    }

    #[test]
    fn failures_among_successes_are_not_an_outage() {
        let pool = pool_of(1..=50);
        for _ in 0..5_u8 {
            let results = pool
                .list(&any())
                .into_iter()
                .map(|pooled| {
                    let result = (pooled.proxy.port == 1).then_some((LATENCY, None));
                    (pooled.proxy, result)
                })
                .collect();
            pool.finish_round(results);
        }
        assert!(!pool.is_offline());
        assert_eq!(ports(&pool), [1]);
    }

    #[test]
    fn latency_follows_the_checks() {
        let pool = pool_of(10..=10);
        for _ in 0..40_u8 {
            pool.finish_round(vec![(Arc::new(proxy(10)), Some((LATENCY, None)))]);
        }
        let latency = pool.list(&any()).first().unwrap().latency;
        assert!(latency.abs_diff(LATENCY) < Duration::from_millis(1), "{latency:?}");
    }

    #[tokio::test]
    async fn countries_come_from_the_database() {
        let _cache = cache::take().await;
        let path = cache::database_path(DbType::Geo).await;
        std::fs::write(&path, cache::country_database()).unwrap();
        let open = async || IpDbs {
            asn: None,
            geo: Some(Arc::new(DbType::Geo.open_mmap().await.unwrap())),
        };
        let in_germany = Filter { countries: vec!["DE".parse().unwrap()], ..any() };
        let in_france = Filter { countries: vec!["FR".parse().unwrap()], ..any() };

        let pool = pool_of(1..=1);
        assert!(!pool.has(&in_germany));
        pool.set_ip_dbs(open().await);
        assert!(pool.has(&in_germany));
        assert!(!pool.has(&in_france));
        #[cfg(feature = "tui")]
        assert_eq!(pool.count_by_country(), [("DE".parse().unwrap(), 1)]);

        // A new database can take the place of the one in use, even on Windows.
        let new = path.with_extension("new");
        std::fs::write(&new, cache::city_database()).unwrap();
        std::fs::rename(new, path).unwrap();
        check_all(&pool, true);
        pool.set_ip_dbs(IpDbs::default());
        assert!(pool.has(&in_germany));
        pool.set_ip_dbs(open().await);
        assert!(!pool.has(&in_germany));
    }
}
