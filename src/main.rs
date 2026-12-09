mod tls;

use std::{env, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::{OriginalUri, State},
    http::{
        header::{
            ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
            ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS,
            ACCESS_CONTROL_REQUEST_METHOD, ORIGIN, VARY,
        },
        HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode,
    },
    response::IntoResponse,
    Router,
};
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::TlsAcceptor;
use url::{form_urlencoded, Url};

/// First byte of every TLS connection (a handshake record). Plain HTTP starts
/// with an ASCII method name, so the two never collide.
const TLS_HANDSHAKE_RECORD: u8 = 0x16;

/// Idle connections that send nothing (or no complete headers) within this
/// time are closed.
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long browsers may cache a preflight result. Chrome caps this at 7200.
const PREFLIGHT_MAX_AGE: &str = "7200";

/// Private Network Access headers (not defined by the `http` crate).
const REQUEST_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-request-private-network");
const ALLOW_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-allow-private-network");

#[derive(Clone)]
struct Config {
    pathname: String,
    token: String,
    cors: Cors,
}

/// Which browser origins may read responses (`CORS_ORIGIN`).
#[derive(Clone, Debug, PartialEq)]
enum Cors {
    /// Never send CORS headers.
    Disabled,
    /// `Access-Control-Allow-Origin: *`.
    Any,
    /// Serialized origins such as `https://app.example.com:8443`.
    List(Vec<String>),
}

/// Parses `CORS_ORIGIN`. Unset means `*`; an empty value disables CORS;
/// otherwise a comma-separated list of origins.
fn parse_cors(value: Option<&str>) -> Result<Cors, String> {
    let Some(value) = value else {
        return Ok(Cors::Any);
    };

    let items: Vec<&str> = value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect();

    if items.is_empty() {
        return Ok(Cors::Disabled);
    }
    if items.contains(&"*") {
        return if items.len() == 1 {
            Ok(Cors::Any)
        } else {
            Err("CORS_ORIGIN cannot combine * with specific origins".into())
        };
    }

    items
        .into_iter()
        .map(parse_origin)
        .collect::<Result<Vec<_>, _>>()
        .map(Cors::List)
}

/// Validates one origin and returns it in the form browsers send in the
/// `Origin` header (lowercase, default port removed).
fn parse_origin(item: &str) -> Result<String, String> {
    let invalid = || {
        format!(
            "CORS_ORIGIN entry {item:?} must be * or an origin such as https://app.example.com:8443"
        )
    };

    // Wildcard subdomains are not supported; `url` would accept `*` as a host.
    if item.contains('*') {
        return Err(invalid());
    }

    let url = Url::parse(item).map_err(|_| invalid())?;
    let is_origin_only = matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();

    if !is_origin_only {
        return Err(invalid());
    }
    Ok(url.origin().ascii_serialization())
}

impl Config {
    fn from_env() -> Result<(Self, u16), String> {
        let pathname = env::var("PATHNAME").unwrap_or_default();
        if !pathname.is_empty()
            && (!pathname.starts_with('/') || pathname.contains('?') || pathname.contains('#'))
        {
            return Err(
                "PATHNAME must be empty or an absolute URL path (for example /health)".into(),
            );
        }

        let token = env::var("TOKEN").unwrap_or_default();
        let port = env::var("PORT")
            .unwrap_or_else(|_| "8080".into())
            .parse::<u16>()
            .map_err(|_| "PORT must be a valid port number".to_string())?;

        if port == 0 {
            return Err("PORT must be between 1 and 65535".into());
        }

        let cors = match env::var("CORS_ORIGIN") {
            Ok(value) => parse_cors(Some(&value))?,
            Err(env::VarError::NotPresent) => parse_cors(None)?,
            Err(env::VarError::NotUnicode(_)) => {
                return Err("CORS_ORIGIN must be valid UTF-8".into())
            }
        };

        Ok((
            Self {
                pathname,
                token,
                cors,
            },
            port,
        ))
    }
}

fn path_matches(configured: &str, requested: &str) -> bool {
    configured.is_empty() || configured == requested
}

