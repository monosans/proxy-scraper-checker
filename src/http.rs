use std::{
    io,
    sync::Arc,
    time::{Duration, SystemTime},
};

use color_eyre::eyre::OptionExt as _;

use crate::config::Config;

const DEFAULT_MAX_RETRIES: u32 = 2;
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(500);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);

static RETRY_STATUSES: &[reqwest::StatusCode] = &[
    reqwest::StatusCode::REQUEST_TIMEOUT,
    reqwest::StatusCode::TOO_MANY_REQUESTS,
    reqwest::StatusCode::INTERNAL_SERVER_ERROR,
    reqwest::StatusCode::BAD_GATEWAY,
    reqwest::StatusCode::SERVICE_UNAVAILABLE,
    reqwest::StatusCode::GATEWAY_TIMEOUT,
];

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BasicAuth {
    pub username: compact_str::CompactString,
    pub password: Option<compact_str::CompactString>,
}

pub enum TlsProfile {
    Scraping,
    Checking,
}

#[cfg_attr(target_os = "android", expect(clippy::unused_async))]
pub async fn build_rustls_config(profile: TlsProfile) -> crate::Result<rustls::ClientConfig> {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    if matches!(profile, TlsProfile::Checking) {
        provider.kx_groups = vec![
            rustls::crypto::aws_lc_rs::kx_group::X25519,
            rustls::crypto::aws_lc_rs::kx_group::SECP256R1,
            rustls::crypto::aws_lc_rs::kx_group::SECP384R1,
        ];
    }

    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?;

    #[cfg(not(target_os = "android"))]
    let builder = tokio::task::spawn_blocking(move || {
        rustls_platform_verifier::BuilderVerifierExt::with_platform_verifier(builder)
    })
    .await??;

    #[cfg(target_os = "android")]
    let builder = builder.with_root_certificates(android_root_store()?);

    let mut config = builder.with_no_client_auth();

    match profile {
        TlsProfile::Scraping => {
            config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        }
        TlsProfile::Checking => {
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            config.resumption = rustls::client::Resumption::disabled();
        }
    }

    Ok(config)
}

/// The roots from the PEM file that `SSL_CERT_FILE` names, as other Unix
/// builds read them through rustls-native-certs, or else the bundled Mozilla
/// roots, which old Android releases lack in their own store.
#[cfg(target_os = "android")]
fn android_root_store() -> crate::Result<rustls::RootCertStore> {
    use color_eyre::eyre::{WrapErr as _, eyre};
    use rustls::pki_types::{CertificateDer, pem::PemObject as _};

    let Some(path) = std::env::var_os("SSL_CERT_FILE").filter(|path| !path.is_empty()) else {
        return Ok(rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() });
    };
    let certs = CertificateDer::pem_file_iter(&path)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .wrap_err_with(|| format!("failed to read SSL_CERT_FILE {}", path.display()))?;
    let mut store = rustls::RootCertStore::empty();
    let (added, _) = store.add_parsable_certificates(certs);
    if added == 0 {
        return Err(eyre!("SSL_CERT_FILE {} holds no usable certificates", path.display()));
    }
    Ok(store)
}

pub struct RetryMiddleware;

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(val) = headers.get("retry-after-ms")
        && let Ok(s) = val.to_str()
        && let Ok(ms) = s.parse()
    {
        return Some(Duration::from_millis(ms));
    }

    if let Some(val) = headers.get(reqwest::header::RETRY_AFTER)
        && let Ok(s) = val.to_str()
    {
        if let Ok(sec) = s.parse() {
            return Some(Duration::from_secs(sec));
        }

        if let Ok(parsed) = httpdate::parse_http_date(s)
            && let Ok(dur) = parsed.duration_since(SystemTime::now())
        {
            return Some(dur);
        }
    }
    None
}

fn backoff(attempt: u32) -> Duration {
    INITIAL_RETRY_DELAY.saturating_mul(2_u32.saturating_pow(attempt)).min(MAX_RETRY_DELAY)
}

fn total_backoff() -> Duration {
    (0..DEFAULT_MAX_RETRIES).map(backoff).fold(Duration::ZERO, Duration::saturating_add)
}

fn calculate_retry_timeout(
    headers: Option<&reqwest::header::HeaderMap>,
    attempt: u32,
) -> Option<Duration> {
    if let Some(h) = headers
        && let Some(after) = parse_retry_after(h)
    {
        if after > total_backoff() {
            return None;
        }
        return Some(after);
    }

    let jitter = 1.0_f64.algebraic_sub(0.25_f64.algebraic_mul(fastrand::f64()));
    Some(backoff(attempt).mul_f64(jitter))
}

