//! remota-agent core. Connects out (WS) to a relay, registers, and on each `OpenChannel`
//! opens a data WS back to the relay and bridges it to a local TCP service.
//!
//! Exposed as a library so the relay's E2E test can drive a real agent in-process.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as TMessage;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use remota_proto::{AgentMsg, RelayMsg};

type DataWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone, Debug)]
pub struct AgentConfig {
    /// Relay base WS URL, e.g. `ws://127.0.0.1:8787` (no trailing path).
    pub relay_base: String,
    /// Enrollment secret presented on Register.
    pub enroll_token: String,
    /// Stable agent id (shown/targeted by the app).
    pub agent_id: String,
    pub name: String,
    pub os: String,
    pub capabilities: Vec<String>,
    /// Per-device secret presented on Register; the relay binds the id to it.
    pub device_key: Option<String>,
    /// The only targets this agent will connect to. Empty means nothing is reachable.
    pub allow: Vec<AllowRule>,
}

/// One `host:port` the agent is willing to bridge to. `*` stands for any host or any port.
///
/// The relay tells the agent where to connect, and the relay's brokering endpoint is gated only
/// by source IP. Without this list an operator — or anyone who reaches that endpoint — could ask
/// the agent for any address on the network it sits in. The machine's owner decides what is
/// reachable, not the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowRule {
    /// `None` matches any host.
    host: Option<String>,
    /// `None` matches any port.
    port: Option<u16>,
}

impl AllowRule {
    pub fn matches(&self, host: &str, port: u16) -> bool {
        let host_ok = match &self.host {
            None => true,
            Some(h) => h.eq_ignore_ascii_case(strip_brackets(host)),
        };
        host_ok && self.port.is_none_or(|p| p == port)
    }
}

/// `[::1]` → `::1`, so an IPv6 literal compares equal with or without its brackets.
fn strip_brackets(host: &str) -> &str {
    host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host)
}

impl std::str::FromStr for AllowRule {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let (host, port) = s
            .rsplit_once(':')
            .ok_or_else(|| format!("'{s}' is not host:port (use * for any host or any port)"))?;
        let host = strip_brackets(host);
        if host.is_empty() {
            return Err(format!("'{s}' has an empty host"));
        }
        let port = match port {
            "*" => None,
            p => Some(p.parse::<u16>().map_err(|_| format!("'{s}' has an invalid port"))?),
        };
        Ok(AllowRule { host: (host != "*").then(|| host.to_string()), port })
    }
}

impl std::fmt::Display for AllowRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let host = self.host.as_deref().unwrap_or("*");
        match self.port {
            Some(p) => write!(f, "{host}:{p}"),
            None => write!(f, "{host}:*"),
        }
    }
}

/// Whether any rule lets the agent connect to `host:port`.
pub fn is_allowed(rules: &[AllowRule], host: &str, port: u16) -> bool {
    rules.iter().any(|r| r.matches(host, port))
}

/// Connect, register, then service `OpenChannel` requests until the control socket closes.
pub async fn run_agent(cfg: AgentConfig) -> Result<()> {
    // rustls 0.23 requires a process-default CryptoProvider before any TLS. Install ring
    // explicitly so wss:// works deterministically regardless of feature unification.
    // Idempotent: ignore the error if another caller already installed one.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let base = cfg.relay_base.trim_end_matches('/').to_string();
    let control_url = format!("{base}/agent/control");

    let (ws, _) = connect_async(&control_url)
        .await
        .with_context(|| format!("connect control {control_url}"))?;
    let (mut tx, mut rx) = ws.split();

    // Register.
    let reg = AgentMsg::Register {
        agent_id: cfg.agent_id.clone(),
        name: cfg.name.clone(),
        os: cfg.os.clone(),
        capabilities: cfg.capabilities.clone(),
        token: cfg.enroll_token.clone(),
        device_key: cfg.device_key.clone(),
    };
    tx.send(TMessage::Text(serde_json::to_string(&reg)?.into())).await?;

    // Expect a Registered ack.
    match rx.next().await {
        Some(Ok(TMessage::Text(t))) => match serde_json::from_str::<RelayMsg>(t.as_str())? {
            RelayMsg::Registered { ok: true } => {}
            RelayMsg::Registered { ok: false } => bail!("relay rejected registration"),
            RelayMsg::Error { msg } => bail!("relay error: {msg}"),
            other => bail!("unexpected first message: {other:?}"),
        },
        other => bail!("no Registered ack: {other:?}"),
    }

    // Heartbeat keeper owns the write half.
    let heartbeat = tokio::spawn(async move {
        let mut iv = tokio::time::interval(Duration::from_secs(20));
        loop {
            iv.tick().await;
            let hb = serde_json::to_string(&AgentMsg::Heartbeat).unwrap();
            if tx.send(TMessage::Text(hb.into())).await.is_err() {
                break;
            }
        }
    });

    // Control loop: spawn a data bridge per OpenChannel.
    while let Some(msg) = rx.next().await {
        let msg = msg?;
        match msg {
            TMessage::Text(t) => match serde_json::from_str::<RelayMsg>(t.as_str()) {
                Ok(RelayMsg::OpenChannel { session_id, token, target_host, target_port }) => {
                    let base = base.clone();
                    let permitted = is_allowed(&cfg.allow, &target_host, target_port);
                    tokio::spawn(async move {
                        let target = permitted.then_some((target_host.as_str(), target_port));
                        if !permitted {
                            eprintln!(
                                "remota-agent: refused {target_host}:{target_port} — not in --allow"
                            );
                        }
                        if let Err(e) = open_channel(base, session_id, token, target).await {
                            eprintln!("remota-agent: data channel error: {e:#}");
                        }
                    });
                }
                Ok(RelayMsg::Error { msg }) => eprintln!("remota-agent: relay error: {msg}"),
                _ => {}
            },
            TMessage::Close(_) => break,
            _ => {}
        }
    }

    heartbeat.abort();
    Ok(())
}

