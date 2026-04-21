use std::{collections::HashSet, env, net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, Request, Response, StatusCode},
    response::IntoResponse,
    routing::any,
};
use reqwest::Client;
use serde::Serialize;
use tracing::{error, info};

#[derive(Clone)]
struct AppState {
    allowed_keys: Arc<HashSet<String>>,
    upstream_base_url: String,
    upstream_api_key: String,
    client: Client,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    init_tracing();

    let bind_addr = parse_bind_addr()?;
    let state = load_state()?;

    let app = Router::new()
        .route("/health", any(health))
        .route("/v1", any(proxy_openai))
        .route("/v1/*path", any(proxy_openai))
        .with_state(state);

    info!(%bind_addr, "Starting OpenAI key-injection proxy");

    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind to {bind_addr}"))?;

    axum::serve(listener, app)
        .await
        .context("server exited with error")?;

    Ok(())
}

fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,reqwest=warn,hyper=warn".into()),
        )
        .init();
}

fn parse_bind_addr() -> Result<SocketAddr> {
    let host = env::var("PROXY_HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
    let port = env::var("PROXY_PORT").unwrap_or_else(|_| "8080".to_string());

    format!("{host}:{port}")
        .parse()
        .with_context(|| format!("invalid PROXY_HOST/PROXY_PORT combination: {host}:{port}"))
}

fn load_state() -> Result<AppState> {
    let upstream_api_key =
        env::var("OPENAI_API_KEY").context("OPENAI_API_KEY is required for upstream forwarding")?;

    let upstream_base_url =
        env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com".to_string());

    let allowed_keys_raw = env::var("ALLOWED_API_KEYS")
        .context("ALLOWED_API_KEYS is required and must contain at least one key")?;
    let allowed_keys = allowed_keys_raw
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(ToOwned::to_owned)
        .collect::<HashSet<_>>();

    if allowed_keys.is_empty() {
        anyhow::bail!("ALLOWED_API_KEYS must contain at least one non-empty key");
    }

    let client = Client::builder()
        .build()
        .context("failed to build reqwest client")?;

    Ok(AppState {
        allowed_keys: Arc::new(allowed_keys),
        upstream_base_url,
        upstream_api_key,
        client,
    })
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn proxy_openai(
    State(state): State<AppState>,
    Path(path): Path<Option<String>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    mut request: Request<Body>,
) -> impl IntoResponse {
    let client_key = match extract_bearer(request.headers()) {
        Some(k) => k,
        None => return unauthorized("missing or malformed Authorization header"),
    };

    if !state.allowed_keys.contains(client_key) {
        return unauthorized("invalid API key");
    }

    let path_suffix = path.unwrap_or_default();

    let query_str = if query.is_empty() {
        String::new()
    } else {
        let encoded = serde_urlencoded::to_string(query).unwrap_or_default();
        format!("?{encoded}")
    };

    let target_url = if path_suffix.is_empty() {
        format!(
            "{}/v1{}",
            state.upstream_base_url.trim_end_matches('/'),
            query_str
        )
    } else {
        format!(
            "{}/v1/{}{}",
            state.upstream_base_url.trim_end_matches('/'),
            path_suffix,
            query_str
        )
    };

    let method = request.method().clone();
    let incoming_headers = request.headers().clone();

    let body_bytes = match axum::body::to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(err) => {
            error!(%err, "failed to read request body");
            return internal_error("failed to read request body");
        }
    };

    let mut upstream_req = state.client.request(method, target_url);

    for (name, value) in &incoming_headers {
        if name.as_str().eq_ignore_ascii_case("authorization")
            || name.as_str().eq_ignore_ascii_case("host")
            || name.as_str().eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        upstream_req = upstream_req.header(name, value);
    }

    upstream_req = upstream_req
        .bearer_auth(&state.upstream_api_key)
        .body(body_bytes);

    match upstream_req.send().await {
        Ok(upstream_resp) => map_upstream_response(upstream_resp),
        Err(err) => {
            error!(%err, "upstream request failed");
            bad_gateway("failed to reach upstream OpenAI endpoint")
        }
    }
}

fn map_upstream_response(upstream_resp: reqwest::Response) -> Response<Body> {
    let status = upstream_resp.status();
    let mut builder = Response::builder().status(status);

    for (name, value) in upstream_resp.headers() {
        if name.as_str().eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        builder = builder.header(name, value);
    }

    let body_stream = Body::from_stream(upstream_resp.bytes_stream());
    builder
        .body(body_stream)
        .unwrap_or_else(|_| internal_error("failed to build upstream response"))
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let auth = headers.get("authorization")?.to_str().ok()?;
    auth.strip_prefix("Bearer ").map(str::trim)
}

fn unauthorized(message: &str) -> Response<Body> {
    json_error(StatusCode::UNAUTHORIZED, message)
}

fn bad_gateway(message: &str) -> Response<Body> {
    json_error(StatusCode::BAD_GATEWAY, message)
}

fn internal_error(message: &str) -> Response<Body> {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, message)
}

fn json_error(status: StatusCode, message: &str) -> Response<Body> {
    (
        status,
        Json(ErrorResponse {
            error: message.to_string(),
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::extract_bearer;
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn extracts_bearer_token() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer test-token"),
        );

        assert_eq!(extract_bearer(&headers), Some("test-token"));
    }

    #[test]
    fn returns_none_for_missing_header() {
        let headers = HeaderMap::new();
        assert_eq!(extract_bearer(&headers), None);
    }
}
