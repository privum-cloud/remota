use std::sync::Arc;

use russh::client::{self, Config, Handle, Handler};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::gateway::{with_timeout, CONNECT_TIMEOUT};
use crate::model::Gateway;

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

/// Stream genérico (TCP direto ou canal SSH tunelado).
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

pub struct AcceptAllHandler;

impl Handler for AcceptAllHandler {
    type Error = russh::Error;
    async fn check_server_key(&mut self, _key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        Ok(true) // homelab/dev — known_hosts é melhoria futura
    }
}

/// Splits `host`, `host:port`, `[v6]`, `[v6]:port` or a bare `v6` literal into
/// (host, port). The host comes back without brackets (what `TcpStream::connect((host, port))`,
/// russh and rustls expect); a missing or invalid port becomes `default_port`.
pub fn split_host_port(target: &str, default_port: u16) -> (String, u16) {
    if let Some((host, tail)) = target.strip_prefix('[').and_then(|r| r.split_once(']')) {
        let port = tail.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default_port);
        return (host.to_string(), port);
    }
    // Two or more colons without brackets: an IPv6 literal, so there is no port to split off.
    if target.matches(':').count() > 1 {
        return (target.to_string(), default_port);
    }
    match target.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().unwrap_or(default_port)),
        None => (target.to_string(), default_port),
    }
}

/// Inverse of [`split_host_port`] for display/addresses: brackets an IPv6 host.
pub fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Liga ao jump host por SSH e autentica por password.
pub async fn connect_jump(gw: &Gateway) -> Result<Handle<AcceptAllHandler>, BoxErr> {
    let config = Arc::new(Config::default());
    let port = gw.port.unwrap_or(22);
    let mut jump = with_timeout(
        CONNECT_TIMEOUT,
        format!("SSH connect to jump host {}:{port}", gw.host),
        client::connect(config, (gw.host.as_str(), port), AcceptAllHandler),
    )
    .await?;
    let user = gw.username.clone().unwrap_or_default();
    let ok = if let Some(kp) = &gw.key_path {
        let key = russh::keys::load_secret_key(kp, None)
            .map_err(|e| format!("failed to load jump SSH key {kp}: {e}"))?;
        let hash_alg = jump.best_supported_rsa_hash().await?.flatten();
        jump.authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg))
            .await?
    } else {
        jump.authenticate_password(user, gw.password.clone().unwrap_or_default()).await?
    };
    if !ok.success() {
        return Err("jump host authentication failed".into());
    }
    Ok(jump)
}

/// Stream ao destino: direto (TCP) ou tunelado por um jump host (SSH `direct-tcpip`).
/// O `Handle` do jump devolvido tem de ficar VIVO durante toda a sessão (senão o túnel fecha).
pub async fn connect_target(
    target: &str,
    gateway: &Option<Gateway>,
) -> Result<(Box<dyn AsyncStream>, Option<Handle<AcceptAllHandler>>), BoxErr> {
    match gateway {
        None => {
            let (host, port) = split_host_port(target, 22);
            let tcp = with_timeout(
                CONNECT_TIMEOUT,
                format!("TCP connect to {target}"),
                tokio::net::TcpStream::connect((host.as_str(), port)),
            )
            .await?;
            Ok((Box::new(tcp), None))
        }
        Some(gw) => {
            let (host, port) = split_host_port(target, 22);
            let jump = connect_jump(gw).await?;
            let channel = jump
                .channel_open_direct_tcpip(host, port as u32, "127.0.0.1", 0)
                .await?;
            Ok((Box::new(channel.into_stream()), Some(jump)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(t: &str) -> (String, u16) {
        split_host_port(t, 22)
    }

    #[test]
    fn splits_hostnames_and_v4() {
        assert_eq!(split("example.com"), ("example.com".into(), 22));
        assert_eq!(split("example.com:2222"), ("example.com".into(), 2222));
        assert_eq!(split("10.0.0.5:3389"), ("10.0.0.5".into(), 3389));
        assert_eq!(split("host:notaport"), ("host".into(), 22));
    }

    #[test]
    fn splits_ipv6_literals() {
        assert_eq!(split("[::1]:2222"), ("::1".into(), 2222));
        assert_eq!(split("[::1]"), ("::1".into(), 22));
        assert_eq!(split("[2001:db8::7]:bad"), ("2001:db8::7".into(), 22));
        // Unbracketed: ambiguous with a port, so the whole thing is the host.
        assert_eq!(split("::1"), ("::1".into(), 22));
        assert_eq!(split("2001:db8::7"), ("2001:db8::7".into(), 22));
        assert_eq!(split_host_port("::1", 3389), ("::1".into(), 3389));
    }

    #[test]
    fn join_brackets_only_ipv6() {
        assert_eq!(join_host_port("::1", 22), "[::1]:22");
        assert_eq!(join_host_port("h.example", 22), "h.example:22");
        let (h, p) = split(&join_host_port("2001:db8::7", 2222));
        assert_eq!((h.as_str(), p), ("2001:db8::7", 2222));
    }
}
