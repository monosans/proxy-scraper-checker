//! The HTTP API and its Swagger page.

use std::{net::IpAddr, sync::Arc};

use axum::{
    Json,
    extract::{FromRequestParts, Query, Request, State},
    http::{
        HeaderValue, StatusCode,
        header::{AUTHORIZATION, CACHE_CONTROL, HOST, RETRY_AFTER, WWW_AUTHENTICATE},
        request::Parts,
        uri::Authority,
    },
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use compact_str::CompactString;
use utoipa::OpenApi as _;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::{
    app::Server,
    auth::{CHALLENGE, Credentials},
    filter::{Filter, parse_countries, parse_max_latency},
    pool::PooledProxy,
};
use crate::{
    ipdb::IpDbs,
    output::{ProxyJson, round},
    proxy::ProxyType,
};

#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        title = "proxy-scraper-checker",
        description = "Working HTTP, SOCKS4 and SOCKS5 proxies, checked all the time.\n\nA \
                       program that takes a proxy address doesn't need this API: give it the \
                       address of this page without a path, `http://127.0.0.1:8833` by \
                       default."
    ),
    // Not picked up from `ApiError` by itself.
    components(schemas(ErrorBody))
)]
struct Docs;

/// A proxy that works. Apart from `url` and `reliability`, it's the same as in
/// `proxies.json`.
#[expect(dead_code, reason = "only describes `ProxyBody`")]
#[derive(utoipa::ToSchema)]
#[schema(example = json!({
    "url": "socks5://1.2.3.4:1080",
    "reliability": 0.83_f64,
    "protocol": "socks5",
    "username": null,
    "password": null,
    "host": "1.2.3.4",
    "port": 1080_u16,
    "timeout": 0.42_f64,
    "exit_ip": "5.6.7.8",
    "asn": {
        "autonomous_system_number": 12345_u16,
        "autonomous_system_organization": "Example Networks",
    },
    "geolocation": {
        "country": { "iso_code": "US", "names": { "en": "United States" } },
        "city": { "names": { "en": "Chicago" } },
        "location": {
            "latitude": 41.85_f64,
            "longitude": -87.65_f64,
            "time_zone": "America/Chicago",
        },
    },
}))]
struct Proxy {
    /// Ready to paste into a program.
    url: String,
    /// How likely the next request is to work, from 0 to 1.
    reliability: f64,
    protocol: ProxyType,
    username: Option<String>,
    password: Option<String>,
    host: String,
    port: u16,
    /// Seconds a whole request takes, on average.
    timeout: f64,
    /// The address sites see.
    #[schema(format = Ipv4)]
    exit_ip: Option<String>,
    /// Who `exit_ip` belongs to.
    asn: Option<Asn>,
    /// Where `exit_ip` is.
    geolocation: Option<Geolocation>,
}

#[expect(dead_code, reason = "only describes what is sent")]
#[derive(utoipa::ToSchema)]
struct Asn {
    #[schema(nullable = false)]
    autonomous_system_number: Option<u32>,
    #[schema(nullable = false)]
    autonomous_system_organization: Option<String>,
}

/// A `GeoLite2` City record, which can have more fields than these. Those the
/// database has no data for are left out.
#[expect(dead_code, reason = "only describes what is sent")]
#[derive(utoipa::ToSchema)]
struct Geolocation {
    #[schema(nullable = false)]
    continent: Option<Place>,
    #[schema(nullable = false)]
    country: Option<Place>,
    #[schema(nullable = false)]
    subdivisions: Option<Vec<Place>>,
    #[schema(nullable = false)]
    city: Option<Place>,
    #[schema(nullable = false)]
    location: Option<Location>,
}

#[expect(dead_code, reason = "only describes what is sent")]
#[derive(utoipa::ToSchema)]
struct Place {
    /// Two letters for a country, up to three for a subdivision.
    #[schema(nullable = false)]
    iso_code: Option<String>,
    #[schema(nullable = false)]
    names: Option<Names>,
}

