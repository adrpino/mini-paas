use std::sync::Arc;
use std::time::Duration;
use tokio::time::interval;

use crate::db::{
    delete_expired_sessions, find_deployment, get_idle_deployments, set_deployment_sleeping,
};
use crate::error::AppError;
use crate::lifecycle::put_to_sleep;
use crate::state::AppState;

/// Performs a single sweep across the database for idle running deployments and scales them to zero.
/// Returns the number of deployments successfully put to sleep.
pub async fn reap_idle_deployments(
    state: &AppState,
    idle_timeout_minutes: i32,
) -> Result<usize, AppError> {
    let idle_apps = get_idle_deployments(&state.db, idle_timeout_minutes)
        .await
        .map_err(|e| AppError(format!("Failed to query idle deployments: {}", e)))?;

    let mut reaped_count = 0;
    for app_id in idle_apps {
        match sleep_if_idle(state, &app_id, idle_timeout_minutes).await {
            Ok(true) => reaped_count += 1,
            Ok(false) => {}
            // It stays marked as running, so the next sweep tries again
            Err(e) => println!("⚠️ [REAPER] Failed to put {app_id} to sleep: {}", e.0),
        }
    }
    Ok(reaped_count)
}

/// Returns false if the app is no longer idle.
async fn sleep_if_idle(
    state: &AppState,
    app_id: &str,
    idle_timeout_minutes: i32,
) -> Result<bool, AppError> {
    // If taken, it is being started or replaced, which can take minutes. The others need not wait.
    let Some(_lock) = state.locks.try_lock(app_id) else {
        return Ok(false);
    };

    // It may have been visited, stopped or deleted before we got the lock
    let still_idle = get_idle_deployments(&state.db, idle_timeout_minutes)
        .await
        .map_err(|e| AppError(e.to_string()))?
        .iter()
        .any(|id| id == app_id);
    let deployment = find_deployment(&state.db, app_id)
        .await
        .map_err(|e| AppError(e.to_string()))?;
    let Some(deployment) = deployment.filter(|_| still_idle) else {
        return Ok(false);
    };

    if let Some(instance_id) = deployment.container_id {
        println!(
            "💤 [REAPER] Deployment {app_id} (instance: {instance_id}) idle for >{idle_timeout_minutes} mins. Putting to sleep..."
        );
        put_to_sleep(state, app_id, &instance_id).await?;
    } else {
        set_deployment_sleeping(&state.db, app_id)
            .await
            .map_err(|e| AppError(e.to_string()))?;
    }
    Ok(true)
}

/// Spawns a background task that periodically stops idle instances and deletes expired sessions.
pub fn start_reaper(state: Arc<AppState>) {
    tokio::spawn(async move {
        // Run the garbage collection check every 60 seconds
        let mut timer = interval(Duration::from_secs(60));

        loop {
            timer.tick().await;

            if let Err(e) = reap_idle_deployments(&state, 5).await {
                println!("⚠️ [REAPER] Periodic sweep error: {}", e);
            }
            if let Err(e) = delete_expired_sessions(&state.db).await {
                println!("⚠️ [REAPER] Failed to delete expired sessions: {e}");
            }
        }
    });
}
