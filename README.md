# LiteSub

轻量级 **Mihomo 订阅分发与 Xray 流量统计服务**，面向 Debian 单节点 Xray（VLESS-Reality / Hysteria2）。

## 特性

- **零外部编译依赖**：纯 Rust 实现 Xray `StatsService/QueryStats` gRPC 调用，无需 `protoc` 或 SQLite C 依赖。
- **增量持久化**：定时以 `reset=true` 轮询 Xray 统计并原子持久化到 `state.json`，Xray 或本服务重启不丢失当月流量。
- **单/双向计费**：支持 `unidirectional`（1x）与 `bidirectional`（2x），同时作用于占位节点与 `Subscription-Userinfo` 响应头。
- **按月重置**：支持自定义重置日、时间与时区（自动处理月末日期对齐），节点和用户同步清零。
- **Mihomo 模版动态下发**：
  - 将模版中 `uuid: 0` / `password: 0` 占位符替换为当前订阅用户的 UUID。
  - 在主 `select` 策略组顶部注入 `已用流量：... / ...` 及全量 `用户名：月流量` 占位项（以隐藏 `proxy-group` 转发至隐藏的 `url-test` 最低延迟测速组，误选不断网）。
  - 响应头附带标准 `Subscription-Userinfo: upload=...; download=...; total=...; expire=...`。

## 构建与运行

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

## 部署

构建 `.deb` 包：

```bash
./scripts/build-deb.sh
# 生成产物：target/debian/litesub_<version>_amd64.deb
```

在 Debian 12/13 上安装并启动：

```bash
sudo apt install ./litesub_0.1.0_amd64.deb

# 编辑配置文件与 Mihomo 模版
sudo vim /etc/litesub/config.toml
sudo vim /etc/litesub/mihomo.yaml

# 启动并设置开机自启
sudo systemctl enable --now litesub
sudo systemctl status litesub
```

卸载：

```bash
# 保留配置与状态文件
sudo apt remove litesub
# 彻底清除配置与 state.json
sudo apt purge litesub
```

## Xray 配置示例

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
