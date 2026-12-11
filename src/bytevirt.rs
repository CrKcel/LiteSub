use crate::config::VpsConfig;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use hmac::{Hmac, Mac};
use reqwest::Client;
use serde::Deserialize;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{info, warn};

type HmacSha256 = Hmac<Sha256>;

/// Bandwidth summary fetched from the ByteVirt VPS API.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ByteVirtTraffic {
    pub used_bytes: u64,
    pub total_limit_bytes: u64,
    pub usage_percent: f64,
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    success: bool,
    data: Option<T>,
    error: Option<String>,
    error_code: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ServicesData {
    #[serde(default)]
    services: Vec<ServiceItem>,
}

#[derive(Debug, Deserialize)]
struct ServiceItem {
    id: u64,
    #[serde(default)]
    domain: String,
    #[serde(default)]
    product_name: String,
    #[serde(default)]
    status: String,
}

#[derive(Debug, Deserialize)]
struct TrafficData {
    bandwidth: BandwidthData,
}

#[derive(Debug, Deserialize)]
struct BandwidthData {
    #[serde(default)]
    used: f64,
    #[serde(default)]
    limit: Option<f64>,
    #[serde(default)]
    total_limit: Option<f64>,
    #[serde(default)]
    usage_percent: Option<f64>,
    #[serde(default)]
    unit: Option<String>,
}

pub struct ByteVirtClient {
    http: Client,
    api_key: String,
    api_secret: String,
    base_url: String,
    pinned_service_id: Option<u64>,
    resolved_service_id: RwLock<Option<u64>>,
}

impl ByteVirtClient {
    pub fn from_config(cfg: &VpsConfig) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .build()
            .context("failed to build HTTP client for ByteVirt API")?;

        let pinned_service_id = cfg.service_id.filter(|&id| id > 0);

        Ok(Self {
            http,
            api_key: cfg.api_key.trim().to_string(),
            api_secret: cfg.api_secret.trim().to_string(),
            base_url: cfg.api_base_url.trim().trim_end_matches('/').to_string(),
            pinned_service_id,
            resolved_service_id: RwLock::new(pinned_service_id),
        })
    }

    /// Queries `/v1/services/{id}/vm/traffic` and returns the parsed bandwidth usage.
    pub async fn fetch_traffic(&self) -> Result<ByteVirtTraffic> {
        let service_id = self.resolve_service_id().await?;
        let path = format!("/v1/services/{service_id}/vm/traffic");
        let empty_query = BTreeMap::new();

        let data: TrafficData = match self.get_json(&path, &empty_query).await {
            Ok(d) => d,
            Err(err) => {
                // If an auto-discovered service_id is no longer found, clear cache so next poll re-discovers.
                if self.pinned_service_id.is_none()
                    && err.to_string().contains("SERVICE_NOT_FOUND")
                {
                    *self.resolved_service_id.write().await = None;
                }
                return Err(err);
            }
        };

        let bw = data.bandwidth;
        let unit = bw.unit.as_deref().unwrap_or("MB");
        let total_limit_val = bw.total_limit.or(bw.limit).unwrap_or(0.0);
        let used_bytes = unit_to_bytes(bw.used, unit);
        let total_limit_bytes = unit_to_bytes(total_limit_val, unit);
        let usage_percent = bw.usage_percent.unwrap_or_else(|| {
            if total_limit_val > 0.0 {
                (bw.used / total_limit_val) * 100.0
            } else {
                0.0
            }
        });

        Ok(ByteVirtTraffic {
            used_bytes,
            total_limit_bytes,
            usage_percent,
        })
    }

    async fn resolve_service_id(&self) -> Result<u64> {
        if let Some(id) = *self.resolved_service_id.read().await {
            return Ok(id);
        }

        let mut query = BTreeMap::new();
        query.insert("status", "Active");
        query.insert("type", "all");

        let data: ServicesData = self
            .get_json("/v1/services", &query)
            .await
            .context("failed to list ByteVirt services for auto-discovery")?;

        let selected = data
            .services
            .iter()
            .find(|s| s.status.eq_ignore_ascii_case("Active"))
            .or_else(|| data.services.first())
            .ok_or_else(|| anyhow!("no active ByteVirt services found for this API key"))?;

        if data.services.len() > 1 {
            let ids: Vec<String> = data.services.iter().map(|s| s.id.to_string()).collect();
            warn!(
                "Multiple ByteVirt services found [{}]; using service_id={} ({} / {}). Set vps.service_id in config.toml to pin a specific service.",
                ids.join(", "),
                selected.id,
                selected.product_name,
                selected.domain
            );
        } else {
            info!(
                "Auto-discovered ByteVirt service_id={} ({} / {})",
                selected.id, selected.product_name, selected.domain
            );
        }

        *self.resolved_service_id.write().await = Some(selected.id);
        Ok(selected.id)
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        query: &BTreeMap<&str, &str>,
    ) -> Result<T> {
        let uri = build_canonical_uri(path, query);
        let timestamp = Utc::now().timestamp();
        let nonce = generate_nonce()?;
        let signature = sign_request("GET", &uri, timestamp, &nonce, "", &self.api_secret);

        let full_url = format!("{}{}", self.base_url, uri);
        let resp = self
            .http
            .get(&full_url)
            .header("X-API-Key", &self.api_key)
            .header("X-Timestamp", timestamp.to_string())
            .header("X-Nonce", &nonce)
            .header("X-Signature", &signature)
            .send()
            .await
            .with_context(|| format!("ByteVirt API request failed: GET {uri}"))?;

        let status = resp.status();
        let body_text = resp
            .text()
            .await
            .with_context(|| format!("failed to read ByteVirt API response body for GET {uri}"))?;

        if let Ok(envelope) = serde_json::from_str::<ApiEnvelope<T>>(&body_text) {
            if !status.is_success() || !envelope.success {
                let code = envelope.error_code.as_deref().unwrap_or("UNKNOWN");
                let msg = envelope.error.as_deref().unwrap_or("unknown API error");
                bail!("ByteVirt API error (HTTP {}, code={}): {}", status.as_u16(), code, msg);
            }
            return envelope
                .data
                .ok_or_else(|| anyhow!("ByteVirt API returned success=true without data field"));
        }

        if !status.is_success() {
            bail!(
                "ByteVirt API returned HTTP {}: {}",
                status.as_u16(),
                body_text.trim()
            );
        }

        bail!(
            "failed to parse ByteVirt API JSON response for GET {}: {}",
            uri,
            body_text.trim()
        )
    }
}

