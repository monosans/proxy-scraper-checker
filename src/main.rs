//! Scrapes proxies from the configured sources, checks them concurrently and
//! saves the working ones.

mod checker;
mod config;
#[cfg(feature = "tui")]
mod event;
mod http;
mod ipdb;
mod output;
mod parsers;
mod proxy;
mod raw_config;
mod scraper;
mod server;
#[cfg(feature = "tui")]
mod tui;
mod utils;

#[cfg(feature = "tui")]
use std::io::Write as _;
use std::{io::IsTerminal as _, sync::Arc};

// Without the TUI, only its features are used: they leave the trace logs
// of the dependencies out of the build.
#[cfg(not(feature = "tui"))]
use log as _;
use tracing_subscriber::{layer::SubscriberExt as _, util::SubscriberInitExt as _};

#[cfg(feature = "dhat")]
#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// auto-allocator replaces the system allocator where that measurably lowers
// peak RSS or CPU time without a large cost in the other, each allocator built
// with its own PGO profile. On glibc the system allocator had the lowest peak
// RSS: jemalloc returning freed pages at once took 0-15% more for at most 6%
// less CPU (and 10% more on scrape on aarch64), mimalloc without transparent
// huge pages 10-34% more for no CPU gain. Against glibc with
// release_free_memory, the server took 15% less with jemalloc on x86_64 and 6%
// more on aarch64, 1-3 MiB. On x86_64 Windows mimalloc took 1-11%
// more for 2-5% less CPU, within the runners' noise. FreeBSD and NetBSD ship
// jemalloc as their libc allocator already, and Android ships Scudo (jemalloc
// on low-memory devices).

// macOS: 7-20% lower peak RSS than libmalloc on arm64, up to 57% on x86_64, and
// the override also takes over malloc for the C dependencies (aws-lc). mimalloc
// took 11-27% more on scrape and tls on arm64 for at most 3% less CPU.
//
// musl on x86_64 and aarch64: 8-22% less CPU than mallocng on check, live and
// tls. Returning freed pages at once (.cargo/config.toml) keeps its peak RSS
// within 9% of mallocng's, against 40% more on scrape without it. On aarch64
// it's built for 64 KiB pages, so it runs on 16 and 64 KiB page kernels too.
// The other musl targets weren't measured and keep mallocng.
//
// In server mode the other allocators took 2-5 times as much memory on macOS. On
// musl mallocng took 3-25% less for 4-21% more CPU.
#[cfg(all(
    feature = "auto-allocator",
    any(
        target_os = "macos",
        all(target_env = "musl", any(target_arch = "x86_64", target_arch = "aarch64"))
    )
))]
#[global_allocator]
static GLOBAL: tikv_jemallocator_auto::Jemalloc = tikv_jemallocator_auto::Jemalloc;

// Windows on arm64: mimalloc with an immediate purge had 6-13% lower peak RSS
// than the system heap on check, live and tls and 3% more on scrape. That's up
// to 6 MiB, and the server took 3 MiB more with it.
// aws-lc keeps the C runtime's malloc, since mimalloc can't override it there.
#[cfg(all(feature = "auto-allocator", windows, target_arch = "aarch64"))]
#[global_allocator]
static GLOBAL: mimalloc_auto::MiMalloc = mimalloc_auto::MiMalloc;

// mimalloc returns freed memory to the OS after a second by default, about the
// length of a run, so the peak kept everything freed before it: up to 7% more
// peak RSS than purging at once, with no measurable time cost.
#[cfg(all(feature = "auto-allocator", windows, target_arch = "aarch64"))]
fn purge_mimalloc_at_once() {
    mimalloc_auto::option_set(mimalloc_auto::sys::mi_option_purge_delay, 0);
}

