use anyhow::{Context, Result};
use prost::Message;
use std::collections::HashMap;
use std::time::Duration;
use tonic::transport::Endpoint;

const QUERY_STATS_PATH: &str = "/xray.app.stats.command.StatsService/QueryStats";

#[derive(Clone, PartialEq, Message)]
pub struct QueryStatsRequest {
    #[prost(string, tag = "1")]
    pub pattern: String,
    #[prost(bool, tag = "2")]
    pub reset: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct Stat {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(int64, tag = "2")]
    pub value: i64,
}

#[derive(Clone, PartialEq, Message)]
pub struct QueryStatsResponse {
    #[prost(message, repeated, tag = "1")]
    pub stat: Vec<Stat>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TrafficDelta {
    pub uplink: u64,
    pub downlink: u64,
}

#[derive(Debug, Clone)]
pub struct XrayStatsClient {
    addr: String,
    timeout: Duration,
}

impl XrayStatsClient {
    pub fn new(addr: impl Into<String>, timeout_secs: u64) -> Self {
        Self {
            addr: addr.into(),
            timeout: Duration::from_secs(timeout_secs),
        }
    }

    /// Queries Xray `StatsService/QueryStats` with `pattern = "user>>>"` and returns
    /// per-email traffic deltas. When `reset` is true, Xray atomically resets the
    /// queried counters in memory.
    pub async fn query_user_traffic(&self, reset: bool) -> Result<HashMap<String, TrafficDelta>> {
        let endpoint = Endpoint::from_shared(self.addr.clone())
            .with_context(|| format!("invalid Xray gRPC address '{}'", self.addr))?
            .connect_timeout(self.timeout)
            .timeout(self.timeout);

        let channel = endpoint
            .connect()
            .await
            .with_context(|| format!("failed to connect to Xray gRPC at '{}'", self.addr))?;

        let mut grpc = tonic::client::Grpc::new(channel);
        grpc.ready()
            .await
            .context("Xray gRPC transport not ready")?;

        let codec = tonic::codec::ProstCodec::<QueryStatsRequest, QueryStatsResponse>::default();
        let path = http::uri::PathAndQuery::from_static(QUERY_STATS_PATH);
        let request = tonic::Request::new(QueryStatsRequest {
            pattern: "user>>>".to_string(),
            reset,
        });

        let response = grpc
            .unary(request, path, codec)
            .await
            .context("Xray QueryStats RPC failed")?
            .into_inner();

        Ok(parse_user_stats(&response.stat))
    }
}

/// Parses Xray stat entries formatted as:
/// `user>>>{email}>>>traffic>>>uplink`
/// `user>>>{email}>>>traffic>>>downlink`
pub fn parse_user_stats(stats: &[Stat]) -> HashMap<String, TrafficDelta> {
    let mut map: HashMap<String, TrafficDelta> = HashMap::new();
    for item in stats {
        if item.value <= 0 {
            continue;
        }
        let parts: Vec<&str> = item.name.split(">>>").collect();
        if parts.len() != 4 || parts[0] != "user" || parts[2] != "traffic" {
            continue;
        }
        let email = parts[1];
        let val = item.value as u64;
        let entry = map.entry(email.to_string()).or_default();
        match parts[3] {
            "uplink" => entry.uplink = entry.uplink.saturating_add(val),
            "downlink" => entry.downlink = entry.downlink.saturating_add(val),
            _ => {}
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context as TaskContext, Poll};
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;

    #[test]
    fn parses_xray_user_stats_correctly() {
        let stats = vec![
            Stat {
                name: "user>>>alice@litesub>>>traffic>>>uplink".to_string(),
                value: 1024,
            },
            Stat {
                name: "user>>>alice@litesub>>>traffic>>>downlink".to_string(),
                value: 4096,
            },
            Stat {
                name: "user>>>bob@litesub>>>traffic>>>downlink".to_string(),
                value: 2048,
            },
            Stat {
                name: "inbound>>>vless>>>traffic>>>downlink".to_string(),
                value: 99999,
            },
            Stat {
                name: "user>>>neg>>>traffic>>>uplink".to_string(),
                value: -5,
            },
        ];

        let parsed = parse_user_stats(&stats);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed.get("alice@litesub"),
            Some(&TrafficDelta {
                uplink: 1024,
                downlink: 4096
            })
        );
        assert_eq!(
            parsed.get("bob@litesub"),
            Some(&TrafficDelta {
                uplink: 0,
                downlink: 2048
            })
        );
    }

    #[derive(Clone, Default)]
    struct MockStatsService;

    impl tonic::server::NamedService for MockStatsService {
        const NAME: &'static str = "xray.app.stats.command.StatsService";
    }

    struct QueryStatsSvc;

    impl tonic::server::UnaryService<QueryStatsRequest> for QueryStatsSvc {
        type Response = QueryStatsResponse;
        type Future =
            Pin<Box<dyn Future<Output = Result<tonic::Response<Self::Response>, tonic::Status>> + Send>>;

        fn call(&mut self, request: tonic::Request<QueryStatsRequest>) -> Self::Future {
            let req = request.into_inner();
            Box::pin(async move {
                assert_eq!(req.pattern, "user>>>");
                assert!(req.reset);
                Ok(tonic::Response::new(QueryStatsResponse {
                    stat: vec![
                        Stat {
                            name: "user>>>alice@litesub>>>traffic>>>uplink".to_string(),
                            value: 5000,
                        },
                        Stat {
                            name: "user>>>alice@litesub>>>traffic>>>downlink".to_string(),
                            value: 15000,
                        },
                    ],
                }))
            })
        }
    }

    impl tower::Service<http::Request<tonic::body::BoxBody>> for MockStatsService {
        type Response = http::Response<tonic::body::BoxBody>;
        type Error = Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: http::Request<tonic::body::BoxBody>) -> Self::Future {
            Box::pin(async move {
                let codec = tonic::codec::ProstCodec::<QueryStatsResponse, QueryStatsRequest>::default();
                let mut grpc = tonic::server::Grpc::new(codec);
                Ok(grpc.unary(QueryStatsSvc, req).await)
            })
        }
    }

    #[tokio::test]
    async fn queries_mock_xray_grpc_server_end_to_end() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = TcpListenerStream::new(listener);

        let server_handle = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(MockStatsService)
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });

        let client = XrayStatsClient::new(format!("http://{addr}"), 5);
        let deltas = client.query_user_traffic(true).await.unwrap();
        assert_eq!(
            deltas.get("alice@litesub"),
            Some(&TrafficDelta {
                uplink: 5000,
                downlink: 15000
            })
        );

        server_handle.abort();
    }
}
