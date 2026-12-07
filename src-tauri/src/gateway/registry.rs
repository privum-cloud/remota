use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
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

/// How many unread failure messages are kept; the oldest is dropped beyond this.
const MAX_RECORDED_ERRORS: usize = 32;

#[derive(Default)]
pub struct SessionRegistry {
    sessions: Mutex<HashMap<String, SessionSpec>>,
    /// Human-readable failure per session id, for transports (RDP) whose wire
    /// protocol cannot carry free text. Read once, bounded.
    errors: Mutex<VecDeque<(String, String)>>,
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self::default()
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
        self.sessions
            .lock()
            .unwrap()
            .insert(spec.id.clone(), spec.clone());
        spec
    }

    /// Valida id+token e **remove** a sessão (uso único). `None` se não casar.
    pub fn consume(&self, id: &str, token: &str) -> Option<SessionSpec> {
        let mut map = self.sessions.lock().unwrap();
        match map.get(id) {
            Some(s) if s.token == token => map.remove(id),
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