#[async_trait::async_trait]
impl reqwest_middleware::Middleware for RetryMiddleware {
    async fn handle(
        &self,
        req: reqwest::Request,
        extensions: &mut http::Extensions,
        next: reqwest_middleware::Next<'_>,
    ) -> reqwest_middleware::Result<reqwest::Response> {
        let mut attempt: u32 = 0;
        let mut original = Some(req);
        loop {
            // Nothing can come after the last attempt to need a copy for.
            let req = if attempt < DEFAULT_MAX_RETRIES {
                original.as_ref().and_then(reqwest::Request::try_clone)
            } else {
                original.take()
            }
            .ok_or_else(|| {
                reqwest_middleware::Error::middleware(io::Error::other(
                    "Request object is not cloneable",
                ))
            })?;

            match next.clone().run(req, extensions).await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_client_error() || status.is_server_error() {
                        if attempt < DEFAULT_MAX_RETRIES
                            && RETRY_STATUSES.contains(&status)
                            && let Some(delay) =
                                calculate_retry_timeout(Some(resp.headers()), attempt)
                        {
                            drop(resp);
                            tokio::time::sleep(delay).await;
                            attempt = attempt.saturating_add(1);
                            continue;
                        }
                        resp.error_for_status_ref()?;
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    let connection_failed =
                        err.is_connect() || (err.is_request() && !err.is_timeout());
                    if attempt < DEFAULT_MAX_RETRIES
                        && connection_failed
                        && let Some(delay) = calculate_retry_timeout(None, attempt)
                    {
                        drop(err);
                        tokio::time::sleep(delay).await;
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }
}

// The middleware is done as soon as a reply starts. `fetch` has to both send
// the request and read the body, so a connection that breaks midway gets the
// whole reply again.
pub async fn retry_broken_body<T, F, Fut>(
    request: reqwest_middleware::RequestBuilder,
    fetch: F,
) -> crate::Result<T>
where
    F: Fn(reqwest_middleware::RequestBuilder) -> Fut,
    Fut: Future<Output = crate::Result<T>>,
{
    let mut attempt: u32 = 0;
    loop {
        let result = fetch(request.try_clone().ok_or_eyre("request is not cloneable")?).await;
        if attempt < DEFAULT_MAX_RETRIES
            && let Err(e) = &result
            && e.downcast_ref::<reqwest::Error>().is_some_and(|e| e.is_decode() && !e.is_timeout())
            && let Some(delay) = calculate_retry_timeout(None, attempt)
        {
            drop(result);
            tokio::time::sleep(delay).await;
            attempt = attempt.saturating_add(1);
            continue;
        }
        return result;
    }
}

pub async fn create_reqwest_client(
    config: &Config,
) -> crate::Result<reqwest_middleware::ClientWithMiddleware> {
    let tls_backend = build_rustls_config(TlsProfile::Scraping).await?;
    let mut builder = reqwest::ClientBuilder::new()
        .user_agent(config.scraping.user_agent.as_bytes())
        .timeout(config.scraping.timeout)
        .connect_timeout(config.scraping.connect_timeout)
        .tls_backend_preconfigured(tls_backend);

    if let Some(proxy) = config.scraping.proxy.clone() {
        builder = builder.proxy(reqwest::Proxy::all(proxy)?);
    }

    let client = builder.build()?;
    let client_with_middleware =
        reqwest_middleware::ClientBuilder::new(client).with(RetryMiddleware).build();

    Ok(client_with_middleware)
}

#[cfg(test)]
pub mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, SystemTime},
    };