#[expect(dead_code, reason = "only describes what is sent")]
#[derive(utoipa::ToSchema)]
struct Names {
    #[schema(nullable = false)]
    en: Option<String>,
}

#[expect(dead_code, reason = "only describes what is sent")]
#[derive(utoipa::ToSchema)]
struct Location {
    #[schema(nullable = false)]
    latitude: Option<f64>,
    #[schema(nullable = false)]
    longitude: Option<f64>,
    #[schema(nullable = false)]
    time_zone: Option<String>,
}

#[derive(serde::Serialize)]
struct ProxyBody<'a> {
    url: CompactString,
    reliability: f64,
    #[serde(flatten)]
    record: ProxyJson<'a>,
}

impl<'a> ProxyBody<'a> {
    fn new(pooled: &'a PooledProxy, ip_dbs: &'a IpDbs) -> Self {
        Self {
            url: pooled.proxy.to_compact_string(true),
            reliability: round(pooled.reliability),
            record: ProxyJson::new(pooled, ip_dbs),
        }
    }
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct ErrorBody {
    /// What went wrong.
    error: String,
}

#[derive(utoipa::IntoResponses)]
pub enum ApiError {
    /// Something in the request is wrong.
    #[response(status = 400)]
    BadRequest(ErrorBody),
    /// The server has a password, and it's missing or wrong.
    #[response(status = 401)]
    Unauthorized(ErrorBody),
    /// No working proxy matches.
    #[response(status = 404)]
    NoMatch(ErrorBody),
    /// No proxies yet, try again in `Retry-After` seconds.
    #[response(status = 503)]
    NotReady(ErrorBody),
}

impl ApiError {
    fn bad_request(error: &impl ToString) -> Self {
        Self::BadRequest(ErrorBody { error: error.to_string() })
    }

    // For when nothing was found.
    fn nothing(server: &Server) -> Self {
        if server.pool.len() == 0 {
            Self::NotReady(ErrorBody { error: "no working proxies yet, try again soon".into() })
        } else {
            Self::NoMatch(ErrorBody { error: "no working proxy matches".into() })
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::BadRequest(body) => (StatusCode::BAD_REQUEST, Json(body)).into_response(),
            Self::Unauthorized(body) => {
                (StatusCode::UNAUTHORIZED, [(WWW_AUTHENTICATE, CHALLENGE)], Json(body))
                    .into_response()
            }
            Self::NoMatch(body) => (StatusCode::NOT_FOUND, Json(body)).into_response(),
            Self::NotReady(body) => {
                (StatusCode::SERVICE_UNAVAILABLE, [(RETRY_AFTER, "10")], Json(body)).into_response()
            }
        }
    }
}

#[derive(serde::Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
struct FilterQuery {
    /// Only this protocol.
    protocol: Option<ProxyType>,
    /// Only these countries: two-letter codes separated by commas, such as
    /// `US,GB`.
    country: Option<String>,
    /// Only proxies whose `timeout` is at most this many seconds, such as
    /// `2.5`.
    #[param(value_type = Option<f64>)]
    max_latency: Option<String>,
}

impl TryFrom<FilterQuery> for Filter {
    type Error = crate::Error;

    fn try_from(query: FilterQuery) -> Result<Self, Self::Error> {
        Ok(Self {
            protocol: query.protocol,
            countries: parse_countries(&query.country.unwrap_or_default())?,
            max_latency: query
                .max_latency
                .map(|seconds| parse_max_latency(&seconds))
                .transpose()?,
            takes_names: false,
        })
    }
}

impl<S> FromRequestParts<S> for Filter
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Query(query) = Query::<FilterQuery>::from_request_parts(parts, state)
            .await
            .map_err(|e| ApiError::bad_request(&e.body_text()))?;
        query.try_into().map_err(|e: crate::Error| ApiError::bad_request(&e))
    }
}

fn next(server: &Server, filter: &Filter) -> Result<PooledProxy, ApiError> {
    server.pool.next(filter, &[]).ok_or_else(|| ApiError::nothing(server))
}

