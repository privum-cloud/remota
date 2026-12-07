//! End-to-end proof for M-agent-0 T4: a client sends bytes through the relay, the relay
//! brokers a session, a real (in-process) agent bridges to a local echo TCP service, and the
//! bytes come back. No public IP, no open port on the "remote" side — only outbound WS.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use remota_agent::{run_agent, AgentConfig};
use remota_relay::build_app;

const TOKEN: &str = "test-enroll";

/// Start the relay on an ephemeral port; return its address.
async fn spawn_relay() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_app(TOKEN.to_string());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Start a TCP echo server on an ephemeral port; return its port.
async fn spawn_echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            if sock.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }
    });
    port
}

/// Minimal HTTP POST /session (hand-rolled to avoid an HTTP client dependency).
/// Returns Some((session_id, token)) on 200, None otherwise (e.g. agent not yet registered).
async fn post_session(addr: SocketAddr, agent_id: &str, target_port: u16) -> Option<(String, String)> {
    let body = format!("{{\"agent_id\":\"{agent_id}\",\"target_port\":{target_port}}}");
    let req = format!(
        "POST /session HTTP/1.1\r\nHost: relay\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let mut sock = TcpStream::connect(addr).await.ok()?;
    sock.write_all(req.as_bytes()).await.ok()?;
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.ok()?;
    let text = String::from_utf8_lossy(&raw);

    let status_ok = text.lines().next().map(|l| l.contains(" 200 ")).unwrap_or(false);
    if !status_ok {
        return None;
    }
    let json = text.split("\r\n\r\n").nth(1)?;
    let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    Some((
        v["session_id"].as_str()?.to_string(),
        v["token"].as_str()?.to_string(),
    ))
}

/// Broker a session, retrying until the agent has registered.
async fn broker(relay: SocketAddr, agent_id: &str, target_port: u16) -> (String, String) {
    for _ in 0..100 {
        if let Some(s) = post_session(relay, agent_id, target_port).await {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("session never brokered (agent {agent_id} did not register)");
}

/// Open a control connection by hand and send one Register; return the relay's first answer.
async fn register_raw(relay: SocketAddr, agent_id: &str, device_key: Option<&str>) -> serde_json::Value {
    let (mut ws, _) = connect_async(format!("ws://{relay}/agent/control")).await.unwrap();
    let mut reg = serde_json::json!({
        "type": "register", "agent_id": agent_id, "name": "raw", "os": "linux",
        "capabilities": ["cli"], "token": TOKEN,
    });
    if let Some(key) = device_key {
        reg["device_key"] = key.into();
    }
    ws.send(Message::Text(reg.to_string().into())).await.unwrap();
    match ws.next().await {
        Some(Ok(Message::Text(t))) => serde_json::from_str(&t).unwrap(),
        other => panic!("expected the relay's answer, got {other:?}"),
    }
}

#[tokio::test]
async fn echo_round_trips_through_relay_and_agent() {
    let relay = spawn_relay().await;
    let echo_port = spawn_echo().await;

    // The "remote" machine runs the agent — outbound WS only.
    let cfg = AgentConfig {
        relay_base: format!("ws://{relay}"),
        enroll_token: TOKEN.into(),
        agent_id: "test-agent".into(),
        name: "tester".into(),
        os: "linux".into(),
        capabilities: vec!["cli".into()],
        device_key: Some("test-device-key".into()),
        allow: vec![format!("127.0.0.1:{echo_port}").parse().unwrap()],
    };
    tokio::spawn(async move {
        let _ = run_agent(cfg).await;
    });

    let (session_id, token) = broker(relay, "test-agent", echo_port).await;

    // The app connects to the data channel as the client leg.
    let url = format!("ws://{relay}/data/{session_id}?token={token}&role=client");
    let (ws, _) = connect_async(&url).await.expect("client data channel");
    let (mut tx, mut rx) = ws.split();

    tx.send(Message::Binary(b"hello-remota".to_vec().into()))
        .await
        .expect("send payload");

    let echoed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(msg)) = rx.next().await {
            match msg {
                Message::Binary(d) => return Some(d.to_vec()),
                Message::Text(t) => return Some(t.as_bytes().to_vec()),
                _ => {}
            }
        }
        None
    })
    .await
    .expect("did not time out")
    .expect("got an echo frame");

    assert_eq!(echoed, b"hello-remota");
}

