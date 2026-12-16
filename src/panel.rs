use askama::Template;
use axum::{
    Form, Router,
    body::Body,
    extract::{FromRequestParts, Path, State},
    http::{StatusCode, request::Parts},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::spawn;
use tower_sessions::Session;

use crate::crypto::{self, encode_hex};
use crate::db::{self, ApiKeyRow, Deployment, EnvVarRow, InstanceLogs};

use crate::error::AppError;
use crate::lifecycle::{delete_app, put_to_sleep};
use crate::settings::{
    AppSettings, MAX_MEMORY_MB, MAX_START_TIMEOUT_SECS, MIN_MEMORY_MB, MIN_START_TIMEOUT_SECS,
    SettingsChange, apply_settings,
};
use crate::state::AppState;

// --- Askama Templates ---

#[derive(Template)]
#[template(path = "login.html")]
struct LoginTemplate<'a> {
    error: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardTemplate {
    deployments: Vec<Deployment>,
}

#[derive(Template)]
#[template(path = "deployment_row.html")]
struct DeploymentRowTemplate {
    dep: Deployment,
}

#[derive(Template)]
#[template(path = "api_keys.html")]
struct ApiKeysTemplate {
    api_keys: Vec<ApiKeyRow>,
    newly_generated_key: Option<String>,
}

#[derive(Template)]
#[template(path = "secrets.html")]
struct SecretsTemplate {
    deployment: Deployment,
    env_vars: Vec<EnvVarRow>,
}

#[derive(Template)]
#[template(path = "logs.html")]
struct LogsTemplate {
    deployment: Deployment,
    /// Output of the running instance.
    current: Option<String>,
    /// Output of the instance that stopped last.
    previous: Option<InstanceLogs>,
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsTemplate {
    deployment: Deployment,
    settings: AppSettings,
    error: Option<String>,
}

// --- Forms ---

#[derive(Deserialize)]
pub struct LoginForm {
    pub email: String,
    pub password: String,
}

#[derive(Deserialize)]
pub struct CreateApiKeyForm {
    pub name: String,
}

#[derive(Deserialize)]
pub struct CreateSecretForm {
    pub key_name: String,
    pub secret_value: String,
}

#[derive(Deserialize)]
pub struct CreateAppForm {
    pub subdomain: String,
}

// --- Auth Extractor (Maily Pattern) ---

#[derive(Debug)]
pub enum AuthError {
    NotLoggedIn,
    SessionError,
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header("Location", "/panel/login")
            .header("HX-Redirect", "/panel/login") // Handle HTMX redirects
            .body(Body::empty())
            .unwrap()
    }
}

pub struct AuthenticatedUser {
    pub user_id: String,
}

impl<S> FromRequestParts<S> for AuthenticatedUser
where
    Arc<AppState>: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let session = Session::from_request_parts(parts, state)
            .await
            .map_err(|_| AuthError::SessionError)?;

        let user_id: String = session
            .get("user_id")
            .await
            .map_err(|_| AuthError::SessionError)?
            .ok_or(AuthError::NotLoggedIn)?;

        Ok(AuthenticatedUser { user_id })
    }
}

/// Fetches a deployment, failing unless the user owns it or is an admin.
async fn authorized_deployment(
    state: &AppState,
    user: &AuthenticatedUser,
    deployment_id: &str,
) -> Result<Deployment, AppError> {
    let user_uuid = uuid::Uuid::parse_str(&user.user_id).map_err(|e| AppError(e.to_string()))?;

    db::get_deployment_for_user(&state.db, deployment_id, user_uuid)
        .await
        .map_err(|e| AppError(e.to_string()))?
        .ok_or_else(|| AppError("Deployment not found".to_string()))
}

// --- Handlers ---

async fn show_login() -> impl IntoResponse {
    Html(LoginTemplate { error: None }.render().unwrap())
}

async fn handle_login(
    State(state): State<Arc<AppState>>,
    session: Session,
    Form(form): Form<LoginForm>,
) -> Result<impl IntoResponse, AppError> {
    // 1. Fetch user by email
    let user_record = db::get_user_by_email(&state.db, &form.email)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    if let Some(user) = user_record {
        // 2. Verify password with Argon2
        use argon2::{Argon2, PasswordHash, PasswordVerifier};

        let parsed_hash = PasswordHash::new(&user.password_hash)
            .map_err(|_| AppError("Invalid hash format in DB".into()))?;

        if Argon2::default()
            .verify_password(form.password.as_bytes(), &parsed_hash)
            .is_ok()
        {
            // Login success! Set session
            session
                .insert("user_id", user.id.to_string())
                .await
                .map_err(|e| AppError(e.to_string()))?;
            return Ok(Redirect::to("/panel").into_response());
        }
    }

    // Login failed
    let html = LoginTemplate {
        error: Some("Invalid email or password"),
    }
    .render()
    .unwrap();
    Ok((StatusCode::UNAUTHORIZED, Html(html)).into_response())
}

