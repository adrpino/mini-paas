//! Starting, stopping and deleting apps without leaving anything behind.

use secrecy::ExposeSecret;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::select;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::sleep;

use crate::build::{image_repository, remove_build_cache, remove_images};
use crate::crypto::decrypt_secret;
use crate::db::{
    Deployment, delete_deployment, find_deployment, save_instance_logs, set_deployment_running,
    set_deployment_sleeping,
};
use crate::error::AppError;
use crate::proxy::wait_for_http;
use crate::runtime::firecracker::{disks_dir, remove_disks};
use crate::state::{AppState, Instance};

/// The port apps must listen on, which they are told in `PORT`.
const APP_PORT: u16 = 3000;

const CRASH_CHECK_INTERVAL: Duration = Duration::from_millis(250);

/// One lock per app, held while its instance is started, stopped or replaced. Without it, two of
/// these at once could forget an instance, which would then run forever.
#[derive(Default)]
pub struct AppLocks(Mutex<HashMap<String, Weak<AsyncMutex<()>>>>);

impl AppLocks {
    pub async fn lock(&self, deployment_id: &str) -> OwnedMutexGuard<()> {
        self.get(deployment_id).lock_owned().await
    }

    /// Returns None if the lock is taken.
    pub fn try_lock(&self, deployment_id: &str) -> Option<OwnedMutexGuard<()>> {
        self.get(deployment_id).try_lock_owned().ok()
    }

    fn get(&self, deployment_id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        let existing = locks.get(deployment_id).and_then(Weak::upgrade);
        existing.unwrap_or_else(|| {
            let lock = Arc::default();
            locks.insert(deployment_id.to_string(), Arc::downgrade(&lock));
            lock
        })
    }
}

/// Why an app did not start, and what it printed until then. Its output is for the owner only.
#[derive(Debug)]
pub struct FailedStart {
    pub error: AppError,
    pub logs: Option<String>,
}

/// Starts an image of an app and, once it answers, sends visitors to it. The instance is gone if
/// this fails. An instance that was running before is not touched. The caller must hold the app's
/// lock.
pub async fn start_instance(
    state: &AppState,
    deployment: &Deployment,
    image_name: &str,
) -> Result<Instance, FailedStart> {
    let mut env_vars = fetch_and_decrypt_env_vars(state, &deployment.id).await;
    // Any other value would make the app unreachable
    env_vars.retain(|variable| !variable.starts_with("PORT="));
    env_vars.push(format!("PORT={APP_PORT}"));

    let (id, address) = state
        .runtime
        .start_app(
            image_name,
            &format!("{APP_PORT}/tcp"),
            i64::from(deployment.memory_mb()),
            env_vars,
        )
        .await
        .map_err(|error| FailedStart { error, logs: None })?;
    let instance = Instance { id, address };

    // Until it is in the database, nothing else could ever stop this instance
    if let Err(error) = register_when_ready(state, deployment, image_name, &instance).await {
        let logs = state.runtime.logs(&instance.id).await;
        if let Err(e) = stop_instance(state, &deployment.id, &instance.id).await {
            println!(
                "⚠️ [LIFECYCLE] Failed to stop unresponsive instance {}: {e}",
                instance.id
            );
        }
        return Err(FailedStart { error, logs });
    }
    Ok(instance)
}

async fn register_when_ready(
    state: &AppState,
    deployment: &Deployment,
    image_name: &str,
    instance: &Instance,
) -> Result<(), AppError> {
    let start_timeout = u64::try_from(deployment.start_timeout_secs).unwrap_or_default();
    let ready = wait_for_http(
        &state.http_client,
        instance.address,
        Duration::from_secs(start_timeout),
    );
    let crash = async {
        while state.runtime.is_alive(&instance.id).await {
            sleep(CRASH_CHECK_INTERVAL).await;
        }
    };
    select! {
        result = ready => result?,
        () = crash => return Err(AppError("The app stopped before it answered".to_string())),
    }
    set_deployment_running(&state.db, &deployment.id, image_name, instance)
        .await
        .map_err(|e| AppError(format!("Failed to update deployment state: {e}")))
}

/// Helper: Fetches and decrypts environment variables for a deployment from the database.
async fn fetch_and_decrypt_env_vars(state: &AppState, deployment_id: &str) -> Vec<String> {
    let mut injected_env_vars = Vec::new();
    let encrypted_rows = sqlx::query_as::<_, (String, Vec<u8>, Vec<u8>)>(
        "SELECT key_name, encrypted_value, nonce FROM environment_variables WHERE deployment_id = $1",
    )
    .bind(deployment_id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    for row in encrypted_rows {
        if let Ok(secret) = decrypt_secret(&state.master_key, &row.1, &row.2) {
            injected_env_vars.push(format!("{}={}", row.0, secret.expose_secret()));
        }
    }

    injected_env_vars
}

/// Stops an instance, keeping its last output. The caller must hold the app's lock.
pub async fn stop_instance(
    state: &AppState,
    deployment_id: &str,
    instance_id: &str,
) -> Result<(), AppError> {
    if let Some(logs) = state.runtime.logs(instance_id).await
        && !logs.trim().is_empty()
        && let Err(e) = save_instance_logs(&state.db, deployment_id, &logs).await
    {
        println!("⚠️ [LIFECYCLE] Failed to keep the logs of {instance_id}: {e}");
    }
    state.runtime.stop_app(instance_id).await?;
    let _ = state.stopped.send(instance_id.to_string()); // fails if nobody is connected
    Ok(())
}

/// Stops the running instance of an app, which starts again on its next visit. The caller must hold
/// the app's lock.
pub async fn put_to_sleep(
    state: &AppState,
    deployment_id: &str,
    instance_id: &str,
) -> Result<(), AppError> {
    stop_instance(state, deployment_id, instance_id).await?;
    set_deployment_sleeping(&state.db, deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))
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
        stop_instance(state, deployment_id, instance_id).await?;
    }
    if let Err(e) = remove_build_output(deployment_id).await {
        // An app that was never deployed normally has none, and may not even need Docker
        if deployment
            .image_name
            .starts_with(&image_repository(deployment_id))
        {
            return Err(e);
        }
        println!("⚠️ [LIFECYCLE] {}", e.0);
    }
    delete_deployment(&state.db, deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))
}

/// Deletes the images, build cache and microVM disks that deploying created.
pub async fn remove_build_output(deployment_id: &str) -> Result<(), AppError> {
    remove_disks(&disks_dir(), &image_repository(deployment_id), None)?;
    remove_images(deployment_id, None).await?;
    remove_build_cache(deployment_id).await;
    Ok(())
}

/// Deletes the images and disks of every version of an app except the current one.
pub async fn remove_unused_versions(
    deployment_id: &str,
    current_image: &str,
) -> Result<(), AppError> {
    let repository = image_repository(deployment_id);
    remove_disks(&disks_dir(), &repository, Some(current_image))?;
    remove_images(deployment_id, Some(current_image)).await
}