/// One enrolled machine must not be able to take over another's id: every enrolled machine
/// holds the same enrollment token, so the token alone proves nothing about *which* machine.
#[tokio::test]
async fn a_second_machine_cannot_register_under_an_id_that_is_online() {
    let relay = spawn_relay().await;
    let echo_port = spawn_echo().await;

    let cfg = AgentConfig {
        relay_base: format!("ws://{relay}"),
        enroll_token: TOKEN.into(),
        agent_id: "victim".into(),
        name: "real".into(),
        os: "linux".into(),
        capabilities: vec!["cli".into()],
        device_key: Some("victims-key".into()),
        allow: vec![format!("127.0.0.1:{echo_port}").parse().unwrap()],
    };
    tokio::spawn(async move {
        let _ = run_agent(cfg).await;
    });
    broker(relay, "victim", echo_port).await; // the real agent is registered

    // Same enrollment token, same id, the impostor's own key.
    let answer = register_raw(relay, "victim", Some("impostors-key")).await;
    assert_eq!(answer["type"], "error", "{answer}");

    // Without a key at all, as an agent built before device keys would.
    let answer = register_raw(relay, "victim", None).await;
    assert_eq!(answer["type"], "error", "{answer}");

    // The real agent is still the one that answers.
    let (session_id, token) = broker(relay, "victim", echo_port).await;
    let url = format!("ws://{relay}/data/{session_id}?token={token}&role=client");
    let (ws, _) = connect_async(&url).await.expect("client data channel");
    let (mut tx, mut rx) = ws.split();
    tx.send(Message::Binary(b"still-me".to_vec().into())).await.unwrap();
    let echoed = tokio::time::timeout(Duration::from_secs(5), rx.next())
        .await
        .expect("did not time out");
    assert_eq!(echoed.unwrap().unwrap().into_data().to_vec(), b"still-me");
}

/// The agent decides what is reachable through it. A target outside its allow list must never
/// be connected to, and the operator's side must be told promptly rather than left waiting.
#[tokio::test]
async fn the_agent_refuses_a_target_outside_its_allow_list() {
    let relay = spawn_relay().await;
    let allowed_port = spawn_echo().await;

    // A service the agent's owner did not offer. It records whether anything connects.
    let forbidden = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let forbidden_port = forbidden.local_addr().unwrap().port();
    let (touched_tx, mut touched_rx) = tokio::sync::mpsc::channel::<()>(1);
    tokio::spawn(async move {
        if forbidden.accept().await.is_ok() {
            let _ = touched_tx.send(()).await;
        }
    });

    let cfg = AgentConfig {
        relay_base: format!("ws://{relay}"),
        enroll_token: TOKEN.into(),
        agent_id: "fenced".into(),
        name: "fenced".into(),
        os: "linux".into(),
        capabilities: vec!["cli".into()],
        device_key: None,
        allow: vec![format!("127.0.0.1:{allowed_port}").parse().unwrap()],
    };
    tokio::spawn(async move {
        let _ = run_agent(cfg).await;
    });

    let (session_id, token) = broker(relay, "fenced", forbidden_port).await;
    let url = format!("ws://{relay}/data/{session_id}?token={token}&role=client");
    let (ws, _) = connect_async(&url).await.expect("client data channel");
    let (mut tx, mut rx) = ws.split();
    let _ = tx.send(Message::Binary(b"let-me-in".to_vec().into())).await;

    // The client leg ends well inside the relay's 30 s pairing timeout, with no payload.
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.next().await {
                Some(Ok(Message::Binary(d))) => panic!("got data through a refused target: {d:?}"),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "the refused session should be closed promptly");

    // And nothing ever reached the forbidden service.
    let touched = tokio::time::timeout(Duration::from_millis(300), touched_rx.recv()).await;
    assert!(touched.is_err(), "the agent connected to a target outside its allow list");
}
