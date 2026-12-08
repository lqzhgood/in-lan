mod tls;

use std::{env, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::{OriginalUri, State},
    http::{Method, Response, StatusCode},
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
use url::form_urlencoded;

/// First byte of every TLS connection (a handshake record). Plain HTTP starts
/// with an ASCII method name, so the two never collide.
const TLS_HANDSHAKE_RECORD: u8 = 0x16;

/// Idle connections that send nothing (or no complete headers) within this
/// time are closed.
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct Config {
    pathname: String,
    token: String,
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

        Ok((Self { pathname, token }, port))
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

async fn probe(
    State(config): State<Arc<Config>>,
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> Response<Body> {
    let authorized_path = path_matches(&config.pathname, uri.path());
    let authorized_token = token_matches(uri.query(), &config.token);

    let response = if !authorized_path || !authorized_token {
        // Empty 404: do not reveal which check failed or return a service banner.
        StatusCode::NOT_FOUND.into_response()
    } else {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/plain; charset=utf-8")
            .body(Body::from("ok"))
            .expect("building a static HTTP response cannot fail")
    };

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
    use super::{log_line, path_matches, token_matches};
    use axum::http::{Method, StatusCode};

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
    use super::{router, serve, tls, Config};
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
        let (cert, key) = tls::self_signed().unwrap();
        let acceptor = tls::acceptor_from_pem(cert.as_bytes(), key.as_bytes()).unwrap();
        let config = Config {
            pathname: "/health".into(),
            token: "secret".into(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve(listener, router(config), acceptor));
        port
    }

    async fn request<S>(mut stream: S, target: &str) -> String
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let req = format!("GET {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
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
}
