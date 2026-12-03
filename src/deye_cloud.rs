use std::fmt::Write;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::telemetry::{self, Metrics, Sample, Store};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    app_id: String,
    app_secret: String,
    email: String,
    password: String,
    company_id: Option<u64>,
    #[serde(default)]
    region: Region,
    station_id: Option<u64>,
    #[serde(default = "default_interval")]
    interval_seconds: u64,
    grid: Option<GridMapping>,
}

fn default_interval() -> u64 {
    300
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Region {
    #[default]
    Eu,
    Us,
}

impl Region {
    fn endpoint(&self) -> &'static str {
        match self {
            Self::Eu => "https://eu1-developer.deyecloud.com/v1.0",
            Self::Us => "https://us1-developer.deyecloud.com/v1.0",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GridMapping {
    field: GridField,
    positive_is: GridDirection,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum GridField {
    WirePower,
    GridPower,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum GridDirection {
    Import,
    Export,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NumberOrText {
    Number(u64),
    Text(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenResponse {
    success: bool,
    access_token: Option<String>,
    expires_in: Option<NumberOrText>,
}

struct Token {
    value: String,
    renew_at: Instant,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StationPage {
    success: bool,
    #[serde(default)]
    station_list: Vec<Station>,
    total: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Station {
    id: u64,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    success: bool,
    last_update_time: Option<NumberOrText>,
    generation_power: Option<f64>,
    consumption_power: Option<f64>,
    grid_power: Option<f64>,
    wire_power: Option<f64>,
    charge_power: Option<f64>,
    discharge_power: Option<f64>,
    #[serde(rename = "batterySOC")]
    battery_soc: Option<f64>,
}

impl Snapshot {
    fn sample(self, station_id: u64, grid: Option<&GridMapping>) -> Result<Sample> {
        ensure!(
            self.success,
            "DeyeCloud rejected the station snapshot request"
        );
        let timestamp = match self
            .last_update_time
            .context("station has no update timestamp")?
        {
            NumberOrText::Number(value) => i64::try_from(value)?,
            NumberOrText::Text(text) => match text.parse::<i64>() {
                Ok(value) => value,
                Err(_) => text
                    .parse::<jiff::Timestamp>()
                    .map_err(|_| anyhow::anyhow!("unrecognised DeyeCloud update timestamp"))?
                    .as_second(),
            },
        };
        let timestamp = if timestamp >= 1_000_000_000_000 {
            timestamp / 1000
        } else {
            timestamp
        };
        let grid_w = grid.and_then(|mapping| {
            let power = match mapping.field {
                GridField::WirePower => self.wire_power,
                GridField::GridPower => self.grid_power,
            };
            power.map(|watts| match mapping.positive_is {
                GridDirection::Import => watts,
                GridDirection::Export => -watts,
            })
        });
        let battery_w = match (self.charge_power, self.discharge_power) {
            (Some(charge), Some(discharge)) => Some(discharge.abs() - charge.abs()),
            (Some(charge), None) if charge != 0.0 => Some(-charge.abs()),
            (None, Some(discharge)) if discharge != 0.0 => Some(discharge.abs()),
            _ => None,
        };
        let sample = Sample {
            version: telemetry::VERSION,
            source: format!("deyecloud-{station_id}"),
            timestamp,
            metrics: Metrics {
                pv_w: self.generation_power,
                load_w: self.consumption_power,
                soc_pct: self.battery_soc,
                grid_w,
                battery_w,
            },
        };
        sample.validate(telemetry::now())?;
        Ok(sample)
    }
}

struct DeyeCloud<'a> {
    client: Client,
    endpoint: &'a str,
    config: &'a Config,
    token: Option<Token>,
}

impl<'a> DeyeCloud<'a> {
    fn new(config: &'a Config, endpoint: &'a str) -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            endpoint,
            config,
            token: None,
        })
    }

    async fn token(&mut self) -> Result<&str> {
        if self
            .token
            .as_ref()
            .is_none_or(|token| Instant::now() >= token.renew_at)
        {
            let config = self.config;
            let mut hash = String::with_capacity(64);
            for byte in Sha256::digest(config.password.as_bytes()) {
                write!(hash, "{byte:02x}")?;
            }
            let mut body =
                json!({"appSecret": config.app_secret, "email": config.email, "password": hash});
            if let Some(company_id) = config.company_id {
                body["companyId"] = json!(company_id);
            }
            let request = self
                .client
                .post(format!("{}/account/token", self.endpoint))
                .query(&[("appId", &config.app_id)])
                .json(&body);
            let response: TokenResponse = decode(send(request).await?, "token request").await?;
            ensure!(
                response.success,
                "DeyeCloud rejected the app or account credentials"
            );
            let value = response
                .access_token
                .filter(|token| !token.is_empty())
                .context("DeyeCloud returned no access token")?;
            let expires_in = match response.expires_in {
                Some(NumberOrText::Number(value)) => value,
                Some(NumberOrText::Text(text)) => text.parse().context("invalid token lifetime")?,
                None => 900,
            };
            let renew_at = Instant::now()
                + Duration::from_secs(expires_in.clamp(1, 86_400).saturating_sub(30));
            self.token = Some(Token { value, renew_at });
        }
        Ok(&self
            .token
            .as_ref()
            .expect("token available after authentication")
            .value)
    }

    async fn post<T: DeserializeOwned>(
        &mut self,
        path: &str,
        payload: serde_json::Value,
    ) -> Result<T> {
        let request = self
            .client
            .post(format!("{}/{path}", self.endpoint))
            .json(&payload);
        let retry = request
            .try_clone()
            .context("could not prepare DeyeCloud retry")?;
        let mut response = send(request.bearer_auth(self.token().await?)).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            self.token = None;
            response = send(retry.bearer_auth(self.token().await?)).await?;
        }
        decode(response, path).await
    }

    async fn stations(&mut self) -> Result<Vec<Station>> {
        let mut stations = Vec::new();
        let page_size = 100;
        for page in 1..=100 {
            let response: StationPage = self
                .post("station/list", json!({"page":page,"size":page_size}))
                .await?;
            ensure!(
                response.success,
                "DeyeCloud rejected the station list request"
            );
            let received = response.station_list.len();
            stations.extend(response.station_list);
            if received < page_size
                || response
                    .total
                    .is_some_and(|total| stations.len() as u64 >= total)
            {
                return Ok(stations);
            }
        }
        bail!("DeyeCloud station list exceeded 100 pages")
    }

    async fn sample(&mut self, station_id: u64) -> Result<Sample> {
        let snapshot: Snapshot = self
            .post("station/latest", json!({"stationId": station_id}))
            .await?;
        snapshot.sample(station_id, self.config.grid.as_ref())
    }
}

async fn send(request: RequestBuilder) -> Result<reqwest::Response> {
    request
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("connect to DeyeCloud")
}

async fn decode<T: DeserializeOwned>(
    mut response: reqwest::Response,
    operation: &str,
) -> Result<T> {
    let status = response.status();
    ensure!(
        status.is_success(),
        "DeyeCloud {operation} returned HTTP {status}"
    );
    let mut json = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            json.len() + chunk.len() <= 1024 * 1024,
            "DeyeCloud response exceeds 1 MiB"
        );
        json.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&json)
        .map_err(|_| anyhow::anyhow!("invalid DeyeCloud {operation} response"))
}

pub async fn run(path: &Path, db: Option<&Path>, once: bool, list_stations: bool) -> Result<()> {
    let file =
        File::open(path).with_context(|| format!("open DeyeCloud config {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o077 == 0,
        "DeyeCloud config must be a private regular file (chmod 600)"
    );
    let mut raw = Vec::new();
    file.take(16_385).read_to_end(&mut raw)?;
    ensure!(raw.len() <= 16_384, "DeyeCloud config exceeds 16 KiB");
    let config: Config = serde_json::from_slice(&raw)
        .map_err(|_| anyhow::anyhow!("invalid DeyeCloud config JSON"))?;
    ensure!(
        [
            &config.app_id,
            &config.app_secret,
            &config.email,
            &config.password
        ]
        .iter()
        .all(|value| !value.is_empty()),
        "DeyeCloud app ID, app secret, email and password are required"
    );
    ensure!(
        (60..=3600).contains(&config.interval_seconds),
        "interval_seconds must be between 60 and 3600"
    );
    let mut cloud = DeyeCloud::new(&config, config.region.endpoint())?;
    if list_stations {
        println!(
            "{}",
            serde_json::to_string_pretty(&cloud.stations().await?)?
        );
        return Ok(());
    }
    let station_id = config
        .station_id
        .filter(|id| *id > 0)
        .context("set station_id using --list-stations")?;
    if once {
        println!(
            "{}",
            serde_json::to_string(&cloud.sample(station_id).await?)?
        );
        return Ok(());
    }
    let mut store = Store::open(db.context("DeyeCloud database is required")?)?;
    let previous = store.latest()?;
    if let Some(sample) = &previous {
        ensure!(
            sample.source == format!("deyecloud-{station_id}"),
            "database belongs to a different telemetry source"
        );
    }
    let mut latest = previous.map(|sample| sample.timestamp);
    let interval = config.interval_seconds;
    let mut delay = interval;
    loop {
        match cloud.sample(station_id).await {
            Ok(sample) => {
                if latest.is_none_or(|timestamp| sample.timestamp > timestamp) {
                    store.put(&sample)?;
                    latest = Some(sample.timestamp);
                }
                if delay != interval {
                    eprintln!("DeyeCloud connection recovered");
                }
                delay = interval;
            }
            Err(error) => {
                if delay == interval {
                    eprintln!("DeyeCloud: {error:#}");
                }
                delay = (delay * 2).min(7200);
            }
        }
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{
        Json, Router,
        extract::{Query, State},
        http::HeaderMap,
        response::IntoResponse,
        routing::post,
    };
    use serde_json::Value;

    #[tokio::test]
    async fn cloud_authenticates_lists_stations_and_retries_one_expired_token() -> Result<()> {
        let counter = Arc::new(AtomicUsize::new(0));
        let observed_at = telemetry::now() - 75;
        let app = Router::new()
            .route("/v1.0/account/token", post(
                |State(counter): State<Arc<AtomicUsize>>, Query(query): Query<Value>, Json(body): Json<Value>| async move {
                    assert_eq!(query["appId"], "fixture-app");
                    assert_eq!(body["appSecret"], "fixture-secret");
                    assert_eq!(body["email"], "fixture@example.com");
                    assert_eq!(body["password"], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
                    let number = counter.fetch_add(1, Ordering::Relaxed) + 1;
                    Json(json!({"success":true,"accessToken":format!("fixture-{number}"),"expiresIn":"3600"}))
                },
            ))
            .route("/v1.0/station/list", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer fixture-1");
                assert_eq!(body["page"], 1);
                Json(json!({"success":true,"stationList":[{"id":42,"name":"Roof"}],"total":1}))
            }))
            .route("/v1.0/station/latest", post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(body, json!({"stationId":42}));
                if headers["authorization"] == "Bearer fixture-1" {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                assert_eq!(headers["authorization"], "Bearer fixture-2");
                Json(json!({
                    "success":true, "lastUpdateTime":observed_at, "generationPower":1200,
                    "consumptionPower":900, "batterySOC":70, "chargePower":-200, "dischargePower":0,
                    "wirePower":100
                })).into_response()
            }))
            .with_state(counter.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/v1.0", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config: Config = serde_json::from_value(json!({
            "app_id":"fixture-app","app_secret":"fixture-secret","email":"fixture@example.com",
            "password":"abc","station_id":42,"grid":{"field":"wire_power","positive_is":"export"}
        }))?;
        let mut api = DeyeCloud::new(&config, &endpoint)?;
        assert_eq!(api.stations().await?[0].id, 42);
        let sample = api.sample(42).await?;
        assert_eq!(sample.timestamp, observed_at);
        assert_eq!(sample.metrics.grid_w, Some(-100.0));
        assert_eq!(sample.metrics.battery_w, Some(-200.0));
        assert_eq!(sample.metrics.soc_pct, Some(70.0));
        let mut store = Store::memory()?;
        store.put(&sample)?;
        assert_eq!(store.latest()?.unwrap().source, "deyecloud-42");
        assert_eq!(counter.load(Ordering::Relaxed), 2);
        server.abort();
        Ok(())
    }
}