/// Builds the canonical URI (`path` or `path?sorted_query`) used both for signing and request URL.
pub fn build_canonical_uri(path: &str, query: &BTreeMap<&str, &str>) -> String {
    if query.is_empty() {
        return path.to_string();
    }
    let qs: String = query
        .iter()
        .map(|(k, v)| format!("{}={}", form_urlencode(k), form_urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{path}?{qs}")
}

/// Computes `HMAC-SHA256(METHOD + URI + TIMESTAMP + NONCE + BODY, api_secret)` as lowercase hex.
pub fn sign_request(
    method: &str,
    uri: &str,
    timestamp: i64,
    nonce: &str,
    body: &str,
    api_secret: &str,
) -> String {
    let payload = format!("{method}{uri}{timestamp}{nonce}{body}");
    let mut mac =
        HmacSha256::new_from_slice(api_secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(payload.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn generate_nonce() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|err| anyhow!("failed to generate random nonce: {err}"))?;
    Ok(hex::encode(bytes))
}

/// Percent-encodes a string matching PHP's `http_build_query` (`application/x-www-form-urlencoded`).
fn form_urlencode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}

/// Converts a bandwidth value with unit (`B`, `KB`, `MB`, `GB`, `TB`) into bytes (1024-based).
pub fn unit_to_bytes(value: f64, unit: &str) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let factor = match unit.trim().to_ascii_uppercase().as_str() {
        "B" | "BYTE" | "BYTES" => 1.0,
        "KB" | "KIB" => 1024.0,
        "MB" | "MIB" => 1024.0 * 1024.0,
        "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        "TB" | "TIB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => {
            warn!("Unknown ByteVirt bandwidth unit '{}', assuming MB", other);
            1024.0 * 1024.0
        }
    };
    (value * factor).round() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Query;
    use axum::http::HeaderMap;
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;
    use tokio::net::TcpListener;

    #[test]
    fn canonical_uri_sorts_query_keys() {
        let mut query = BTreeMap::new();
        query.insert("type", "all");
        query.insert("status", "Active");
        query.insert("page", "1");
        let uri = build_canonical_uri("/v1/services", &query);
        assert_eq!(uri, "/v1/services?page=1&status=Active&type=all");
    }

    #[test]
    fn sign_request_matches_expected_hmac_sha256() {
        let sig = sign_request(
            "GET",
            "/v1/services/888/vm/traffic",
            1700000000,
            "0123456789abcdef0123456789abcdef",
            "",
            "test-secret",
        );
        // Verify deterministic 64-char lowercase hex output
        assert_eq!(sig.len(), 64);
        assert!(sig.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        // Recompute independently
        let mut mac = HmacSha256::new_from_slice(b"test-secret").unwrap();
        mac.update(b"GET/v1/services/888/vm/traffic17000000000123456789abcdef0123456789abcdef");
        assert_eq!(sig, hex::encode(mac.finalize().into_bytes()));
    }

    #[test]
    fn converts_units_to_bytes() {
        assert_eq!(unit_to_bytes(1024.0, "MB"), 1024 * 1024 * 1024);
        assert_eq!(unit_to_bytes(1048576.0, "MB"), 1024 * 1024 * 1024 * 1024);
        assert_eq!(unit_to_bytes(2.5, "GB"), (2.5 * 1024.0 * 1024.0 * 1024.0) as u64);
        assert_eq!(unit_to_bytes(0.0, "MB"), 0);
        assert_eq!(unit_to_bytes(-5.0, "MB"), 0);
    }

    #[tokio::test]
    async fn fetches_traffic_with_auto_discovery_and_verified_signature() {
        let secret = "my-super-secret";
        let api_key = "client_key_123";

        let app = Router::new()
            .route(
                "/modules/addons/resellerapi/api.php/v1/services",
                get(move |headers: HeaderMap, Query(params): Query<BTreeMap<String, String>>| async move {
                    assert_eq!(headers.get("x-api-key").unwrap(), api_key);
                    let ts: i64 = headers
                        .get("x-timestamp")
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .parse()
                        .unwrap();
                    let nonce = headers.get("x-nonce").unwrap().to_str().unwrap();
                    assert!(nonce.len() >= 32);
                    let sig = headers.get("x-signature").unwrap().to_str().unwrap();

                    let mut sorted = BTreeMap::new();
                    for (k, v) in &params {
                        sorted.insert(k.as_str(), v.as_str());
                    }
                    let canonical = build_canonical_uri("/v1/services", &sorted);
                    let expected = sign_request("GET", &canonical, ts, nonce, "", secret);
                    assert_eq!(sig, expected);

                    Json(json!({
                        "success": true,
                        "data": {
                            "services": [
                                {
                                    "id": 888,
                                    "domain": "vm888.example",
                                    "product_name": "VPS-Basic",
                                    "status": "Active"
                                }
                            ]
                        },
                        "timestamp": ts
                    }))
                }),
            )
            .route(
                "/modules/addons/resellerapi/api.php/v1/services/888/vm/traffic",
                get(move |headers: HeaderMap| async move {
                    assert_eq!(headers.get("x-api-key").unwrap(), api_key);
                    let ts: i64 = headers
                        .get("x-timestamp")
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .parse()
                        .unwrap();
                    let nonce = headers.get("x-nonce").unwrap().to_str().unwrap();
                    let sig = headers.get("x-signature").unwrap().to_str().unwrap();
                    let expected =
                        sign_request("GET", "/v1/services/888/vm/traffic", ts, nonce, "", secret);
                    assert_eq!(sig, expected);

                    Json(json!({
                        "success": true,
                        "data": {
                            "service_id": 888,
                            "bandwidth": {
                                "used": 1024,
                                "limit": 1048576,
                                "additional": 0,
                                "total_limit": 1048576,
                                "available": 1047552,
                                "usage_percent": 0.1,
                                "unit": "MB"
                            },
                            "last_update": "2026-06-06 11:00:00"
                        },
                        "timestamp": ts
                    }))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cfg = VpsConfig {
            bytevirt: 1,
            api_key: api_key.to_string(),
            api_secret: secret.to_string(),
            api_base_url: format!("http://{addr}/modules/addons/resellerapi/api.php"),
            service_id: None,
            timeout_secs: 5,
        };

        let client = ByteVirtClient::from_config(&cfg).unwrap();
        let traffic = client.fetch_traffic().await.unwrap();
        assert_eq!(traffic.used_bytes, 1024 * 1024 * 1024);
        assert_eq!(traffic.total_limit_bytes, 1024 * 1024 * 1024 * 1024);
        assert!((traffic.usage_percent - 0.1).abs() < f64::EPSILON);

        server_handle.abort();
    }
}
