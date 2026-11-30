//! Process shutdown signal handling shared by the gateway and the REST API.

use std::future::Future;
use std::time::Duration;

use crate::agent::acp::stdin_pump::EofSignal;

/// Name reported when a supervised gateway stops because its supervisor
/// closed the gateway's stdin.
pub const SUPERVISOR_STDIN_CLOSED: &str = "supervisor stdin closed";

/// Convert the configured `gateway.shutdownGraceSecs` into a [`Duration`].
pub fn grace_duration(grace_secs: u64) -> Duration {
    Duration::from_secs(grace_secs)
}

/// Resolve once the first signal in `signals` fires, returning its name.
///
/// Pure helper over named futures so the "first one wins" logic is testable
/// without raising real OS signals. Never resolves for an empty list.
pub async fn first_signal<F>(signals: Vec<(&'static str, F)>) -> &'static str
where
    F: std::future::Future<Output = ()> + Unpin,
{
    if signals.is_empty() {
        return std::future::pending().await;
    }
    let (name, _, _) = futures::future::select_all(signals.into_iter().map(|(name, fut)| {
        Box::pin(async move {
            fut.await;
            name
        })
    }))
    .await;
    name
}

/// Wait for a termination request and return the signal's name.
///
/// Unix: SIGINT or SIGTERM (docker stop, systemd, k8s).
/// Windows: Ctrl-C, Ctrl-Break, console close or system shutdown.
/// If a handler cannot be installed, falls back to Ctrl-C only.
pub async fn wait_for_shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) {
            (Ok(mut sigint), Ok(mut sigterm)) => {
                return first_signal(vec![
                    (
                        "SIGINT",
                        Box::pin(async move {
                            sigint.recv().await;
                        })
                            as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
                    ),
                    (
                        "SIGTERM",
                        Box::pin(async move {
                            sigterm.recv().await;
                        }),
                    ),
                ])
                .await;
            }
            (Err(err), _) | (_, Err(err)) => {
                log::warn!("Could not install signal handlers ({err}); falling back to Ctrl-C");
            }
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        match (
            windows::ctrl_c(),
            windows::ctrl_break(),
            windows::ctrl_close(),
            windows::ctrl_shutdown(),
        ) {
            (Ok(mut c), Ok(mut b), Ok(mut close), Ok(mut shutdown)) => {
                return first_signal(vec![
                    (
                        "Ctrl-C",
                        Box::pin(async move {
                            c.recv().await;
                        })
                            as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
                    ),
                    (
                        "Ctrl-Break",
                        Box::pin(async move {
                            b.recv().await;
                        }),
                    ),
                    (
                        "console close",
                        Box::pin(async move {
                            close.recv().await;
                        }),
                    ),
                    (
                        "system shutdown",
                        Box::pin(async move {
                            shutdown.recv().await;
                        }),
                    ),
                ])
                .await;
            }
            _ => log::warn!("Could not install signal handlers; falling back to Ctrl-C"),
        }
    }
    let _ = tokio::signal::ctrl_c().await;
    "Ctrl-C"
}

/// Wait for an OS termination signal or, for a supervised gateway, for its
/// supervisor to close stdin. Returns the name of whichever came first.
///
/// Closing stdin is how a Bot supervisor stops a gateway on every platform
/// (Windows has no SIGTERM), and it also stops the gateway if the supervisor
/// dies. Only use this for the *first* wait: once stdin is closed it stays
/// closed, so a "second signal forces exit" wait must use
/// [`wait_for_shutdown_signal`] alone.
pub async fn wait_for_shutdown_or_stdin_eof(stdin_eof: Option<&mut EofSignal>) -> &'static str {
    first_of_signal_or_eof(wait_for_shutdown_signal(), stdin_eof).await
}

/// Race `os_signal` against an optional end-of-stdin signal.
///
/// Split from [`wait_for_shutdown_or_stdin_eof`] so the race can be tested
/// without raising real OS signals.
async fn first_of_signal_or_eof<F>(os_signal: F, stdin_eof: Option<&mut EofSignal>) -> &'static str
where
    F: Future<Output = &'static str>,
{
    match stdin_eof {
        Some(eof) => tokio::select! {
            name = os_signal => name,
            _ = eof.reached() => SUPERVISOR_STDIN_CLOSED,
        },
        None => os_signal.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;

    type BoxedSignal = Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

    #[tokio::test]
    async fn first_signal_returns_the_one_that_fires() {
        let never: BoxedSignal = Box::pin(std::future::pending());
        let ready: BoxedSignal = Box::pin(async {});
        let name = first_signal(vec![("never", never), ("ready", ready)]).await;
        assert_eq!(name, "ready");
    }

    #[tokio::test]
    async fn first_signal_with_no_signals_never_resolves() {
        let result = tokio::time::timeout(
            Duration::from_millis(50),
            first_signal::<BoxedSignal>(vec![]),
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn closed_stdin_stops_a_supervised_gateway() {
        let mut pump = crate::agent::acp::stdin_pump::spawn_pump(std::io::Cursor::new(Vec::new()));
        let name = tokio::time::timeout(
            Duration::from_secs(5),
            first_of_signal_or_eof(std::future::pending(), Some(&mut pump.eof)),
        )
        .await
        .expect("closed stdin should end the wait");
        assert_eq!(name, SUPERVISOR_STDIN_CLOSED);
    }

    #[tokio::test]
    async fn os_signal_still_stops_a_supervised_gateway_while_stdin_is_open() {
        let (_keep_stdin_open, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
        let mut pump = crate::agent::acp::stdin_pump::spawn_pump(BlockingSource(receiver));
        let name = first_of_signal_or_eof(async { "SIGTERM" }, Some(&mut pump.eof)).await;
        assert_eq!(name, "SIGTERM");
    }

    #[tokio::test]
    async fn unsupervised_gateway_waits_only_for_os_signals() {
        let name = first_of_signal_or_eof(async { "Ctrl-C" }, None).await;
        assert_eq!(name, "Ctrl-C");
    }

    /// A stdin stand-in that blocks until the test drops the sender.
    struct BlockingSource(std::sync::mpsc::Receiver<Vec<u8>>);

    impl std::io::Read for BlockingSource {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.recv() {
                Ok(bytes) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Err(_) => Ok(0),
            }
        }
    }

    #[test]
    fn grace_duration_converts_seconds() {
        assert_eq!(grace_duration(0), Duration::ZERO);
        assert_eq!(grace_duration(8), Duration::from_secs(8));
    }
}
