# LiteSub

轻量级 **Mihomo 订阅分发与 Xray 流量统计服务**（Rust 实现），面向 Debian 12/13 AMD64 单节点 Xray（VLESS-Reality / Hysteria2）。

## 特性

- **零外部编译依赖**：纯 Rust 实现 Xray `StatsService/QueryStats` gRPC 调用，无需 `protoc` 或 SQLite C 依赖。
- **增量持久化**：定时以 `reset=true` 轮询 Xray 统计并原子持久化到 `state.json`，Xray 或本服务重启不丢失当月流量。
- **单/双向计费**：支持 `unidirectional`（1x）与 `bidirectional`（2x），同时作用于占位节点与 `Subscription-Userinfo` 响应头。
- **按月自动重置**：支持自定义重置日、时间与时区（自动处理月末日期对齐），节点和所有用户同步清零。
- **Mihomo 模版动态下发**：
  - 将模版中 `uuid: 0` / `password: 0` 占位符替换为当前订阅用户的 UUID。
  - 在 `proxies` 与目标 `proxy-groups` 顶部注入 `已用流量：... / ...` 及全量 `用户名：月流量` 占位节点。
  - 响应头附带标准 `Subscription-Userinfo: upload=...; download=...; total=...; expire=...`。

## Xray 服务端配置示例

在 Xray 的 `config.json` 中启用 `stats`、`api`、`policy` 以及对应的入站和路由（同一用户在 VLESS-Reality 和 Hysteria2 中使用相同的 `email` 即可合并统计）：

```json
{
  "stats": {},
  "api": {
    "tag": "api",
    "services": ["StatsService"]
  },
  "policy": {
    "levels": {
      "0": {
        "statsUserUplink": true,
        "statsUserDownlink": true
      }
    }
  },
  "inbounds": [
    {
      "tag": "api",
      "listen": "127.0.0.1",
      "port": 10085,
      "protocol": "dokodemo-door",
      "settings": {
        "address": "127.0.0.1"
      }
    }
  ],
  "routing": {
    "rules": [
      {
        "inboundTag": ["api"],
        "outboundTag": "api",
        "type": "field"
      }
    ]
  }
}
```

## 快速构建与运行

```bash
# 编译 Release 版本
cargo build --release

# 准备配置目录
cp config/config.example.toml config/config.toml
cp config/mihomo.example.yaml config/mihomo.yaml
# 编辑 config/config.toml 与 config/mihomo.yaml

# 运行服务
./target/release/litesub --config-dir ./config
```

测试订阅接口：

```bash
curl -i http://127.0.0.1:8080/sub/replace-with-strong-random-token-alice
```

## Debian 12/13 AMD64 部署

1. 在 Debian AMD64 上编译（或使用 `cargo build --release --target x86_64-unknown-linux-gnu` 交叉编译）。
2. 安装二进制与配置：

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin litesub
sudo install -m 0755 target/release/litesub /usr/local/bin/litesub
sudo mkdir -p /etc/litesub
sudo cp config/config.example.toml /etc/litesub/config.toml
sudo cp config/mihomo.example.yaml /etc/litesub/mihomo.yaml
sudo chown -R litesub:litesub /etc/litesub
sudo chmod 600 /etc/litesub/config.toml
```

3. 注册并启动 systemd 服务：

```bash
sudo cp deploy/litesub.service /etc/systemd/system/litesub.service
sudo systemctl daemon-reload
sudo systemctl enable --now litesub
sudo systemctl status litesub
```

4. 建议通过 Caddy 或 Nginx 反代 `127.0.0.1:8080` 以提供 HTTPS 订阅地址。