fn list(server: &Server, filter: &Filter) -> Result<Vec<PooledProxy>, ApiError> {
    let proxies = server.pool.list(filter);
    if proxies.is_empty() { Err(ApiError::nothing(server)) } else { Ok(proxies) }
}

/// Get the next proxy.
///
/// A different one every time: the better half of the proxies takes turns.
#[utoipa::path(get, path = "/proxy", tag = "JSON", params(FilterQuery),
    responses((status = 200, body = Proxy), ApiError))]
async fn get_proxy(
    State(server): State<Arc<Server>>,
    filter: Filter,
) -> Result<Response, ApiError> {
    let pooled = next(&server, &filter)?;
    Ok(Json(ProxyBody::new(&pooled, &server.pool.ip_dbs())).into_response())
}

/// Get all proxies, the best first.
#[utoipa::path(get, path = "/proxies", tag = "JSON", params(FilterQuery),
    responses((status = 200, body = Vec<Proxy>), ApiError))]
async fn get_proxies(
    State(server): State<Arc<Server>>,
    filter: Filter,
) -> Result<Response, ApiError> {
    let proxies = list(&server, &filter)?;
    let ip_dbs = server.pool.ip_dbs();
    let body: Vec<_> = proxies.iter().map(|pooled| ProxyBody::new(pooled, &ip_dbs)).collect();
    Ok(Json(body).into_response())
}

/// Get the next proxy as text.
///
/// The same as `/proxy`, but only the address.
#[utoipa::path(get, path = "/proxy.txt", tag = "Text", params(FilterQuery),
    responses((status = 200, body = String, example = "socks5://1.2.3.4:1080"), ApiError))]
async fn get_proxy_text(
    State(server): State<Arc<Server>>,
    filter: Filter,
) -> Result<String, ApiError> {
    Ok(next(&server, &filter)?.proxy.to_compact_string(true).into())
}

/// Get all proxies as text.
///
/// The same as `/proxies`, but only the addresses, one per line.
#[utoipa::path(get, path = "/proxies.txt", tag = "Text", params(FilterQuery),
    responses(
        (status = 200, body = String, example = "socks5://1.2.3.4:1080\nhttp://5.6.7.8:3128\n"),
        ApiError,
    ))]
async fn get_proxies_text(
    State(server): State<Arc<Server>>,
    filter: Filter,
) -> Result<String, ApiError> {
    let mut text = String::new();
    for pooled in list(&server, &filter)? {
        pooled.proxy.write_to(&mut text, true);
        text.push('\n');
    }
    Ok(text)
}

#[derive(serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
enum StatusName {
    /// Going through the sources for the first time.
    Starting,
    Ready,
    /// Every proxy fails, so this computer is probably offline.
    Offline,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
struct StatusBody {
    status: StatusName,
    /// Working proxies right now.
    #[schema(example = 312)]
    proxies: usize,
    #[schema(example = 120)]
    http: usize,
    #[schema(example = 92)]
    socks4: usize,
    #[schema(example = 100)]
    socks5: usize,
    /// Seconds since the sources were last gone through.
    #[schema(example = 840)]
    updated_seconds_ago: Option<u64>,
}

/// See how many proxies there are.
#[utoipa::path(get, path = "/status", tag = "JSON",
    responses(
        (status = 200, body = StatusBody),
        (status = 400, body = ErrorBody, description = "Something in the request is wrong."),
        (status = 401, body = ErrorBody,
            description = "The server has a password, and it's missing or wrong."),
    ))]
async fn get_status(State(server): State<Arc<Server>>) -> Json<StatusBody> {
    let counts = server.pool.count_by_protocol();
    let [http, socks4, socks5] = [ProxyType::Http, ProxyType::Socks4, ProxyType::Socks5]
        .map(|protocol| *counts.get(protocol));
    Json(StatusBody {
        status: if server.pool.is_offline() {
            StatusName::Offline
        } else if server.is_starting() {
            StatusName::Starting
        } else {
            StatusName::Ready
        },
        proxies: http.saturating_add(socks4).saturating_add(socks5),
        http,
        socks4,
        socks5,
        updated_seconds_ago: server
            .last_update
            .lock()
            .map(|last_update| last_update.finished.elapsed().as_secs()),
    })
}

