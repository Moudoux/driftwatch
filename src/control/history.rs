//! Each machine's CPU, memory and network usage over time: one sample a
//! minute, whether the UI is open or not, kept `DRIFTWATCH_USAGE_HISTORY_DAYS`.
//! Only the machine's own counters are read (`/v1/stats?containers=false`),
//! which doesn't touch Docker.

use std::collections::HashMap;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::json;
use tokio::time::MissedTickBehavior;

use super::App;
use super::api::ApiError;
use super::db::now;
use super::usage;
use crate::model::StatsSample;

pub const INTERVAL: Duration = Duration::from_secs(60);
const PRUNE_EVERY: u32 = 60;
/// Points a graph gets at most; longer ranges are averaged into stretches.
const MAX_POINTS: i64 = 360;

pub fn spawn(app: App) {
    let days = app.cfg.usage_history_days;
    if days == 0 {
        tracing::info!("usage history is off: DRIFTWATCH_USAGE_HISTORY_DAYS=0");
        return;
    }
    tokio::spawn(async move {
        let keep = i64::from(days) * 86_400;
        let mut last: HashMap<String, StatsSample> = HashMap::new();
        let mut tick = tokio::time::interval(INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut n: u32 = 0;
        loop {
            tick.tick().await;
            if n.is_multiple_of(PRUNE_EVERY)
                && let Err(e) = app.db.prune_usage(now() - keep)
            {
                tracing::warn!("couldn't prune the usage history: {e:#}");
            }
            n = n.wrapping_add(1);

            let machines = app.registry.machines().await;
            let samples = futures_util::future::join_all(
                machines
                    .iter()
                    .map(|m| async { (m.id.clone(), m.host_sample().await) }),
            )
            .await;
            last.retain(|id, _| machines.iter().any(|m| &m.id == id));
            for (id, sample) in samples {
                match sample {
                    Ok(s) => {
                        let point = usage::history_point(last.get(&id), &s);
                        if let Err(e) = app.db.insert_usage(&id, &point) {
                            tracing::warn!("couldn't store the usage of {id}: {e:#}");
                        }
                        last.insert(id, s);
                    }
                    // Unreachable: a gap in the graph. The poller logs why.
                    Err(e) => {
                        tracing::debug!("usage history of {id}: {e:#}");
                        last.remove(&id);
                    }
                }
            }
        }
    });
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    /// Seconds back from now.
    range: Option<i64>,
}

/// `GET /api/machines/{id}/history?range=<seconds>`
pub async fn show(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(q): Query<HistoryQuery>,
) -> Result<impl IntoResponse, ApiError> {
    if app.registry.get(&id).await.is_none() {
        return Err(ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "machine not found",
        ));
    }
    let days = i64::from(app.cfg.usage_history_days);
    let range = q.range.unwrap_or(3600).clamp(600, days.max(1) * 86_400);
    let sample = INTERVAL.as_secs() as i64;
    // Whole minutes, so stretches line up from one request to the next.
    let step = ((range / MAX_POINTS).max(sample) + sample - 1) / sample * sample;
    let since = (now() - range) / step * step;
    let points = if days == 0 {
        Vec::new()
    } else {
        app.db.usage(&id, since, step)?
    };
    Ok(Json(json!({
        "keepDays": days,
        "step": step,
        "since": since,
        "points": points,
    })))
}
