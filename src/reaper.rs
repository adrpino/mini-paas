use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::interval;

use crate::runtime::AppRuntime;

/// Spawns a background task that periodically scans for and terminates idle containers.
pub fn start_reaper(db: PgPool, runtime: Arc<dyn AppRuntime>) {
    tokio::spawn(async move {
        // Run the garbage collection check every 60 seconds
        let mut timer = interval(Duration::from_secs(60));

        loop {
            timer.tick().await;

            // 1. Find all apps that are marked as RUNNING, are allowed to scale to zero,
            // and haven't been accessed in the last 5 minutes.
            let query = r#"
                SELECT id, container_id 
                FROM deployments 
                WHERE status = 'RUNNING' 
                  AND scale_to_zero = TRUE 
                  AND last_accessed_at < NOW() - INTERVAL '5 minutes'
            "#;

            match sqlx::query(query).fetch_all(&db).await {
                Ok(idle_apps) => {
                    for row in idle_apps {
                        let app_id: String = row.get("id");
                        let container_id_opt: Option<String> = row.get("container_id");

                        if let Some(container_id) = container_id_opt {
                            println!(
                                "💤 [REAPER] App {} has been idle for 5 minutes. Putting to sleep...",
                                app_id
                            );

                            // 2. Kill the actual Docker container to free up RAM
                            if let Err(e) = runtime.stop_app(&container_id).await {
                                println!(
                                    "⚠️ [REAPER] Failed to stop container {}: {}",
                                    container_id, e
                                );
                            }

                            // 3. Update the database state so the proxy knows it needs a cold start next time
                            let update_query = "UPDATE deployments SET status = 'SLEEPING', internal_port = NULL WHERE id = $1";
                            if let Err(e) =
                                sqlx::query(update_query).bind(&app_id).execute(&db).await
                            {
                                println!(
                                    "⚠️ [REAPER] Failed to update DB state for app {}: {}",
                                    app_id, e
                                );
                            } else {
                                println!("🪦 [REAPER] App {} successfully put to sleep.", app_id);
                            }
                        }
                    }
                }
                Err(e) => {
                    println!("⚠️ [REAPER] Failed to query idle apps: {}", e);
                }
            }
        }
    });
}
