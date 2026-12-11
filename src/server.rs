use crate::config::{AppConfig, UserConfig};
use crate::mihomo::render_subscription_from_file;
use crate::traffic::TrafficManager;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::error;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    pub template_path: PathBuf,
    pub traffic: Arc<TrafficManager>,
    pub users_by_token: Arc<HashMap<String, UserConfig>>,
}

pub fn build_router(state: AppState) -> Router {
    let sub_route = format!("{}/{{token}}", state.config.normalized_sub_path());
    Router::new()
        .route("/healthz", get(healthz))
        .route(&sub_route, get(get_subscription))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn get_subscription(
    State(state): State<AppState>,
    AxumPath(token): AxumPath<String>,
) -> impl IntoResponse {
    let Some(user) = state.users_by_token.get(&token) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };

    let snapshot = state.traffic.snapshot().await;
    let yaml = match render_subscription_from_file(&state.template_path, &user.uuid, &snapshot) {
        Ok(y) => y,
        Err(err) => {
            error!("Failed to render Mihomo template: {err:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to render subscription",
            )
                .into_response();
        }
    };

    let userinfo = snapshot.subscription_userinfo_header();

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/yaml; charset=utf-8"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));

    if let Ok(val) = HeaderValue::from_str(&userinfo) {
        headers.insert(HeaderName::from_static("subscription-userinfo"), val);
    }
    if let Ok(val) = HeaderValue::from_str(&state.config.server.update_interval_hours.to_string()) {
        headers.insert(HeaderName::from_static("profile-update-interval"), val);
    }
    let disposition = format!(
        "attachment; filename=\"{}.yaml\"",
        state.config.server.profile_name.replace('"', "")
    );
    if let Ok(val) = HeaderValue::from_str(&disposition) {
        headers.insert(CONTENT_DISPOSITION, val);
    }

    (StatusCode::OK, headers, yaml).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        BillingMode, ServerConfig, TemplateConfig, TrafficConfig, VpsConfig, XrayConfig,
    };
    use axum::body::Body;
    use axum::http::Request;
    use tempfile::tempdir;
    use tower::ServiceExt;

    #[tokio::test]
    async fn subscription_endpoint_returns_userinfo_and_replaced_yaml() {
        let dir = tempdir().unwrap();
        let tpl_path = dir.path().join("mihomo.yaml");
        std::fs::write(
            &tpl_path,
            r#"
proxies:
  - name: "Node-VLESS"
    type: vless
    server: 1.2.3.4
    port: 443
    uuid: 0
proxy-groups:
  - name: "Main"
    type: select
    proxies:
      - "Node-VLESS"
"#,
        )
        .unwrap();

        let cfg = Arc::new(AppConfig {
            server: ServerConfig {
                listen: "127.0.0.1:0".to_string(),
                sub_path: "/sub".to_string(),
                profile_name: "LiteSub".to_string(),
                update_interval_hours: 12,
            },
            xray: XrayConfig::default(),
            traffic: TrafficConfig {
                total_quota_gb: 500.0,
                billing_mode: BillingMode::Bidirectional,
                reset_day: 1,
                reset_time: "00:00:00".to_string(),
                timezone: "+08:00".to_string(),
                state_file: "state.json".to_string(),
            },
            vps: VpsConfig::default(),
            template: TemplateConfig::default(),
            user_count: Some(1),
            users: vec![UserConfig {
                name: "Alice".to_string(),
                xray_email: Some("alice@node".to_string()),
                uuid: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string(),
                token: "valid-token".to_string(),
            }],
        });

        let traffic = Arc::new(TrafficManager::load_or_init(cfg.clone(), dir.path()).unwrap());
        let users_by_token = Arc::new(
            cfg.users
                .iter()
                .cloned()
                .map(|u| (u.token.clone(), u))
                .collect(),
        );

        let app = build_router(AppState {
            config: cfg.clone(),
            template_path: tpl_path,
            traffic,
            users_by_token,
        });

        // Valid token
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sub/valid-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let userinfo = resp
            .headers()
            .get("subscription-userinfo")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(userinfo.contains("upload=0; download=0;"));
        assert!(userinfo.contains(&format!("total={};", cfg.total_quota_bytes())));
        assert!(userinfo.contains("expire="));

        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_str = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(body_str.contains("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        assert!(body_str.contains("0.0% | 0 B / 500.00 GB"));
        assert!(body_str.contains("Alice："));

        // Invalid token -> 404
        let resp_404 = app
            .oneshot(
                Request::builder()
                    .uri("/sub/invalid-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_404.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn subscription_endpoint_uses_vps_api_values_in_userinfo_header() {
        use axum::Json;
        use serde_json::json;
        use tokio::net::TcpListener;

        let mock_vps = Router::new().route(
            "/api.php/v1/services/888/vm/traffic",
            get(|| async {
                Json(json!({
                    "success": true,
                    "data": {
                        "service_id": 888,
                        "bandwidth": {
                            "used": 2048,
                            "limit": 1048576,
                            "total_limit": 1048576,
                            "usage_percent": 0.2,
                            "unit": "MB"
                        }
                    }
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_handle = tokio::spawn(async move {
            axum::serve(listener, mock_vps).await.unwrap();
        });

        let dir = tempdir().unwrap();
        let tpl_path = dir.path().join("mihomo.yaml");
        std::fs::write(
            &tpl_path,
            r#"
proxies:
  - name: "Node-VLESS"
    type: vless
    server: 1.2.3.4
    port: 443
    uuid: 0
"#,
        )
        .unwrap();

        let cfg = Arc::new(AppConfig {
            server: ServerConfig::default(),
            xray: XrayConfig {
                grpc_addr: "http://127.0.0.1:1".to_string(),
                poll_interval_secs: 60,
                timeout_secs: 1,
            },
            traffic: TrafficConfig {
                total_quota_gb: 500.0,
                billing_mode: BillingMode::Bidirectional,
                reset_day: 1,
                reset_time: "00:00:00".to_string(),
                timezone: "+08:00".to_string(),
                state_file: "state.json".to_string(),
            },
            vps: VpsConfig {
                bytevirt: 1,
                api_key: "test-key".to_string(),
                api_secret: "test-secret".to_string(),
                api_base_url: format!("http://{addr}/api.php"),
                service_id: Some(888),
                timeout_secs: 5,
            },
            template: TemplateConfig::default(),
            user_count: Some(1),
            users: vec![UserConfig {
                name: "Alice".to_string(),
                xray_email: Some("alice@node".to_string()),
                uuid: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string(),
                token: "valid-token".to_string(),
            }],
        });

        let traffic = Arc::new(TrafficManager::load_or_init(cfg.clone(), dir.path()).unwrap());
        traffic.poll_once().await;

        let users_by_token = Arc::new(
            cfg.users
                .iter()
                .cloned()
                .map(|u| (u.token.clone(), u))
                .collect(),
        );

        let app = build_router(AppState {
            config: cfg,
            template_path: tpl_path,
            traffic,
            users_by_token,
        });

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/sub/valid-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let expected_used = 2048u64 * 1024 * 1024;
        let expected_total = 1_048_576u64 * 1024 * 1024;
        let userinfo = resp
            .headers()
            .get("subscription-userinfo")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(userinfo.starts_with(&format!(
            "upload=0; download={expected_used}; total={expected_total}; expire="
        )));

        mock_handle.abort();
    }
}
