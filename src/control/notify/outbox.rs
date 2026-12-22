//! Sends the stored host alerts until Switchboard takes them, beside the
//! queue of the other notifications, so a flood of those doesn't hold them
//! up. A crash between Switchboard's answer and the delete sends one twice
//! (with the same `data.alertId`), never not at all.
//!
//! Nothing here logs a title or body: this log can be read through MCP.

use std::time::Duration;

use serde_json::Value;

use super::SendError;
use crate::control::App;
use crate::control::db::host::OutboxRow;
use crate::control::db::now;

/// The longest wait while Switchboard can't be reached.
const MAX_WAIT: i64 = 60;
/// The longest wait after it refused.
const MAX_WAIT_REFUSED: i64 = 300;

fn wait(attempts: u32, e: SendError) -> i64 {
    let max = match e {
        SendError::Unavailable => MAX_WAIT,
        SendError::Unauthorized | SendError::Refused(_) => MAX_WAIT_REFUSED,
    };
    (2i64 << attempts.min(10)).min(max)
}

/// The message as it is sent, with the alerts that were only counted.
fn body(m: &OutboxRow) -> Option<Vec<u8>> {
    if m.skipped == 0 {
        return Some(m.message.clone().into_bytes());
    }
    let mut v: Value = serde_json::from_str(&m.message).ok()?;
    let text = format!(
        "{}\n\n{} more alerts about this machine came while this one waited. See Driftwatch.",
        v["body"].as_str().unwrap_or_default(),
        m.skipped
    );
    v["body"] = text.into();
    serde_json::to_vec(&v).ok()
}

/// Sends what is due. Stops at the first that can't be delivered for a
/// reason the others share.
async fn send_due(app: &App) -> anyhow::Result<()> {
    loop {
        let cur = app.notify.current();
        let (true, Some(token)) = (cur.active(), cur.token.as_deref()) else {
            return Ok(());
        };
        let Some(m) = app.db.outbox_due(now())? else {
            return Ok(());
        };
        let outcome = match body(&m) {
            Some(b) => app.notify.post(token, b).await,
            None => Err(SendError::Refused(0)),
        };
        match outcome {
            Ok(()) => app.db.outbox_sent(&m)?,
            Err(e) => {
                app.db
                    .outbox_failed(&m, &e.code(), now() + wait(m.attempts, e))?;
                tracing::warn!(
                    "host alert {} not sent yet: {}; trying again",
                    m.id,
                    e.code()
                );
                if !matches!(e, SendError::Refused(_)) {
                    return Ok(());
                }
            }
        }
    }
}

pub fn spawn(app: App) {
    tokio::spawn(async move {
        // Whatever waited before a restart is due now.
        app.notify.outbox_retry.notify_one();
        loop {
            let pause = match app.db.outbox_next() {
                Ok(Some(at)) if app.notify.current().active() => (at - now()).clamp(1, 60),
                _ => 3600,
            };
            tokio::select! {
                _ = app.notify.outbox.notified() => {}
                _ = app.notify.outbox_retry.notified() => {
                    if let Err(e) = app.db.outbox_retry() {
                        tracing::warn!("couldn't read the outbox: {e:#}");
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(pause as u64)) => {}
            }
            if let Err(e) = send_due(&app).await {
                tracing::warn!("couldn't read the outbox: {e:#}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits() {
        let w = |n, e| wait(n, e);
        assert_eq!(w(0, SendError::Unavailable), 2);
        assert_eq!(w(3, SendError::Unavailable), 16);
        assert_eq!(w(4_000_000, SendError::Unavailable), MAX_WAIT);
        assert_eq!(w(50, SendError::Unauthorized), MAX_WAIT_REFUSED);
    }
}
