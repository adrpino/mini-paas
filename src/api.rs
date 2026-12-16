use axum::{
    Json,
    body::Bytes,
    extract::{FromRef, FromRequestParts, Path, State},
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::env::temp_dir;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::spawn;
use tokio::task::spawn_blocking;
use tokio::time::sleep;
use uuid::Uuid;

use crate::archive::secure_extract;
use crate::build::{build_image, new_image_name};
use crate::crypto::{encode_hex, encrypt_secret};
use crate::db::{
    Deployment, claim_subdomain, create_stub_deployment, find_deployment, find_owned_deployment,
};
use crate::error::AppError;
use crate::lifecycle::{
    FailedStart, remove_build_output, remove_unused_versions, start_instance, stop_instance,
};
use crate::runtime::firecracker::{disk_path, disks_dir};
use crate::settings::{AppSettings, SettingsChange, apply_settings};
use crate::state::AppState;
use crate::transmogrifier::{remove_extracted_files, transmogrify_docker_image};

/// Time for the replaced version to finish the requests it already received.
const DRAIN_TIME: Duration = Duration::from_secs(2);

/// How much of a failed version's output the deploy response contains.
const FAILURE_LOG_LINES: usize = 20;

pub struct ApiUser {
    pub user_id: Uuid,
}

impl<S> FromRequestParts<S> for ApiUser
where
    Arc<AppState>: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let auth_header = parts
            .headers
            .get("Authorization")
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "));

        let token = match auth_header {
            Some(t) => t,
            None => {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "Missing or invalid Authorization header",
                )
                    .into_response());
            }
        };

        // Hash the provided token
        let mut hasher = Sha256::new();
        hasher.update(token.as_bytes());
        let hash = encode_hex(&hasher.finalize());

        let app_state = Arc::<AppState>::from_ref(state);

        // Look up the hash in the database
        let record = sqlx::query("SELECT user_id FROM api_keys WHERE key_hash = $1")
            .bind(hash)
            .fetch_optional(&app_state.db)
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response())?;

        match record {
            Some(row) => {
                let uid: Option<Uuid> = row.get("user_id");
                if let Some(uid) = uid {
                    Ok(ApiUser { user_id: uid })
                } else {
                    Err((StatusCode::UNAUTHORIZED, "Invalid API Key state").into_response())
                }
            }
            None => Err((StatusCode::UNAUTHORIZED, "Invalid API Key").into_response()),
        }
    }
}

pub async fn create_app_handler(
    State(state): State<Arc<AppState>>,
    Path(subdomain): Path<String>,
    api_user: ApiUser,
) -> Result<impl IntoResponse, AppError> {
    println!("[API] Received app creation request for: {}", subdomain);

    create_stub_deployment(&state.db, api_user.user_id, &subdomain)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    Ok((StatusCode::CREATED, "App stub created successfully"))
}

pub async fn deploy_handler(
    State(state): State<Arc<AppState>>,
    Path(subdomain): Path<String>,
    api_user: ApiUser,
    body: Bytes, // The raw zip payload
) -> Result<impl IntoResponse, AppError> {
    println!(
        "[API] Received deployment request for subdomain: {}",
        subdomain
    );

    // Claim the subdomain before building, so a rejected deploy can never touch the owner's image
    let claimed = claim_subdomain(&state.db, api_user.user_id, &subdomain)
        .await
        .map_err(|e| AppError(e.to_string()))?;
    if claimed.user_id != Some(api_user.user_id) {
        return Err(AppError(
            "Forbidden: You do not own this subdomain".to_string(),
        ));
    }

    // In its own task, so a client that disconnects does not leave a half-finished deploy behind
    let image_name = spawn(deploy(state, claimed.id, body))
        .await
        .map_err(|e| AppError(format!("Deploy task failed: {e}")))??;

    println!("[API] Deployment successful for {}", subdomain);
    Ok((
        StatusCode::OK,
        format!(
            "Successfully deployed {} as image {}",
            subdomain, image_name
        ),
    ))
}

const ARCHIVE_NAME: &str = "upload.tar.zst";

/// Temporary directory of one deploy. Deleted on drop, so also when a step fails.
struct UploadDir(PathBuf);