// glibc gives threads that allocate an arena of their own, up to 8 per CPU, and
// the blocking pool (fs, getaddrinfo) adds threads next to the runtime's one.
// A single arena: 9-14% lower peak RSS on arm64 and 0-2% on x86_64 in
// allocator-bench, with no measurable time cost. Not with tokio-multi-thread,
// whose workers it slowed by up to 45%.
//
// The mmap threshold otherwise grows with every large buffer freed, up to
// 32 MiB, after which those buffers come from the heap and stay in it. Fixing
// it: 9-12% lower peak RSS on scrape, no change on the other workloads or in
// time. Every value from 16 KiB to 1 MiB saved the same, so it is glibc's own
// starting value.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_glibc_malloc() {
    // SAFETY: mallopt takes no pointers and only changes a malloc parameter.
    // It returns 0 if glibc rejects it, which leaves the default.
    #[expect(unsafe_code, reason = "mallopt is FFI, sound per the SAFETY note above")]
    let _: libc::c_int = unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024) };
    if !cfg!(feature = "tokio-multi-thread") {
        // SAFETY: as above.
        #[expect(unsafe_code, reason = "mallopt is FFI, sound per the SAFETY note above")]
        let _: libc::c_int = unsafe { libc::mallopt(libc::M_ARENA_MAX, 1) };
    }
}

// What an update frees stays in the heap of the server, in the gaps between what
// is still in use. With it given back after every save, the RSS between updates
// was 17 MiB instead of 25 on glibc, and 11 MiB instead of 24 on x86_64 Windows,
// where it otherwise grows for about a hundred updates. The CPU time was within
// 2%. jemalloc and mimalloc, as set up here, give it back on their own.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn release_free_memory() {
    // SAFETY: malloc_trim takes no pointers and only returns pages with nothing
    // allocated in them.
    #[expect(unsafe_code, reason = "malloc_trim is FFI, sound per the SAFETY note above")]
    let _: libc::c_int = unsafe { libc::malloc_trim(0) };
}

#[cfg(all(windows, not(target_arch = "aarch64")))]
fn release_free_memory() {
    use windows_sys::Win32::System::{
        Memory::{HeapOptimizeResources, HeapSetInformation},
        SystemServices::{
            HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
        },
    };

    let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
        Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
        Flags: 0,
    };
    // SAFETY: a null handle stands for every heap of the process, and the pointer
    // and the size are those of `info`, which is only read. Windows before 8.1
    // returns an error, which changes nothing.
    #[expect(unsafe_code, reason = "HeapSetInformation is FFI, sound per the SAFETY note above")]
    let _: windows_sys::core::BOOL = unsafe {
        HeapSetInformation(
            std::ptr::null_mut(),
            HeapOptimizeResources,
            std::ptr::from_ref(&info).cast(),
            size_of_val(&info),
        )
    };
}

#[cfg(not(any(
    all(target_os = "linux", target_env = "gnu"),
    all(windows, not(target_arch = "aarch64"))
)))]
const fn release_free_memory() {}

type Error = color_eyre::Report;
type Result<T> = color_eyre::Result<T>;

type HashMap<K, V> = rapidhash::RapidHashMap<K, V>;
type HashSet<T> = rapidhash::RapidHashSet<T>;

fn create_logging_filter(debug: bool) -> tracing_subscriber::filter::Targets {
    let base = tracing_subscriber::filter::Targets::new()
        .with_default(tracing::level_filters::LevelFilter::INFO)
        .with_target(
            "rustls_platform_verifier::verification",
            tracing::level_filters::LevelFilter::OFF,
        );

    if debug {
        base.with_target("proxy_scraper_checker", tracing::level_filters::LevelFilter::DEBUG)
    } else {
        base
    }
}

async fn download_ipdb(
    config: Arc<config::Config>,
    http_client: reqwest_middleware::ClientWithMiddleware,
    token: tokio_util::sync::CancellationToken,
    #[cfg(feature = "tui")] tx: tokio::sync::mpsc::UnboundedSender<event::Event>,
) {
    let databases = [
        (ipdb::DbType::Asn, config.asn_enabled()),
        (ipdb::DbType::Geo, config.geolocation_enabled()),
    ];
    drop(config);

    let mut join_set = tokio::task::JoinSet::new();

    for (db_type, enabled) in databases {
        if !enabled {
            continue;
        }

        let http_client = http_client.clone();
        let token = token.clone();
        #[cfg(feature = "tui")]
        let tx = tx.clone();

        join_set.spawn(async move {
            let download = db_type.download(
                http_client,
                #[cfg(feature = "tui")]
                tx.clone(),
            );

            let result = tokio::select! {
                biased;
                res = download => res,
                () = token.cancelled() => Ok(()),
            };

            if let Err(e) = &result {
                tracing::warn!(
                    "failed to download {} database: {}",
                    db_type.name(),
                    utils::pretty_error(e),
                );
            }

            #[cfg(feature = "tui")]
            if !token.is_cancelled() {
                drop(tx.send(event::Event::App(event::AppEvent::IpDbFinished(
                    db_type,
                    result.is_ok(),
                ))));
            }
        });
    }

    drop(http_client);
    drop(token);
    #[cfg(feature = "tui")]
    drop(tx);

    // A panic here should cost the ASN and geolocation data, not the run:
    // every real download failure is already logged inside the task, and
    // save_proxies degrades gracefully when a database is unavailable.
    while let Some(res) = join_set.join_next().await {
        if let Err(e) = res {
            tracing::error!("IP database task panicked: {}", utils::pretty_error(&e.into()));
        }
    }
}

