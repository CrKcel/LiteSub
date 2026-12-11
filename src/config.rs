use anyhow::{bail, Context, Result};
use chrono::{FixedOffset, NaiveTime};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const BYTES_PER_GIB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub xray: XrayConfig,
    pub traffic: TrafficConfig,
    #[serde(default)]
    pub vps: VpsConfig,
    #[serde(default)]
    pub template: TemplateConfig,
    /// Optional declared user count; if set, validated against `users.len()`.
    pub user_count: Option<usize>,
    #[serde(default)]
    pub users: Vec<UserConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_sub_path")]
    pub sub_path: String,
    #[serde(default = "default_profile_name")]
    pub profile_name: String,
    #[serde(default = "default_update_interval_hours")]
    pub update_interval_hours: u32,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            sub_path: default_sub_path(),
            profile_name: default_profile_name(),
            update_interval_hours: default_update_interval_hours(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct XrayConfig {
    #[serde(default = "default_grpc_addr")]
    pub grpc_addr: String,
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for XrayConfig {
    fn default() -> Self {
        Self {
            grpc_addr: default_grpc_addr(),
            poll_interval_secs: default_poll_interval_secs(),
            timeout_secs: default_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BillingMode {
    Unidirectional,
    Bidirectional,
}

impl BillingMode {
    pub fn multiplier(self) -> u64 {
        match self {
            BillingMode::Unidirectional => 1,
            BillingMode::Bidirectional => 2,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TrafficConfig {
    pub total_quota_gb: f64,
    #[serde(default = "default_billing_mode")]
    pub billing_mode: BillingMode,
    #[serde(default = "default_reset_day")]
    pub reset_day: u32,
    #[serde(default = "default_reset_time")]
    pub reset_time: String,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default = "default_state_file")]
    pub state_file: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VpsConfig {
    /// Enable ByteVirt VPS traffic query API (`0` = disabled, `1` = enabled).
    #[serde(default)]
    pub bytevirt: u8,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub api_secret: String,
    #[serde(default)]
    pub api_base_url: String,
    /// Optional ByteVirt service ID. When omitted or 0, auto-discovers via `GET /v1/services`.
    #[serde(default)]
    pub service_id: Option<u64>,
    #[serde(default = "default_vps_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for VpsConfig {
    fn default() -> Self {
        Self {
            bytevirt: 0,
            api_key: String::new(),
            api_secret: String::new(),
            api_base_url: String::new(),
            service_id: None,
            timeout_secs: default_vps_timeout_secs(),
        }
    }
}

impl VpsConfig {
    pub fn bytevirt_enabled(&self) -> bool {
        self.bytevirt == 1
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TemplateConfig {
    #[serde(default = "default_template_path")]
    pub path: String,
}

impl Default for TemplateConfig {
    fn default() -> Self {
        Self {
            path: default_template_path(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserConfig {
    pub name: String,
    /// Optional Xray inbound client `email`. Defaults to `name` when omitted.
    pub xray_email: Option<String>,
    pub uuid: String,
    pub token: String,
}

impl UserConfig {
    pub fn effective_xray_email(&self) -> &str {
        self.xray_email.as_deref().unwrap_or(&self.name)
    }
}

fn default_listen() -> String {
    "127.0.0.1:8080".to_string()
}

fn default_sub_path() -> String {
    "/sub".to_string()
}

fn default_profile_name() -> String {
    "LiteSub".to_string()
}

fn default_update_interval_hours() -> u32 {
    24
}

fn default_grpc_addr() -> String {
    "http://127.0.0.1:10085".to_string()
}

fn default_poll_interval_secs() -> u64 {
    60
}

fn default_timeout_secs() -> u64 {
    5
}

fn default_billing_mode() -> BillingMode {
    BillingMode::Unidirectional
}

fn default_reset_day() -> u32 {
    1
}

fn default_reset_time() -> String {
    "00:00:00".to_string()
}

fn default_timezone() -> String {
    "+08:00".to_string()
}

fn default_state_file() -> String {
    "state.json".to_string()
}

fn default_vps_timeout_secs() -> u64 {
    10
}

fn default_template_path() -> String {
    "mihomo.yaml".to_string()
}

impl AppConfig {
    pub fn load_from_dir(config_dir: &Path) -> Result<Self> {
        let config_path = config_dir.join("config.toml");
        let raw = std::fs::read_to_string(&config_path)
            .with_context(|| format!("failed to read config file: {}", config_path.display()))?;
        let cfg: AppConfig = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML config: {}", config_path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.traffic.total_quota_gb <= 0.0 || !self.traffic.total_quota_gb.is_finite() {
            bail!("traffic.total_quota_gb must be a positive finite number");
        }
        if !(1..=31).contains(&self.traffic.reset_day) {
            bail!("traffic.reset_day must be between 1 and 31");
        }
        parse_reset_time(&self.traffic.reset_time)?;
        parse_timezone(&self.traffic.timezone)?;

        if self.xray.poll_interval_secs == 0 {
            bail!("xray.poll_interval_secs must be greater than 0");
        }
        if self.xray.timeout_secs == 0 {
            bail!("xray.timeout_secs must be greater than 0");
        }

        if self.vps.bytevirt > 1 {
            bail!("vps.bytevirt must be 0 or 1");
        }
        if self.vps.bytevirt_enabled() {
            if self.vps.api_key.trim().is_empty() {
                bail!("vps.api_key must not be empty when vps.bytevirt = 1");
            }
            if self.vps.api_secret.trim().is_empty() {
                bail!("vps.api_secret must not be empty when vps.bytevirt = 1");
            }
            let base = self.vps.api_base_url.trim();
            if base.is_empty() {
                bail!("vps.api_base_url must not be empty when vps.bytevirt = 1");
            }
            if !base.starts_with("http://") && !base.starts_with("https://") {
                bail!("vps.api_base_url must start with http:// or https://");
            }
            if self.vps.timeout_secs == 0 {
                bail!("vps.timeout_secs must be greater than 0");
            }
        }

        if let Some(expected) = self.user_count {
            if expected != self.users.len() {
                bail!(
                    "user_count ({}) does not match number of [[users]] entries ({})",
                    expected,
                    self.users.len()
                );
            }
        }

        if self.users.is_empty() {
            bail!("at least one [[users]] entry must be configured");
        }

        let mut tokens = HashSet::new();
        let mut emails = HashSet::new();
        for user in &self.users {
            if user.name.trim().is_empty() {
                bail!("user.name must not be empty");
            }
            if user.uuid.trim().is_empty() {
                bail!("user.uuid for '{}' must not be empty", user.name);
            }
            if user.token.trim().is_empty() {
                bail!("user.token for '{}' must not be empty", user.name);
            }
            if !tokens.insert(user.token.as_str()) {
                bail!("duplicate user.token detected: '{}'", user.token);
            }
            let email = user.effective_xray_email();
            if !emails.insert(email) {
                bail!("duplicate xray_email detected: '{}'", email);
            }
        }

        Ok(())
    }

    pub fn total_quota_bytes(&self) -> u64 {
        (self.traffic.total_quota_gb * BYTES_PER_GIB).round() as u64
    }

    pub fn resolve_path(&self, config_dir: &Path, raw: &str) -> PathBuf {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            config_dir.join(p)
        }
    }

    pub fn state_file_path(&self, config_dir: &Path) -> PathBuf {
        self.resolve_path(config_dir, &self.traffic.state_file)
    }

    pub fn template_file_path(&self, config_dir: &Path) -> PathBuf {
        self.resolve_path(config_dir, &self.template.path)
    }

    pub fn normalized_sub_path(&self) -> String {
        let trimmed = self.server.sub_path.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            "/sub".to_string()
        } else if trimmed.starts_with('/') {
            trimmed.to_string()
        } else {
            format!("/{trimmed}")
        }
    }
}

pub fn parse_reset_time(raw: &str) -> Result<NaiveTime> {
    NaiveTime::parse_from_str(raw.trim(), "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(raw.trim(), "%H:%M"))
        .with_context(|| format!("invalid traffic.reset_time '{}', expected HH:MM:SS or HH:MM", raw))
}

pub fn parse_timezone(raw: &str) -> Result<FixedOffset> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("UTC") || s.eq_ignore_ascii_case("Z") {
        return FixedOffset::east_opt(0).context("invalid UTC offset");
    }
    let bytes = s.as_bytes();
    if bytes.len() != 6 || (bytes[0] != b'+' && bytes[0] != b'-') || bytes[3] != b':' {
        bail!(
            "invalid traffic.timezone '{}', expected fixed offset like +08:00, -05:00, or UTC",
            raw
        );
    }
    let sign = if bytes[0] == b'+' { 1 } else { -1 };
    let hours: i32 = s[1..3]
        .parse()
        .with_context(|| format!("invalid hours in timezone '{}'", raw))?;
    let mins: i32 = s[4..6]
        .parse()
        .with_context(|| format!("invalid minutes in timezone '{}'", raw))?;
    if hours > 23 || mins > 59 {
        bail!("timezone offset out of range: '{}'", raw);
    }
    let total_secs = sign * (hours * 3600 + mins * 60);
    FixedOffset::east_opt(total_secs)
        .with_context(|| format!("invalid timezone offset '{}'", raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_toml(vps_section: &str) -> String {
        format!(
            r#"
[traffic]
total_quota_gb = 1000.0
{vps_section}
[[users]]
name = "Alice"
uuid = "11111111-1111-1111-1111-111111111111"
token = "tok-alice"
"#
        )
    }

    #[test]
    fn validates_vps_bytevirt_config() {
        // Default (no [vps] section) is valid and disabled
        let cfg: AppConfig = toml::from_str(&base_toml("")).unwrap();
        assert!(!cfg.vps.bytevirt_enabled());
        cfg.validate().unwrap();

        // bytevirt = 1 with required fields is valid
        let cfg: AppConfig = toml::from_str(&base_toml(
            r#"
[vps]
bytevirt = 1
api_key = "key_123"
api_secret = "secret_456"
api_base_url = "https://panel.example.com/modules/addons/resellerapi/api.php"
"#,
        ))
        .unwrap();
        assert!(cfg.vps.bytevirt_enabled());
        cfg.validate().unwrap();

        // bytevirt = 1 missing api_key fails
        let cfg: AppConfig = toml::from_str(&base_toml(
            r#"
[vps]
bytevirt = 1
api_secret = "secret_456"
api_base_url = "https://panel.example.com/modules/addons/resellerapi/api.php"
"#,
        ))
        .unwrap();
        assert!(cfg.validate().is_err());

        // bytevirt = 2 fails
        let cfg: AppConfig = toml::from_str(&base_toml(
            r#"
[vps]
bytevirt = 2
"#,
        ))
        .unwrap();
        assert!(cfg.validate().is_err());
    }
}
