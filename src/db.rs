use crate::error::AppError;
use crate::settings::AppSettings;
use crate::state::Instance;
use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng},
};
use sqlx::PgPool;
use time::OffsetDateTime;

/// The default admin password and the ones this repository's documentation has used as examples.
const PUBLIC_PASSWORDS: [&str; 3] = ["admin", "supersecretpassword", "secure-password"];

pub async fn run_migrations(pool: &PgPool) -> Result<(), AppError> {
    println!("🔄 Running database migrations...");
    sqlx::migrate!()
        .run(pool)
        .await
        .map_err(|e| AppError(format!("Migration failed: {}", e)))?;
    println!("✅ Migrations complete.");
    Ok(())
}

pub async fn seed_admin(pool: &PgPool) -> Result<(), AppError> {
    let admin_email =
        std::env::var("ADMIN_EMAIL").unwrap_or_else(|_| "admin@example.com".to_string());
    let admin_password = std::env::var("ADMIN_PASSWORD").unwrap_or_else(|_| "admin".to_string());

    let salt = SaltString::generate(&mut OsRng);
    let argon2 = Argon2::default();
    let password_hash = argon2
        .hash_password(admin_password.as_bytes(), &salt)
        .map_err(|e| AppError(format!("Hashing error: {}", e)))?
        .to_string();

    let admin_id = uuid::Uuid::new_v4();

    sqlx::query(
        r#"
        INSERT INTO users (id, email, password_hash, is_admin)
        VALUES ($1, $2, $3, TRUE)
        ON CONFLICT (email) DO UPDATE 
        SET password_hash = EXCLUDED.password_hash;
        "#,
    )
    .bind(admin_id)
    .bind(&admin_email)
    .bind(&password_hash)
    .execute(pool)
    .await
    .map_err(|e| AppError(e.to_string()))?;

    println!("👤 Admin user ensured: {}", admin_email);
    Ok(())
}

/// Finds an admin account whose password is public. Looks at the stored accounts, because changing
/// `ADMIN_EMAIL` leaves the previous admin in place.
pub async fn find_admin_with_public_password(pool: &PgPool) -> Result<Option<String>, AppError> {
    let admins = sqlx::query_as::<_, (String, String)>(
        "SELECT email, password_hash FROM users WHERE is_admin ORDER BY email",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| AppError(e.to_string()))?;

    Ok(admins
        .into_iter()
        .find(|(_, hash)| {
            PasswordHash::new(hash).is_ok_and(|hash| {
                PUBLIC_PASSWORDS.iter().any(|password| {
                    Argon2::default()
                        .verify_password(password.as_bytes(), &hash)
                        .is_ok()
                })
            })
        })
        .map(|(email, _)| email))
}

#[allow(dead_code)]
#[derive(Debug, sqlx::FromRow)]
pub struct Deployment {
    pub id: String,
    pub user_id: Option<uuid::Uuid>,
    pub subdomain: String,
    pub image_name: String,
    pub status: String,
    pub container_id: Option<String>,
    pub address: Option<String>,
    pub memory_limit_mb: Option<i32>,
    pub scale_to_zero: Option<bool>,
    pub last_accessed_at: Option<OffsetDateTime>,
    pub start_timeout_secs: i32,
}

impl Deployment {
    pub fn memory_mb(&self) -> i32 {
        self.memory_limit_mb.unwrap_or(128)
    }
}

#[derive(Debug, sqlx::FromRow)]
pub struct User {
    pub id: uuid::Uuid,
    pub password_hash: String,
}

pub async fn get_user_by_email(pool: &PgPool, email: &str) -> Result<Option<User>, sqlx::Error> {
    sqlx::query_as::<_, User>("SELECT id, password_hash FROM users WHERE email = $1")
        .bind(email)
        .fetch_optional(pool)
        .await
}

