//! Notice that this machine is about to suspend, so the service closes its
//! links first and they stay closed after the lid opens.
//!
//! Closing them before the sleep (rather than after waking) is what makes
//! "no automatic reconnect" hold on both machines: the network is still up,
//! so the peer receives the same `AuthRevoke` an explicit Disconnect sends,
//! deactivates its own entry and does not redial either. The user reconnects
//! with Connect on either PC.
//!
//! Linux: logind's `PrepareForSleep` signal, with a delay inhibitor so the
//! revoke leaves before the system sleeps. Elsewhere nothing is watched yet
//! and links come back on their own after a suspend.

use std::future;

use tokio::sync::{mpsc, oneshot};

/// The system is about to sleep. The service answers with [`Self::done`]
/// once its links are closed; the sleep waits for that (bounded).
pub(crate) struct GoingToSleep {
    done: oneshot::Sender<()>,
}

impl GoingToSleep {
    pub(crate) fn new() -> (Self, oneshot::Receiver<()>) {
        let (done, rx) = oneshot::channel();
        (Self { done }, rx)
    }

    pub(crate) fn done(self) {
        let _ = self.done.send(());
    }
}

pub(crate) type SleepEvents = mpsc::Receiver<GoingToSleep>;

/// The next sleep notice; pending forever without a watcher (or once it
/// stopped).
pub(crate) async fn next(events: &mut Option<SleepEvents>) -> GoingToSleep {
    if let Some(rx) = events {
        if let Some(event) = rx.recv().await {
            return event;
        }
        *events = None;
    }
    future::pending().await
}

/// Start watching the OS for suspends, where supported.
pub(crate) fn watch() -> Option<SleepEvents> {
    #[cfg(target_os = "linux")]
    {
        let (tx, rx) = mpsc::channel(1);
        tokio::task::spawn_local(logind::run(tx));
        Some(rx)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
mod logind {
    use std::time::Duration;

    use futures::StreamExt;
    use tokio::sync::mpsc;
    use zbus::zvariant::OwnedFd;

    use super::GoingToSleep;

    /// Longest the service may take to close its links.
    const SERVICE_DEADLINE: Duration = Duration::from_secs(2);
    /// The revokes are queued to the connection tasks: give them this long to
    /// reach the wire before the network goes down.
    const FLUSH: Duration = Duration::from_millis(400);

    pub(super) async fn run(tx: mpsc::Sender<GoingToSleep>) {
        if let Err(e) = watch(&tx).await {
            log::warn!(
                "not watching for system sleep ({e}); links will reconnect on their own after a suspend"
            );
        }
    }

    async fn watch(tx: &mpsc::Sender<GoingToSleep>) -> zbus::Result<()> {
        let conn = zbus::Connection::system().await?;
        let manager = zbus::Proxy::new(
            &conn,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await?;
        let mut signals = manager.receive_signal("PrepareForSleep").await?;
        let mut inhibitor = inhibit(&manager).await;
        log::info!("watching for system sleep: links close before a suspend and stay closed");
        while let Some(message) = signals.next().await {
            let starting: bool = message.body().deserialize()?;
            if starting {
                log::info!("system is going to sleep: disconnecting every peer");
                let (event, done) = GoingToSleep::new();
                if tx.send(event).await.is_err() {
                    break;
                }
                let _ = tokio::time::timeout(SERVICE_DEADLINE, done).await;
                tokio::time::sleep(FLUSH).await;
                // let the sleep proceed
                drop(inhibitor.take());
            } else {
                log::info!("system woke up: peers stay disconnected until Connect is clicked");
                inhibitor = inhibit(&manager).await;
            }
        }
        Ok(())
    }

    /// A delay inhibitor: logind holds the sleep (at most its
    /// `InhibitDelayMaxSec`) until the descriptor is closed.
    async fn inhibit(manager: &zbus::Proxy<'_>) -> Option<OwnedFd> {
        match manager
            .call::<_, _, OwnedFd>(
                "Inhibit",
                &(
                    "sleep",
                    "Lan Mouse",
                    "Disconnect peers before sleeping",
                    "delay",
                ),
            )
            .await
        {
            Ok(fd) => Some(fd),
            Err(e) => {
                log::warn!("could not delay system sleep ({e}); a peer may miss the disconnect");
                None
            }
        }
    }
}
