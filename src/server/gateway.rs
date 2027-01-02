//! The rotating proxy: an HTTP and SOCKS5 proxy on one port, which sends every
//! connection through another proxy of the pool. What is meant for the server
//! itself, as from a browser that opens its address, goes to the API.
//!
//! Free proxies are slow and fail a lot, and a client shouldn't notice. So the
//! next proxy is tried as soon as one fails or takes longer than usual, and the
//! first to deliver an answer wins.

use std::{
    convert::Infallible,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, atomic::Ordering},
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::body::Body;
use base64::{Engine as _, prelude::BASE64_STANDARD};
use color_eyre::eyre::{WrapErr as _, eyre};
use compact_str::{CompactString, format_compact};
use http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri,
    header::{
        CONNECTION, CONTENT_TYPE, EXPECT, HOST, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE,
        TRAILER, TRANSFER_ENCODING, UPGRADE,
    },
    uri::Scheme,
};
use hyper::{
    body::{Body as _, Bytes, Frame, Incoming, SizeHint},
    service::service_fn,
};
use hyper_util::{
    client::legacy::connect::{
        HttpConnector,
        proxy::{SocksV4, SocksV5, Tunnel},
    },
    rt::{TokioIo, TokioTimer},
};
use tokio::{
    io::{
        AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf, copy_bidirectional,
    },
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{Instant, sleep, timeout},
};
use tower::{Service as _, service_fn as connector_fn};

use super::{
    api,
    app::Server,
    auth::{CHALLENGE, Credentials},
    filter::{Filter, Wish},
    pool::PooledProxy,
    socks5::{self, Reply},
};
use crate::{
    HashMap,
    checker::resolve_for_socks4,
    proxy::{Proxy, ProxyType},
    utils::pretty_error,
};

// With the best quarter of the pool to choose from, this many failures in a row
// mean that the site is the problem.
const MAX_ATTEMPTS: usize = 8;
const MAX_ATTEMPTS_AT_ONCE: usize = 3;
// How long an attempt is alone before the next one joins it: as long as this
// proxy usually takes, within these limits.
const MIN_HEAD_START: Duration = Duration::from_millis(250);
const MAX_HEAD_START: Duration = Duration::from_secs(2);

// How long clients wait for the first proxies after a start.
const WARM_UP: Duration = Duration::from_secs(30);
// How long a client may take to say what it wants.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(60);
// In most protocols the client speaks first, and at once.
const FIRST_WORDS_TIMEOUT: Duration = Duration::from_millis(500);
// Some pages take long, and only the client knows how long is too long.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
// Proxies vanish without closing their connections.
const KEEP_ALIVE: Duration = Duration::from_secs(60);

// The one that has gone unused for the longest makes room for a new one.
const MAX_SESSIONS: usize = 10_000;

const TLS_HANDSHAKE: u8 = 22;
const TLS_ALERT: u8 = 21;
const TLS_HEADER_BYTES: usize = 5;
const TLS_MESSAGE_HEADER_BYTES: usize = 4;
const MAX_TLS_RECORD_BYTES: usize = 16 * 1024;

// Tells this server from all the others, see `leads_back`.
const INSTANCE: HeaderName = HeaderName::from_static("x-instance");

struct Session {
    proxy: Arc<Proxy>,
    // Whether this proxy has got an answer for the session.
    worked: bool,
    last_used: Instant,
}

struct Gateway {
    server: Arc<Server>,
    api: axum::Router,
    connector: HttpConnector,
    sessions: parking_lot::Mutex<HashMap<CompactString, Session>>,
}

/// A connection to a proxy during the handshake, read byte by byte. The
/// connectors drop what comes right after the proxy's reply, and that can be a
/// greeting of the site.
struct ProxyStream(TcpStream);

impl AsyncRead for ProxyStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut byte = [0];
        let mut read = ReadBuf::new(&mut byte);
        ready!(Pin::new(&mut self.0).poll_read(cx, &mut read))?;
        buf.put_slice(read.filled());
        Poll::Ready(Ok(()))
    }
}

#[expect(clippy::missing_trait_methods, reason = "a handshake has nothing to write vectored")]
impl AsyncWrite for ProxyStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// The body of an answer, which casts doubt on the proxy if it breaks off.
struct WatchedBody {
    body: Body,
    proxy: Arc<Proxy>,
    server: Arc<Server>,
}