/// Whether anybody could own this name, unlike an IP address, `localhost` or
/// what computers and containers are called in their own network.
fn is_public_name(host: &str) -> bool {
    if host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok() {
        return false;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host.rsplit_once('.')
        .is_some_and(|(_, last)| !matches!(last, "internal" | "local" | "localhost"))
}

// Browsers ask for the password and then send it along, so the docs need no
// button for it.
async fn guard(
    State(server): State<Arc<Server>>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    // A site can point its own name at this computer, and the browser then lets
    // it read what the server answers. Only a password stops that.
    if server.settings.password.is_empty()
        && let Some(host) = request.headers().get(HOST)
        && Authority::try_from(host.as_bytes()).map_or(true, |host| is_public_name(host.host()))
    {
        return Err(ApiError::bad_request(
            &"use the IP address of this server, or set 'server.password' in its config to reach \
              it by a domain name",
        ));
    }
    let credentials = Credentials::from_headers(request.headers(), &AUTHORIZATION)
        .map_err(|e| ApiError::bad_request(&e))?;
    if credentials.open(&server.settings) {
        Ok(next.run(request).await)
    } else {
        Err(ApiError::Unauthorized(ErrorBody { error: "this server needs a password".into() }))
    }
}

pub fn router(server: Arc<Server>) -> axum::Router {
    let guard = middleware::from_fn_with_state(Arc::clone(&server), guard);
    let (router, docs) = OpenApiRouter::with_openapi(Docs::openapi())
        .routes(routes!(get_proxy))
        .routes(routes!(get_proxies))
        .routes(routes!(get_proxy_text))
        .routes(routes!(get_proxies_text))
        .routes(routes!(get_status))
        .with_state(server)
        .split_for_parts();
    router
        .layer(middleware::map_response(async |mut response: Response| {
            response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }))
        .merge(
            utoipa_swagger_ui::SwaggerUi::new("/docs")
                .url("/openapi.json", docs)
                .config(utoipa_swagger_ui::Config::default().try_it_out_enabled(true)),
        )
        .route("/", get(async || Redirect::to("/docs/")))
        .layer(guard)
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, sync::Arc, time::Duration};

    use axum::{
        body::{Body, to_bytes},
        http::{
            Request, Response, StatusCode,
            header::{AUTHORIZATION, HOST, RETRY_AFTER, WWW_AUTHENTICATE},
        },
    };
    use compact_str::CompactString;
    use serde_json::{Value, json};
    use tower::Service as _;

    use super::{Server, router};
    use crate::{
        ipdb::{DbType, IpDbs, tests::cache},
        proxy::{CheckedProxy, Proxy, ProxyAuth, ProxyType},
        server::app::tests::{empty_server, server_with},
    };

    fn proxies() -> Vec<Proxy> {
        vec![
            Proxy {
                protocol: ProxyType::Http,
                host: CompactString::const_new("192.0.2.1"),
                port: 80,
                auth: None,
            },
            Proxy {
                protocol: ProxyType::Socks5,
                host: CompactString::const_new("192.0.2.2"),
                port: 1080,
                auth: Some(Box::new(ProxyAuth {
                    username: CompactString::const_new("user"),
                    password: CompactString::const_new("pass"),
                })),
            },
        ]
    }

    async fn respond(server: &Arc<Server>, path: &str) -> Response<Body> {
        let request = Request::get(path).body(Body::empty()).unwrap();
        router(Arc::clone(server)).call(request).await.unwrap()
    }

    async fn text(server: &Arc<Server>, path: &str) -> (StatusCode, String) {
        let response = respond(server, path).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.into()).unwrap())
    }

    async fn json(server: &Arc<Server>, path: &str) -> (StatusCode, Value) {
        let (status, body) = text(server, path).await;
        (status, serde_json::from_str(&body).unwrap())
    }

    #[tokio::test]
    async fn every_request_gets_the_next_proxy() {
        let server = server_with(proxies()).await;
        let (status, first) = json(&server, "/proxy").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            first,
            json!({
                "url": "http://192.0.2.1:80",
                "reliability": 0.5_f64,
                "protocol": "http",
                "username": null,
                "password": null,
                "host": "192.0.2.1",
                "port": 80_u16,
                "timeout": 0.1_f64,
                "exit_ip": null,
                "asn": null,
                "geolocation": null,
            })
        );
        let (status, second) = text(&server, "/proxy.txt").await;
        assert_eq!(
            (status, second.as_str()),
            (StatusCode::OK, "socks5://user:pass@192.0.2.2:1080")
        );
        let (_, third) = json(&server, "/proxy").await;
        assert_eq!(first, third);
    }

    #[tokio::test]
    async fn exit_ips_are_looked_up() {
        let _cache = cache::take().await;
        let path = cache::database_path(DbType::Geo).await;
        std::fs::write(path, cache::city_database()).unwrap();
        let server = empty_server(|_| {}).await;
        server.pool.set_ip_dbs(IpDbs::open(&server.config).await);
        for proxy in proxies() {
            let exit_ip = Some(Ipv4Addr::new(192, 0, 2, 3));
            server.pool.add(CheckedProxy { proxy, latency: Duration::ZERO, exit_ip });
        }
        for (path, city) in
            [("/proxy", "/geolocation/city/names/en"), ("/proxies", "/1/geolocation/city/names/en")]
        {
            let (_, body) = json(&server, path).await;
            assert_eq!(body.pointer(city).unwrap(), "Munich");
        }
    }

    #[tokio::test]
    async fn a_list_has_everything_that_matches() {
        let server = server_with(proxies()).await;
        let (_, all) = text(&server, "/proxies.txt").await;
        assert_eq!(all, "http://192.0.2.1:80\nsocks5://user:pass@192.0.2.2:1080\n");
        let (_, fast) = json(&server, "/proxies?max_latency=0.15").await;
        assert_eq!(fast.as_array().unwrap().len(), 1);
        let (_, socks5) = json(&server, "/proxies?protocol=socks5").await;
        assert_eq!(socks5.pointer("/0/username").unwrap(), "user");
        assert_eq!(socks5.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn nothing_to_give_out_is_an_error_with_a_reason() {
        let server = server_with(proxies()).await;
        for path in ["/proxy", "/proxies", "/proxy.txt", "/proxies.txt"] {
            let (status, body) = json(&server, &format!("{path}?country=US,GB")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(body, json!({ "error": "no working proxy matches" }), "{path}");
        }

        let empty = empty_server(|_| {}).await;
        let response = respond(&empty, "/proxy").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key(RETRY_AFTER));
    }

    #[tokio::test]
    async fn a_mistake_in_a_parameter_is_explained() {
        let server = server_with(proxies()).await;
        for (query, named) in [
            ("protocol=ftp", "ftp"),
            ("country=germany", "germany"),
            ("max_latency=fast", "fast"),
            ("contry=US", "contry"),
        ] {
            let (status, body) = json(&server, &format!("/proxy?{query}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            let error = body.pointer("/error").unwrap().as_str().unwrap();
            assert!(error.contains(named), "{error}");
        }
    }

    #[tokio::test]
    async fn a_password_covers_everything() {
        let mut server = server_with(proxies()).await;
        Arc::get_mut(&mut server).unwrap().settings.password = "secret".into();
        for path in ["/", "/docs/", "/openapi.json", "/proxy", "/proxies.txt", "/status"] {
            let response = respond(&server, path).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert!(response.headers().contains_key(WWW_AUTHENTICATE), "{path}");
        }

        // any:secret
        let request = Request::get("/proxy").header(AUTHORIZATION, "Basic YW55OnNlY3JldA==");
        let request = request.body(Body::empty()).unwrap();
        let response = router(Arc::clone(&server)).call(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn no_site_can_read_the_answers_by_pointing_its_name_here() {
        let mut server = server_with(proxies()).await;
        let status = async |server: &Arc<Server>, host| {
            let request = Request::get("/proxies").header(HOST, host).body(Body::empty()).unwrap();
            router(Arc::clone(server)).call(request).await.unwrap().status()
        };
        for host in [
            "127.0.0.1:8833",
            "192.168.1.10",
            "[::1]:8833",
            "[::ffff:127.0.0.1]:8833",
            "localhost:8833",
            "server:8833",
            "host.docker.internal:8833",
            "mypc.local",
        ] {
            assert_eq!(status(&server, host).await, StatusCode::OK, "{host}");
        }
        for host in ["evil.test:8833", "127.0.0.1.evil.test", "evil.test.", ""] {
            assert_eq!(status(&server, host).await, StatusCode::BAD_REQUEST, "{host}");
        }

        Arc::get_mut(&mut server).unwrap().settings.password = "secret".into();
        assert_eq!(status(&server, "proxies.test").await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_status_counts_the_proxies() {
        let server = empty_server(|_| {}).await;
        let (_, body) = json(&server, "/status").await;
        assert_eq!(body.pointer("/status").unwrap(), "starting");
        assert!(body.pointer("/updated_seconds_ago").unwrap().is_null());
        for proxy in proxies() {
            server.pool.add(CheckedProxy { proxy, latency: Duration::ZERO, exit_ip: None });
        }
        let (_, body) = json(&server, "/status").await;
        assert_eq!(
            ["/proxies", "/http", "/socks4", "/socks5"].map(|count| body.pointer(count).unwrap()),
            [2_u8, 1, 0, 1]
        );

        let (_, body) = json(&server_with(proxies()).await, "/status").await;
        assert_eq!(body.pointer("/status").unwrap(), "ready");
        assert_eq!(body.pointer("/updated_seconds_ago").unwrap(), 0_u8);
    }

    fn references<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
        match value {
            Value::Object(fields) => {
                found.extend(fields.get("$ref").and_then(Value::as_str));
                for field in fields.values() {
                    references(field, found);
                }
            }
            Value::Array(items) => {
                for item in items {
                    references(item, found);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }

    // The fields of a body are those its schema names, no more and no less.
    fn assert_described(docs: &Value, schema: &str, body: &Value) {
        let schema = docs.pointer(&format!("/components/schemas/{schema}/properties")).unwrap();
        let described: Vec<_> = schema.as_object().unwrap().keys().collect();
        let sent: Vec<_> = body.as_object().unwrap().keys().collect();
        assert_eq!(described, sent);
    }

    #[tokio::test]
    async fn the_docs_describe_what_the_api_does() {
        let server = server_with(proxies()).await;
        assert_eq!(respond(&server, "/docs/").await.status(), StatusCode::OK);
        assert_eq!(respond(&server, "/").await.headers().get("location").unwrap(), "/docs/");

        let (_, docs) = json(&server, "/openapi.json").await;
        let mut found = Vec::new();
        references(&docs, &mut found);
        assert!(found.contains(&"#/components/schemas/ErrorBody"), "{found:?}");
        for reference in found {
            assert!(docs.pointer(reference.trim_start_matches('#')).is_some(), "{reference}");
        }

        let paths = docs.pointer("/paths").unwrap().as_object().unwrap();
        assert_eq!(paths.len(), 5);
        for (path, description) in paths {
            assert_eq!(respond(&server, path).await.status(), StatusCode::OK, "{path}");
            for parameter in description
                .pointer("/get/parameters")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                assert_eq!(parameter.pointer("/in").unwrap(), "query", "{parameter}");
                assert_eq!(parameter.pointer("/required").unwrap(), false, "{parameter}");
            }
        }

        assert_described(&docs, "Proxy", &json(&server, "/proxy").await.1);
        assert_described(&docs, "StatusBody", &json(&server, "/status").await.1);
        assert_described(&docs, "ErrorBody", &json(&server, "/proxy?country=US").await.1);
    }
}
