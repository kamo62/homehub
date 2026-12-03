use std::fmt::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::telemetry::{self, DAY, RETENTION, Store};

type Engine = Arc<Mutex<Store>>;
type ApiResult<T> = std::result::Result<T, ApiError>;

pub async fn serve(
    bind: SocketAddr,
    db: Option<PathBuf>,
    demo: bool,
    stale_after: i64,
) -> Result<()> {
    ensure!(
        bind.ip().is_loopback(),
        "the dashboard must bind to loopback"
    );
    let mut store = match db {
        Some(path) => Store::open(&path)?,
        None => Store::memory()?,
    };
    if demo {
        let now = telemetry::now();
        for timestamp in (now - DAY..=now).step_by(30) {
            store.put(&telemetry::demo(timestamp))?;
        }
    }
    let engine = Arc::new(Mutex::new(store));
    if demo {
        let engine = engine.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let result = query_store(engine.clone(), |store| {
                    store.put(&telemetry::demo(telemetry::now()))
                })
                .await;
                if result.is_err() {
                    break;
                }
            }
        });
    }
    let app = Router::new()
        .route("/", get(|| async { Html(include_str!("dashboard.html")) }))
        .route(
            "/dashboard.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("dashboard.js"),
                )
            }),
        )
        .route("/api/latest", get(move |state| latest(state, stale_after)))
        .route("/api/history", get(history))
        .route("/api/history.csv", get(csv))
        .route("/api/energy", get(energy))
        .with_state(engine)
        .layer(middleware::from_fn(local_host));
    let listener = tokio::net::TcpListener::bind(bind).await?;
    eprintln!("Dashboard at http://{}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

async fn local_host(request: Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let valid = host
        .and_then(|text| text.parse::<Authority>().ok())
        .is_some_and(|authority| {
            matches!(authority.host(), "localhost" | "127.0.0.1" | "[::1]")
                || authority
                    .host()
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
    if !valid {
        return (
            StatusCode::BAD_REQUEST,
            "use a loopback address for this dashboard",
        )
            .into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'",
    ));
    response
}

struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

async fn query_store<T: Send + 'static>(
    engine: Engine,
    f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
) -> ApiResult<T> {
    let result = tokio::task::spawn_blocking(move || {
        let mut store = engine.lock().ok().context("telemetry store unavailable")?;
        f(&mut store)
    })
    .await;
    result
        .context("telemetry worker failed")
        .and_then(|result| result)
        .map_err(|error| {
            eprintln!("telemetry query failed: {error:#}");
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "telemetry store unavailable",
            )
        })
}

async fn latest(State(engine): State<Engine>, stale_after: i64) -> ApiResult<Json<Value>> {
    let sample = query_store(engine, |store| store.latest()).await?;
    let status = match &sample {
        None => "waiting",
        Some(sample) if telemetry::now() - sample.timestamp > stale_after => "stale",
        Some(_) => "live",
    };
    Ok(Json(json!({"status": status, "sample": sample})))
}

#[derive(Deserialize)]
struct Range {
    from: Option<i64>,
    to: Option<i64>,
    bucket: Option<i64>,
}

impl Range {
    fn checked(self, span_limit: i64) -> ApiResult<(i64, i64, i64)> {
        let now = telemetry::now();
        let to = self.to.unwrap_or(now + 1);
        let from = self.from.unwrap_or(to.saturating_sub(DAY));
        if !(now - RETENTION - 5..=now + 5).contains(&from)
            || to > now + 6
            || from >= to
            || to - from > span_limit
        {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                "range must be within the available history",
            ));
        }
        let bucket = self.bucket.unwrap_or(60);
        if !(1..=DAY).contains(&bucket) {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                "bucket must be between 1 and 86400 seconds",
            ));
        }
        Ok((from, to, bucket.max((to - from + 1999) / 2000)))
    }
}

async fn history(
    State(engine): State<Engine>,
    Query(range): Query<Range>,
) -> ApiResult<Json<Value>> {
    let (from, to, bucket) = range.checked(RETENTION)?;
    let points = query_store(engine, move |store| store.history(from, to, bucket)).await?;
    Ok(Json(json!({"bucket_seconds": bucket, "points": points})))
}

async fn csv(
    State(engine): State<Engine>,
    Query(range): Query<Range>,
) -> ApiResult<(HeaderMap, String)> {
    let (from, to, bucket) = range.checked(RETENTION)?;
    let points = query_store(engine, move |store| store.history(from, to, bucket)).await?;
    let mut contents = String::from(
        "timestamp_utc_unix,bucket_seconds,pv_w,load_w,grid_w,battery_w,soc_pct,samples\n",
    );
    for point in points {
        let m = point.metrics;
        let numeric = |value: Option<f64>| value.map(|value| value.to_string()).unwrap_or_default();
        writeln!(
            &mut contents,
            "{},{},{},{},{},{},{},{}",
            point.timestamp,
            bucket,
            numeric(m.pv_w),
            numeric(m.load_w),
            numeric(m.grid_w),
            numeric(m.battery_w),
            numeric(m.soc_pct),
            point.samples
        )
        .expect("writing to a String is infallible");
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"solar-history.csv\""),
    );
    Ok((headers, contents))
}

async fn energy(
    State(engine): State<Engine>,
    Query(range): Query<Range>,
) -> ApiResult<Json<Value>> {
    let (from, to, _) = range.checked(27 * 3600)?;
    let estimates = query_store(engine, move |store| store.energy(from, to)).await?;
    Ok(Json(
        json!({"method": "estimated_from_power", "from": from, "to": to, "energy": estimates}),
    ))
}
