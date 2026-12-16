//! Stopping and deleting apps without leaving anything behind.

use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::build::{image_name, remove_image};
use crate::db::{delete_deployment, find_deployment, save_instance_logs};
use crate::error::AppError;
use crate::runtime::AppRuntime;
use crate::runtime::firecracker::{disks_dir, remove_disks};
use crate::state::AppState;

/// One lock per app, held while its instance is started, stopped or replaced. Without it, two of
/// these at once could forget an instance, which would then run forever.
#[derive(Default)]
pub struct AppLocks(Mutex<HashMap<String, Weak<AsyncMutex<()>>>>);

impl AppLocks {
    pub async fn lock(&self, deployment_id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            let existing = locks.get(deployment_id).and_then(Weak::upgrade);
            existing.unwrap_or_else(|| {
                let lock = Arc::default();
                locks.insert(deployment_id.to_string(), Arc::downgrade(&lock));
                lock
            })
        };
        lock.lock_owned().await
    }
}

/// Stops an instance, keeping its last output. The caller must hold the app's lock.
pub async fn stop_instance(
    db: &PgPool,
    runtime: &dyn AppRuntime,
    deployment_id: &str,
    instance_id: &str,
) -> Result<(), AppError> {
    if let Some(logs) = runtime.logs(instance_id).await
        && !logs.trim().is_empty()
        && let Err(e) = save_instance_logs(db, deployment_id, &logs).await
    {
        println!("⚠️ [LIFECYCLE] Failed to keep the logs of {instance_id}: {e}");
    }
    runtime.stop_app(instance_id).await
}

/// Deletes an app and everything it occupies. The database row goes last, so if a step fails the
/// app stays in the dashboard and can be deleted again.
pub async fn delete_app(state: &AppState, deployment_id: &str) -> Result<(), AppError> {
    let _lock = state.locks.lock(deployment_id).await;
    let Some(deployment) = find_deployment(&state.db, deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))?
    else {
        return Ok(());
    };
    if let Some(instance_id) = &deployment.container_id {
        state.runtime.stop_app(instance_id).await?;
    }
    if let Err(e) = remove_build_output(deployment_id).await {
        // An app that was never deployed normally has none, and may not even need Docker
        if deployment.image_name == image_name(deployment_id) {
            return Err(e);
        }
        println!("⚠️ [LIFECYCLE] {}", e.0);
    }
    delete_deployment(&state.db, deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))
}

/// Deletes the image, build cache and microVM disk that deploying created.
pub async fn remove_build_output(deployment_id: &str) -> Result<(), AppError> {
    let image = image_name(deployment_id);
    remove_disks(&disks_dir(), &image)?;
    remove_image(&image).await
}