async fn handle_logout(session: Session) -> Result<impl IntoResponse, AppError> {
    // Unlike clearing it, this also deletes the session from the database
    session.flush().await.map_err(|e| AppError(e.to_string()))?;
    Ok(Redirect::to("/panel/login"))
}

async fn show_dashboard(
    State(state): State<Arc<AppState>>,
    user: AuthenticatedUser, // Extractor enforces login!
) -> Result<impl IntoResponse, AppError> {
    let user_uuid = uuid::Uuid::parse_str(&user.user_id).map_err(|e| AppError(e.to_string()))?;
    let deployments = db::get_deployments_for_user(&state.db, user_uuid)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    let html = DashboardTemplate { deployments }.render().unwrap();
    Ok(Html(html).into_response())
}

async fn create_app(
    State(state): State<Arc<AppState>>,
    user: AuthenticatedUser,
    Form(form): Form<CreateAppForm>,
) -> Result<impl IntoResponse, AppError> {
    let user_uuid = uuid::Uuid::parse_str(&user.user_id).map_err(|e| AppError(e.to_string()))?;

    db::create_stub_deployment(&state.db, user_uuid, &form.subdomain)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    Ok(Redirect::to("/panel").into_response())
}

async fn stop_deployment(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    user: AuthenticatedUser,
) -> Result<impl IntoResponse, AppError> {
    authorized_deployment(&state, &user, &id).await?;

    // 1. Stop the instance. Looked up once locked, because it may have just been replaced.
    let _lock = state.locks.lock(&id).await;
    let deployment = db::get_deployment_by_id(&state.db, &id)
        .await
        .map_err(|e| AppError(e.to_string()))?;
    if let Some(cid) = deployment.container_id {
        put_to_sleep(&state, &id, &cid).await?;
    }

    // 2. Fetch updated row and render HTMX fragment
    let updated_dep = db::get_deployment_by_id(&state.db, &id)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    let html = DeploymentRowTemplate { dep: updated_dep }.render().unwrap();
    Ok(Html(html).into_response())
}

async fn delete_deployment(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    user: AuthenticatedUser,
) -> Result<impl IntoResponse, AppError> {
    authorized_deployment(&state, &user, &id).await?;

    // In its own task, so closing the page does not leave it half done
    spawn(async move { delete_app(&state, &id).await })
        .await
        .map_err(|e| AppError(format!("Delete task failed: {e}")))??;

    // Return empty 200 OK so HTMX removes the row from the DOM entirely
    Ok((StatusCode::OK, "").into_response())
}

async fn show_logs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    user: AuthenticatedUser,
) -> Result<impl IntoResponse, AppError> {
    let deployment = authorized_deployment(&state, &user, &id).await?;
    let current = match &deployment.container_id {
        Some(instance_id) => state.runtime.logs(instance_id).await,
        None => None,
    };
    let previous = db::get_instance_logs(&state.db, &id)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    let html = LogsTemplate {
        deployment,
        current,
        previous,
    }
    .render()
    .unwrap();
    Ok(Html(html).into_response())
}

async fn show_settings(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    user: AuthenticatedUser,
) -> Result<impl IntoResponse, AppError> {
    let deployment = authorized_deployment(&state, &user, &id).await?;
    let html = SettingsTemplate {
        settings: AppSettings::of(&deployment),
        deployment,
        error: None,
    }
    .render()
    .unwrap();
    Ok(Html(html))
}

async fn change_settings(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    user: AuthenticatedUser,
    Form(change): Form<SettingsChange>,
) -> Result<Response, AppError> {
    let deployment = authorized_deployment(&state, &user, &id).await?;
    let current = AppSettings::of(&deployment);
    match current.with(change) {
        Ok(settings) => {
            apply_settings(&state, &id, settings).await?;
            Ok(Redirect::to("/panel").into_response())
        }
        Err(message) => {
            let html = SettingsTemplate {
                deployment,
                settings: current,
                error: Some(message),
            }
            .render()
            .unwrap();
            Ok((StatusCode::BAD_REQUEST, Html(html)).into_response())
        }
    }
}

// --- API Key Handlers ---

async fn show_api_keys(
    State(state): State<Arc<AppState>>,
    user: AuthenticatedUser,
) -> Result<impl IntoResponse, AppError> {
    let user_uuid = uuid::Uuid::parse_str(&user.user_id).map_err(|e| AppError(e.to_string()))?;

    let api_keys = db::get_api_keys(&state.db, user_uuid)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    let html = ApiKeysTemplate {
        api_keys,
        newly_generated_key: None,
    }
    .render()
    .unwrap();
    Ok(Html(html).into_response())
}