async fn save_and_summarize<T>(
    config: &Arc<config::Config>,
    found: &proxy::PerProxyType<usize>,
    proxies: Vec<T>,
    token: tokio_util::sync::CancellationToken,
    #[cfg(feature = "tui")] tx: &tokio::sync::mpsc::UnboundedSender<event::Event>,
) -> Result<compact_str::CompactString>
where
    T: output::ProxyRecord,
{
    if proxies.is_empty() {
        let summary = compact_str::CompactString::const_new(output::NOTHING_TO_SAVE);
        tracing::warn!("{summary}");
        return Ok(summary);
    }

    // A stop during the save comes after everything was checked.
    let stopped = token.is_cancelled();
    drop(token);
    let saved = output::count_by_protocol(&proxies);
    #[cfg(feature = "tui")]
    let saved_count = proxies.len();
    #[cfg(feature = "tui")]
    drop(tx.send(event::Event::App(event::AppEvent::Stage(event::Stage::Saving))));

    let location = output::save_proxies(Arc::clone(config), proxies).await?;

    #[cfg(feature = "tui")]
    drop(tx.send(event::Event::App(event::AppEvent::Saved(saved_count))));

    let summary = output::summary(config, found, &saved, &location, stopped);
    tracing::info!("{summary}");
    Ok(summary)
}

// Everything the sources have, with the IP databases brought up to date on the
// way.
async fn collect(
    config: Arc<config::Config>,
    token: tokio_util::sync::CancellationToken,
    #[cfg(feature = "tui")] tx: tokio::sync::mpsc::UnboundedSender<event::Event>,
) -> Result<Vec<proxy::Proxy>> {
    let http_client = http::create_reqwest_client(&config).await?;

    // The databases download while scraping rather than while checking, so
    // the download does not compete with the checks for bandwidth and skew
    // their timeouts.
    let ((), scraped) = tokio::join!(
        download_ipdb(
            Arc::clone(&config),
            http_client.clone(),
            token.clone(),
            #[cfg(feature = "tui")]
            tx.clone(),
        ),
        scraper::scrape_all(
            config,
            http_client,
            token,
            #[cfg(feature = "tui")]
            tx,
        ),
    );
    scraped
}

async fn main_task(
    config: Arc<config::Config>,
    token: tokio_util::sync::CancellationToken,
    #[cfg(feature = "tui")] tx: tokio::sync::mpsc::UnboundedSender<event::Event>,
) -> Result<compact_str::CompactString> {
    let scraped = collect(
        Arc::clone(&config),
        token.clone(),
        #[cfg(feature = "tui")]
        tx.clone(),
    )
    .await?;
    let found = output::count_by_protocol(&scraped);

    let summary = if let Some(check_url) = config.checking.check_url.clone() {
        let proxies = checker::check_all(
            Arc::clone(&config),
            check_url,
            scraped,
            token.clone(),
            #[cfg(feature = "tui")]
            tx.clone(),
        )
        .await?;
        save_and_summarize(
            &config,
            &found,
            proxies,
            token,
            #[cfg(feature = "tui")]
            &tx,
        )
        .await?
    } else {
        save_and_summarize(
            &config,
            &found,
            scraped,
            token,
            #[cfg(feature = "tui")]
            &tx,
        )
        .await?
    };

    tracing::info!("Thank you for using proxy-scraper-checker!");

    #[cfg(feature = "tui")]
    drop(tx.send(event::Event::App(event::AppEvent::Done)));

    Ok(summary)
}

