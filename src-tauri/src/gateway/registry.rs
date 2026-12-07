use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
pub enum SessionKind {
    RawTcp,
    RdpRdcleanpath,
    Ssh,
}

#[derive(Clone, Debug)]
pub struct SessionSpec {
    pub id: String,
    pub token: String,
    pub target: String,
    pub kind: SessionKind,
    /// Credenciais para protocolos onde o gateway autentica (SSH). `None` p/ bridge cru.
    pub username: Option<String>,
    pub password: Option<String>,
    /// Caminho da chave privada SSH (auth por chave, prioritária sobre password).
    pub key_path: Option<String>,
    /// Jump host (SSH ProxyJump): se presente, liga ao destino tunelado por ele.
    pub gateway: Option<crate::model::Gateway>,
    /// Relay self-hosted (NAT traversal): se presente, liga ao destino pelo túnel do relay.
    pub relay: Option<crate::model::Relay>,
}

/// How long a minted session may wait for the renderer to connect. The spec holds
/// credentials, so an abandoned one must not live forever.
const SESSION_TTL: Duration = Duration::from_secs(60);

/// How many unread failure messages are kept; the oldest is dropped beyond this.
const MAX_RECORDED_ERRORS: usize = 32;

struct Entry {
    spec: SessionSpec,
    created: Instant,
}

pub struct SessionRegistry {
    sessions: Mutex<HashMap<String, Entry>>,
    ttl: Duration,
    /// Human-readable failure per session id, for transports (RDP) whose wire
    /// protocol cannot carry free text. Read once, bounded.
    errors: Mutex<VecDeque<(String, String)>>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self {
            sessions: Mutex::default(),
            ttl: SESSION_TTL,
            errors: Mutex::default(),
        }
    }
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn with_ttl(ttl: Duration) -> Self {
        Self { ttl, ..Self::default() }
    }

    pub fn create(&self, target: String, kind: SessionKind) -> SessionSpec {
        self.create_with_creds(target, kind, None, None, None, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_with_creds(
        &self,
        target: String,
        kind: SessionKind,
        username: Option<String>,
        password: Option<String>,
        key_path: Option<String>,
        gateway: Option<crate::model::Gateway>,
        relay: Option<crate::model::Relay>,
    ) -> SessionSpec {
        let spec = SessionSpec {
            id: Uuid::new_v4().to_string(),
            token: Uuid::new_v4().to_string(),
            target,
            kind,
            username,
            password,
            key_path,
            gateway,
            relay,
        };
        let mut map = self.sessions.lock().unwrap();
        // Drop sessions nobody connected to in time (and their credentials).
        map.retain(|_, e| e.created.elapsed() <= self.ttl);
        map.insert(spec.id.clone(), Entry { spec: spec.clone(), created: Instant::now() });
        spec
    }

    /// Valida id+token e **remove** a sessão (uso único). `None` se não casar.
    pub fn consume(&self, id: &str, token: &str) -> Option<SessionSpec> {
        let mut map = self.sessions.lock().unwrap();
        if map.get(id)?.created.elapsed() > self.ttl {
            map.remove(id);
            return None;
        }
        match map.get(id) {
            Some(e) if e.spec.token == token => map.remove(id).map(|e| e.spec),
            _ => None,
        }
    }

    /// Remembers why session `id` failed, for the UI to fetch with [`take_error`](Self::take_error).
    pub fn record_error(&self, id: &str, message: String) {
        let mut errors = self.errors.lock().unwrap();
        errors.retain(|(i, _)| i != id);
        if errors.len() >= MAX_RECORDED_ERRORS {
            errors.pop_front();
        }
        errors.push_back((id.to_string(), message));
    }

    /// Returns and forgets the failure recorded for `id` (single read).
    pub fn take_error(&self, id: &str) -> Option<String> {
        let mut errors = self.errors.lock().unwrap();
        let pos = errors.iter().position(|(i, _)| i == id)?;
        errors.remove(pos).map(|(_, m)| m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_returns_distinct_id_and_token() {
        let reg = SessionRegistry::new();
        let a = reg.create("127.0.0.1:5900".into(), SessionKind::RawTcp);
        let b = reg.create("127.0.0.1:5900".into(), SessionKind::RawTcp);
        assert_ne!(a.id, b.id);
        assert_ne!(a.token, b.token);
        assert_eq!(a.kind, SessionKind::RawTcp);
    }

    #[test]
    fn consume_succeeds_once_then_fails() {
        let reg = SessionRegistry::new();
        let s = reg.create("host:3389".into(), SessionKind::RdpRdcleanpath);
        assert!(reg.consume(&s.id, &s.token).is_some());
        assert!(reg.consume(&s.id, &s.token).is_none(), "token deve ser uso único");
    }

    #[test]
    fn consume_rejects_wrong_token() {
        let reg = SessionRegistry::new();
        let s = reg.create("host:23".into(), SessionKind::RawTcp);
        assert!(reg.consume(&s.id, "token-errado").is_none());
    }

    #[test]
    fn consume_refuses_and_drops_an_expired_session() {
        let reg = SessionRegistry::with_ttl(Duration::from_millis(20));
        let s = reg.create("host:22".into(), SessionKind::Ssh);
        std::thread::sleep(Duration::from_millis(60));
        assert!(reg.consume(&s.id, &s.token).is_none(), "expired session must be refused");
        assert!(reg.sessions.lock().unwrap().is_empty(), "and dropped");
    }

    #[test]
    fn create_purges_expired_sessions() {
        let reg = SessionRegistry::with_ttl(Duration::from_millis(20));
        reg.create("a:22".into(), SessionKind::Ssh);
        std::thread::sleep(Duration::from_millis(60));
        let fresh = reg.create("b:22".into(), SessionKind::Ssh);
        assert_eq!(reg.sessions.lock().unwrap().len(), 1);
        assert!(reg.consume(&fresh.id, &fresh.token).is_some(), "a fresh session still works");
    }

    #[test]
    fn recorded_error_is_returned_once() {
        let reg = SessionRegistry::new();
        reg.record_error("a", "boom".into());
        assert_eq!(reg.take_error("a").as_deref(), Some("boom"));
        assert_eq!(reg.take_error("a"), None);
        assert_eq!(reg.take_error("unknown"), None);
    }

    #[test]
    fn recorded_errors_are_bounded() {
        let reg = SessionRegistry::new();
        for i in 0..MAX_RECORDED_ERRORS + 5 {
            reg.record_error(&format!("s{i}"), "x".into());
        }
        assert_eq!(reg.errors.lock().unwrap().len(), MAX_RECORDED_ERRORS);
        assert_eq!(reg.take_error("s0"), None, "oldest entries are dropped");
        assert!(reg.take_error(&format!("s{}", MAX_RECORDED_ERRORS + 4)).is_some());
    }
}
