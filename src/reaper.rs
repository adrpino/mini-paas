use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::interval;

use crate::error::AppError;
use crate::runtime::AppRuntime;

/// Performs a single sweep across the database for idle running deployments and scales them to zero.
/// Returns the number of deployments successfully put to sleep.
pub async fn reap_idle_deployments(
    db: &PgPool,
    runtime: &dyn AppRuntime,
    idle_timeout_minutes: i64,
) -> Result<usize, AppError> {
    // 1. Find all apps that are marked as RUNNING, are allowed to scale to zero,
    // and haven't been accessed in the configured idle window.
    let query = format!(
        r#"
        SELECT id, container_id 
        FROM deployments 
        WHERE status = 'RUNNING' 
          AND scale_to_zero = TRUE 
          AND last_accessed_at < NOW() - INTERVAL '{} minutes'
        "#,
        idle_timeout_minutes
    );

    let idle_apps = sqlx::query(&query)
        .fetch_all(db)
        .await
        .map_err(|e| AppError(format!("Failed to query idle deployments: {}", e)))?;

    let mut reaped_count = 0;

    for row in idle_apps {
        let app_id: String = row.get("id");
        let container_id_opt: Option<String> = row.get("container_id");

        if let Some(container_id) = container_id_opt {
            println!(
                "💤 [REAPER] Deployment {} (instance: {}) idle for >{} mins. Putting to sleep...",
                app_id, container_id, idle_timeout_minutes
            );

            // 2. Kill the running container or microVM instance
            if let Err(e) = runtime.stop_app(&container_id).await {
                println!(
                    "⚠️ [REAPER] Warning stopping instance {}: {}",
                    container_id, e
                );
            }

            // 3. Update the database state to SLEEPING
            let update_query =
                "UPDATE deployments SET status = 'SLEEPING', internal_port = NULL WHERE id = $1";
            if let Err(e) = sqlx::query(update_query).bind(&app_id).execute(db).await {
                println!(
                    "⚠️ [REAPER] Failed to update DB state for app {}: {}",
                    app_id, e
                );
            } else {
                println!(
                    "🪦 [REAPER] Deployment {} successfully put to sleep.",
                    app_id
                );
                reaped_count += 1;
            }
        }
    }

    Ok(reaped_count)
}

/// Spawns a background task that periodically scans for and terminates idle containers.
pub fn start_reaper(db: PgPool, runtime: Arc<dyn AppRuntime>) {
    tokio::spawn(async move {
        // Run the garbage collection check every 60 seconds
        let mut timer = interval(Duration::from_secs(60));

        loop {
            timer.tick().await;

            if let Err(e) = reap_idle_deployments(&db, runtime.as_ref(), 5).await {
                println!("⚠️ [REAPER] Periodic sweep error: {}", e);
            }
        }
    });
}