async fn run(
    config: Arc<config::Config>,
    token: tokio_util::sync::CancellationToken,
    #[cfg(feature = "tui")] tx: tokio::sync::mpsc::UnboundedSender<event::Event>,
) -> Result<compact_str::CompactString> {
    if config.server.is_none() {
        return main_task(
            config,
            token,
            #[cfg(feature = "tui")]
            tx,
        )
        .await;
    }
    let summary = server::app::run(
        config,
        token,
        #[cfg(feature = "tui")]
        tx.clone(),
    )
    .await?;
    // It only ends when asked to, so there is nothing left to look at.
    #[cfg(feature = "tui")]
    drop(tx.send(event::Event::App(event::AppEvent::Quit)));
    Ok(summary)
}

#[cfg(any(unix, windows))]
fn stop_on_signal<S, R>(
    signal_name: &'static str,
    signal: std::io::Result<S>,
    stop: impl FnOnce() + Send + 'static,
) where
    S: Future<Output = Option<R>> + Send + 'static,
    R: Send + 'static,
{
    let signal = match signal {
        Ok(signal) => signal,
        Err(e) => {
            tracing::warn!(
                "Failed to listen for {} signal: {}",
                signal_name,
                utils::pretty_error(&e.into())
            );
            return;
        }
    };
    // Not tied to the token: after ESC cancels the run, the TUI stays open
    // until it is told to quit.
    tokio::spawn(async move {
        if let Some(_receiver) = signal.await {
            tracing::info!("Received {signal_name} signal, exiting...");
            stop();
            // With nothing listening, Windows would let a second Ctrl-C kill
            // the process, which by then is saving what it found.
            std::future::pending::<()>().await;
        }
    });
}

#[cfg(any(unix, windows))]
fn watch_signals(
    token: &tokio_util::sync::CancellationToken,
    #[cfg(feature = "tui")] tx: &tokio::sync::mpsc::UnboundedSender<event::Event>,
) {
    let token = token.clone();
    #[cfg(feature = "tui")]
    let tx = tx.clone();
    let stop = move || {
        token.cancel();
        #[cfg(feature = "tui")]
        drop(tx.send(event::Event::App(event::AppEvent::Quit)));
    };

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        // Listening would undo nohup, which ignores SIGHUP to keep a run going
        // and takes it off the terminal to do so.
        let on_terminal = std::io::stdin().is_terminal()
            || std::io::stdout().is_terminal()
            || std::io::stderr().is_terminal();
        let signals = [
            ("SIGINT", SignalKind::interrupt(), true),
            ("SIGTERM", SignalKind::terminate(), true),
            ("SIGHUP", SignalKind::hangup(), on_terminal),
        ];
        for (signal_name, kind, wanted) in signals {
            if wanted {
                stop_on_signal(
                    signal_name,
                    signal(kind)
                        .map(async move |mut signal| signal.recv().await.map(move |()| signal)),
                    stop.clone(),
                );
            }
        }
    }

    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

        stop_on_signal(
            "Ctrl-C",
            ctrl_c().map(async move |mut signal| signal.recv().await.map(move |()| signal)),
            stop.clone(),
        );
        stop_on_signal(
            "Ctrl-Break",
            ctrl_break().map(async move |mut signal| signal.recv().await.map(move |()| signal)),
            stop.clone(),
        );
        stop_on_signal(
            "console close",
            ctrl_close().map(async move |mut signal| signal.recv().await.map(move |()| signal)),
            stop,
        );
    }
}

// Neither side may drop the other mid-way: a run that fails closes the
// terminal, and a terminal that fails stops the run, which still saves what it
// found. The TUI gets a task of its own so that a panic in it fails the same
// way.
#[cfg(feature = "tui")]
async fn join_run_and_tui(
    run: impl Future<Output = Result<compact_str::CompactString>>,
    tui: impl Future<Output = Result<()>> + Send + 'static,
    token: tokio_util::sync::CancellationToken,
    tx: tokio::sync::mpsc::UnboundedSender<event::Event>,
) -> (Result<compact_str::CompactString>, Result<()>) {
    let tui = tokio::spawn(tui);
    tokio::join!(
        async move {
            let result = run.await;
            if result.is_err() {
                drop(tx.send(event::Event::App(event::AppEvent::Quit)));
            }
            result
        },
        async move {
            let result = tui.await.map_err(Into::into).and_then(|result| result);
            if result.is_err() {
                token.cancel();
            }
            result
        }
    )
}

