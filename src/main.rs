use std::{env, net::SocketAddr, sync::Arc};

use axum::{
    body::Body,
    extract::{OriginalUri, State},
    http::{Response, StatusCode},
    response::IntoResponse,
    Router,
};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use url::form_urlencoded;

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
            return Err("PATHNAME must be empty or an absolute URL path (for example /health)".into());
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

async fn probe(State(config): State<Arc<Config>>, OriginalUri(uri): OriginalUri) -> Response<Body> {
    let authorized_path = path_matches(&config.pathname, uri.path());
    let authorized_token = token_matches(uri.query(), &config.token);

    if !authorized_path || !authorized_token {
        // Empty 404: do not reveal which check failed or return a service banner.
        return StatusCode::NOT_FOUND.into_response();
    }

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from("ok"))
        .expect("building a static HTTP response cannot fail")
}

#[tokio::main]
async fn main() {
    let (config, port) = Config::from_env().unwrap_or_else(|error| {
        eprintln!("Configuration error: {error}");
        std::process::exit(1);
    });

    let address = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = TcpListener::bind(address).await.unwrap_or_else(|error| {
        eprintln!("Could not bind to {address}: {error}");
        std::process::exit(1);
    });

    // Intentionally do not install request/access logging: query tokens must not be logged.
    let app = Router::new()
        .fallback(probe)
        .with_state(Arc::new(config));

    println!("in-lan listening on 0.0.0.0:{port}");

    axum::serve(listener, app).await.unwrap_or_else(|error| {
        eprintln!("HTTP server error: {error}");
        std::process::exit(1);
    });
}

#[cfg(test)]
mod tests {
    use super::{path_matches, token_matches};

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
