use std::fmt::Write;
use std::fs::File;
use std::io::Read;

use anyhow::{Context, Result, ensure};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, extract::State, routing::get};
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, TcpStream};

const OPTIONS_PATH: &str = "/addons/self/options/config";
const OPTIONS_LIMIT: u64 = 256 * 1024;

pub fn generate_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow::anyhow!("generate Supervisor options token: {error}"))?;
    let mut token = String::with_capacity(64);
    for byte in bytes {
        write!(token, "{byte:02x}")?;
    }
    Ok(token)
}

struct Options {
    token: String,
    payload: Value,
}

pub async fn serve() -> Result<()> {
    let token = std::env::var("SUPERVISOR_TOKEN").context("missing Supervisor options token")?;
    ensure!(
        token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid Supervisor options token"
    );
    let mut raw = Vec::new();
    File::open("/options.json")?
        .take(OPTIONS_LIMIT + 1)
        .read_to_end(&mut raw)?;
    ensure!(raw.len() as u64 <= OPTIONS_LIMIT, "options file too large");
    let options: Map<String, Value> = serde_json::from_slice(&raw)?;
    let state = std::sync::Arc::new(Options {
        token,
        payload: json!({"result":"ok", "data":options}),
    });
    let app = Router::new()
        .route(
            "/supervisor/ping",
            get(|| async { Json(json!({"result":"ok", "data":{}})) }),
        )
        .route(OPTIONS_PATH, get(read_options))
        .with_state(state);
    axum::serve(TcpListener::bind("0.0.0.0:80").await?, app).await?;
    Ok(())
}

pub async fn check() -> Result<()> {
    TcpStream::connect("127.0.0.1:80").await?;
    Ok(())
}

async fn read_options(
    State(options): State<std::sync::Arc<Options>>,
    headers: HeaderMap,
) -> Response {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '));
    if bearer.is_some_and(|(scheme, token)| {
        scheme.eq_ignore_ascii_case("Bearer")
            && bool::from(token.as_bytes().ct_eq(options.token.as_bytes()))
    }) {
        return (
            [(header::CACHE_CONTROL, "no-store")],
            Json(&options.payload),
        )
            .into_response();
    }
    StatusCode::UNAUTHORIZED.into_response()
}