fn token_matches(query: Option<&str>, expected: &str) -> bool {
    if expected.is_empty() {
        return true;
    }

    let Some(query) = query else {
        return false;
    };

    let mut supplied_token: Option<String> = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if key == "token" {
            // Reject duplicate token parameters rather than choosing one ambiguously.
            if supplied_token.is_some() {
                return false;
            }
            supplied_token = Some(value.into_owned());
        }
    }

    let Some(supplied_token) = supplied_token else {
        return false;
    };

    bool::from(supplied_token.as_bytes().ct_eq(expected.as_bytes()))
}

/// Builds one log line: method, path and status. The query string is never
/// included because it may contain the token. The path is capped so that a
/// flood of long URLs cannot inflate the log.
fn log_line(method: &Method, path: &str, status: StatusCode) -> String {
    let path: String = path.chars().take(200).collect();
    format!("{method} {path} {}", status.as_u16())
}

/// Returns the `Access-Control-Allow-Origin` value for this request, or
/// `None` when the request has no `Origin` or the origin is not allowed.
fn allowed_origin(cors: &Cors, origin: Option<&HeaderValue>) -> Option<HeaderValue> {
    let origin = origin?;
    match cors {
        Cors::Disabled => None,
        Cors::Any => Some(HeaderValue::from_static("*")),
        Cors::List(origins) => origins
            .iter()
            .any(|allowed| allowed.as_bytes() == origin.as_bytes())
            .then(|| origin.clone()),
    }
}

/// A CORS preflight is an OPTIONS request carrying both `Origin` and
/// `Access-Control-Request-Method`. Any other OPTIONS is a normal request.
fn is_preflight(method: &Method, headers: &HeaderMap) -> bool {
    method == Method::OPTIONS
        && headers.contains_key(ORIGIN)
        && headers.contains_key(ACCESS_CONTROL_REQUEST_METHOD)
}

/// Adds the preflight answer: every requested method and header is allowed,
/// because the probe answers all of them the same way.
fn add_preflight_headers(request: &HeaderMap, response: &mut HeaderMap) {
    if let Some(method) = request.get(ACCESS_CONTROL_REQUEST_METHOD) {
        response.insert(ACCESS_CONTROL_ALLOW_METHODS, method.clone());
    }
    if let Some(headers) = request.get(ACCESS_CONTROL_REQUEST_HEADERS) {
        response.insert(ACCESS_CONTROL_ALLOW_HEADERS, headers.clone());
    }
    if request
        .get(REQUEST_PRIVATE_NETWORK)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"true"))
    {
        response.insert(ALLOW_PRIVATE_NETWORK, HeaderValue::from_static("true"));
    }
    response.insert(
        ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static(PREFLIGHT_MAX_AGE),
    );
    response.append(
        VARY,
        HeaderValue::from_static("Access-Control-Request-Method, Access-Control-Request-Headers"),
    );
}

