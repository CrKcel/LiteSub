use crate::traffic::{format_bytes, TrafficSnapshot};
use anyhow::{bail, Context, Result};
use serde_yaml::{Mapping, Value};
use std::collections::HashSet;
use std::path::Path;

const AUTO_GROUP_BASE_NAME: &str = "LiteSub-Auto";
const URL_TEST_TARGET: &str = "https://www.gstatic.com/generate_204";
const URL_TEST_INTERVAL_SECS: u64 = 300;
const URL_TEST_TOLERANCE_MS: u64 = 50;

/// Reads `template_path`, replaces `0` placeholders in `uuid` / `password` with `user_uuid`,
/// injects traffic placeholder proxy-groups routed to a hidden `url-test` group, and returns YAML.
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

    // 1. Build placeholder info node names.
    let mut placeholder_names: Vec<String> = Vec::with_capacity(1 + snapshot.user_totals.len());
    let summary_name = format_summary_name(snapshot.billed_node_used(), snapshot.total_quota_bytes);
    placeholder_names.push(summary_name);

    for (username, used_bytes) in &snapshot.user_totals {
        placeholder_names.push(format!("{}：{}", username, format_bytes(*used_bytes)));
    }

    // 2. Replace `0` placeholders in existing proxies and collect real proxy names.
    let proxies_key = Value::String("proxies".to_string());
    let existing_proxies = root
        .entry(proxies_key)
        .or_insert_with(|| Value::Sequence(Vec::new()));

    let seq = existing_proxies
        .as_sequence_mut()
        .context("`proxies` in Mihomo template must be a YAML sequence")?;

    let mut real_proxy_names: Vec<String> = Vec::with_capacity(seq.len());
    for proxy in seq.iter_mut() {
        if let Some(map) = proxy.as_mapping_mut() {
            replace_zero_placeholder(map, "uuid", user_uuid);
            replace_zero_placeholder(map, "password", user_uuid);
            if let Some(name) = map
                .get(Value::String("name".to_string()))
                .and_then(Value::as_str)
            {
                if !name.is_empty() {
                    real_proxy_names.push(name.to_string());
                }
            }
        }
    }

    // 3. Inject placeholder proxy-groups routed via a hidden lowest-latency `url-test` group.
    let groups_key = Value::String("proxy-groups".to_string());
    let existing_groups = root
        .entry(groups_key)
        .or_insert_with(|| Value::Sequence(Vec::new()));

    let groups_seq = existing_groups
        .as_sequence_mut()
        .context("`proxy-groups` in Mihomo template must be a YAML sequence")?;

    let existing_group_names: HashSet<String> = groups_seq
        .iter()
        .filter_map(|g| {
            g.as_mapping()
                .and_then(|m| m.get(Value::String("name".to_string())))
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();

    // Prepend placeholder names into the first visible `select` group so users see them in Rule mode.
    if let Some(primary_select) = groups_seq.iter_mut().find(|g| is_visible_select_group(g)) {
        if let Some(map) = primary_select.as_mapping_mut() {
            let group_proxies = map
                .entry(Value::String("proxies".to_string()))
                .or_insert_with(|| Value::Sequence(Vec::new()));
            if let Some(group_proxies_seq) = group_proxies.as_sequence_mut() {
                let mut updated: Vec<Value> = placeholder_names
                    .iter()
                    .map(|n| Value::String(n.clone()))
                    .collect();
                updated.append(group_proxies_seq);
                *group_proxies_seq = updated;
            }
        }
    }

    // Build hidden `url-test` fallback group (or fall back to DIRECT if template has no real proxies).
    let placeholder_target = if real_proxy_names.is_empty() {
        "DIRECT".to_string()
    } else {
        let auto_group_name = pick_unique_group_name(&existing_group_names, AUTO_GROUP_BASE_NAME);
        groups_seq.push(build_hidden_url_test_group(
            &auto_group_name,
            &real_proxy_names,
        ));
        auto_group_name
    };

    for name in &placeholder_names {
        groups_seq.push(build_placeholder_group(name, &placeholder_target));
    }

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

fn is_visible_select_group(group: &Value) -> bool {
    let Some(map) = group.as_mapping() else {
        return false;
    };
    let is_select = map
        .get(Value::String("type".to_string()))
        .and_then(Value::as_str)
        == Some("select");
    let is_hidden = map
        .get(Value::String("hidden".to_string()))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    is_select && !is_hidden
}

fn pick_unique_group_name(existing: &HashSet<String>, base: &str) -> String {
    if !existing.contains(base) {
        return base.to_string();
    }
    let mut idx = 2usize;
    loop {
        let candidate = format!("{base}-{idx}");
        if !existing.contains(&candidate) {
            return candidate;
        }
        idx += 1;
    }
}

fn build_hidden_url_test_group(name: &str, real_proxies: &[String]) -> Value {
    let mut map = Mapping::new();
    map.insert(
        Value::String("name".to_string()),
        Value::String(name.to_string()),
    );
    map.insert(
        Value::String("type".to_string()),
        Value::String("url-test".to_string()),
    );
    map.insert(Value::String("hidden".to_string()), Value::Bool(true));
    map.insert(Value::String("lazy".to_string()), Value::Bool(false));
    map.insert(
        Value::String("url".to_string()),
        Value::String(URL_TEST_TARGET.to_string()),
    );
    map.insert(
        Value::String("interval".to_string()),
        Value::Number(URL_TEST_INTERVAL_SECS.into()),
    );
    map.insert(
        Value::String("tolerance".to_string()),
        Value::Number(URL_TEST_TOLERANCE_MS.into()),
    );
    map.insert(
        Value::String("proxies".to_string()),
        Value::Sequence(
            real_proxies
                .iter()
                .map(|p| Value::String(p.clone()))
                .collect(),
        ),
    );
    Value::Mapping(map)
}

fn format_summary_name(used: u64, total: u64) -> String {
    let pct = if total == 0 {
        0.0
    } else {
        (used as f64 / total as f64) * 100.0
    };
    format!("{pct:.1}% | {} / {}", format_bytes(used), format_bytes(total))
}

fn build_placeholder_group(name: &str, target_group: &str) -> Value {
    let mut map = Mapping::new();
    map.insert(
        Value::String("name".to_string()),
        Value::String(name.to_string()),
    );
    map.insert(
        Value::String("type".to_string()),
        Value::String("select".to_string()),
    );
    map.insert(Value::String("hidden".to_string()), Value::Bool(true));
    map.insert(
        Value::String("proxies".to_string()),
        Value::Sequence(vec![Value::String(target_group.to_string())]),
    );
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
    fn replaces_zero_placeholders_and_routes_info_groups_to_hidden_url_test() {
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

        // Only the 3 real proxies remain in `proxies` (no dead 127.0.0.1:1 nodes).
        let proxies = doc["proxies"].as_sequence().unwrap();
        assert_eq!(proxies.len(), 3);
        assert_eq!(
            proxies[0]["uuid"].as_str(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(
            proxies[1]["password"].as_str(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(proxies[2]["uuid"].as_str(), Some("keep-existing-uuid"));

        // Primary `select` group has placeholder names prepended.
        let groups = doc["proxy-groups"].as_sequence().unwrap();
        // 2 original + 1 hidden url-test + 3 hidden placeholder select groups = 6
        assert_eq!(groups.len(), 6);

        let proxy_group = groups[0]["proxies"].as_sequence().unwrap();
        assert_eq!(proxy_group.len(), 5);
        assert_eq!(
            proxy_group[0].as_str(),
            Some("3.0% | 3.00 GB / 100.00 GB")
        );
        assert_eq!(proxy_group[1].as_str(), Some("Alice：2.00 GB"));
        assert_eq!(proxy_group[2].as_str(), Some("Bob：1.00 GB"));
        assert_eq!(proxy_group[3].as_str(), Some("VLESS-Reality"));
        assert_eq!(proxy_group[4].as_str(), Some("Hysteria2"));

        // Existing non-primary groups remain untouched.
        let auto_group = groups[1]["proxies"].as_sequence().unwrap();
        assert_eq!(auto_group.len(), 1);
        assert_eq!(auto_group[0].as_str(), Some("VLESS-Reality"));

        // Hidden url-test fallback group includes all real proxies.
        assert_eq!(groups[2]["name"].as_str(), Some("LiteSub-Auto"));
        assert_eq!(groups[2]["type"].as_str(), Some("url-test"));
        assert_eq!(groups[2]["hidden"].as_bool(), Some(true));
        assert_eq!(groups[2]["lazy"].as_bool(), Some(false));
        let auto_proxies = groups[2]["proxies"].as_sequence().unwrap();
        assert_eq!(auto_proxies.len(), 3);
        assert_eq!(auto_proxies[0].as_str(), Some("VLESS-Reality"));
        assert_eq!(auto_proxies[1].as_str(), Some("Hysteria2"));
        assert_eq!(auto_proxies[2].as_str(), Some("Static-Other"));

        // Each placeholder group is hidden and forwards to `LiteSub-Auto`.
        for (idx, expected_name) in [
            (3, "3.0% | 3.00 GB / 100.00 GB"),
            (4, "Alice：2.00 GB"),
            (5, "Bob：1.00 GB"),
        ] {
            assert_eq!(groups[idx]["name"].as_str(), Some(expected_name));
            assert_eq!(groups[idx]["type"].as_str(), Some("select"));
            assert_eq!(groups[idx]["hidden"].as_bool(), Some(true));
            let targets = groups[idx]["proxies"].as_sequence().unwrap();
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].as_str(), Some("LiteSub-Auto"));
        }
    }

    #[test]
    fn avoids_name_collision_with_existing_litesub_auto_group() {
        let tpl = r#"
proxies:
  - name: "Node-A"
    type: vless
    server: example.com
    port: 443
    uuid: 0
proxy-groups:
  - name: "LiteSub-Auto"
    type: url-test
    proxies:
      - "Node-A"
  - name: "Proxy"
    type: select
    proxies:
      - "Node-A"
"#;
        let snapshot = TrafficSnapshot {
            billed_node_uplink: 0,
            billed_node_downlink: 0,
            total_quota_bytes: 1024,
            next_reset_timestamp: 1_800_000_000,
            user_totals: vec![],
        };
        let rendered = render_subscription_yaml(tpl, "u", &snapshot).unwrap();
        let doc: Value = serde_yaml::from_str(&rendered).unwrap();
        let groups = doc["proxy-groups"].as_sequence().unwrap();

        assert_eq!(groups[2]["name"].as_str(), Some("LiteSub-Auto-2"));
        assert_eq!(
            groups[3]["proxies"].as_sequence().unwrap()[0].as_str(),
            Some("LiteSub-Auto-2")
        );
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
