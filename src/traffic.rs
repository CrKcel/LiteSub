use crate::bytevirt::{ByteVirtClient, ByteVirtTraffic};
use crate::config::AppConfig;
use crate::cycle::ResetSchedule;
use crate::xray_grpc::{TrafficDelta, XrayStatsClient};
use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserTraffic {
    pub uplink: u64,
    pub downlink: u64,
}

impl UserTraffic {
    pub fn total(self) -> u64 {
        self.uplink.saturating_add(self.downlink)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrafficState {
    pub cycle_start: DateTime<FixedOffset>,
    pub next_reset: DateTime<FixedOffset>,
    pub node_uplink: u64,
    pub node_downlink: u64,
    pub users: HashMap<String, UserTraffic>,
}

impl TrafficState {
    pub fn new_for_cycle(
        cycle_start: DateTime<FixedOffset>,
        next_reset: DateTime<FixedOffset>,
    ) -> Self {
        Self {
            cycle_start,
            next_reset,
            node_uplink: 0,
            node_downlink: 0,
            users: HashMap::new(),
        }
    }

    pub fn apply_deltas(&mut self, deltas: &HashMap<String, TrafficDelta>) -> bool {
        let mut changed = false;
        for (email, delta) in deltas {
            if delta.uplink == 0 && delta.downlink == 0 {
                continue;
            }
            changed = true;
            self.node_uplink = self.node_uplink.saturating_add(delta.uplink);
            self.node_downlink = self.node_downlink.saturating_add(delta.downlink);
            let entry = self.users.entry(email.clone()).or_default();
            entry.uplink = entry.uplink.saturating_add(delta.uplink);
            entry.downlink = entry.downlink.saturating_add(delta.downlink);
        }
        changed
    }

    pub fn reset_for_cycle(
        &mut self,
        cycle_start: DateTime<FixedOffset>,
        next_reset: DateTime<FixedOffset>,
    ) {
        self.cycle_start = cycle_start;
        self.next_reset = next_reset;
        self.node_uplink = 0;
        self.node_downlink = 0;
        self.users.clear();
    }
}

/// Billing-adjusted snapshot ready for HTTP headers and Mihomo placeholder rendering.
#[derive(Debug, Clone)]
pub struct TrafficSnapshot {
    pub billed_node_uplink: u64,
    pub billed_node_downlink: u64,
    pub total_quota_bytes: u64,
    pub next_reset_timestamp: i64,
    /// `(display_name, billed_total_bytes)` in the order declared in `config.toml`.
    pub user_totals: Vec<(String, u64)>,
    /// Optional VPS provider bandwidth summary (e.g. ByteVirt API). When present,
    /// overrides both the top `<percent>% | ... / ...` placeholder node in Mihomo `proxies`
    /// and the traffic values in the `Subscription-Userinfo` response header.
    pub vps_summary: Option<ByteVirtTraffic>,
}

impl TrafficSnapshot {
    pub fn billed_node_used(&self) -> u64 {
        self.billed_node_uplink
            .saturating_add(self.billed_node_downlink)
    }

    pub fn subscription_userinfo_header(&self) -> String {
        let (upload, download, total) = match self.vps_summary {
            Some(vps) => (0, vps.used_bytes, vps.total_limit_bytes),
            None => (
                self.billed_node_uplink,
                self.billed_node_downlink,
                self.total_quota_bytes,
            ),
        };
        format!(
            "upload={upload}; download={download}; total={total}; expire={}",
            self.next_reset_timestamp
        )
    }
}

pub struct TrafficManager {
    config: Arc<AppConfig>,
    schedule: ResetSchedule,
    state_path: PathBuf,
    xray: XrayStatsClient,
    bytevirt: Option<ByteVirtClient>,
    state: RwLock<TrafficState>,
    vps_traffic: RwLock<Option<ByteVirtTraffic>>,
}

impl TrafficManager {
    pub fn load_or_init(config: Arc<AppConfig>, config_dir: &Path) -> Result<Self> {
        let schedule = ResetSchedule::from_config(&config.traffic)?;
        let state_path = config.state_file_path(config_dir);
        let now = Utc::now().with_timezone(&schedule.offset);

        let mut state = if state_path.exists() {
            let raw = std::fs::read_to_string(&state_path).with_context(|| {
                format!("failed to read state file: {}", state_path.display())
            })?;
            serde_json::from_str::<TrafficState>(&raw).with_context(|| {
                format!("failed to parse state file: {}", state_path.display())
            })?
        } else {
            let (start, next) = schedule.cycle_bounds(now);
            TrafficState::new_for_cycle(start, next)
        };

        // Ensure cycle is up to date if the service was offline across a reset boundary.
        if now >= state.next_reset {
            let (start, next) = schedule.cycle_bounds(now);
            info!(
                "Billing cycle crossed while offline; resetting counters for cycle {} -> {}",
                start, next
            );
            state.reset_for_cycle(start, next);
        }

        persist_state_atomic(&state_path, &state)?;

        let xray = XrayStatsClient::new(config.xray.grpc_addr.clone(), config.xray.timeout_secs);
        let bytevirt = if config.vps.bytevirt_enabled() {
            Some(ByteVirtClient::from_config(&config.vps)?)
        } else {
            None
        };

        Ok(Self {
            config,
            schedule,
            state_path,
            xray,
            bytevirt,
            state: RwLock::new(state),
            vps_traffic: RwLock::new(None),
        })
    }

    pub async fn poll_once(&self) {
        let now = Utc::now().with_timezone(&self.schedule.offset);
        self.poll_once_at(now).await;
    }

    pub async fn poll_once_at(&self, now: DateTime<FixedOffset>) {
        let needs_reset = {
            let guard = self.state.read().await;
            now >= guard.next_reset
        };

        if needs_reset {
            // Flush residual Xray counters from the previous cycle.
            if let Err(err) = self.xray.query_user_traffic(true).await {
                warn!("Failed to flush Xray stats during monthly reset: {err:#}");
            }
            let (start, next) = self.schedule.cycle_bounds(now);
            let mut guard = self.state.write().await;
            guard.reset_for_cycle(start, next);
            info!(
                "Monthly traffic reset completed. New cycle: {} -> {}",
                start, next
            );
            if let Err(err) = persist_state_atomic(&self.state_path, &guard) {
                warn!("Failed to persist state after reset: {err:#}");
            }
        } else {
            match self.xray.query_user_traffic(true).await {
                Ok(deltas) => {
                    if !deltas.is_empty() {
                        let mut guard = self.state.write().await;
                        if guard.apply_deltas(&deltas) {
                            if let Err(err) = persist_state_atomic(&self.state_path, &guard) {
                                warn!("Failed to persist traffic state: {err:#}");
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!("Failed to poll Xray gRPC stats: {err:#}");
                }
            }
        }

        if let Some(ref client) = self.bytevirt {
            match client.fetch_traffic().await {
                Ok(vps_data) => {
                    *self.vps_traffic.write().await = Some(vps_data);
                }
                Err(err) => {
                    warn!("Failed to poll ByteVirt traffic API: {err:#}");
                }
            }
        }
    }

    pub async fn persist_now(&self) -> Result<()> {
        let guard = self.state.read().await;
        persist_state_atomic(&self.state_path, &guard)
    }

    pub async fn snapshot(&self) -> TrafficSnapshot {
        let now = Utc::now().with_timezone(&self.schedule.offset);
        self.snapshot_at(now).await
    }

    pub async fn snapshot_at(&self, now: DateTime<FixedOffset>) -> TrafficSnapshot {
        // Lazily reflect a reset if a request arrives right after the boundary before the next poll.
        let needs_reset = {
            let guard = self.state.read().await;
            now >= guard.next_reset
        };
        if needs_reset {
            let (start, next) = self.schedule.cycle_bounds(now);
            let mut guard = self.state.write().await;
            if now >= guard.next_reset {
                guard.reset_for_cycle(start, next);
                if let Err(err) = persist_state_atomic(&self.state_path, &guard) {
                    warn!("Failed to persist state during lazy reset: {err:#}");
                }
            }
        }

        let guard = self.state.read().await;
        let vps_summary = *self.vps_traffic.read().await;
        let mut snapshot = build_snapshot(&self.config, &guard);
        snapshot.vps_summary = vps_summary;
        snapshot
    }
}

pub fn build_snapshot(config: &AppConfig, state: &TrafficState) -> TrafficSnapshot {
    let mult = config.traffic.billing_mode.multiplier();
    let billed_node_uplink = state.node_uplink.saturating_mul(mult);
    let billed_node_downlink = state.node_downlink.saturating_mul(mult);

    let user_totals = config
        .users
        .iter()
        .map(|u| {
            let raw = state
                .users
                .get(u.effective_xray_email())
                .copied()
                .unwrap_or_default()
                .total();
            (u.name.clone(), raw.saturating_mul(mult))
        })
        .collect();

    TrafficSnapshot {
        billed_node_uplink,
        billed_node_downlink,
        total_quota_bytes: config.total_quota_bytes(),
        next_reset_timestamp: state.next_reset.timestamp(),
        user_totals,
        vps_summary: None,
    }
}

pub fn persist_state_atomic(path: &Path, state: &TrafficState) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let tmp_path = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(state).context("failed to serialize traffic state")?;
    std::fs::write(&tmp_path, json)
        .with_context(|| format!("failed to write temp state file {}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        BillingMode, ServerConfig, TemplateConfig, TrafficConfig, UserConfig, VpsConfig, XrayConfig,
    };
    use tempfile::tempdir;

    fn sample_config(billing_mode: BillingMode) -> AppConfig {
        AppConfig {
            server: ServerConfig::default(),
            xray: XrayConfig::default(),
            traffic: TrafficConfig {
                total_quota_gb: 100.0,
                billing_mode,
                reset_day: 1,
                reset_time: "00:00:00".to_string(),
                timezone: "+08:00".to_string(),
                state_file: "state.json".to_string(),
            },
            vps: VpsConfig::default(),
            template: TemplateConfig::default(),
            user_count: Some(2),
            users: vec![
                UserConfig {
                    name: "Alice".to_string(),
                    xray_email: Some("alice@node".to_string()),
                    uuid: "11111111-1111-1111-1111-111111111111".to_string(),
                    token: "tok-a".to_string(),
                },
                UserConfig {
                    name: "Bob".to_string(),
                    xray_email: None,
                    uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                    token: "tok-b".to_string(),
                },
            ],
        }
    }

    #[test]
    fn billing_multiplier_and_accumulation() {
        let start = DateTime::parse_from_rfc3339("2026-05-01T00:00:00+08:00").unwrap();
        let next = DateTime::parse_from_rfc3339("2026-06-01T00:00:00+08:00").unwrap();
        let mut state = TrafficState::new_for_cycle(start, next);

        let mut deltas = HashMap::new();
        deltas.insert(
            "alice@node".to_string(),
            TrafficDelta {
                uplink: 1000,
                downlink: 3000,
            },
        );
        deltas.insert(
            "Bob".to_string(),
            TrafficDelta {
                uplink: 500,
                downlink: 1500,
            },
        );
        assert!(state.apply_deltas(&deltas));

        let uni_snap = build_snapshot(&sample_config(BillingMode::Unidirectional), &state);
        assert_eq!(uni_snap.billed_node_uplink, 1500);
        assert_eq!(uni_snap.billed_node_downlink, 4500);
        assert_eq!(uni_snap.billed_node_used(), 6000);
        assert_eq!(uni_snap.user_totals[0], ("Alice".to_string(), 4000));
        assert_eq!(uni_snap.user_totals[1], ("Bob".to_string(), 2000));

        let bi_snap = build_snapshot(&sample_config(BillingMode::Bidirectional), &state);
        assert_eq!(bi_snap.billed_node_uplink, 3000);
        assert_eq!(bi_snap.billed_node_downlink, 9000);
        assert_eq!(bi_snap.billed_node_used(), 12000);
        assert_eq!(bi_snap.user_totals[0], ("Alice".to_string(), 8000));
        assert_eq!(bi_snap.user_totals[1], ("Bob".to_string(), 4000));
    }

    #[test]
    fn persists_and_reloads_state_atomically() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let start = DateTime::parse_from_rfc3339("2026-05-01T00:00:00+08:00").unwrap();
        let next = DateTime::parse_from_rfc3339("2026-06-01T00:00:00+08:00").unwrap();
        let mut state = TrafficState::new_for_cycle(start, next);
        state.node_uplink = 12345;
        state.node_downlink = 67890;

        persist_state_atomic(&path, &state).unwrap();
        let reloaded: TrafficState =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(reloaded.node_uplink, 12345);
        assert_eq!(reloaded.node_downlink, 67890);
        assert_eq!(reloaded.next_reset, next);
    }

    #[test]
    fn formats_bytes_human_readably() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.00 GB");
    }

    #[test]
    fn formats_subscription_userinfo_with_and_without_vps_summary() {
        let mut snapshot = TrafficSnapshot {
            billed_node_uplink: 1000,
            billed_node_downlink: 2000,
            total_quota_bytes: 10_000,
            next_reset_timestamp: 1_800_000_000,
            user_totals: vec![],
            vps_summary: None,
        };

        assert_eq!(
            snapshot.subscription_userinfo_header(),
            "upload=1000; download=2000; total=10000; expire=1800000000"
        );

        snapshot.vps_summary = Some(ByteVirtTraffic {
            used_bytes: 50_000,
            total_limit_bytes: 1_000_000,
            usage_percent: 5.0,
        });
        assert_eq!(
            snapshot.subscription_userinfo_header(),
            "upload=0; download=50000; total=1000000; expire=1800000000"
        );
    }
}
