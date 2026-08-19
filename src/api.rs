use axum::{
    body::Bytes,
    extract::{FromRef, FromRequestParts, Path, State},
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

use crate::archive::secure_extract;
use crate::build::build_image;
use crate::crypto::{encode_hex, encrypt_secret};
use crate::db::create_stub_deployment;
use crate::error::AppError;
use crate::runtime::firecracker::sanitize_disk_name;
use crate::state::AppState;
use crate::transmogrifier::transmogrify_docker_image;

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

    let deploy_id = Uuid::new_v4().to_string();
    let base_tmp = PathBuf::from("/tmp").join(&deploy_id);
    let archive_path = base_tmp.with_extension("tar.zst");
    let extract_dir = base_tmp.clone();

    // 1. Save archive to disk
    fs::write(&archive_path, &body)
        .map_err(|e| AppError(format!("Failed to save upload: {}", e)))?;

    // Create the extraction directory
    fs::create_dir_all(&extract_dir)
        .map_err(|e| AppError(format!("Failed to create extract dir: {}", e)))?;

    // 2. Securely extract
    if let Err(e) = secure_extract(&archive_path, &extract_dir) {
        // Cleanup on failure
        let _ = fs::remove_file(&archive_path);
        let _ = fs::remove_dir_all(&extract_dir);
        return Err(e);
    }

    // 3. Build image via Nixpacks
    // Replace dots with underscores because Docker image names cannot contain dots
    let image_name = format!("paas_app_{}", subdomain.replace(".", "_"));

    let build_result = build_image(&extract_dir, &image_name).await;

    // Cleanup local files after build (regardless of success/failure)
    let _ = fs::remove_file(&archive_path);
    let _ = fs::remove_dir_all(&extract_dir);

    build_result?; // Bubble up build error if Nixpacks failed

    // 4. Generate rootless ext4 microVM disk from the built image
    let disks_dir = std::env::var("FIRECRACKER_DISKS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("mini-paas").join("disks"));

    let disk_file_name = format!("{}.ext4", sanitize_disk_name(&image_name));
    let target_disk_path = disks_dir.join(disk_file_name);

    if let Err(e) = transmogrify_docker_image(&image_name, &target_disk_path).await {
        println!(
            "⚠️ [API] Notice: could not generate ext4 disk for {}: {}",
            image_name, e
        );
    } else {
        println!(
            "📦 [API] Transmogrified {} into ext4 microVM disk at {}",
            image_name,
            target_disk_path.display()
        );
    }

    // 5. Update Database
    // Check if a deployment already exists for this subdomain
    let existing =
        sqlx::query("SELECT container_id, user_id FROM deployments WHERE subdomain = $1")
            .bind(&subdomain)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| AppError(e.to_string()))?;

    if let Some(record) = existing {
        let record_user_id: Option<Uuid> = record.get("user_id");
        // Enforce Ownership
        if record_user_id != Some(api_user.user_id) {
            return Err(AppError(
                "Forbidden: You do not own this subdomain".to_string(),
            ));
        }

        let container_id_opt: Option<String> = record.get("container_id");
        // If an old version of the app is running, kill it so the proxy boots the new version on next request
        if let Some(container_id_string) = container_id_opt {
            println!(
                "[API] Stopping old container {} for {}",
                container_id_string, subdomain
            );
            let _ = state.runtime.stop_app(&container_id_string).await;
        }

        // Update the state to SLEEPING
        sqlx::query(
            "UPDATE deployments SET image_name = $1, status = 'SLEEPING', container_id = NULL, internal_port = NULL WHERE subdomain = $2"
        )
        .bind(&image_name)
        .bind(&subdomain)
        .execute(&state.db).await.map_err(|e| AppError(e.to_string()))?;
    } else {
        // Insert a brand new deployment, tying it to the user who deployed it
        sqlx::query(
            "INSERT INTO deployments (id, user_id, subdomain, image_name, status) VALUES ($1, $2, $3, $4, 'SLEEPING')"
        )
        .bind(&deploy_id)
        .bind(api_user.user_id)
        .bind(&subdomain)
        .bind(&image_name)
        .execute(&state.db).await.map_err(|e| AppError(e.to_string()))?;
    }

    println!("[API] Deployment successful for {}", subdomain);
    Ok((
        StatusCode::OK,
        format!(
            "Successfully deployed {} as image {}",
            subdomain, image_name
        ),
    ))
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
