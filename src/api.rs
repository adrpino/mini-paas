use axum::{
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
use tokio::spawn;
use uuid::Uuid;

use crate::archive::secure_extract;
use crate::build::{build_image, image_name, remove_old_images};
use crate::crypto::{encode_hex, encrypt_secret};
use crate::db::{claim_subdomain, create_stub_deployment, find_deployment};
use crate::error::AppError;
use crate::lifecycle::{remove_build_output, stop_instance};
use crate::runtime::firecracker::{disk_path, disks_dir};
use crate::state::AppState;
use crate::transmogrifier::{remove_extracted_files, transmogrify_docker_image};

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

/// Builds the uploaded source and makes it the version that boots next. Returns the image name.
async fn deploy(
    state: Arc<AppState>,
    deployment_id: String,
    archive: Bytes,
) -> Result<String, AppError> {
    let upload = UploadDir::create()?;
    let archive_path = upload.0.join("upload.tar.zst");
    let source_dir = upload.0.join("source");

    // 1. Save archive to disk
    fs::write(&archive_path, &archive)
        .map_err(|e| AppError(format!("Failed to save upload: {}", e)))?;
    drop(archive); // up to 50 MB, and builds take minutes

    // 2. Securely extract
    fs::create_dir(&source_dir)
        .map_err(|e| AppError(format!("Failed to create extract dir: {}", e)))?;
    secure_extract(&archive_path, &source_dir)?;

    // 3. Build image via Nixpacks
    let image_name = image_name(&deployment_id);
    let built = build_image(&source_dir, &image_name).await;
    drop(upload);

    // 4. Generate rootless ext4 microVM disk from the built image
    let disk = match &built {
        Ok(()) => {
            transmogrify_docker_image(&image_name, &disk_path(&disks_dir(), &image_name)).await
        }
        Err(_) => Ok(0),
    };

    // 5. Switch to the new version, unless the app was deleted in the meantime
    let _lock = state.locks.lock(&deployment_id).await;
    let Some(current) = find_deployment(&state.db, &deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))?
    else {
        remove_build_output(&deployment_id).await?;
        return Err(AppError(
            "The app was deleted while it was being deployed".into(),
        ));
    };
    built?;
    if let Err(e) = disk {
        if state.runtime.boots_from_disk() {
            return Err(e);
        }
        println!(
            "⚠️ [API] Notice: could not generate ext4 disk for {}: {}",
            image_name, e
        );
    }

    // If an old version of the app is running, stop it so the proxy boots the new version on next request
    if let Some(container_id) = current.container_id {
        println!("[API] Stopping old instance {container_id}");
        stop_instance(
            &state.db,
            state.runtime.as_ref(),
            &deployment_id,
            &container_id,
        )
        .await?;
    }

    sqlx::query(
        "UPDATE deployments SET image_name = $1, status = 'SLEEPING', container_id = NULL, address = NULL WHERE id = $2"
    )
    .bind(&image_name)
    .bind(&deployment_id)
    .execute(&state.db).await.map_err(|e| AppError(e.to_string()))?;

    if let Err(e) = remove_old_images(&image_name).await {
        println!("⚠️ [API] {}", e.0);
    }
    Ok(image_name)
}

#[derive(serde::Deserialize)]
pub struct EnvSyncPayload {
    pub variables: std::collections::HashMap<String, String>,
}

pub async fn env_sync_handler(
    State(state): State<Arc<AppState>>,
    Path(subdomain): Path<String>,
    api_user: ApiUser,
    axum::Json(payload): axum::Json<EnvSyncPayload>,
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