impl UploadDir {
    fn create() -> Result<Self, AppError> {
        let dir = Self(temp_dir().join(format!("paas-deploy-{}", Uuid::new_v4())));
        fs::create_dir(&dir.0)
            .map_err(|e| AppError(format!("Failed to create upload directory: {e}")))?;
        Ok(dir)
    }
}

impl Drop for UploadDir {
    fn drop(&mut self) {
        remove_extracted_files(&self.0);
    }
}

/// Builds the uploaded source and replaces the running version with it. Returns the image name.
async fn deploy(
    state: Arc<AppState>,
    deployment_id: String,
    archive: Bytes,
) -> Result<String, AppError> {
    let upload = UploadDir::create()?;
    fs::write(upload.0.join(ARCHIVE_NAME), &archive)
        .map_err(|e| AppError(format!("Failed to save upload: {}", e)))?;
    drop(archive); // up to 50 MB, and builds take minutes

    // Also makes it safe to delete every version but the current one below
    let _turn = state.deploys.lock(&deployment_id).await;
    let image_name = new_image_name(&deployment_id);
    let released = match build(upload, &image_name, state.runtime.boots_from_disk()).await {
        Ok(()) => release(&state, &deployment_id, &image_name).await,
        Err(e) => Err(e),
    };

    // Either the replaced version or the new one that failed
    let cleaned_up = match find_deployment(&state.db, &deployment_id).await {
        Ok(Some(current)) => remove_unused_versions(&deployment_id, &current.image_name).await,
        Ok(None) => remove_build_output(&deployment_id).await,
        Err(e) => Err(AppError(e.to_string())),
    };
    if let Err(e) = cleaned_up {
        println!("⚠️ [API] Failed to clean up after deploying: {}", e.0);
    }
    released.map(|()| image_name)
}

/// Builds the image and microVM disk of a new version, without touching the one in use.
async fn build(upload: UploadDir, image_name: &str, needs_disk: bool) -> Result<(), AppError> {
    // 1. Securely extract
    let (archive_path, source_dir) = (upload.0.join(ARCHIVE_NAME), upload.0.join("source"));
    fs::create_dir(&source_dir)
        .map_err(|e| AppError(format!("Failed to create extract dir: {}", e)))?;
    let target_dir = source_dir.clone();
    spawn_blocking(move || secure_extract(&archive_path, &target_dir))
        .await
        .map_err(|e| AppError(format!("Extract task failed: {e}")))??;

    // 2. Build image via Nixpacks
    build_image(&source_dir, image_name).await?;
    drop(upload);

    // 3. Generate rootless ext4 microVM disk from the built image
    let disk = disk_path(&disks_dir(), image_name);
    match transmogrify_docker_image(image_name, &disk).await {
        Err(e) if needs_disk => Err(e),
        Err(e) => {
            println!("⚠️ [API] Notice: could not generate ext4 disk for {image_name}: {e}");
            Ok(())
        }
        Ok(_) => Ok(()),
    }
}

/// Starts the new version next to the old one. Visitors only move over, and the old one is only
/// stopped, once the new one answers.
async fn release(state: &AppState, deployment_id: &str, image_name: &str) -> Result<(), AppError> {
    let _lock = state.locks.lock(deployment_id).await;
    let current = find_deployment(&state.db, deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))?
        .ok_or_else(|| AppError("The app was deleted while it was being deployed".into()))?;

    let instance = start_instance(state, &current, image_name)
        .await
        .map_err(|failure| describe_failed_start(&current, &failure))?;
    println!("[API] Now serving {image_name} with {}", instance.id);

    if let Some(old_instance) = &current.container_id {
        sleep(DRAIN_TIME).await;
        println!("[API] Stopping old instance {old_instance}");
        if let Err(e) = stop_instance(state, deployment_id, old_instance).await {
            println!("⚠️ [API] Failed to stop old instance {old_instance}: {e}");
        }
    }
    Ok(())
}