/// Open the data WS back to the relay and bridge it to the local target.
///
/// `target` is `None` when the allow list refused the request. The data channel is still
/// opened and then closed straight away: that ends the operator's leg at once, instead of
/// leaving it parked on the relay until the pairing timeout.
async fn open_channel(
    relay_base: String,
    session_id: String,
    token: String,
    target: Option<(&str, u16)>,
) -> Result<()> {
    let data_url = format!("{relay_base}/data/{session_id}?token={token}&role=agent");
    // The session token is in that URL; keep it out of the journal.
    let (mut ws, _) = connect_async(&data_url)
        .await
        .with_context(|| format!("connect data {relay_base}/data/{session_id}"))?;
    let Some((target_host, target_port)) = target else {
        let _ = ws.close(None).await;
        return Ok(());
    };
    let tcp = match TcpStream::connect((target_host, target_port)).await {
        Ok(tcp) => tcp,
        Err(e) => {
            let _ = ws.close(None).await;
            return Err(e).with_context(|| format!("connect target {target_host}:{target_port}"));
        }
    };
    bridge_ws_tcp(ws, tcp).await;
    Ok(())
}

/// Bidirectional bridge: WS Binary/Text → TCP, and TCP bytes → WS Binary. Ends on either close.
async fn bridge_ws_tcp(ws: DataWs, tcp: TcpStream) {
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (mut tcp_rd, mut tcp_wr) = tcp.into_split();

    let ws_to_tcp = async move {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                TMessage::Binary(d) => {
                    if tcp_wr.write_all(&d).await.is_err() {
                        break;
                    }
                }
                TMessage::Text(t) => {
                    if tcp_wr.write_all(t.as_bytes()).await.is_err() {
                        break;
                    }
                }
                TMessage::Close(_) => break,
                _ => {}
            }
        }
        let _ = tcp_wr.shutdown().await;
    };

    let tcp_to_ws = async move {
        let mut buf = vec![0u8; 16384];
        loop {
            match tcp_rd.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if ws_tx.send(TMessage::Binary(buf[..n].to_vec().into())).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = ws_tx.send(TMessage::Close(None)).await;
    };

    tokio::select! {
        _ = ws_to_tcp => {}
        _ = tcp_to_ws => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(list: &[&str]) -> Vec<AllowRule> {
        list.iter().map(|r| r.parse().unwrap()).collect()
    }

    #[test]
    fn nothing_is_reachable_without_a_rule() {
        assert!(!is_allowed(&[], "127.0.0.1", 22));
    }

    #[test]
    fn an_exact_rule_matches_only_that_host_and_port() {
        let r = rules(&["127.0.0.1:22"]);
        assert!(is_allowed(&r, "127.0.0.1", 22));
        assert!(!is_allowed(&r, "127.0.0.1", 5432));
        assert!(!is_allowed(&r, "10.0.0.5", 22));
        // A different spelling of the same machine is a different rule: the agent does not
        // resolve names to decide, because a name can be made to resolve anywhere.
        assert!(!is_allowed(&r, "localhost", 22));
    }

    #[test]
    fn wildcards_cover_any_port_or_any_host() {
        let any_port = rules(&["127.0.0.1:*"]);
        assert!(is_allowed(&any_port, "127.0.0.1", 5900));
        assert!(!is_allowed(&any_port, "10.0.0.5", 5900));

        let any_host = rules(&["*:22"]);
        assert!(is_allowed(&any_host, "10.0.0.5", 22));
        assert!(!is_allowed(&any_host, "10.0.0.5", 3389));
    }

    #[test]
    fn host_names_compare_without_case_and_ipv6_without_brackets() {
        let r = rules(&["Db.Internal:5432", "[::1]:22"]);
        assert!(is_allowed(&r, "db.internal", 5432));
        assert!(is_allowed(&r, "::1", 22));
        assert!(is_allowed(&r, "[::1]", 22));
    }

    #[test]
    fn a_malformed_rule_is_rejected_rather_than_widened() {
        for bad in ["127.0.0.1", ":22", "127.0.0.1:ssh", "127.0.0.1:70000", ""] {
            assert!(bad.parse::<AllowRule>().is_err(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn a_rule_prints_the_way_it_is_written() {
        for text in ["127.0.0.1:22", "*:22", "127.0.0.1:*"] {
            assert_eq!(text.parse::<AllowRule>().unwrap().to_string(), text);
        }
    }
}