async fn probe(
    State(config): State<Arc<Config>>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response<Body> {
    let authorized_path = path_matches(&config.pathname, uri.path());
    let authorized_token = token_matches(uri.query(), &config.token);
    let allow_origin = allowed_origin(&config.cors, headers.get(ORIGIN));
    let preflight = is_preflight(&method, &headers);

    let mut response = if !authorized_path || !authorized_token {
        // Empty 404: do not reveal which check failed or return a service banner.
        StatusCode::NOT_FOUND.into_response()
    } else if preflight {
        let mut response = StatusCode::NO_CONTENT.into_response();
        if allow_origin.is_some() {
            add_preflight_headers(&headers, response.headers_mut());
        }
        response
    } else {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/plain; charset=utf-8")
            .body(Body::from("ok"))
            .expect("building a static HTTP response cannot fail")
    };

    if let Some(value) = allow_origin {
        response
            .headers_mut()
            .insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    if matches!(config.cors, Cors::List(_)) && headers.contains_key(ORIGIN) {
        // The answer depends on Origin, so shared caches must key on it.
        response
            .headers_mut()
            .append(VARY, HeaderValue::from_static("Origin"));
    }

    println!("{}", log_line(&method, uri.path(), response.status()));
    response
}

fn router(config: Config) -> Router {
    Router::new().fallback(probe).with_state(Arc::new(config))
}

/// Accepts connections on one port and serves each as HTTPS or plain HTTP,
/// depending on its first byte.
async fn serve(listener: TcpListener, app: Router, acceptor: TlsAcceptor) {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(_) => {
                // Usually a temporary limit such as "too many open files"; retry shortly.
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        tokio::spawn(handle_connection(stream, app.clone(), acceptor.clone()));
    }
}

async fn handle_connection(stream: TcpStream, app: Router, acceptor: TlsAcceptor) {
    // Peek does not consume the byte, so the HTTP or TLS layer still sees it.
    let mut first = [0u8; 1];
    let is_tls = match timeout(FIRST_BYTE_TIMEOUT, stream.peek(&mut first)).await {
        Ok(Ok(n)) if n > 0 => first[0] == TLS_HANDSHAKE_RECORD,
        // Timed out, closed without sending anything, or a socket error.
        _ => return,
    };

    if is_tls {
        if let Ok(Ok(tls_stream)) = timeout(FIRST_BYTE_TIMEOUT, acceptor.accept(stream)).await {
            serve_http(tls_stream, app).await;
        }
    } else {
        serve_http(stream, app).await;
    }
}

async fn serve_http<S>(io: S, app: Router)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // Errors here are client-side problems (bad request, reset); drop the connection quietly.
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(FIRST_BYTE_TIMEOUT)
        .serve_connection(TokioIo::new(io), TowerToHyperService::new(app))
        .await;
}

#[tokio::main]
async fn main() {
    let (config, port) = Config::from_env().unwrap_or_else(|error| {
        eprintln!("Configuration error: {error}");
        std::process::exit(1);
    });

    let tls = tls::from_env().unwrap_or_else(|error| {
        eprintln!("TLS configuration error: {error}");
        std::process::exit(1);
    });
    match &tls.source {
        tls::Source::Loaded(path) => println!("Using certificate {}", path.display()),
        tls::Source::Generated(path) => {
            println!("Created self-signed certificate {}", path.display())
        }
        tls::Source::InMemory => println!("Using an in-memory self-signed certificate"),
    }

    let address = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = TcpListener::bind(address).await.unwrap_or_else(|error| {
        eprintln!("Could not bind to {address}: {error}");
        std::process::exit(1);
    });

    println!("in-lan listening on 0.0.0.0:{port} (HTTP and HTTPS)");
    serve(listener, router(config), tls.acceptor).await;
}

#[cfg(test)]
mod tests {
    use super::{allowed_origin, log_line, parse_cors, path_matches, token_matches, Cors};
    use axum::http::{HeaderValue, Method, StatusCode};

    fn list(origins: &[&str]) -> Cors {
        Cors::List(origins.iter().map(|o| o.to_string()).collect())
    }

    #[test]
    fn cors_defaults_to_any_and_empty_disables() {
        assert_eq!(parse_cors(None), Ok(Cors::Any));
        assert_eq!(parse_cors(Some("*")), Ok(Cors::Any));
        assert_eq!(parse_cors(Some(" * ")), Ok(Cors::Any));
        assert_eq!(parse_cors(Some("")), Ok(Cors::Disabled));
        assert_eq!(parse_cors(Some(" , ")), Ok(Cors::Disabled));
    }

    #[test]
    fn cors_list_is_normalized() {
        assert_eq!(
            parse_cors(Some(
                "HTTPS://App.Example.com:443/, http://192.168.1.10:3000"
            )),
            Ok(list(&[
                "https://app.example.com",
                "http://192.168.1.10:3000"
            ]))
        );
    }

    #[test]
    fn cors_rejects_invalid_entries() {
        for value in [
            "*,https://a.example",
            "app.example.com",
            "ftp://a.example",
            "https://a.example/path",
            "https://a.example?x=1",
            "https://a.example#x",
            "https://user@a.example",
            "null",
            "https://*.example.com",
        ] {
            assert!(parse_cors(Some(value)).is_err(), "{value}");
        }
    }

    #[test]
    fn allowed_origin_follows_config() {
        let origin = HeaderValue::from_static("https://a.example");
        let other = HeaderValue::from_static("https://b.example");
        let null = HeaderValue::from_static("null");

        assert_eq!(allowed_origin(&Cors::Any, None), None);
        assert_eq!(
            allowed_origin(&Cors::Any, Some(&origin)),
            Some(HeaderValue::from_static("*"))
        );
        assert_eq!(allowed_origin(&Cors::Disabled, Some(&origin)), None);

        let cors = list(&["https://a.example"]);
        assert_eq!(allowed_origin(&cors, Some(&origin)), Some(origin.clone()));
        assert_eq!(allowed_origin(&cors, Some(&other)), None);
        assert_eq!(allowed_origin(&cors, Some(&null)), None);
    }

    #[test]
    fn log_line_has_method_path_and_status() {
        assert_eq!(
            log_line(&Method::GET, "/health", StatusCode::OK),
            "GET /health 200"
        );
        assert_eq!(
            log_line(&Method::POST, "/x", StatusCode::NOT_FOUND),
            "POST /x 404"
        );
    }

    #[test]
    fn log_line_truncates_long_paths() {
        let long_path = format!("/{}", "a".repeat(500));
        let line = log_line(&Method::GET, &long_path, StatusCode::OK);
        // "GET " + 200 path chars + " 200"
        assert_eq!(line.len(), 4 + 200 + 4);
    }

    #[test]
    fn empty_path_allows_every_path() {
        assert!(path_matches("", "/"));
        assert!(path_matches("", "/anything/here"));
    }

    #[test]
    fn configured_path_must_match_exactly() {
        assert!(path_matches("/health", "/health"));
        assert!(!path_matches("/health", "/"));
        assert!(!path_matches("/health", "/health/"));
    }

    #[test]
    fn empty_token_disables_authentication() {
        assert!(token_matches(None, ""));
        assert!(token_matches(Some("anything=here"), ""));
    }

    #[test]
    fn token_must_be_present_and_match() {
        assert!(token_matches(Some("token=secret"), "secret"));
        assert!(token_matches(Some("other=1&token=secret"), "secret"));
        assert!(!token_matches(None, "secret"));
        assert!(!token_matches(Some("token=wrong"), "secret"));
        assert!(!token_matches(Some("token=secret&token=wrong"), "secret"));
    }
}

#[cfg(test)]
mod server_tests {
    use super::{router, serve, tls, Config, Cors};
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    use tokio_rustls::{
        rustls::{
            client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
            pki_types::{CertificateDer, ServerName, UnixTime},
            ClientConfig, DigitallySignedStruct, SignatureScheme,
        },
        TlsConnector,
    };

    /// Test-only verifier that accepts any certificate (like `curl -k`).
    #[derive(Debug)]
    struct AcceptAny;

    impl ServerCertVerifier for AcceptAny {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            tls::provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    async fn start() -> u16 {
        start_with(Cors::Any).await
    }

    async fn start_with(cors: Cors) -> u16 {
        let (cert, key) = tls::self_signed().unwrap();
        let acceptor = tls::acceptor_from_pem(cert.as_bytes(), key.as_bytes()).unwrap();
        let config = Config {
            pathname: "/health".into(),
            token: "secret".into(),
            cors,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve(listener, router(config), acceptor));
        port
    }

    async fn request<S>(stream: S, target: &str) -> String
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        send(stream, "GET", target, "").await
    }

    /// Sends one request; `headers` is extra header lines, each ending in CRLF.
    async fn send<S>(mut stream: S, method: &str, target: &str, headers: &str) -> String
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let req =
            format!("{method} {target} HTTP/1.1\r\nHost: x\r\n{headers}Connection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn same_port_serves_http_and_https() {
        let port = start().await;

        let http = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let response = request(http, "/health?token=secret").await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("ok"), "{response}");

        let http = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let response = request(http, "/health?token=wrong").await;
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");

        let client = ClientConfig::builder_with_provider(tls::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny))
            .with_no_client_auth();
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let https = TlsConnector::from(Arc::new(client))
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let response = request(https, "/health?token=secret").await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("ok"), "{response}");
    }

    async fn http(port: u16, method: &str, target: &str, headers: &str) -> String {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        send(stream, method, target, headers)
            .await
            .to_ascii_lowercase()
    }

    const PREFLIGHT: &str = "Origin: https://app.example\r\n\
        Access-Control-Request-Method: PUT\r\n\
        Access-Control-Request-Headers: x-custom, content-type\r\n\
        Access-Control-Request-Private-Network: true\r\n";

    #[tokio::test]
    async fn cors_any_adds_headers_only_with_origin() {
        let port = start().await;

        let response = http(port, "GET", "/health?token=secret", "").await;
        assert!(response.starts_with("http/1.1 200"), "{response}");
        assert!(!response.contains("access-control-"), "{response}");

        let origin = "Origin: https://app.example\r\n";
        let response = http(port, "GET", "/health?token=secret", origin).await;
        assert!(response.starts_with("http/1.1 200"), "{response}");
        assert!(
            response.contains("access-control-allow-origin: *\r\n"),
            "{response}"
        );
        assert!(!response.contains("vary:"), "{response}");
        assert!(
            !response.contains("access-control-allow-credentials"),
            "{response}"
        );

        let response = http(port, "GET", "/health?token=wrong", origin).await;
        assert!(response.starts_with("http/1.1 404"), "{response}");
        assert!(
            response.contains("access-control-allow-origin: *\r\n"),
            "{response}"
        );
    }

    #[tokio::test]
    async fn preflight_is_answered_after_authorization() {
        let port = start().await;

        let response = http(port, "OPTIONS", "/health?token=secret", PREFLIGHT).await;
        assert!(response.starts_with("http/1.1 204"), "{response}");
        assert!(
            response.contains("access-control-allow-origin: *\r\n"),
            "{response}"
        );
        assert!(
            response.contains("access-control-allow-methods: put\r\n"),
            "{response}"
        );
        assert!(
            response.contains("access-control-allow-headers: x-custom, content-type\r\n"),
            "{response}"
        );
        assert!(
            response.contains("access-control-allow-private-network: true\r\n"),
            "{response}"
        );
        assert!(
            response.contains("access-control-max-age: 7200\r\n"),
            "{response}"
        );
        assert!(
            response.contains("vary: access-control-request-method"),
            "{response}"
        );
        assert!(response.ends_with("\r\n\r\n"), "empty body: {response}");

        let response = http(port, "OPTIONS", "/health?token=wrong", PREFLIGHT).await;
        assert!(response.starts_with("http/1.1 404"), "{response}");
        assert!(
            !response.contains("access-control-allow-methods"),
            "{response}"
        );

        // OPTIONS without Access-Control-Request-Method is a normal request.
        let origin = "Origin: https://app.example\r\n";
        let response = http(port, "OPTIONS", "/health?token=secret", origin).await;
        assert!(response.starts_with("http/1.1 200"), "{response}");
        assert!(response.ends_with("ok"), "{response}");
    }

    #[tokio::test]
    async fn cors_list_echoes_allowed_origin_only() {
        let port = start_with(Cors::List(vec!["https://app.example".into()])).await;

        let origin = "Origin: https://app.example\r\n";
        let response = http(port, "GET", "/health?token=secret", origin).await;
        assert!(
            response.contains("access-control-allow-origin: https://app.example\r\n"),
            "{response}"
        );
        assert!(response.contains("vary: origin\r\n"), "{response}");

        let other = "Origin: https://evil.example\r\n";
        let response = http(port, "GET", "/health?token=secret", other).await;
        assert!(response.starts_with("http/1.1 200"), "{response}");
        assert!(!response.contains("access-control-"), "{response}");
        assert!(response.contains("vary: origin\r\n"), "{response}");

        let preflight = PREFLIGHT.replace("app.example", "evil.example");
        let response = http(port, "OPTIONS", "/health?token=secret", &preflight).await;
        assert!(response.starts_with("http/1.1 204"), "{response}");
        assert!(!response.contains("access-control-"), "{response}");
    }

    #[tokio::test]
    async fn cors_disabled_sends_no_headers() {
        let port = start_with(Cors::Disabled).await;

        let origin = "Origin: https://app.example\r\n";
        let response = http(port, "GET", "/health?token=secret", origin).await;
        assert!(response.starts_with("http/1.1 200"), "{response}");
        assert!(!response.contains("access-control-"), "{response}");
        assert!(!response.contains("vary:"), "{response}");
    }
}