    use reqwest::header::{HeaderMap, HeaderValue};
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{TcpListener, TcpStream},
        sync::oneshot,
    };

    use super::{backoff, calculate_retry_timeout, parse_retry_after, retry_broken_body};
    use crate::config::tests::test_config;

    const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    const CUT_SHORT: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\no";
    const UNAVAILABLE: &str = "HTTP/1.1 503 Service Unavailable\r\nRetry-After-Ms: \
                               1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const NOT_FOUND: &str =
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    // The head of each request received, in order.
    pub type Requests = Arc<parking_lot::Mutex<Vec<String>>>;

    // Reads a request without a body.
    async fn accept(listener: &TcpListener) -> (TcpStream, String) {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut chunk = [0_u8; 1024];
            let read = socket.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0);
            request.extend_from_slice(chunk.get(..read).unwrap());
        }
        (socket, String::from_utf8(request).unwrap())
    }

    // Answers one connection per reply, in order.
    pub async fn serve<R>(replies: Vec<R>) -> (SocketAddr, Requests)
    where
        R: AsRef<[u8]> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Requests::default();
        let received = Arc::clone(&requests);
        tokio::spawn(async move {
            for reply in replies {
                let (mut socket, request) = accept(&listener).await;
                received.lock().push(request);
                socket.write_all(reply.as_ref()).await.unwrap();
            }
        });
        (address, requests)
    }

    // Sends `reply`, then holds the connection open and silent for as long as
    // the receiver is kept.
    pub async fn serve_then_stall(
        reply: &'static str,
    ) -> (SocketAddr, oneshot::Receiver<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (held, holder) = oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await;
            drop(listener);
            socket.write_all(reply.as_bytes()).await.unwrap();
            drop(held.send(socket));
        });
        (address, holder)
    }

    pub async fn client() -> reqwest_middleware::ClientWithMiddleware {
        let config = test_config(|_| {}).await;
        super::create_reqwest_client(&config).await.unwrap()
    }

    async fn get(address: SocketAddr) -> reqwest_middleware::Result<reqwest::Response> {
        client().await.get(format!("http://{address}/")).send().await
    }

    fn header(name: &'static str, value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[tokio::test]
    async fn a_temporary_failure_is_retried() {
        let (address, requests) = serve(vec![UNAVAILABLE, OK]).await;
        let response = get(address).await.unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        assert_eq!(requests.lock().len(), 2);
    }

    #[tokio::test]
    async fn a_connection_closed_before_the_reply_is_retried() {
        let (address, requests) = serve(vec!["", OK]).await;
        let response = get(address).await.unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        assert_eq!(requests.lock().len(), 2);
    }

    #[tokio::test]
    async fn retries_run_out() {
        let (address, requests) = serve(vec![UNAVAILABLE, UNAVAILABLE, UNAVAILABLE, OK]).await;
        get(address).await.unwrap_err();
        assert_eq!(requests.lock().len(), 3);
    }

    #[tokio::test]
    async fn a_body_that_keeps_breaking_is_given_up_on() {
        let (address, requests) = serve(vec![CUT_SHORT, CUT_SHORT, CUT_SHORT, OK]).await;
        let request = client().await.get(format!("http://{address}/"));

        let error =
            retry_broken_body(request, async |request| Ok(request.send().await?.text().await?))
                .await
                .unwrap_err();

        assert!(error.downcast_ref::<reqwest::Error>().unwrap().is_decode(), "{error}");
        assert_eq!(requests.lock().len(), 3);
    }

    #[tokio::test]
    async fn a_body_that_is_too_slow_is_not_retried() {
        let (address, _held) =
            serve_then_stall("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\no").await;
        let request =
            client().await.get(format!("http://{address}/")).timeout(Duration::from_millis(200));
        let attempts = AtomicUsize::new(0);

        let error = retry_broken_body(request, async |request| {
            attempts.fetch_add(1, Ordering::Relaxed);
            Ok(request.send().await?.text().await?)
        })
        .await
        .unwrap_err();

        assert!(error.downcast_ref::<reqwest::Error>().unwrap().is_timeout(), "{error}");
        assert_eq!(attempts.into_inner(), 1);
    }

    #[tokio::test]
    async fn a_permanent_failure_is_not_retried() {
        let (address, requests) = serve(vec![NOT_FOUND, OK]).await;
        get(address).await.unwrap_err();
        assert_eq!(requests.lock().len(), 1);
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_repeated_is_refused() {
        let (address, requests) = serve(vec![OK]).await;

        let error = client()
            .await
            .post(format!("http://{address}/"))
            .body(reqwest::Body::wrap(String::from("streamed")))
            .send()
            .await
            .unwrap_err();

        assert!(error.to_string().contains("Request object is not cloneable"), "{error}");
        assert_eq!(requests.lock().len(), 0);
    }

    #[test]
    fn retry_after_comes_in_three_forms() {
        assert_eq!(
            parse_retry_after(&header("retry-after-ms", "1500")),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(parse_retry_after(&header("retry-after", "3")), Some(Duration::from_secs(3)));

        let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(60));
        let delay = parse_retry_after(&header("retry-after", &date)).unwrap();
        assert!(delay > Duration::from_secs(50));

        assert_eq!(parse_retry_after(&header("retry-after", "?")), None);
        assert_eq!(parse_retry_after(&HeaderMap::new()), None);
    }

    #[test]
    fn a_server_asking_for_too_long_a_wait_is_not_waited_for() {
        assert_eq!(
            calculate_retry_timeout(Some(&header("retry-after", "1")), 0),
            Some(Duration::from_secs(1))
        );
        assert_eq!(calculate_retry_timeout(Some(&header("retry-after", "3600")), 0), None);
    }

    #[test]
    fn backoff_doubles_up_to_a_limit() {
        assert_eq!(backoff(0), Duration::from_millis(500));
        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(10), Duration::from_secs(8));
    }

    #[test]
    fn jitter_only_shortens_the_wait_slightly() {
        for _ in 0_u8..100 {
            let delay = calculate_retry_timeout(None, 1).unwrap();
            assert!(delay <= Duration::from_secs(1));
            assert!(delay >= Duration::from_millis(750));
        }
    }
}
