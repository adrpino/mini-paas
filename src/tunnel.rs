//! Connections that stay open after their request, such as WebSockets.

use axum::http::{Extensions, Response as HttpResponse};
use reqwest::{Response, Upgraded};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, split};
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio::time::sleep;
use tokio::{select, spawn, try_join};

use crate::db::record_visit;
use crate::state::{AppState, Instance};

const CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Checks without any traffic after which a connection is closed. Together 5 minutes, like the time
/// after which apps without visits are put to sleep.
const MAX_QUIET_CHECKS: u32 = 10;

/// The visitor's side of a connection, available once the response was sent.
pub struct ClientSide(Response);

impl ClientSide {
    /// Takes over the connection of a request. reqwest can only do this for responses, but what it
    /// needs is in the extensions, which requests and responses have in common.
    pub fn new(request_extensions: Extensions) -> Self {
        let mut carrier = HttpResponse::new("");
        *carrier.extensions_mut() = request_extensions;
        Self(Response::from(carrier))
    }

    async fn open(self) -> reqwest::Result<Upgraded> {
        self.0.upgrade().await
    }
}

/// Passes data between a visitor and an app in the background, until either closes the connection,
/// the app is stopped, or nothing was sent for a while. Traffic keeps the app awake.
pub fn open_tunnel(
    state: Arc<AppState>,
    deployment_id: String,
    instance: Instance,
    client: ClientSide,
    app: Response,
    stopped: Receiver<String>,
) {
    spawn(async move {
        let (client, app) = match try_join!(client.open(), app.upgrade()) {
            Ok(connections) => connections,
            Err(e) => {
                println!("⚠️ [TUNNEL] Failed to open a connection to {deployment_id}: {e}");
                return;
            }
        };
        let has_traffic = AtomicBool::new(false);
        let on_traffic = || {
            let (db, id) = (state.db.clone(), deployment_id.clone());
            spawn(async move {
                if let Err(e) = record_visit(&db, &id).await {
                    println!("⚠️ [TUNNEL] Failed to keep {id} awake: {e}");
                }
            });
        };
        select! {
            _ = relay(client, app, &has_traffic) => {}
            () = until_quiet(&has_traffic, CHECK_INTERVAL, on_traffic) => {}
            () = until_stopped(&state, &instance.id, stopped) => {}
        }
    });
}

/// Copies in both directions until both are closed or one fails.
async fn relay(
    client: impl AsyncRead + AsyncWrite,
    app: impl AsyncRead + AsyncWrite,
    has_traffic: &AtomicBool,
) -> io::Result<((), ())> {
    let (from_client, to_client) = split(client);
    let (from_app, to_app) = split(app);
    try_join!(
        copy(from_client, to_app, has_traffic),
        copy(from_app, to_client, has_traffic)
    )
}

async fn copy(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    has_traffic: &AtomicBool,
) -> io::Result<()> {
    let mut buffer = vec![0; 8 * 1024];
    loop {
        let length = from.read(&mut buffer).await?;
        if length == 0 {
            return to.shutdown().await;
        }
        has_traffic.store(true, Ordering::Relaxed);
        to.write_all(&buffer[..length]).await?;
        to.flush().await?;
    }
}

/// Returns once there was no traffic for `MAX_QUIET_CHECKS` intervals. A visitor who lost their
/// network never closes the connection, so it would otherwise stay open forever.
async fn until_quiet(has_traffic: &AtomicBool, interval: Duration, on_traffic: impl Fn()) {
    let mut quiet_checks = 0;
    while quiet_checks < MAX_QUIET_CHECKS {
        sleep(interval).await;
        if has_traffic.swap(false, Ordering::Relaxed) {
            quiet_checks = 0;
            on_traffic();
        } else {
            quiet_checks += 1;
        }
    }
}

/// Returns once the instance is stopped. A microVM disappears without closing its connections, so
/// visitors would not notice that they have to connect again.
async fn until_stopped(state: &AppState, instance_id: &str, mut stopped: Receiver<String>) {
    loop {
        match stopped.recv().await {
            Ok(id) if id != instance_id => {}
            // Missed some messages, which may have included ours
            Err(RecvError::Lagged(_)) if state.runtime.is_alive(instance_id).await => {}
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::duplex;
    use tokio::time::timeout;

    #[tokio::test]
    async fn test_relay_copies_both_ways_until_closed() {
        let (mut visitor, client) = duplex(64);
        let (app, mut server) = duplex(64);
        let has_traffic = AtomicBool::new(false);
        let conversation = async {
            visitor.write_all(b"ping").await.unwrap();
            let mut received = [0; 4];
            server.read_exact(&mut received).await.unwrap();
            assert_eq!(&received, b"ping");
            server.write_all(b"pong").await.unwrap();
            visitor.read_exact(&mut received).await.unwrap();
            assert_eq!(&received, b"pong");
            drop((visitor, server));
        };
        let (relayed, ()) = tokio::join!(relay(client, app, &has_traffic), conversation);
        relayed.unwrap();
        assert!(has_traffic.into_inner());
    }

    #[tokio::test]
    async fn test_only_quiet_connections_end() {
        let interval = Duration::from_millis(10);
        let has_traffic = AtomicBool::new(false);
        let busy = async {
            loop {
                has_traffic.store(true, Ordering::Relaxed);
                sleep(interval).await;
            }
        };
        let recorded = AtomicUsize::new(0);
        let on_traffic = || {
            recorded.fetch_add(1, Ordering::Relaxed);
        };
        select! {
            () = busy => {}
            () = until_quiet(&has_traffic, interval, on_traffic) => panic!("closed while in use"),
            () = sleep(interval * 40) => {}
        }
        assert!(recorded.load(Ordering::Relaxed) > 1);

        timeout(
            Duration::from_secs(5),
            until_quiet(&has_traffic, interval, || {}),
        )
        .await
        .expect("a quiet connection stayed open");
    }
}