async fn create_api_key(
    State(state): State<Arc<AppState>>,
    user: AuthenticatedUser,
    Form(form): Form<CreateApiKeyForm>,
) -> Result<impl IntoResponse, AppError> {
    let user_uuid = uuid::Uuid::parse_str(&user.user_id).map_err(|e| AppError(e.to_string()))?;

    // Generate a secure random string
    use rand::RngExt;
    use rand::distr::Alphanumeric;

    let raw_key: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(32)
        .map(char::from)
        .collect();

    let prefixed_key = format!("mp_{}", raw_key);

    // Hash it
    let mut hasher = Sha256::new();
    hasher.update(prefixed_key.as_bytes());
    let key_hash = encode_hex(&hasher.finalize());

    // Save hash to DB
    db::create_api_key(&state.db, user_uuid, &form.name, &key_hash)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    // Re-fetch keys
    let api_keys = db::get_api_keys(&state.db, user_uuid)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    // Render template showing the plain-text key exactly once
    let html = ApiKeysTemplate {
        api_keys,
        newly_generated_key: Some(prefixed_key),
    }
    .render()
    .unwrap();
    Ok(Html(html).into_response())
}

async fn revoke_api_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    user: AuthenticatedUser,
) -> Result<impl IntoResponse, AppError> {
    let user_uuid = uuid::Uuid::parse_str(&user.user_id).map_err(|e| AppError(e.to_string()))?;
    let key_uuid = uuid::Uuid::parse_str(&id).map_err(|e| AppError(e.to_string()))?;

    db::delete_api_key(&state.db, key_uuid, user_uuid)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    Ok(Redirect::to("/panel/api-keys").into_response())
}

// --- Secret Handlers ---

async fn show_secrets(
    State(state): State<Arc<AppState>>,
    Path(deployment_id): Path<String>,
    user: AuthenticatedUser,
) -> Result<impl IntoResponse, AppError> {
    let deployment = authorized_deployment(&state, &user, &deployment_id).await?;

    let env_vars = db::get_env_vars(&state.db, &deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    let html = SecretsTemplate {
        deployment,
        env_vars,
    }
    .render()
    .unwrap();
    Ok(Html(html).into_response())
}

async fn create_secret(
    State(state): State<Arc<AppState>>,
    Path(deployment_id): Path<String>,
    user: AuthenticatedUser,
    Form(form): Form<CreateSecretForm>,
) -> Result<impl IntoResponse, AppError> {
    authorized_deployment(&state, &user, &deployment_id).await?;

    // Encrypt the secret before saving
    let (ciphertext, nonce) = crypto::encrypt_secret(&state.master_key, &form.secret_value)?;

    db::add_env_var(
        &state.db,
        &deployment_id,
        &form.key_name,
        &ciphertext,
        &nonce,
    )
    .await
    .map_err(|e| AppError(e.to_string()))?;

    Ok(Redirect::to(&format!("/panel/deployments/{}/secrets", deployment_id)).into_response())
}

async fn delete_secret(
    State(state): State<Arc<AppState>>,
    Path((deployment_id, secret_id)): Path<(String, String)>,
    user: AuthenticatedUser,
) -> Result<impl IntoResponse, AppError> {
    authorized_deployment(&state, &user, &deployment_id).await?;
    let secret_uuid = uuid::Uuid::parse_str(&secret_id).map_err(|e| AppError(e.to_string()))?;

    db::delete_env_var(&state.db, &deployment_id, secret_uuid)
        .await
        .map_err(|e| AppError(e.to_string()))?;

    Ok(Redirect::to(&format!("/panel/deployments/{}/secrets", deployment_id)).into_response())
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(show_dashboard))
        .route("/login", get(show_login).post(handle_login))
        .route("/logout", post(handle_logout))
        .route("/deployments", post(create_app))
        .route("/deployments/{id}/stop", post(stop_deployment))
        .route("/deployments/{id}/delete", post(delete_deployment))
        .route("/deployments/{id}/logs", get(show_logs))
        .route(
            "/deployments/{id}/settings",
            get(show_settings).post(change_settings),
        )
        // New UI routes
        .route("/api-keys", get(show_api_keys).post(create_api_key))
        .route("/api-keys/{id}/delete", post(revoke_api_key))
        .route(
            "/deployments/{deployment_id}/secrets",
            get(show_secrets).post(create_secret),
        )
        .route(
            "/deployments/{deployment_id}/secrets/{secret_id}/delete",
            post(delete_secret),
        )
}
