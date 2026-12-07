pub mod rdp;
pub mod registry;
pub mod relay;
pub mod server;
pub mod ssh;
pub mod tunnel;
pub use registry::{SessionKind, SessionRegistry, SessionSpec};
pub use server::start;

use std::fmt::Display;
use std::future::Future;
use std::time::Duration;

/// How long establishing a connection (TCP, SSH handshake, relay exchange) may take.
/// Never applied to an established session.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs a connect-phase future with a deadline. Both a timeout and a failure become an
/// error that names what was being attempted, so the tab shows more than a hang.
pub async fn with_timeout<T, E: Display>(
    limit: Duration,
    what: impl Display,
    fut: impl Future<Output = Result<T, E>>,
) -> Result<T, Box<dyn std::error::Error + Send + Sync>> {
    match tokio::time::timeout(limit, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("{what} failed: {e}").into()),
        Err(_) => Err(format!("{what} timed out after {limit:?}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn with_timeout_names_what_timed_out() {
        let never = std::future::pending::<Result<(), std::io::Error>>();
        let err = with_timeout(Duration::from_millis(10), "TCP connect to h:1", never)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "TCP connect to h:1 timed out after 10ms");
    }

    #[tokio::test]
    async fn with_timeout_passes_through_results() {
        let ok = with_timeout(Duration::from_secs(1), "x", async { Ok::<_, std::io::Error>(7) }).await;
        assert_eq!(ok.unwrap(), 7);
        let err = with_timeout(Duration::from_secs(1), "x", async { Err::<(), _>("nope") })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "x failed: nope");
    }
}
