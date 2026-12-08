use crate::traffic::{format_bytes, TrafficSnapshot};
use anyhow::{bail, Context, Result};
use serde_yaml::{Mapping, Value};
use std::path::Path;

/// Reads `template_path`, replaces `0` placeholders in `uuid` / `password` with `user_uuid`,
/// injects traffic placeholder nodes into `proxies`, and returns YAML.
pub fn render_subscription_from_file(
    template_path: &Path,
    user_uuid: &str,
    snapshot: &TrafficSnapshot,
) -> Result<String> {
    let raw = std::fs::read_to_string(template_path).with_context(|| {
        format!(
            "failed to read Mihomo template file: {}",
            template_path.display()
        )
    })?;
    render_subscription_yaml(&raw, user_uuid, snapshot)
}

pub fn render_subscription_yaml(
    template_yaml: &str,
    user_uuid: &str,
    snapshot: &TrafficSnapshot,
) -> Result<String> {
    let mut doc: Value =
        serde_yaml::from_str(template_yaml).context("failed to parse Mihomo template YAML")?;

    let root = match doc.as_mapping_mut() {
        Some(m) => m,
        None => bail!("Mihomo template root must be a YAML mapping"),
    };

    // 1. Build placeholder info nodes.
    let mut placeholder_names: Vec<String> = Vec::with_capacity(1 + snapshot.user_totals.len());
    let summary_name = format_summary_name(snapshot.billed_node_used(), snapshot.total_quota_bytes);
    placeholder_names.push(summary_name);

    for (username, used_bytes) in &snapshot.user_totals {
        placeholder_names.push(format!("{}：{}", username, format_bytes(*used_bytes)));
    }

    let placeholder_proxies: Vec<Value> = placeholder_names
        .iter()
        .map(|name| build_placeholder_proxy(name))
        .collect();

    // 2. Replace `0` placeholders in existing proxies and prepend placeholder nodes.
    let proxies_key = Value::String("proxies".to_string());
    let existing_proxies = root
        .entry(proxies_key)
        .or_insert_with(|| Value::Sequence(Vec::new()));

    let seq = existing_proxies
        .as_sequence_mut()
        .context("`proxies` in Mihomo template must be a YAML sequence")?;

    for proxy in seq.iter_mut() {
        if let Some(map) = proxy.as_mapping_mut() {
            replace_zero_placeholder(map, "uuid", user_uuid);
            replace_zero_placeholder(map, "password", user_uuid);
        }
    }

    let mut new_proxies = placeholder_proxies;
    new_proxies.append(seq);
    *seq = new_proxies;

    serde_yaml::to_string(&doc).context("failed to serialize rendered Mihomo YAML")
}

fn is_zero_placeholder(val: &Value) -> bool {
    match val {
        Value::Number(n) => n.as_u64() == Some(0) || n.as_i64() == Some(0),
        Value::String(s) => s.trim() == "0",
        _ => false,
    }
}

fn replace_zero_placeholder(map: &mut Mapping, field: &str, replacement: &str) {
    let key = Value::String(field.to_string());
    if let Some(val) = map.get_mut(&key) {
        if is_zero_placeholder(val) {
            *val = Value::String(replacement.to_string());
        }
    }
}

fn format_summary_name(used: u64, total: u64) -> String {
    let pct = if total == 0 {
        0.0
    } else {
        (used as f64 / total as f64) * 100.0
    };
    format!("{pct:.1}% | {} / {}", format_bytes(used), format_bytes(total))
}

fn build_placeholder_proxy(name: &str) -> Value {
    let mut map = Mapping::new();
    map.insert(
        Value::String("name".to_string()),
        Value::String(name.to_string()),
    );
    map.insert(
        Value::String("type".to_string()),
        Value::String("http".to_string()),
    );
    map.insert(
        Value::String("server".to_string()),
        Value::String("127.0.0.1".to_string()),
    );
    map.insert(Value::String("port".to_string()), Value::Number(1.into()));
    Value::Mapping(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TEMPLATE: &str = r#"
port: 7890
proxies:
  - name: "VLESS-Reality"
    type: vless
    server: example.com
    port: 443
    uuid: 0
    tls: true
  - name: "Hysteria2"
    type: hysteria2
    server: example.com
    port: 8443
    password: "0"
  - name: "Static-Other"
    type: vless
    server: other.example.com
    port: 443
    uuid: "keep-existing-uuid"

proxy-groups:
  - name: "Proxy"
    type: select
    proxies:
      - "VLESS-Reality"
      - "Hysteria2"
  - name: "Auto"
    type: url-test
    proxies:
      - "VLESS-Reality"
"#;

    #[test]
    fn replaces_zero_placeholders_and_injects_info_nodes() {
        let snapshot = TrafficSnapshot {
            billed_node_uplink: 1024 * 1024 * 1024,          // 1 GB
            billed_node_downlink: 2 * 1024 * 1024 * 1024,    // 2 GB
            total_quota_bytes: 100 * 1024 * 1024 * 1024,     // 100 GB
            next_reset_timestamp: 1_800_000_000,
            user_totals: vec![
                ("Alice".to_string(), 2 * 1024 * 1024 * 1024),
                ("Bob".to_string(), 1024 * 1024 * 1024),
            ],
        };

        let rendered = render_subscription_yaml(
            SAMPLE_TEMPLATE,
            "11111111-2222-3333-4444-555555555555",
            &snapshot,
        )
        .unwrap();

        let doc: Value = serde_yaml::from_str(&rendered).unwrap();
        let proxies = doc["proxies"].as_sequence().unwrap();
        // 3 placeholder nodes + 3 original nodes
        assert_eq!(proxies.len(), 6);
        assert_eq!(
            proxies[0]["name"].as_str(),
            Some("3.0% | 3.00 GB / 100.00 GB")
        );
        assert_eq!(proxies[1]["name"].as_str(), Some("Alice：2.00 GB"));
        assert_eq!(proxies[2]["name"].as_str(), Some("Bob：1.00 GB"));

        // Verify replacements
        assert_eq!(
            proxies[3]["uuid"].as_str(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(
            proxies[4]["password"].as_str(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        // Non-zero UUID untouched
        assert_eq!(proxies[5]["uuid"].as_str(), Some("keep-existing-uuid"));

        // Verify proxy-groups are not modified with placeholder nodes
        let proxy_group = doc["proxy-groups"][0]["proxies"].as_sequence().unwrap();
        assert_eq!(proxy_group.len(), 2);
        assert_eq!(proxy_group[0].as_str(), Some("VLESS-Reality"));
        assert_eq!(proxy_group[1].as_str(), Some("Hysteria2"));

        let auto_group = doc["proxy-groups"][1]["proxies"].as_sequence().unwrap();
        assert_eq!(auto_group.len(), 1);
    }

    #[test]
    fn formats_summary_name_with_percentage_prefix() {
        let gib = 1024 * 1024 * 1024u64;
        assert_eq!(format_summary_name(0, 0), "0.0% | 0 B / 0 B");
        assert_eq!(
            format_summary_name(125 * gib / 10, 100 * gib),
            "12.5% | 12.50 GB / 100.00 GB"
        );
        assert_eq!(
            format_summary_name(120 * gib, 100 * gib),
            "120.0% | 120.00 GB / 100.00 GB"
        );
    }
}