#[cfg(feature = "tui")]
async fn run_with_tui(
    raw_config: raw_config::RawConfig,
    logging_filter: tracing_subscriber::filter::Targets,
) -> Result<()> {
    tui_logger::init_logger(tui_logger::LevelFilter::Debug)?;
    tracing_subscriber::registry()
        .with(logging_filter)
        .with(tui_logger::TuiTracingSubscriberLayer)
        .init();

    let config = Arc::new(config::Config::from_raw_config(raw_config).await?);

    let terminal = ratatui::try_init()?;
    let terminal_guard = tui::app::RatatuiRestoreGuard;

    let token = tokio_util::sync::CancellationToken::new();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

    #[cfg(any(unix, windows))]
    watch_signals(&token, &tx);

    let run = run(Arc::clone(&config), token.clone(), tx.clone());
    let quit = tx.clone();
    let tui_token = token.clone();
    let tui = async move {
        let result = tui::app::run(terminal, config, tui_token, tx, rx).await;
        drop(terminal_guard);
        result
    };

    let (summary, tui_result) = join_run_and_tui(run, tui, token, quit).await;

    match summary {
        Ok(summary) => {
            // The alternate screen takes everything with it when it closes, so
            // this is the only part of the run left in the scrollback.
            drop(writeln!(std::io::stdout(), "{summary}"));
            tui_result
        }
        Err(e) => utils::keep_both_errors(Err(e), tui_result),
    }
}

async fn run_without_tui(
    raw_config: raw_config::RawConfig,
    logging_filter: tracing_subscriber::filter::Targets,
) -> Result<()> {
    // Colors are for people: escape codes only litter log files.
    let colored = std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    tracing_subscriber::registry()
        .with(logging_filter)
        .with(tracing_subscriber::fmt::layer().with_ansi(colored).with_target(false))
        .init();

    let config = Arc::new(config::Config::from_raw_config(raw_config).await?);

    let token = tokio_util::sync::CancellationToken::new();

    // The events have no reader here, so sending them just fails.
    #[cfg(feature = "tui")]
    let tx = tokio::sync::mpsc::unbounded_channel().0;

    #[cfg(any(unix, windows))]
    watch_signals(
        &token,
        #[cfg(feature = "tui")]
        &tx,
    );

    run(
        config,
        token,
        #[cfg(feature = "tui")]
        tx,
    )
    .await?;

    Ok(())
}

#[cfg_attr(feature = "tokio-multi-thread", tokio::main(flavor = "multi_thread"))]
#[cfg_attr(not(feature = "tokio-multi-thread"), tokio::main(flavor = "current_thread"))]
async fn main() -> Result<()> {
    // First, so they apply before the blocking pool starts any thread.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    tune_glibc_malloc();
    #[cfg(all(feature = "auto-allocator", windows, target_arch = "aarch64"))]
    purge_mimalloc_at_once();

    #[cfg(feature = "dhat")]
    let _profiler = dhat::Profiler::new_heap();

    color_eyre::install()?;

    // Only parsed here: building the Config can log, which needs the subscriber
    // the debug flag configures.
    let raw_config = raw_config::read_config(&raw_config::get_config_path()).await?;
    let logging_filter = create_logging_filter(raw_config.debug);

    // Under cron or with the output redirected there is nothing to draw on.
    #[cfg(feature = "tui")]
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return run_with_tui(raw_config, logging_filter).await;
    }

    run_without_tui(raw_config, logging_filter).await
}

#[cfg(test)]
#[cfg(feature = "tui")]
mod tests {
    use std::{io, pin::Pin, sync::Arc, time::Duration};

    use color_eyre::eyre::eyre;
    use compact_str::CompactString;
    use tokio::sync::{mpsc::unbounded_channel, oneshot};
    use tokio_util::sync::CancellationToken;
    use tracing::Level;

