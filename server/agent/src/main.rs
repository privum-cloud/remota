//! remota-agent binary. Runs on the remote machine (behind NAT), phones home to a relay.

use std::path::{Path, PathBuf};

use clap::Parser;
use uuid::Uuid;

use remota_agent::{run_agent, AgentConfig, AllowRule};

#[derive(Parser, Debug)]
#[command(name = "remota-agent", version, about = "Remota self-hosted remote-access agent")]
struct Args {
    /// Relay base WS URL, e.g. ws://relay.example:8787 (TLS: wss://relay.example).
    #[arg(long)]
    relay: String,
    /// Enrollment token (shared secret presented on register). Prefer the REMOTA_TOKEN
    /// environment variable: a command-line argument is visible to every local user in `ps`.
    #[arg(long, env = "REMOTA_TOKEN", hide_env_values = true)]
    token: String,
    /// Friendly name shown in Remota (display label only).
    #[arg(long, default_value = "remota-agent")]
    name: String,
    /// Override the device id. If omitted, a random id is generated and persisted
    /// in <state-dir>/agent-id on first run, then reused (AnyDesk-style address).
    #[arg(long)]
    id: Option<String>,
    /// Where the generated device id is persisted.
    #[arg(long, default_value = "/var/lib/remota-agent")]
    state_dir: PathBuf,
    /// Comma-separated capabilities advertised to the relay.
    #[arg(long, value_delimiter = ',', default_value = "cli")]
    capabilities: Vec<String>,
    /// Comma-separated host:port targets this agent may connect to on the operator's behalf.
    /// `*` stands for any host or any port. Anything not listed is refused, whatever the
    /// relay asks for. The default reaches only this machine's own SSH server.
    #[arg(long, env = "REMOTA_ALLOW", value_delimiter = ',', default_value = "127.0.0.1:22")]
    allow: Vec<AllowRule>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let agent_id = resolve_agent_id(args.id, &args.state_dir)?;
    let device_key = resolve_device_key(&args.state_dir)?;
    let allowed: Vec<String> = args.allow.iter().map(ToString::to_string).collect();

    let cfg = AgentConfig {
        relay_base: args.relay,
        enroll_token: args.token,
        agent_id,
        name: args.name,
        os: std::env::consts::OS.to_string(),
        capabilities: args.capabilities,
        device_key: Some(device_key),
        allow: args.allow,
    };

    println!("remota-agent: device id = {}", cfg.agent_id);
    println!("remota-agent: reachable targets = {}", allowed.join(", "));
    println!(
        "remota-agent: connecting to {} as \"{}\" (caps={:?})",
        cfg.relay_base, cfg.name, cfg.capabilities
    );
    run_agent(cfg).await
}

/// Resolve the device id: explicit override wins; else read the persisted id;
/// else generate a fresh random id and persist it under `state_dir`.
fn resolve_agent_id(explicit: Option<String>, state_dir: &Path) -> anyhow::Result<String> {
    if let Some(id) = explicit {
        return Ok(id);
    }
    let path = state_dir.join("agent-id");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let id = existing.trim().to_string();
        if !id.is_empty() {
            return Ok(id);
        }
    }
    let id = generate_id();
    std::fs::create_dir_all(state_dir).map_err(|e| {
        anyhow::anyhow!("cannot create state dir {}: {e} (pass --state-dir to a writable path)", state_dir.display())
    })?;
    std::fs::write(&path, format!("{id}\n"))?;
    Ok(id)
}

/// Read the per-device secret, or generate and persist one on first run.
///
/// The relay binds this machine's id to the key the first time it sees them together, so
/// another machine holding the same enrollment token cannot register under this id. It is kept
/// next to the id, in a file only the service user can read.
fn resolve_device_key(state_dir: &Path) -> anyhow::Result<String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let path = state_dir.join("device-key");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let key = existing.trim().to_string();
        if !key.is_empty() {
            return Ok(key);
        }
    }
    // Two v4 UUIDs: 244 random bits from the OS generator, without another dependency.
    let key = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    std::fs::create_dir_all(state_dir).map_err(|e| {
        anyhow::anyhow!("cannot create state dir {}: {e} (pass --state-dir to a writable path)", state_dir.display())
    })?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    writeln!(file, "{key}")?;
    Ok(key)
}

/// 12 random digits grouped AnyDesk-style: XXXX-XXXX-XXXX (non-guessable address).
fn generate_id() -> String {
    let n = (Uuid::new_v4().as_u128() % 1_000_000_000_000) as u64;
    let s = format!("{n:012}");
    format!("{}-{}-{}", &s[0..4], &s[4..8], &s[8..12])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("remota-agent-{name}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
        let mut argv = vec!["remota-agent", "--relay", "wss://r.example"];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv)
    }

    #[test]
    fn the_device_key_is_generated_once_and_then_reused() {
        let dir = tmp("key-reuse");
        let first = resolve_device_key(&dir).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(resolve_device_key(&dir).unwrap(), first);
    }

    #[test]
    fn the_device_key_file_is_readable_by_its_owner_only() {
        let dir = tmp("key-mode");
        resolve_device_key(&dir).unwrap();
        let mode = std::fs::metadata(dir.join("device-key")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn two_machines_do_not_generate_the_same_key() {
        assert_ne!(resolve_device_key(&tmp("a")).unwrap(), resolve_device_key(&tmp("b")).unwrap());
    }

    #[test]
    fn the_token_flag_still_works() {
        assert_eq!(parse(&["--token", "t"]).unwrap().token, "t");
    }

    #[test]
    fn by_default_only_the_local_ssh_server_is_reachable() {
        let args = parse(&["--token", "t"]).unwrap();
        let shown: Vec<String> = args.allow.iter().map(ToString::to_string).collect();
        assert_eq!(shown, ["127.0.0.1:22"]);
    }

    #[test]
    fn allow_takes_a_comma_separated_list() {
        let args = parse(&["--token", "t", "--allow", "127.0.0.1:22,127.0.0.1:5900"]).unwrap();
        assert_eq!(args.allow.len(), 2);
    }

    #[test]
    fn a_malformed_allow_rule_stops_the_agent_from_starting() {
        assert!(parse(&["--token", "t", "--allow", "10.0.0.5"]).is_err());
    }
}
