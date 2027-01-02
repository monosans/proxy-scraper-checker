use std::time::Duration;

use compact_str::CompactString;

use crate::{
    ipdb,
    proxy::{PerProxyType, ProxyType},
    server::filter::Country,
};

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    #[default]
    Scraping,
    Checking,
    /// Only a run that ends has it: the server saves now and then, next to
    /// everything else it does.
    Saving,
    /// Only the server has it: until the next time through the sources.
    Waiting,
}

#[derive(Clone)]
pub struct FastProxy {
    pub protocol: ProxyType,
    pub address: CompactString,
    pub latency: Duration,
    /// Only the server knows it this early.
    pub country: Option<Country>,
}

/// What the server has and does right now.
#[derive(Default)]
pub struct ServerStatus {
    pub working: PerProxyType<usize>,
    /// The most common ones first.
    pub countries: Vec<(Country, usize)>,
    pub offline: bool,
    pub best: Vec<FastProxy>,
    pub requests: usize,
    pub failed: usize,
    pub next_update: Option<Duration>,
}

pub enum AppEvent {
    Stage(Stage),

    IpDbTotal(ipdb::DbType, Option<u64>),
    IpDbDownloaded(ipdb::DbType, usize),
    IpDbFinished(ipdb::DbType, bool),

    SourcesTotal(ProxyType, usize),
    SourceScraped(ProxyType),

    TotalProxies(ProxyType, usize),
    ProxyChecked(ProxyType),
    ProxyWorking(FastProxy),
    /// The server has it already, and checks it when its time comes.
    ProxyKept(ProxyType),
    Server(Box<ServerStatus>),

    Saved(usize),
    InputLost,
    Done,
    Quit,
}

pub enum Event {
    Tick,
    Crossterm(crossterm::event::Event),
    App(AppEvent),
}