    use crate::{
        config::tests::{temp_directory, test_config},
        create_logging_filter, download_ipdb,
        event::{AppEvent, Event},
        http::{self, tests::serve},
        ipdb::{self, tests::cache},
        join_run_and_tui, main_task,
        raw_config::SourceConfig,
        stop_on_signal,
        utils::tests::capture_logs,
    };

    const NO_TUNNEL: &str =
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    #[test]
    fn debug_mode_shows_the_debug_messages_of_this_program_only() {
        let ours = "proxy_scraper_checker::checker";
        let theirs = "hyper_util::client::legacy";
        let verifier = "rustls_platform_verifier::verification";

        let normal = create_logging_filter(false);
        assert!(normal.would_enable(ours, &Level::INFO));
        assert!(!normal.would_enable(ours, &Level::DEBUG));
        assert!(normal.would_enable(theirs, &Level::INFO));

        let debug = create_logging_filter(true);
        assert!(debug.would_enable(ours, &Level::DEBUG));
        assert!(!debug.would_enable(theirs, &Level::DEBUG));

        for filter in [normal, debug] {
            assert!(!filter.would_enable(verifier, &Level::ERROR));
        }
    }

    // The same types for every test, so that they all run the same code.
    type Signal = std::future::Ready<Option<()>>;
    type Stop = Box<dyn FnOnce() + Send>;
    type Run = Pin<Box<dyn Future<Output = crate::Result<CompactString>>>>;
    type Tui = Pin<Box<dyn Future<Output = crate::Result<()>> + Send>>;

    fn stop_with(stopped: oneshot::Sender<()>) -> Stop {
        Box::new(move || stopped.send(()).unwrap())
    }

    #[tokio::test]
    async fn a_signal_that_cannot_be_listened_for_is_only_a_warning() {
        let logs = capture_logs();
        let (stopped, not_stopped) = oneshot::channel();
        let signal: io::Result<Signal> = Err(io::Error::other("not supported"));

        stop_on_signal("TEST", signal, stop_with(stopped));

        not_stopped.await.unwrap_err();
        let text = logs.text();
        assert!(text.contains("Failed to listen for TEST signal: not supported"), "{text}");
    }

    #[tokio::test]
    async fn a_signal_stops_the_run() {
        let logs = capture_logs();
        let (stopped, stop_seen) = oneshot::channel();

        let signal: Signal = std::future::ready(Some(()));

        stop_on_signal("TEST", Ok(signal), stop_with(stopped));

        within_a_test(stop_seen).await.unwrap();
        let text = logs.text();
        assert!(text.contains("Received TEST signal, exiting..."), "{text}");
    }

    #[tokio::test]
    async fn signals_that_stop_coming_stop_nothing() {
        let (stopped, not_stopped) = oneshot::channel();
        let signal: Signal = std::future::ready(None);

        stop_on_signal("TEST", Ok(signal), stop_with(stopped));

        // The listener ends, and the stop goes with it unused.
        within_a_test(not_stopped).await.unwrap_err();
    }