impl hyper::body::Body for WatchedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let polled = Pin::new(&mut self.body).poll_frame(cx);
        if matches!(polled, Poll::Ready(Some(Err(_)))) {
            self.server.pool.doubt(&self.proxy);
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// What a client sends first.
enum FirstWords {
    /// Safe to send through one proxy after another: until it is answered,
    /// nothing has happened on the site. What the client sent right after it
    /// isn't, as that can already be a request.
    ClientHello {
        hello: Bytes,
        rest: Bytes,
    },
    Other(Bytes),
}

pub async fn serve(listener: TcpListener, server: Arc<Server>) -> ! {
    let gateway = Arc::new(Gateway::new(server));
    loop {
        match listener.accept().await {
            Ok((client, address)) => {
                tokio::spawn(Arc::clone(&gateway).handle(client, address));
            }
            Err(e) => {
                tracing::warn!("failed to accept a connection: {e}");
                // It could be out of file descriptors, which takes time to pass.
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

impl Gateway {
    fn new(server: Arc<Server>) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.set_keepalive(Some(KEEP_ALIVE));
        connector.set_connect_timeout(Some(server.config.checking.connect_timeout));
        let api = api::router(Arc::clone(&server));
        Self { server, api, connector, sessions: parking_lot::Mutex::default() }
    }

    async fn handle(self: Arc<Self>, client: TcpStream, address: SocketAddr) {
        drop(client.set_nodelay(true));
        let mut first_byte = [0];
        let result = match timeout(CLIENT_TIMEOUT, client.peek(&mut first_byte)).await {
            Ok(Ok(1..)) if first_byte == [socks5::VERSION] => self.handle_socks5(client).await,
            Ok(Ok(1..)) => self.handle_http(client).await,
            // It left without a word, as browsers do with spare connections.
            _ => return,
        };
        if let Err(e) = result {
            tracing::debug!("client {address}: {}", pretty_error(&e));
        }
    }

    async fn handle_socks5(self: Arc<Self>, mut client: TcpStream) -> crate::Result<()> {
        let (destination, wish) = timeout(CLIENT_TIMEOUT, async {
            let has_password = !self.server.settings.password.is_empty();
            let sent = socks5::read_credentials(&mut client, has_password).await?;
            let has_sent = sent.is_some();
            let credentials = sent.unwrap_or_default();
            let wish = if credentials.open(&self.server.settings) {
                self.parse_wish(&credentials.username).inspect_err(|e| {
                    tracing::warn!("{}", pretty_error(e));
                })
            } else {
                Err(eyre!("wrong password"))
            };
            if has_sent {
                socks5::answer_credentials(&mut client, wish.is_ok()).await?;
            }
            let wish = wish?;
            crate::Result::Ok((socks5::read_destination(&mut client).await?, wish))
        })
        .await??;

        self.server.requests.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = self.wait_for_proxies(&wish).await {
            self.give_up(&destination, &e);
            return Ok(socks5::reply(&mut client, Reply::GeneralFailure).await?);
        }
        socks5::reply(&mut client, Reply::Succeeded).await?;
        self.tunnel(client, destination, &wish).await
    }

    async fn handle_http(self: Arc<Self>, client: TcpStream) -> crate::Result<()> {
        let service = service_fn(move |request: Request<Incoming>| {
            let gateway = Arc::clone(&self);
            async move { gateway.answer(request.map(Body::new)).await }
        });
        hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(CLIENT_TIMEOUT)
            .preserve_header_case(true)
            .serve_connection(TokioIo::new(client), service)
            .with_upgrades()
            .await?;
        Ok(())
    }

    async fn answer(self: Arc<Self>, request: Request<Body>) -> Result<Response<Body>, Infallible> {
        // Only a proxy is told the whole address.
        if request.uri().host().is_none_or(str::is_empty) {
            let mut response = self.api.clone().call(request).await?;
            response.headers_mut().insert(INSTANCE, self.server.instance.into());
            return Ok(response);
        }
        Ok(self.pass_on(request).await)
    }

    async fn pass_on(self: Arc<Self>, request: Request<Body>) -> Response<Body> {
        let wish = match Credentials::from_headers(request.headers(), &PROXY_AUTHORIZATION) {
            Ok(credentials) if !credentials.open(&self.server.settings) => {
                let mut response = error_response(
                    StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                    "This proxy needs a password",
                );
                response.headers_mut().insert(PROXY_AUTHENTICATE, CHALLENGE);
                return response;
            }
            Ok(credentials) => self.parse_wish(&credentials.username),
            Err(e) => Err(e),
        };
        let wish = match wish {
            Ok(wish) => wish,
            Err(e) => {
                tracing::warn!("{}", pretty_error(&e));
                return error_response(StatusCode::BAD_REQUEST, &pretty_error(&e));
            }
        };
        let destination = request.uri().clone();
        let is_tunnel = request.method() == Method::CONNECT;
        if is_tunnel && destination.port().is_none() {
            return error_response(StatusCode::BAD_REQUEST, "CONNECT needs a port");
        }
        if !is_tunnel && destination.scheme() != Some(&Scheme::HTTP) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "Only http:// can be asked for directly, everything else needs CONNECT",
            );
        }

        self.server.requests.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = self.wait_for_proxies(&wish).await {
            self.give_up(&destination, &e);
            return error_response(StatusCode::SERVICE_UNAVAILABLE, &pretty_error(&e));
        }

        if is_tunnel {
            tokio::spawn(async move {
                let result = match hyper::upgrade::on(request).await {
                    Ok(client) => self.tunnel(TokioIo::new(client), destination, &wish).await,
                    Err(e) => Err(e.into()),
                };
                if let Err(e) = result {
                    tracing::debug!("{}", pretty_error(&e));
                }
            });
            return Response::default();
        }

        self.forward(request, &wish).await.unwrap_or_else(|e| {
            self.give_up(&destination, &e);
            error_response(StatusCode::BAD_GATEWAY, &pretty_error(&e))
        })
    }

    fn give_up(&self, destination: &Uri, e: &color_eyre::Report) {
        self.server.failed_requests.fetch_add(1, Ordering::Relaxed);
        tracing::warn!("{}: {}", shown(destination), pretty_error(e));
    }

    fn parse_wish(&self, username: &str) -> crate::Result<Wish> {
        Wish::parse(username, &self.server.settings.proxy_countries)
    }

    async fn wait_for_proxies(&self, wish: &Wish) -> crate::Result<()> {
        let pool = &self.server.pool;
        let started = Instant::now();
        while !pool.has(&wish.filter) {
            if !self.server.is_starting() || started.elapsed() > WARM_UP {
                return Err(if pool.len() == 0 {
                    eyre!("no working proxies yet, try again soon")
                } else {
                    eyre!("no working proxy matches")
                });
            }
            sleep(Duration::from_millis(200)).await;
        }
        Ok(())
    }

    /// Connects a client that was told it's already connected, so failing means
    /// hanging up on it.
    async fn tunnel<C>(&self, mut client: C, destination: Uri, wish: &Wish) -> crate::Result<()>
    where
        C: AsyncRead + AsyncWrite + Unpin,
    {
        let first_words = read_first_words(&mut client).await?;
        let connected = match first_words {
            FirstWords::ClientHello { hello, rest } => {
                self.connect_tls(&destination, hello, rest, wish).await
            }
            FirstWords::Other(words) => self.connect(&destination, words, wish).await,
        };
        let (mut upstream, reply) = match connected {
            Ok(connected) => connected,
            Err(e) => {
                self.give_up(&destination, &e);
                return Ok(());
            }
        };
        client.write_all(&reply).await?;
        drop(reply);
        copy_bidirectional(&mut client, &mut upstream).await?;
        Ok(())
    }

    /// Returns a connection on which the site has answered, and that answer.
    async fn connect_tls(
        &self,
        destination: &Uri,
        hello: Bytes,
        rest: Bytes,
        wish: &Wish,
    ) -> crate::Result<(TcpStream, Bytes)> {
        let answer_timeout = self.server.config.checking.timeout;
        let (proxy, (mut stream, answer)) = self
            .race(destination, wish, |proxy| {
                let stream = self.open(&proxy, Some(destination.clone()));
                let hello = hello.clone();
                async move {
                    let mut stream = stream.await?;
                    timeout(answer_timeout, async {
                        stream.write_all(&hello).await?;
                        drop(hello);
                        let mut answer = vec![0; MAX_TLS_RECORD_BYTES];
                        let length = stream.read(&mut answer).await?;
                        answer.truncate(length);
                        match answer.first() {
                            Some(&(TLS_HANDSHAKE | TLS_ALERT)) => Ok((stream, answer.into())),
                            Some(_) => Err(eyre!("answered with something other than TLS")),
                            None => Err(eyre!("hung up instead of answering")),
                        }
                    })
                    .await?
                }
            })
            .await?;
        self.server.pool.report(&proxy, true);
        stream.write_all(&rest).await.inspect_err(|_| self.server.pool.doubt(&proxy))?;
        Ok((stream, answer))
    }

    /// Returns a connection to the site as far as the proxy knows, with what
    /// the client said first already sent.
    async fn connect(
        &self,
        destination: &Uri,
        words: Bytes,
        wish: &Wish,
    ) -> crate::Result<(TcpStream, Bytes)> {
        let (proxy, mut stream) = self
            .race(destination, wish, |proxy| self.open(&proxy, Some(destination.clone())))
            .await?;
        stream.write_all(&words).await.inspect_err(|_| self.server.pool.doubt(&proxy))?;
        Ok((stream, Bytes::new()))
    }

    async fn forward(&self, request: Request<Body>, wish: &Wish) -> crate::Result<Response<Body>> {
        let (mut head, body) = request.into_parts();
        let destination = head.uri.clone();
        remove_connection_headers(&mut head.headers);
        head.headers.remove(EXPECT);
        head.headers.insert(HOST, HeaderValue::from_str(&shown(&destination))?);

        // An HTTP proxy fetches the page itself. Not all of them connect to
        // port 80 when asked to.
        let open = |proxy: &Proxy| {
            let tunnel = (proxy.protocol != ProxyType::Http).then(|| destination.clone());
            self.open(proxy, tunnel)
        };

        if !(head.method.is_safe() && body.is_end_stream()) {
            // The site may act on it, so it must not get it twice.
            let (proxy, stream) = self.race(&destination, wish, |proxy| open(&proxy)).await?;
            let request = Request::from_parts(prepare(head, &proxy)?, body);
            let response =
                send(stream, request).await.inspect_err(|_| self.server.pool.doubt(&proxy))?;
            return Ok(self.watch(response, proxy));
        }

        // Shown if every proxy gets one, as then it comes from the site.
        let refusal = Arc::new(parking_lot::Mutex::new(None));
        let raced = self
            .race(&destination, wish, |proxy| {
                let stream = open(&proxy);
                let head = prepare(head.clone(), &proxy);
                let refusal = Arc::clone(&refusal);
                async move {
                    let request = Request::from_parts(head?, Body::empty());
                    let response =
                        timeout(RESPONSE_TIMEOUT, send(stream.await?, request)).await??;
                    let status = response.status();
                    match status {
                        StatusCode::BAD_GATEWAY
                        | StatusCode::SERVICE_UNAVAILABLE
                        | StatusCode::GATEWAY_TIMEOUT => {
                            *refusal.lock() = Some(response);
                            Err(eyre!("answered {status}"))
                        }
                        _ => Ok(response),
                    }
                }
            })
            .await;
        match raced {
            Ok((proxy, response)) => {
                self.server.pool.report(&proxy, true);
                Ok(self.watch(response, proxy))
            }
            Err(e) => refusal.lock().take().ok_or(e),
        }
    }

    fn watch(&self, response: Response<Body>, proxy: Arc<Proxy>) -> Response<Body> {
        let server = Arc::clone(&self.server);
        response.map(|body| Body::new(WatchedBody { body, proxy, server }))
    }

    /// Connects to the proxy, and through it to the destination if there is
    /// one.
    fn open(
        &self,
        proxy: &Proxy,
        destination: Option<Uri>,
    ) -> impl Future<Output = crate::Result<TcpStream>> + Send + use<> {
        let mut connector = self.connector.clone();
        let address = Uri::try_from(format!("http://{}:{}", proxy.host, proxy.port));
        let protocol = proxy.protocol;
        let auth = proxy.auth.clone();
        let connect_timeout = self.server.config.checking.connect_timeout;
        async move {
            let address = address?;
            timeout(connect_timeout, async {
                let Some(destination) = destination else {
                    return crate::Result::Ok(connector.call(address).await?.into_inner());
                };
                let connector = connector_fn(move |address| {
                    let connecting = connector.call(address);
                    async move {
                        connecting
                            .await
                            .map(|stream| TokioIo::new(ProxyStream(stream.into_inner())))
                    }
                });
                let stream = match protocol {
                    ProxyType::Http => {
                        let mut tunnel = Tunnel::new(address, connector);
                        if let Some(auth) = auth {
                            tunnel = tunnel.with_auth(basic_auth(&auth.username, &auth.password)?);
                        }
                        tunnel.call(destination).await?
                    }
                    ProxyType::Socks4 => {
                        let destination = with_address(destination).await?;
                        SocksV4::new(address, connector).call(destination).await?
                    }
                    ProxyType::Socks5 => {
                        let mut socks = SocksV5::new(address, connector);
                        if let Some(auth) = auth {
                            socks = socks.with_auth(auth.username.into(), auth.password.into());
                        }
                        socks.call(destination).await?
                    }
                };
                Ok(stream.into_inner().0)
            })
            .await
            .wrap_err("took too long to connect")?
        }
    }

    /// Makes attempts through different proxies until one of them succeeds.
    async fn race<T, F, Fut>(
        &self,
        destination: &Uri,
        wish: &Wish,
        attempt: F,
    ) -> crate::Result<(Arc<Proxy>, T)>
    where
        T: Send + 'static,
        F: Fn(Arc<Proxy>) -> Fut,
        Fut: Future<Output = crate::Result<T>> + Send + 'static,
    {
        let pool = &self.server.pool;
        let mut attempts = JoinSet::new();
        let mut tried = Vec::new();
        let mut failed: Vec<Arc<Proxy>> = Vec::new();

        loop {
            let mut head_start = None;
            if tried.len() < MAX_ATTEMPTS
                && attempts.len() < MAX_ATTEMPTS_AT_ONCE
                && let Some(next) = self.choose(wish, &tried)
            {
                let PooledProxy { proxy, latency, .. } = next;
                // Only a failure moves a session to another proxy.
                head_start =
                    wish.session.is_none().then(|| latency.clamp(MIN_HEAD_START, MAX_HEAD_START));
                tried.push(Arc::clone(&proxy));
                let attempt = attempt(Arc::clone(&proxy));
                attempts.spawn(async move { (proxy, attempt.await) });
            }

            let result = tokio::select! {
                result = attempts.join_next() => result,
                () = sleep(head_start.unwrap_or_default()), if head_start.is_some() => continue,
            };
            match result {
                Some(Ok((proxy, Ok(value)))) => {
                    // Through this proxy it works, so the others are to blame.
                    // An IPv6 address is more than many of them can handle.
                    if !destination.host().is_some_and(|host| host.starts_with('[')) {
                        for proxy in failed {
                            pool.report(&proxy, false);
                        }
                    }
                    self.settle(wish, &proxy);
                    return Ok((proxy, value));
                }
                Some(Ok((proxy, Err(e)))) => {
                    tracing::debug!(
                        "{} through {}: {}",
                        shown(destination),
                        proxy.shown(),
                        pretty_error(&e)
                    );
                    failed.push(proxy);
                }
                Some(Err(e)) => return Err(e.into()),
                None => break,
            }
        }

        let Some(first) = tried.first() else {
            return Err(eyre!("no working proxy matches"));
        };
        self.move_back(wish, first, &tried);
        // It can be the site or our own network just as well.
        for proxy in &failed {
            pool.doubt(proxy);
        }
        Err(eyre!("tried {} proxies, and none got an answer", tried.len()))
    }

    /// The proxy for the next attempt. Everyone in a session gets the same one,
    /// however many of them ask at once.
    fn choose(&self, wish: &Wish, tried: &[Arc<Proxy>]) -> Option<PooledProxy> {
        let pool = &self.server.pool;
        let Some(name) = &wish.session else {
            return self.next(&wish.filter, tried);
        };
        let mut sessions = self.sessions.lock();
        if let Some(session) = sessions.get_mut(name)
            && !tried.contains(&session.proxy)
            && let Some(current) = pool.get(&session.proxy, &wish.filter)
        {
            session.last_used = Instant::now();
            return Some(current);
        }
        let next = self.next(&wish.filter, tried)?;
        if sessions.len() >= MAX_SESSIONS && !sessions.contains_key(name) {
            let oldest = sessions.iter().min_by_key(|(_, session)| session.last_used);
            if let Some(oldest) = oldest.map(|(name, _)| name.clone()) {
                sessions.remove(&oldest);
            }
        }
        let session =
            Session { proxy: Arc::clone(&next.proxy), worked: false, last_used: Instant::now() };
        sessions.insert(name.clone(), session);
        drop(sessions);
        Some(next)
    }

    /// SOCKS4 proxies come last. The names of sites are looked up here for them,
    /// where the DNS server sees them and may lie about sites that are blocked.
    fn next(&self, filter: &Filter, tried: &[Arc<Proxy>]) -> Option<PooledProxy> {
        let pool = &self.server.pool;
        pool.next(&Filter { takes_names: true, ..filter.clone() }, tried)
            .or_else(|| pool.next(filter, tried))
    }

    fn settle(&self, wish: &Wish, proxy: &Arc<Proxy>) {
        if let Some(name) = &wish.session
            && let Some(session) = self.sessions.lock().get_mut(name)
            && session.proxy == *proxy
        {
            session.worked = true;
        }
    }

    /// When nothing worked, the site may be to blame, and that's no reason for a
    /// session to change its proxy, unless it's already using the new one.
    fn move_back(&self, wish: &Wish, first: &Arc<Proxy>, tried: &[Arc<Proxy>]) {
        if let Some(name) = &wish.session
            && let Some(session) = self.sessions.lock().get_mut(name)
            && !session.worked
            && tried.contains(&session.proxy)
        {
            session.proxy = Arc::clone(first);
        }
    }
}

/// The same destination by its address, or by its name if it has no IPv4 one, as
/// a few SOCKS4 proxies take that too.
async fn with_address(destination: Uri) -> crate::Result<Uri> {
    let host = destination.host().unwrap_or_default().into();
    let port = destination.port_u16().unwrap_or(80);
    Ok(match resolve_for_socks4(host, port).await.first() {
        Some(address) => format!("http://{address}").try_into()?,
        None => destination,
    })
}

/// Whether this proxy is the server itself, under an address it can't know: that
/// of a router or of the computer around its container. It gets into the lists
/// like any other open proxy.
pub async fn leads_back(proxy: &Proxy, instance: u64, patience: Duration) -> bool {
    let ask = async {
        let stream = TcpStream::connect((proxy.host.as_str(), proxy.port)).await?;
        let host = format_compact!("{}:{}", proxy.host, proxy.port);
        let request = Request::get("/").header(HOST, host.as_str()).body(Body::empty())?;
        crate::Result::Ok(send(stream, request).await?.headers().get(INSTANCE).cloned())
    };
    timeout(patience, ask).await.is_ok_and(|answer| {
        answer.is_ok_and(|found| found.is_some_and(|found| found == HeaderValue::from(instance)))
    })
}

/// Reads until it's clear whether this is the start of a TLS connection.
async fn read_first_words<C>(client: &mut C) -> crate::Result<FirstWords>
where
    C: AsyncRead + Unpin,
{
    let mut words = Vec::with_capacity(4096);
    let hello_length = timeout(FIRST_WORDS_TIMEOUT, async {
        loop {
            if let Some(length) = client_hello_length(&words) {
                return Ok(length);
            }
            if client.read_buf(&mut words).await? == 0 {
                return crate::Result::Ok(0);
            }
        }
    })
    .await
    .unwrap_or(Ok(0))?;
    let mut hello = Bytes::from(words);
    if hello_length == 0 {
        return Ok(FirstWords::Other(hello));
    }
    let rest = hello.split_off(hello_length);
    Ok(FirstWords::ClientHello { hello, rest })
}

/// How long the `ClientHello` is, once all of it is there. 0 if it's something
/// else.
fn client_hello_length(words: &[u8]) -> Option<usize> {
    let Some((&[record_type, _, _, high, low], message)) =
        words.split_first_chunk::<TLS_HEADER_BYTES>()
    else {
        return words.first().is_some_and(|&first| first != TLS_HANDSHAKE).then_some(0);
    };
    let record_bytes = (usize::from(high) << 8_u32) | usize::from(low);
    if record_type != TLS_HANDSHAKE || record_bytes > MAX_TLS_RECORD_BYTES {
        return Some(0);
    }
    let &[_, high, middle, low] = message.first_chunk::<TLS_MESSAGE_HEADER_BYTES>()?;
    let message_bytes =
        (usize::from(high) << 16_u32) | (usize::from(middle) << 8_u32) | usize::from(low);
    // Split over several records, it isn't worth putting back together.
    if message_bytes.saturating_add(TLS_MESSAGE_HEADER_BYTES) > record_bytes {
        return Some(0);
    }
    (message.len() >= record_bytes).then(|| record_bytes.saturating_add(TLS_HEADER_BYTES))
}

fn basic_auth(username: &str, password: &str) -> crate::Result<HeaderValue> {
    let credentials = BASE64_STANDARD.encode(format_compact!("{username}:{password}"));
    Ok(HeaderValue::try_from(format!("Basic {credentials}"))?)
}

/// The host and the port, without the path and the password, which are nobody's
/// business in the logs.
fn shown(destination: &Uri) -> CompactString {
    let host = destination.host().unwrap_or_default();
    destination.port().map_or_else(|| host.into(), |port| format_compact!("{host}:{port}"))
}

fn error_response(status: StatusCode, message: &str) -> Response<Body> {
    let mut response = Response::new(Body::from(format!("{message}\n")));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    response
}

/// Removes what is meant for the next hop only.
fn remove_connection_headers(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        CONNECTION,
        PROXY_AUTHENTICATE,
        PROXY_AUTHORIZATION,
        TE,
        TRAILER,
        TRANSFER_ENCODING,
        UPGRADE,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
    ] {
        headers.remove(name);
    }
}

fn prepare(mut head: http::request::Parts, proxy: &Proxy) -> crate::Result<http::request::Parts> {
    if proxy.protocol == ProxyType::Http {
        if let Some(auth) = &proxy.auth {
            head.headers.insert(PROXY_AUTHORIZATION, basic_auth(&auth.username, &auth.password)?);
        }
    } else {
        head.uri = head.uri.path_and_query().map_or_else(Uri::default, |path| path.clone().into());
    }
    Ok(head)
}

async fn send(stream: TcpStream, request: Request<Body>) -> crate::Result<Response<Body>> {
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .handshake(TokioIo::new(stream))
        .await?;
    tokio::spawn(connection);
    let mut response = sender.send_request(request).await?;
    if response.status() == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        return Err(eyre!("the proxy wants a password"));
    }
    remove_connection_headers(response.headers_mut());
    Ok(response.map(Body::new))
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{Arc, atomic::Ordering},
        time::Duration,
    };

    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{TcpListener, TcpStream},
        time::{Instant, sleep, timeout},
    };

    use super::{Gateway, MAX_SESSIONS, Wish, client_hello_length, leads_back, serve};
    use crate::{
        http::tests::{Requests, serve as serve_replies, serve_then_stall},
        proxy::Proxy,
        server::{
            app::{
                Server,
                tests::{http_proxy, server_with, socks4_proxy},
            },
            filter::Filter,
            pool::NEW_PROXY_RELIABILITY,
        },
        utils::tests::capture_logs,
    };

    const HANG_UP: &str = "";
    const UNAVAILABLE: &str =
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 6\r\nConnection: close\r\n\r\nclosed";
    const WANTS_PASSWORD: &str = "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: \
                                  0\r\nConnection: close\r\n\r\n";
    // A record with a message of four bytes.
    const CLIENT_HELLO: &[u8] = &[22, 3, 1, 0, 8, 1, 0, 0, 4, 1, 2, 3, 4];
    const SERVER_HELLO: &[u8] = &[22, 3, 3, 0, 1, 2];

    fn page(text: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        )
    }

    // Proxies that answer one connection per reply each.
    async fn proxies<const N: usize>(replies: [Vec<String>; N]) -> (Vec<Proxy>, Vec<Requests>) {
        let mut proxies = Vec::new();
        let mut requests = Vec::new();
        for replies in replies {
            let (address, received) = serve_replies(replies).await;
            proxies.push(http_proxy(address));
            requests.push(received);
        }
        (proxies, requests)
    }

    // A proxy that opens every tunnel, and answers what comes through itself.
    async fn tunnel_proxy(answer: &'static [u8]) -> (Proxy, Requests) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Requests::default();
        let received = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let head = read_head(&mut client).await;
                received.lock().push(head);
                client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                let mut words = [0; 64];
                let length = client.read(&mut words).await.unwrap();
                received.lock().push(format!("{:?}", words.get(..length).unwrap()));
                client.write_all(answer).await.unwrap();
                let length = client.read(&mut words).await.unwrap_or_default();
                received.lock().push(format!("{:?}", words.get(..length).unwrap()));
            }
        });
        (http_proxy(address), requests)
    }

    async fn read_head(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        String::from_utf8(head).unwrap()
    }

    async fn gateway(server: &Arc<Server>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, Arc::clone(server)));
        address
    }

    // The whole answer to a request that asks for the connection to be closed.
    async fn exchange(gateway: SocketAddr, request: &str) -> String {
        let mut client = TcpStream::connect(gateway).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        timeout(Duration::from_secs(20), client.read_to_string(&mut answer))
            .await
            .unwrap()
            .unwrap();
        answer
    }

    async fn get(gateway: SocketAddr, headers: &str) -> String {
        let request = format!(
            "GET http://site.test/page HTTP/1.1\r\nHost: x\r\n{headers}Connection: close\r\n\r\n"
        );
        exchange(gateway, &request).await
    }

    fn with_username(username: &str) -> String {
        with_credentials(&format!("{username}:whatever"))
    }

    fn with_credentials(credentials: &str) -> String {
        use base64::Engine as _;
        let credentials = base64::prelude::BASE64_STANDARD.encode(credentials);
        format!("Proxy-Authorization: Basic {credentials}\r\n")
    }

    // In the order the proxies were given in.
    fn reliabilities(server: &Server, proxies: &[u16]) -> Vec<f64> {
        let list = server.pool.list(&Filter::default());
        proxies
            .iter()
            .map(|&port| list.iter().find(|pooled| pooled.proxy.port == port).unwrap().reliability)
            .collect()
    }

    fn ports(proxies: &[Proxy]) -> Vec<u16> {
        proxies.iter().map(|proxy| proxy.port).collect()
    }

    #[tokio::test]
    async fn another_proxy_takes_over_from_one_that_fails() {
        let (proxies, requests) = proxies([
            vec![HANG_UP.into()],
            vec![WANTS_PASSWORD.into()],
            vec![UNAVAILABLE.into()],
            vec![page("hello")],
        ])
        .await;
        let ports = ports(&proxies);
        let server = server_with(proxies).await;

        let answer = get(gateway(&server).await, "").await;

        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.ends_with("\r\n\r\nhello"), "{answer}");
        assert!(requests.iter().all(|requests| requests.lock().len() == 1));
        let reliabilities = reliabilities(&server, &ports);
        let (last, failed) = reliabilities.split_last().unwrap();
        assert!(*last > NEW_PROXY_RELIABILITY, "{reliabilities:?}");
        assert!(
            failed.iter().all(|&reliability| reliability < NEW_PROXY_RELIABILITY),
            "{reliabilities:?}"
        );
    }

    #[tokio::test]
    async fn a_slow_proxy_is_overtaken_and_not_blamed() {
        let (slow, _held) = serve_then_stall("").await;
        let (fast, _) = serve_replies(vec![page("fast")]).await;
        let server = server_with(vec![http_proxy(slow), http_proxy(fast)]).await;
        let started = Instant::now();

        let answer = get(gateway(&server).await, "").await;

        assert!(answer.ends_with("fast"), "{answer}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(reliabilities(&server, &[slow.port()]), [NEW_PROXY_RELIABILITY]);
    }

    #[tokio::test]
    async fn a_request_that_changes_something_is_sent_once() {
        for failure in [HANG_UP, WANTS_PASSWORD] {
            let (proxies, requests) = proxies([vec![failure.into()], vec![page("again")]]).await;
            let server = server_with(proxies).await;

            let answer = exchange(
                gateway(&server).await,
                "POST http://site.test/pay HTTP/1.1\r\nHost: site.test\r\nContent-Length: \
                 0\r\nConnection: close\r\n\r\n",
            )
            .await;

            assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
            let received: Vec<_> = requests.iter().map(|requests| requests.lock().len()).collect();
            assert_eq!(received, [1, 0]);
            // It could be the proxy, so it's checked right away.
            assert_eq!(server.pool.take_due(10).len(), 1);
        }
    }

    #[tokio::test]
    async fn a_proxy_that_breaks_off_an_answer_is_checked_at_once() {
        for method in ["GET", "POST"] {
            let cut = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhalf";
            let (proxies, requests) = proxies([vec![cut.into()], vec![page("again")]]).await;
            let broken = proxies.first().unwrap().port;
            let server = server_with(proxies).await;

            let request = format!(
                "{method} http://site.test/ HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n"
            );
            let answer = exchange(gateway(&server).await, &request).await;

            assert!(answer.ends_with("\r\n\r\nhalf"), "{answer}");
            let received: Vec<_> = requests.iter().map(|requests| requests.lock().len()).collect();
            assert_eq!(received, [1, 0]);
            let due = server.pool.take_due(10);
            assert_eq!(due.iter().map(|proxy| proxy.port).collect::<Vec<_>>(), [broken]);
        }
    }

    #[tokio::test]
    async fn an_error_every_proxy_gets_is_shown_as_the_site_sent_it() {
        let (proxies, _) = proxies([vec![UNAVAILABLE.into()], vec![UNAVAILABLE.into()]]).await;
        let ports = ports(&proxies);
        let server = server_with(proxies).await;

        let answer = get(gateway(&server).await, "").await;

        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
        assert!(answer.ends_with("closed"), "{answer}");
        // Whose fault it was is for the checks to find out, and right away.
        assert_eq!(reliabilities(&server, &ports), [NEW_PROXY_RELIABILITY; 2]);
        assert_eq!(server.pool.take_due(10).len(), 2);
    }

    #[tokio::test]
    async fn the_site_sees_the_request_without_what_was_meant_for_us() {
        let logs = capture_logs();
        let (proxies, requests) = proxies([vec![page("")]]).await;
        let server = server_with(proxies).await;

        let request = format!(
            "GET http://me:secret@site.test:81/page?q=private HTTP/1.1\r\nHost: x\r\nX-Kept: \
             1\r\nX-Hop: 1\r\n{}Proxy-Connection: close\r\nConnection: close, X-Hop\r\n\r\n",
            with_username("session-a")
        );
        exchange(gateway(&server).await, &request).await;

        let head = requests.first().unwrap().lock().pop().unwrap();
        assert!(head.contains("\r\nX-Kept: 1\r\n"), "{head}");
        let lowercase = head.to_ascii_lowercase();
        assert!(lowercase.contains("\r\nhost: site.test:81\r\n"), "{head}");
        for removed in ["proxy-", "x-hop", "connection:"] {
            assert!(!lowercase.contains(removed), "{head}");
        }
        let logs = logs.text();
        assert!(!logs.contains("secret") && !logs.contains("private"), "{logs}");
    }

    #[tokio::test]
    async fn a_session_stays_with_its_proxy() {
        let (proxies, _) = proxies([
            vec![page("a"), page("a"), page("a"), page("a")],
            vec![page("b"), page("b"), page("b")],
        ])
        .await;
        let gateway = gateway(&server_with(proxies).await).await;
        let session = with_username("session-anna");

        let mut answers = Vec::new();
        for headers in ["", "", &session, "", &session, &session] {
            answers.push(get(gateway, headers).await.pop().unwrap());
        }
        // Without a session they take turns: a, b, then anna gets a.
        assert_eq!(answers, ['a', 'b', 'a', 'b', 'a', 'a']);
    }

    #[tokio::test]
    async fn a_session_moves_on_when_its_proxy_fails() {
        let (proxies, _) =
            proxies([vec![page("a"), HANG_UP.into()], vec![page("b"), page("b")]]).await;
        let gateway = gateway(&server_with(proxies).await).await;
        let session = with_username("session-anna");
        let mut answers = Vec::new();
        for _ in 0..3_u8 {
            answers.push(get(gateway, &session).await.pop().unwrap());
        }
        assert_eq!(answers, ['a', 'b', 'b']);
    }

    #[tokio::test]
    async fn requests_that_start_a_session_together_share_its_proxy() {
        let (proxies, requests) =
            proxies([vec![HANG_UP.into(); 2], vec![page("b"); 2], vec![page("c"); 2]]).await;
        let gateway = gateway(&server_with(proxies).await).await;
        let session = with_username("session-anna");

        let (first, second) = tokio::join!(get(gateway, &session), get(gateway, &session));

        assert!(first.ends_with('b') && second.ends_with('b'), "{first}\n{second}");
        assert_eq!(requests.last().unwrap().lock().len(), 0);
    }

    #[tokio::test]
    async fn a_failed_request_leaves_the_session_where_another_one_worked() {
        let addresses = ["127.0.0.1:1", "127.0.0.1:2"];
        let proxies = addresses.map(|address| http_proxy(address.parse().unwrap()));
        let gateway = Gateway::new(server_with(proxies.into()).await);
        let wish = Wish::parse("session-anna", &[]).unwrap();
        let choose = |tried: &[_]| gateway.choose(&wish, tried).unwrap().proxy;

        let first = choose(&[]);
        let tried = [Arc::clone(&first), choose(&[Arc::clone(&first)])];
        gateway.move_back(&wish, &first, &tried);
        assert_eq!(choose(&[]).port, first.port);

        let second = choose(&[Arc::clone(&first)]);
        gateway.settle(&wish, &second);
        gateway.move_back(&wish, &first, &tried);
        assert_eq!(choose(&[]).port, second.port);
    }

    #[tokio::test]
    async fn the_server_knows_itself_under_any_address() {
        let server = server_with(vec![]).await;
        let itself = http_proxy(gateway(&server).await);
        let twin = http_proxy(gateway(&server_with(vec![]).await).await);
        let (address, _) = serve_replies(vec![page("a site")]).await;
        let patience = Duration::from_secs(20);
        assert!(leads_back(&itself, server.instance, patience).await);
        assert!(!leads_back(&twin, server.instance, patience).await);
        assert!(!leads_back(&http_proxy(address), server.instance, patience).await);
    }

    #[tokio::test]
    async fn a_site_that_is_down_moves_no_session() {
        let (proxies, _) =
            proxies([vec![HANG_UP.into(), page("a")], vec![HANG_UP.into(), page("b")]]).await;
        let gateway = gateway(&server_with(proxies).await).await;
        let session = with_username("session-anna");
        assert!(get(gateway, &session).await.starts_with("HTTP/1.1 502 "));
        assert!(get(gateway, &session).await.ends_with('a'));
    }

    #[tokio::test]
    async fn the_longest_unused_session_makes_room_for_a_new_one() {
        let server = server_with(vec![http_proxy("127.0.0.1:9".parse().unwrap())]).await;
        let gateway = Gateway::new(server);
        let wish = |session: usize| Wish::parse(&format!("session-{session}"), &[]).unwrap();
        for session in 0..MAX_SESSIONS {
            assert!(gateway.choose(&wish(session), &[]).is_some());
        }
        // Used again, so it's no longer the oldest.
        assert!(gateway.choose(&wish(0), &[]).is_some());
        assert!(gateway.choose(&wish(MAX_SESSIONS), &[]).is_some());

        let sessions = gateway.sessions.lock();
        assert_eq!(sessions.len(), MAX_SESSIONS);
        assert!(sessions.contains_key("0") && !sessions.contains_key("1"));
        drop(sessions);
    }

    #[tokio::test]
    async fn requests_count_as_failed_when_the_client_gets_no_answer() {
        const POST: &str = "POST http://site.test/ HTTP/1.1\r\nHost: x\r\nContent-Length: \
                            0\r\nConnection: close\r\n\r\n";
        const SOCKS5: &str = "\u{5}\u{1}\0\u{5}\u{1}\0\u{3}\u{4}site\0P";
        const PAGE: &str = "GET http://site.test/ HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        const NO_PORT: &str = "CONNECT site.test HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        for (request, reply, counts) in [
            (PAGE, Some(page("hello")), (1, 0)),
            (PAGE, Some(UNAVAILABLE.into()), (1, 0)),
            (PAGE, Some(HANG_UP.into()), (1, 1)),
            (PAGE, None, (1, 1)),
            (POST, Some(HANG_UP.into()), (1, 1)),
            (SOCKS5, None, (1, 1)),
            (NO_PORT, None, (0, 0)),
        ] {
            let proxies = match reply {
                Some(reply) => proxies([vec![reply]]).await.0,
                None => Vec::new(),
            };
            let server = server_with(proxies).await;
            let mut client = TcpStream::connect(gateway(&server).await).await.unwrap();
            client.write_all(request.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            timeout(Duration::from_secs(20), client.read_to_end(&mut answer))
                .await
                .unwrap()
                .unwrap();
            let counted = (
                server.requests.load(Ordering::Relaxed),
                server.failed_requests.load(Ordering::Relaxed),
            );
            assert_eq!(counted, counts, "{request:?}: {}", String::from_utf8_lossy(&answer));
        }
    }

    #[tokio::test]
    async fn what_cannot_be_done_is_explained() {
        let (proxies, _) = proxies([vec![]]).await;
        let gateway = gateway(&server_with(proxies).await).await;

        let answer = get(gateway, &with_username("country-de")).await;
        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
        assert!(answer.ends_with("no working proxy matches\n"), "{answer}");

        let answer = get(gateway, &with_username("contry-de")).await;
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
        assert!(answer.contains("unknown 'contry'"), "{answer}");

        let unencrypted =
            "GET https://site.test/ HTTP/1.1\r\nHost: site.test\r\nConnection: close\r\n\r\n";
        let answer = exchange(gateway, unencrypted).await;
        assert!(answer.contains("needs CONNECT"), "{answer}");
    }

    #[tokio::test]
    async fn socks4_proxies_come_last_and_get_an_address() {
        let (socks4, asked_for) = socks4_proxy().await;
        let (mut proxies, _) = proxies([vec![page("a"), page("a")]]).await;
        proxies.insert(0, socks4);
        let gateway = gateway(&server_with(proxies).await).await;
        let ask = async |headers: &str| {
            let request = format!(
                "GET http://localhost:81/ HTTP/1.1\r\nHost: x\r\n{headers}Connection: \
                 close\r\n\r\n"
            );
            exchange(gateway, &request).await
        };

        assert!(ask("").await.ends_with('a'));
        assert!(ask("").await.ends_with('a'));
        assert_eq!(asked_for.lock().len(), 0);
        let answer = ask(&with_username("protocol-socks4")).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        assert_eq!(*asked_for.lock(), ["127.0.0.1:81".parse().unwrap()]);

        // The other proxy has nothing left to say.
        assert!(ask("").await.starts_with("HTTP/1.1 200 "));
        assert_eq!(asked_for.lock().len(), 2);
    }

    #[tokio::test]
    async fn a_greeting_that_comes_with_the_reply_of_the_proxy_arrives() {
        const GREETING: &[u8] = b"SSH-2.0-site\r\n";
        let reply = "HTTP/1.1 200 OK\r\n\r\nSSH-2.0-site\r\n";
        // Some clients wait for it, and some speak at once.
        for words in ["", "SSH-2.0-client\r\n"] {
            let (proxy, _held) = serve_then_stall(reply).await;
            let server = server_with(vec![http_proxy(proxy)]).await;
            let mut client = TcpStream::connect(gateway(&server).await).await.unwrap();
            client.write_all(b"CONNECT site.test:22 HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
            read_head(&mut client).await;
            client.write_all(words.as_bytes()).await.unwrap();
            let mut greeting = [0; GREETING.len()];
            timeout(Duration::from_secs(20), client.read_exact(&mut greeting))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(greeting, GREETING);
        }
    }

    #[tokio::test]
    async fn the_api_is_at_the_address_of_the_proxy() {
        let (proxies, requests) = proxies([vec![page("hello")]]).await;
        let gateway = gateway(&server_with(proxies).await).await;

        let opened = "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
        let answer = exchange(gateway, opened).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        assert!(answer.contains("\"proxies\":1"), "{answer}");
        assert_eq!(requests.first().unwrap().lock().len(), 0);

        // The same path on a site is none of the API's business.
        let passed_on =
            "GET http://site.test/status HTTP/1.1\r\nHost: site.test\r\nConnection: close\r\n\r\n";
        assert!(exchange(gateway, passed_on).await.ends_with("hello"));
    }

    #[tokio::test]
    async fn a_proxy_that_answers_for_the_site_is_replaced() {
        let (liar, lied_to) = tunnel_proxy(b"HTTP/1.1 200 OK\r\n\r\nBuy a proxy!").await;
        let (honest, requests) = tunnel_proxy(SERVER_HELLO).await;
        let ports = [liar.port, honest.port];
        let server = server_with(vec![liar, honest]).await;

        let mut client = TcpStream::connect(gateway(&server).await).await.unwrap();
        client.write_all(b"CONNECT site.test:443 HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let head = read_head(&mut client).await;
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        // The early data may be a request, so only one proxy gets it.
        client.write_all(&[CLIENT_HELLO, b"early data"].concat()).await.unwrap();
        let mut answer = [0; SERVER_HELLO.len()];
        timeout(Duration::from_secs(20), client.read_exact(&mut answer)).await.unwrap().unwrap();

        assert_eq!(answer, SERVER_HELLO);
        timeout(Duration::from_secs(20), async {
            while requests.lock().len() < 3 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*lied_to.lock().get(1).unwrap(), format!("{CLIENT_HELLO:?}"));
        let requests = requests.lock();
        assert!(requests.first().unwrap().starts_with("CONNECT site.test:443 HTTP/1.1\r\n"));
        assert_eq!(*requests.get(1).unwrap(), format!("{CLIENT_HELLO:?}"));
        assert_eq!(*requests.get(2).unwrap(), format!("{:?}", b"early data"));
        drop(requests);
        assert!(reliabilities(&server, &[ports[0]]) < [NEW_PROXY_RELIABILITY].into());
        assert!(reliabilities(&server, &[ports[1]]) > [NEW_PROXY_RELIABILITY].into());
    }

    #[tokio::test]
    async fn socks5_clients_are_served_on_the_same_port() {
        let (proxy, requests) = tunnel_proxy(b"pong").await;
        let gateway = gateway(&server_with(vec![proxy]).await).await;
        let request = b"\x05\x01\x00\x03\x09site.test\x00\x50";

        let mut client = TcpStream::connect(gateway).await.unwrap();
        client.write_all(b"\x05\x01\x00").await.unwrap();
        let mut accepted = [0; 2];
        client.read_exact(&mut accepted).await.unwrap();
        assert_eq!(accepted, [5, 0]);
        client.write_all(request).await.unwrap();
        let mut reply = [0; 10];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [5, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        client.write_all(b"ping").await.unwrap();
        let mut answer = [0; 4];
        client.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"pong");
        assert_eq!(*requests.lock().get(1).unwrap(), format!("{:?}", b"ping"));

        // A mistyped username is refused like a wrong password.
        let mut client = TcpStream::connect(gateway).await.unwrap();
        client.write_all(b"\x05\x01\x02\x01\x09contry-us\x00").await.unwrap();
        let mut refused = [0; 4];
        client.read_exact(&mut refused).await.unwrap();
        assert_eq!(refused, [5, 2, 1, 1]);
    }

    #[tokio::test]
    async fn a_password_keeps_strangers_out() {
        let (address, requests) = serve_replies(vec![page("hello")]).await;
        let mut server = server_with(vec![http_proxy(address)]).await;
        Arc::get_mut(&mut server).unwrap().settings.password = "secret".into();
        let gateway = gateway(&server).await;

        for headers in ["", &with_username("any")] {
            let answer = get(gateway, headers).await;
            assert!(answer.starts_with("HTTP/1.1 407 "), "{answer}");
            assert!(answer.to_lowercase().contains("proxy-authenticate: basic "), "{answer}");
        }
        let connect = "CONNECT site.test:443 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        let answer = exchange(gateway, connect).await;
        assert!(answer.starts_with("HTTP/1.1 407 "), "{answer}");
        for (sent, refusal) in [
            (b"\x05\x01\x00".as_slice(), [5, 0xFF].as_slice()),
            (b"\x05\x01\x02\x01\x03any\x05wrong", &[5, 2, 1, 1]),
        ] {
            let mut client = TcpStream::connect(gateway).await.unwrap();
            client.write_all(sent).await.unwrap();
            let mut answer = Vec::new();
            client.read_to_end(&mut answer).await.unwrap();
            assert_eq!(answer, refusal);
        }
        assert_eq!(requests.lock().len(), 0);

        let mut client = TcpStream::connect(gateway).await.unwrap();
        client.write_all(b"\x05\x01\x02\x01\x03any\x06secret").await.unwrap();
        let mut accepted = [0; 4];
        client.read_exact(&mut accepted).await.unwrap();
        assert_eq!(accepted, [5, 2, 1, 0]);
        let answer = get(gateway, &with_credentials("any:secret")).await;
        assert!(answer.ends_with("hello"), "{answer}");
    }

    #[test]
    fn a_whole_client_hello_is_told_from_everything_else() {
        let mut part = CLIENT_HELLO;
        while let Some((_, shorter)) = part.split_last() {
            part = shorter;
            assert_eq!(client_hello_length(part), None, "{part:?}");
        }
        assert_eq!(client_hello_length(CLIENT_HELLO), Some(CLIENT_HELLO.len()));
        let with_more = [CLIENT_HELLO, b"early data"].concat();
        assert_eq!(client_hello_length(&with_more), Some(CLIENT_HELLO.len()));

        assert_eq!(client_hello_length(b"GET / HTTP/1.1"), Some(0));
        assert_eq!(client_hello_length(b"S"), Some(0));
        // A record longer than TLS allows.
        assert_eq!(client_hello_length(&[22, 3, 1, 0xFF, 0xFF]), Some(0));
        // A message that goes on in the next record.
        assert_eq!(client_hello_length(&[22, 3, 1, 0, 5, 1, 0, 1, 0, 0]), Some(0));
    }
}