/// Lists the deployments a user may manage: their own, or all of them for admins.
pub async fn get_deployments_for_user(
    pool: &PgPool,
    user_id: uuid::Uuid,
) -> Result<Vec<Deployment>, sqlx::Error> {
    sqlx::query_as::<_, Deployment>(
        r#"
        SELECT * FROM deployments
        WHERE user_id = $1 OR EXISTS (SELECT 1 FROM users WHERE id = $1 AND is_admin)
        ORDER BY subdomain ASC
        "#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
}

/// Fetches the deployment of a subdomain only if it belongs to the user.
pub async fn find_owned_deployment(
    pool: &PgPool,
    subdomain: &str,
    user_id: uuid::Uuid,
) -> Result<Option<Deployment>, sqlx::Error> {
    sqlx::query_as("SELECT * FROM deployments WHERE subdomain = $1 AND user_id = $2")
        .bind(subdomain)
        .bind(user_id)
        .fetch_optional(pool)
        .await
}

/// Fetches a deployment only if the user may manage it (owner or admin).
pub async fn get_deployment_for_user(
    pool: &PgPool,
    id: &str,
    user_id: uuid::Uuid,
) -> Result<Option<Deployment>, sqlx::Error> {
    sqlx::query_as::<_, Deployment>(
        r#"
        SELECT * FROM deployments
        WHERE id = $1
          AND (user_id = $2 OR EXISTS (SELECT 1 FROM users WHERE id = $2 AND is_admin))
        "#,
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

/// Registers the subdomain for the user if it is free, and returns whichever deployment holds it.
/// The caller must check `user_id` on the result.
pub async fn claim_subdomain(
    pool: &PgPool,
    user_id: uuid::Uuid,
    subdomain: &str,
) -> Result<Deployment, sqlx::Error> {
    sqlx::query(
        "INSERT INTO deployments (id, user_id, subdomain, image_name, status) VALUES ($1, $2, $3, 'none', 'PENDING') ON CONFLICT (subdomain) DO NOTHING"
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(user_id)
    .bind(subdomain)
    .execute(pool)
    .await?;

    sqlx::query_as::<_, Deployment>("SELECT * FROM deployments WHERE subdomain = $1")
        .bind(subdomain)
        .fetch_one(pool)
        .await
}

pub async fn get_deployment_by_id(pool: &PgPool, id: &str) -> Result<Deployment, sqlx::Error> {
    sqlx::query_as::<_, Deployment>("SELECT * FROM deployments WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
}

/// Like `get_deployment_by_id`, for callers that expect the app may have been deleted.
pub async fn find_deployment(pool: &PgPool, id: &str) -> Result<Option<Deployment>, sqlx::Error> {
    sqlx::query_as::<_, Deployment>("SELECT * FROM deployments WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// Lists running apps that may sleep and had no requests for the given time.
pub async fn get_idle_deployments(
    pool: &PgPool,
    idle_minutes: i32,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        r#"
        SELECT id FROM deployments
        WHERE status = 'RUNNING'
          AND scale_to_zero
          AND last_accessed_at < NOW() - make_interval(mins => $1)
        "#,
    )
    .bind(idle_minutes)
    .fetch_all(pool)
    .await
}

/// Keeps the output of an app's stopped instance, replacing that of the one before.
pub async fn save_instance_logs(
    pool: &PgPool,
    deployment_id: &str,
    content: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        INSERT INTO instance_logs (deployment_id, content) VALUES ($1, $2)
        ON CONFLICT (deployment_id) DO UPDATE
        SET content = EXCLUDED.content, stopped_at = CURRENT_TIMESTAMP
        "#,
    )
    .bind(deployment_id)
    .bind(content)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
pub struct InstanceLogs {
    pub content: String,
    pub stopped_at: OffsetDateTime,
}

pub async fn get_instance_logs(
    pool: &PgPool,
    deployment_id: &str,
) -> Result<Option<InstanceLogs>, sqlx::Error> {
    sqlx::query_as("SELECT content, stopped_at FROM instance_logs WHERE deployment_id = $1")
        .bind(deployment_id)
        .fetch_optional(pool)
        .await
}

/// Deletes dashboard sessions nobody can use anymore. Returns how many there were.
pub async fn delete_expired_sessions(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(r#"DELETE FROM "tower_sessions"."session" WHERE expiry_date < NOW()"#)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Makes an instance the one that visitors reach.
pub async fn set_deployment_running(
    pool: &PgPool,
    id: &str,
    image_name: &str,
    instance: &Instance,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE deployments
        SET status = 'RUNNING', image_name = $1, container_id = $2, address = $3,
            last_accessed_at = CURRENT_TIMESTAMP
        WHERE id = $4
        "#,
    )
    .bind(image_name)
    .bind(&instance.id)
    .bind(instance.address.to_string())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Postpones putting the app to sleep.
pub async fn record_visit(pool: &PgPool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE deployments SET last_accessed_at = CURRENT_TIMESTAMP WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn save_settings(
    pool: &PgPool,
    id: &str,
    settings: AppSettings,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE deployments SET memory_limit_mb = $1, start_timeout_secs = $2 WHERE id = $3",
    )
    .bind(settings.memory_mb)
    .bind(settings.start_timeout_secs)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_deployment_sleeping(pool: &PgPool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE deployments SET status = 'SLEEPING', container_id = NULL, address = NULL WHERE id = $1"
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_deployment(pool: &PgPool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM deployments WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn create_stub_deployment(
    pool: &PgPool,
    user_id: uuid::Uuid,
    subdomain: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO deployments (id, user_id, subdomain, image_name, status) VALUES ($1, $2, $3, 'none', 'PENDING')"
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(user_id)
    .bind(subdomain)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
pub struct ApiKeyRow {
    pub id: uuid::Uuid,
    pub name: String,
    pub created_at: Option<OffsetDateTime>,
}

#[derive(Debug, sqlx::FromRow)]
pub struct EnvVarRow {
    pub id: uuid::Uuid,
    pub key_name: String,
}

// --- API Keys ---

pub async fn get_api_keys(
    pool: &PgPool,
    user_id: uuid::Uuid,
) -> Result<Vec<ApiKeyRow>, sqlx::Error> {
    sqlx::query_as::<_, ApiKeyRow>(
        "SELECT id, name, created_at FROM api_keys WHERE user_id = $1 ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
}

pub async fn create_api_key(
    pool: &PgPool,
    user_id: uuid::Uuid,
    name: &str,
    key_hash: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO api_keys (id, user_id, key_hash, name) VALUES ($1, $2, $3, $4)")
        .bind(uuid::Uuid::new_v4())
        .bind(user_id)
        .bind(key_hash)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_api_key(
    pool: &PgPool,
    id: uuid::Uuid,
    user_id: uuid::Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM api_keys WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

// --- Secrets ---

pub async fn get_env_vars(
    pool: &PgPool,
    deployment_id: &str,
) -> Result<Vec<EnvVarRow>, sqlx::Error> {
    sqlx::query_as::<_, EnvVarRow>(
        "SELECT id, key_name FROM environment_variables WHERE deployment_id = $1 ORDER BY key_name ASC"
    )
    .bind(deployment_id)
    .fetch_all(pool)
    .await
}

pub async fn add_env_var(
    pool: &PgPool,
    deployment_id: &str,
    key_name: &str,
    encrypted_value: &[u8],
    nonce: &[u8],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO environment_variables (id, deployment_id, key_name, encrypted_value, nonce) VALUES ($1, $2, $3, $4, $5)"
    )
    .bind(uuid::Uuid::new_v4())
    .bind(deployment_id)
    .bind(key_name)
    .bind(encrypted_value)
    .bind(nonce)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_env_var(
    pool: &PgPool,
    deployment_id: &str,
    id: uuid::Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM environment_variables WHERE id = $1 AND deployment_id = $2")
        .bind(id)
        .bind(deployment_id)
        .execute(pool)
        .await?;
    Ok(())
}