    fn finished_downloads(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
    ) -> Vec<(&'static str, bool)> {
        let mut finished = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let Event::App(AppEvent::IpDbFinished(db_type, ok)) = event {
                finished.push((db_type.name(), ok));
            }
        }
        finished.sort_unstable();
        finished
    }

    #[tokio::test]
    async fn only_the_enabled_databases_are_downloaded() {
        let _cache = cache::take().await;
        let logs = capture_logs();
        // Three tries for the one database.
        let (download_proxy, tries) = serve(vec![NO_TUNNEL; 3]).await;
        let config = Arc::new(
            test_config(move |raw| {
                raw.output.json.include_asn = false;
                raw.scraping.proxy = Some(format!("http://{download_proxy}").parse().unwrap());
            })
            .await,
        );
        let client = http::create_reqwest_client(&config).await.unwrap();

        let (tx, mut rx) = unbounded_channel();
        download_ipdb(Arc::clone(&config), client.clone(), CancellationToken::new(), tx).await;

        assert_eq!(finished_downloads(&mut rx), [("geolocation", false)]);
        drop(rx);
        assert_eq!(tries.lock().len(), 3);
        let text = logs.text();
        drop(logs);
        assert!(text.contains("failed to download geolocation database: "), "{text}");
        drop(text);

        // Nothing is left to tell about a stopped run.
        let token = CancellationToken::new();
        token.cancel();
        let (tx, mut rx) = unbounded_channel();
        download_ipdb(config, client, token, tx).await;
        assert_eq!(finished_downloads(&mut rx), []);
        assert_eq!(tries.lock().len(), 3);
    }

    #[tokio::test]
    async fn a_run_that_finds_nothing_leaves_the_previous_results() {
        let directory = temp_directory("nothing-found");
        let source = directory.join("empty.txt");
        std::fs::write(&source, "no proxies here").unwrap();
        let mut config = test_config(move |raw| {
            raw.output.json.enabled = false;
            raw.scraping.http.enabled = true;
            raw.scraping.http.urls = vec![SourceConfig::Simple(source.to_str().unwrap().into())];
            raw.scraping.socks4.enabled = false;
            raw.scraping.socks5.enabled = false;
        })
        .await;
        config.output.path.clone_from(&directory);

        let (tx, mut rx) = unbounded_channel();
        let summary = main_task(Arc::new(config), CancellationToken::new(), tx).await.unwrap();

        assert_eq!(summary, "No proxies to save - previous results left untouched");
        drop(summary);
        let events: Vec<_> = std::iter::from_fn(move || rx.try_recv().ok()).collect();
        assert!(matches!(events.last(), Some(Event::App(AppEvent::Done))));
        assert!(!events.iter().any(|event| matches!(event, Event::App(AppEvent::Saved(_)))));
        drop(events);
        assert!(!directory.join("proxies").exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn without_a_check_url_every_proxy_found_is_saved_unchecked() {
        let directory = temp_directory("unchecked");
        let source = directory.join("proxies.txt");
        // Nothing listens there, so this proxy would fail a check.
        std::fs::write(&source, "127.0.0.1:9").unwrap();
        let mut config = test_config(move |raw| {
            raw.checking.check_url = None;
            raw.scraping.http.enabled = true;
            raw.scraping.http.urls = vec![SourceConfig::Simple(source.to_str().unwrap().into())];
            raw.scraping.socks4.enabled = false;
            raw.scraping.socks5.enabled = false;
        })
        .await;
        config.output.path.clone_from(&directory);

        let tx = unbounded_channel().0;
        let summary = main_task(Arc::new(config), CancellationToken::new(), tx).await.unwrap();

        assert!(summary.starts_with("Saved 1 proxy to "), "{summary}");
        drop(summary);
        assert_eq!(
            std::fs::read_to_string(directory.join("proxies/all.txt")).unwrap(),
            "http://127.0.0.1:9"
        );
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(directory.join("proxies.json")).unwrap())
                .unwrap();
        assert!(json.pointer("/0/timeout").unwrap().is_null());
        drop(json);
        std::fs::remove_dir_all(directory).unwrap();
    }

    // A side that never tells the other would hang the tests rather than fail.
    async fn within_a_test<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), future).await.unwrap()
    }

    #[tokio::test]
    async fn a_failed_terminal_stops_the_run_and_keeps_its_result() {
        let token = CancellationToken::new();
        let stopped = token.clone();
        let run: Run = Box::pin(async move {
            stopped.cancelled().await;
            Ok(CompactString::const_new("saved"))
        });
        let tui: Tui = Box::pin(async { Err(eyre!("the terminal is gone")) });
        let tx = unbounded_channel().0;

        let (summary, tui_result) = within_a_test(join_run_and_tui(run, tui, token, tx)).await;

        assert_eq!(summary.unwrap(), "saved");
        drop(tui_result.unwrap_err());
    }

    #[tokio::test]
    async fn a_panic_in_the_terminal_stops_the_run_and_keeps_its_result() {
        let token = CancellationToken::new();
        let stopped = token.clone();
        let run: Run = Box::pin(async move {
            stopped.cancelled().await;
            Ok(CompactString::const_new("saved"))
        });

        let tui: Tui = Box::pin(async {
            std::hint::black_box(None::<()>).unwrap();
            Ok(())
        });
        let tx = unbounded_channel().0;

        let (summary, tui_result) = within_a_test(join_run_and_tui(run, tui, token, tx)).await;

        assert_eq!(summary.unwrap(), "saved");
        drop(tui_result.unwrap_err());
    }

    #[tokio::test]
    async fn a_failed_run_closes_the_terminal() {
        let (tx, mut rx) = unbounded_channel();
        let run: Run = Box::pin(async { Err(eyre!("the save failed")) });
        let tui: Tui = Box::pin(async move {
            let event = rx.recv().await;
            assert!(matches!(event, Some(Event::App(AppEvent::Quit))));
            Ok(())
        });

        let (summary, tui_result) =
            within_a_test(join_run_and_tui(run, tui, CancellationToken::new(), tx)).await;

        drop(summary.unwrap_err());
        tui_result.unwrap();
    }

    // Returns the proxy that was saved, as it appears in the JSON output.
    async fn run_with_failing_downloads() -> serde_json::Value {
        const EXIT_IP: &str =
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n192.0.2.1";

        let directory = temp_directory("failing-downloads");
        let (working_proxy, _) = serve(vec![EXIT_IP]).await;
        let source = directory.join("proxies.txt");
        std::fs::write(&source, working_proxy.to_string()).unwrap();

        // Each database gets three tries. The source is a file and the check
        // goes through the proxy under test, so only the downloads use this.
        let (download_proxy, tries) = serve(vec![NO_TUNNEL; 6]).await;

        let mut config = test_config(move |raw| {
            raw.checking.check_url = Some("http://127.0.0.1:9/".parse().unwrap());
            raw.output.json.enabled = true;
            raw.output.json.include_asn = true;
            raw.output.json.include_geolocation = true;
            raw.scraping.proxy = Some(format!("http://{download_proxy}").parse().unwrap());
            raw.scraping.http.enabled = true;
            raw.scraping.http.urls = vec![SourceConfig::Simple(source.to_str().unwrap().into())];
            raw.scraping.socks4.enabled = false;
            raw.scraping.socks5.enabled = false;
        })
        .await;
        config.output.path.clone_from(&directory);

        let (tx, mut rx) = unbounded_channel();
        let summary = main_task(Arc::new(config), CancellationToken::new(), tx).await.unwrap();

        assert!(summary.starts_with("Saved 1 of 1 proxy"), "{summary}");
        drop(summary);
        assert_eq!(tries.lock().len(), 6);
        drop(tries);

        assert_eq!(finished_downloads(&mut rx), [("ASN", false), ("geolocation", false)]);
        drop(rx);

        assert_eq!(
            std::fs::read_to_string(directory.join("proxies/all.txt")).unwrap(),
            format!("http://{working_proxy}")
        );
        let read_json = |name: &str| -> serde_json::Value {
            let text = std::fs::read_to_string(directory.join(name)).unwrap();
            serde_json::from_str(&text).unwrap()
        };
        let json = read_json("proxies.json");
        assert_eq!(json, read_json("proxies_pretty.json"));

        std::fs::remove_dir_all(directory).unwrap();
        json.pointer("/0").unwrap().clone()
    }

    #[tokio::test]
    async fn a_failed_download_falls_back_on_the_cached_ip_databases() {
        let _cache = cache::take().await;
        let proxy = run_with_failing_downloads().await;
        assert_eq!(proxy.pointer("/exit_ip").unwrap(), "192.0.2.1");
        assert!(proxy.pointer("/asn").unwrap().is_null());
        assert!(proxy.pointer("/geolocation").unwrap().is_null());
        drop(proxy);

        let paths = [
            cache::database_path(ipdb::DbType::Asn).await,
            cache::database_path(ipdb::DbType::Geo).await,
        ];
        let cached = cache::database(7);
        for path in &paths {
            std::fs::write(path, &cached).unwrap();
        }

        let proxy = run_with_failing_downloads().await;
        assert_eq!(proxy.pointer("/exit_ip").unwrap(), "192.0.2.1");
        assert_eq!(proxy.pointer("/asn/autonomous_system_number").unwrap(), 7_u32);
        assert!(proxy.pointer("/geolocation").unwrap().is_object());
        drop(proxy);
        for path in paths {
            assert_eq!(std::fs::read(path).unwrap(), cached);
        }
    }
}
