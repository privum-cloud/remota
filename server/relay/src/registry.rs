//! In-memory registry of online agents (control-channel side).

use std::collections::HashMap;

use serde::Serialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, Mutex};

use remota_proto::RelayMsg;

/// A live agent control connection: metadata + a channel to push messages to its WS writer task.
#[derive(Clone)]
pub struct AgentConn {
    pub name: String,
    pub os: String,
    pub capabilities: Vec<String>,
    pub tx: mpsc::Sender<RelayMsg>,
}

/// Public (debug) view of an online agent, for `GET /agents`.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct AgentInfo {
    pub agent_id: String,
    pub name: String,
    pub os: String,
    pub capabilities: Vec<String>,
}

/// Why a registration was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum RegisterError {
    /// Another control connection already holds this id.
    AlreadyOnline,
    /// The id is bound to a device key and this registration did not present it.
    WrongDeviceKey,
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegisterError::AlreadyOnline => write!(f, "this device id is already online"),
            RegisterError::WrongDeviceKey => {
                write!(f, "this device id is bound to a different device key")
            }
        }
    }
}

/// Identifies one registration, so a connection that ends can only remove *its own* entry.
pub type ConnId = u64;

#[derive(Default)]
struct Inner {
    online: HashMap<String, (ConnId, AgentConn)>,
    /// agent id → SHA-256 of the device key it first registered with. Lives as long as the
    /// relay process: the relay keeps no state on disk, so a restart forgets the bindings and
    /// the next registration of each id binds it again.
    bound: HashMap<String, [u8; 32]>,
    next_conn: ConnId,
}

#[derive(Default)]
pub struct Registry {
    inner: Mutex<Inner>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an agent, or say why not.
    ///
    /// Two things stop one enrolled machine from taking over another's id, which the shared
    /// enrollment token alone does not:
    ///
    /// - an id that is online cannot be registered again, so a session brokered to it cannot be
    ///   silently redirected to a second connection;
    /// - the first registration that presents a device key binds the id to it, and from then on
    ///   only that key registers the id.
    pub async fn register(
        &self,
        agent_id: String,
        conn: AgentConn,
        device_key: Option<&str>,
    ) -> Result<ConnId, RegisterError> {
        let mut inner = self.inner.lock().await;

        let presented: Option<[u8; 32]> = device_key.map(|k| Sha256::digest(k.as_bytes()).into());
        if let Some(bound) = inner.bound.get(&agent_id) {
            let matches = presented.is_some_and(|p| bool::from(p.ct_eq(bound)));
            if !matches {
                return Err(RegisterError::WrongDeviceKey);
            }
        }
        if inner.online.contains_key(&agent_id) {
            return Err(RegisterError::AlreadyOnline);
        }

        if let Some(p) = presented {
            inner.bound.entry(agent_id.clone()).or_insert(p);
        }
        inner.next_conn += 1;
        let conn_id = inner.next_conn;
        inner.online.insert(agent_id, (conn_id, conn));
        Ok(conn_id)
    }

    /// Remove the entry for `agent_id` only if it still belongs to `conn_id`.
    pub async fn remove(&self, agent_id: &str, conn_id: ConnId) {
        let mut inner = self.inner.lock().await;
        if inner.online.get(agent_id).is_some_and(|(id, _)| *id == conn_id) {
            inner.online.remove(agent_id);
        }
    }

    /// Clone of the message channel for a given agent, if online.
    pub async fn sender(&self, agent_id: &str) -> Option<mpsc::Sender<RelayMsg>> {
        self.inner.lock().await.online.get(agent_id).map(|(_, c)| c.tx.clone())
    }

    pub async fn list(&self) -> Vec<AgentInfo> {
        self.inner
            .lock()
            .await
            .online
            .iter()
            .map(|(id, (_, c))| AgentInfo {
                agent_id: id.clone(),
                name: c.name.clone(),
                os: c.os.clone(),
                capabilities: c.capabilities.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_conn(name: &str) -> AgentConn {
        let (tx, _rx) = mpsc::channel(1);
        AgentConn { name: name.into(), os: "linux".into(), capabilities: vec!["cli".into()], tx }
    }

    #[tokio::test]
    async fn register_list_remove() {
        let reg = Registry::new();
        assert!(reg.list().await.is_empty());

        let conn = reg.register("a1".into(), dummy_conn("pi"), None).await.unwrap();
        let list = reg.list().await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].agent_id, "a1");
        assert_eq!(list[0].name, "pi");
        assert!(reg.sender("a1").await.is_some());
        assert!(reg.sender("nope").await.is_none());

        reg.remove("a1", conn).await;
        assert!(reg.list().await.is_empty());
        assert!(reg.sender("a1").await.is_none());
    }

    #[tokio::test]
    async fn an_online_id_cannot_be_registered_a_second_time() {
        let reg = Registry::new();
        reg.register("a1".into(), dummy_conn("real"), None).await.unwrap();

        let second = reg.register("a1".into(), dummy_conn("impostor"), None).await;
        assert_eq!(second.unwrap_err(), RegisterError::AlreadyOnline);
        // The original registration is untouched.
        assert_eq!(reg.list().await[0].name, "real");
    }

    #[tokio::test]
    async fn a_refused_connection_cannot_remove_the_live_one() {
        // The impostor's handler still runs its cleanup when its socket closes. It must not be
        // able to knock the real agent offline with it.
        let reg = Registry::new();
        let real = reg.register("a1".into(), dummy_conn("real"), None).await.unwrap();

        reg.remove("a1", real + 1).await;
        assert!(reg.sender("a1").await.is_some());

        reg.remove("a1", real).await;
        assert!(reg.sender("a1").await.is_none());
    }

    #[tokio::test]
    async fn an_id_stays_bound_to_the_device_key_it_first_presented() {
        let reg = Registry::new();
        let conn = reg.register("a1".into(), dummy_conn("real"), Some("key-A")).await.unwrap();
        reg.remove("a1", conn).await;

        // Offline now, so "already online" is not what protects the id any more.
        let wrong = reg.register("a1".into(), dummy_conn("impostor"), Some("key-B")).await;
        assert_eq!(wrong.unwrap_err(), RegisterError::WrongDeviceKey);
        let none = reg.register("a1".into(), dummy_conn("impostor"), None).await;
        assert_eq!(none.unwrap_err(), RegisterError::WrongDeviceKey);

        // The rightful device comes back.
        assert!(reg.register("a1".into(), dummy_conn("real"), Some("key-A")).await.is_ok());
    }

    #[tokio::test]
    async fn an_agent_without_a_device_key_still_registers() {
        // Agents built before device keys existed. Nothing is bound, so nothing is checked.
        let reg = Registry::new();
        let conn = reg.register("old".into(), dummy_conn("old"), None).await.unwrap();
        reg.remove("old", conn).await;
        assert!(reg.register("old".into(), dummy_conn("old"), None).await.is_ok());
    }

    #[tokio::test]
    async fn a_wrong_key_is_reported_before_already_online() {
        // Whoever fails the key check learns nothing about whether the device is online.
        let reg = Registry::new();
        reg.register("a1".into(), dummy_conn("real"), Some("key-A")).await.unwrap();
        let wrong = reg.register("a1".into(), dummy_conn("impostor"), Some("key-B")).await;
        assert_eq!(wrong.unwrap_err(), RegisterError::WrongDeviceKey);
    }
}