/// Pure function: Explains to the owner why the new version was not released.
fn describe_failed_start(current: &Deployment, failure: &FailedStart) -> AppError {
    let mut message = format!("The new version did not start: {}.", failure.error.0);
    if current.status != "PENDING" {
        message.push_str(" The previous version stays in place.");
    }
    message.push_str(&format!(
        "\nApps must listen on the port in the PORT variable. This one may use {} MB of memory and {} seconds to start, which 'paas settings' can change.",
        current.memory_mb(),
        current.start_timeout_secs
    ));
    let logs = failure.logs.as_deref().unwrap_or_default().trim_end();
    if !logs.is_empty() {
        let lines: Vec<_> = logs.lines().collect();
        let recent = &lines[lines.len().saturating_sub(FAILURE_LOG_LINES)..];
        message.push_str(&format!("\n\nIts last output:\n{}", recent.join("\n")));
    }
    AppError(message)
}

async fn owned_deployment(
    state: &AppState,
    user: &ApiUser,
    subdomain: &str,
) -> Result<Deployment, AppError> {
    find_owned_deployment(&state.db, subdomain, user.user_id)
        .await
        .map_err(|e| AppError(e.to_string()))?
        .ok_or_else(|| AppError(format!("You have no app called {subdomain}")))
}

pub async fn show_settings_handler(
    State(state): State<Arc<AppState>>,
    Path(subdomain): Path<String>,
    api_user: ApiUser,
) -> Result<Json<AppSettings>, AppError> {
    let deployment = owned_deployment(&state, &api_user, &subdomain).await?;
    Ok(Json(AppSettings::of(&deployment)))
}

pub async fn change_settings_handler(
    State(state): State<Arc<AppState>>,
    Path(subdomain): Path<String>,
    api_user: ApiUser,
    Json(change): Json<SettingsChange>,
) -> Result<Response, AppError> {
    let deployment = owned_deployment(&state, &api_user, &subdomain).await?;
    match AppSettings::of(&deployment).with(change) {
        Ok(settings) => {
            apply_settings(&state, &deployment.id, settings).await?;
            Ok(Json(settings).into_response())
        }
        Err(message) => Ok((StatusCode::BAD_REQUEST, message).into_response()),
    }
}

#[derive(serde::Deserialize)]
pub struct EnvSyncPayload {
    pub variables: std::collections::HashMap<String, String>,
}

pub async fn env_sync_handler(
    State(state): State<Arc<AppState>>,
    Path(subdomain): Path<String>,
    api_user: ApiUser,
    Json(payload): Json<EnvSyncPayload>,
) -> Result<impl IntoResponse, AppError> {
    println!(
        "[API] Received env sync request for subdomain: {}",
        subdomain
    );

    // 1. Verify ownership and get deployment_id
    let deployment = sqlx::query("SELECT id, user_id FROM deployments WHERE subdomain = $1")
        .bind(&subdomain)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    let dep_row = match deployment {
        Some(d) => {
            let record_user_id: Option<Uuid> = d.get("user_id");
            if record_user_id != Some(api_user.user_id) {
                return Err(AppError(
                    "Forbidden: You do not own this subdomain".to_string(),
                ));
            }
            d
        }
        None => {
            return Err(AppError(format!(
                "Deployment not found: {}. Please run 'paas init' first.",
                subdomain
            )));
        }
    };

    let dep_id: String = dep_row.get("id");

    // 2. Clear existing env vars to perform a full sync
    sqlx::query("DELETE FROM environment_variables WHERE deployment_id = $1")
        .bind(&dep_id)
        .execute(&state.db)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    // 3. Encrypt and Insert new vars
    for (key, value) in payload.variables {
        let (encrypted, nonce) =
            encrypt_secret(&state.master_key, &value).map_err(|e| AppError(e.to_string()))?;

        sqlx::query(
            "INSERT INTO environment_variables (id, deployment_id, key_name, encrypted_value, nonce) VALUES ($1, $2, $3, $4, $5)"
        )
        .bind(Uuid::new_v4())
        .bind(&dep_id)
        .bind(&key)
        .bind(&encrypted)
        .bind(&nonce)
        .execute(&state.db)
        .await
        .map_err(|e| AppError(e.to_string()))?;
    }

    Ok((StatusCode::OK, "Environment variables synced successfully"))
}
