use std::{
    collections::{HashMap, HashSet},
    env,
    net::SocketAddr,
    sync::Arc,
};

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
    providers: Arc<HashMap<String, ProviderConfig>>,
    client: Client,
}

#[derive(Clone)]
struct ProviderConfig {
    base_url: String,
    auth: UpstreamAuth,
    route_prefix: String,
    request_rewriter: RequestRewriter,
}

#[derive(Clone)]
enum UpstreamAuth {
    BearerToken(String),
    BasicAuth { username: String, password: String },
}

type RequestRewriter = fn(&str, Vec<u8>) -> Vec<u8>;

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
        .route("/proxy/:provider", any(proxy_provider))
        .route("/proxy/:provider/*path", any(proxy_provider_with_path))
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
    let openai_api_key =
        env::var("OPENAI_API_KEY").context("OPENAI_API_KEY is required for OpenAI forwarding")?;
    let openai_base_url =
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

    let mut providers = HashMap::new();
    providers.insert(
        "openai".to_string(),
        ProviderConfig {
            base_url: openai_base_url,
            auth: UpstreamAuth::BearerToken(openai_api_key),
            route_prefix: "/v1".to_string(),
            request_rewriter: passthrough_rewriter,
        },
    );

    if let Some(homeassistant_base_url) = optional_env("HOMEASSISTANT_BASE_URL") {
        let homeassistant_api_key = env::var("HOMEASSISTANT_API_KEY")
            .context("HOMEASSISTANT_API_KEY is required when HOMEASSISTANT_BASE_URL is set")?;
        providers.insert(
            "homeassistant".to_string(),
            ProviderConfig {
                base_url: homeassistant_base_url,
                auth: UpstreamAuth::BearerToken(homeassistant_api_key),
                route_prefix: "/api".to_string(),
                request_rewriter: homeassistant_rewriter,
            },
        );
    }

    if let Some(caldav_base_url) = optional_env("CALDAV_BASE_URL") {
        let username = env::var("CALDAV_USERNAME")
            .context("CALDAV_USERNAME is required when CALDAV_BASE_URL is set")?;
        let password = env::var("CALDAV_PASSWORD")
            .context("CALDAV_PASSWORD is required when CALDAV_BASE_URL is set")?;
        providers.insert(
            "caldav".to_string(),
            ProviderConfig {
                base_url: caldav_base_url,
                auth: UpstreamAuth::BasicAuth { username, password },
                route_prefix: String::new(),
                request_rewriter: passthrough_rewriter,
            },
        );
    }

    Ok(AppState {
        allowed_keys: Arc::new(allowed_keys),
        providers: Arc::new(providers),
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
    request: Request<Body>,
) -> impl IntoResponse {
    proxy_request("openai", path, query, request, state).await
}

async fn proxy_provider(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    request: Request<Body>,
) -> impl IntoResponse {
    proxy_request(&provider, None, query, request, state).await
}

async fn proxy_provider_with_path(
    State(state): State<AppState>,
    Path((provider, path)): Path<(String, String)>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    request: Request<Body>,
) -> impl IntoResponse {
    proxy_request(&provider, Some(path), query, request, state).await
}

async fn proxy_request(
    provider_name: &str,
    path: Option<String>,
    query: std::collections::HashMap<String, String>,
    request: Request<Body>,
    state: AppState,
) -> Response<Body> {
    let provider = match state.providers.get(provider_name) {
        Some(provider) => provider,
        None => return not_found("unknown provider"),
    };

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
            "{}{}{}",
            provider.base_url.trim_end_matches('/'),
            provider.route_prefix,
            query_str
        )
    } else {
        format!(
            "{}{}/{}{}",
            provider.base_url.trim_end_matches('/'),
            provider.route_prefix,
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

    let rewritten_body = (provider.request_rewriter)(&path_suffix, body_bytes.to_vec());
    upstream_req = upstream_req.body(rewritten_body);

    upstream_req = match &provider.auth {
        UpstreamAuth::BearerToken(token) => upstream_req.bearer_auth(token),
        UpstreamAuth::BasicAuth { username, password } => {
            upstream_req.basic_auth(username, Some(password))
        }
    };

    match upstream_req.send().await {
        Ok(upstream_resp) => map_upstream_response(upstream_resp),
        Err(err) => {
            error!(%err, "upstream request failed");
            bad_gateway("failed to reach upstream endpoint")
        }
    }
}

fn passthrough_rewriter(_: &str, body: Vec<u8>) -> Vec<u8> {
    body
}

fn homeassistant_rewriter(path: &str, body: Vec<u8>) -> Vec<u8> {
    if !path.starts_with("services/") {
        return body;
    }

    body
}

fn optional_env(key: &str) -> Option<String> {
    env::var(key).ok().and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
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

fn not_found(message: &str) -> Response<Body> {
    json_error(StatusCode::NOT_FOUND, message)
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
