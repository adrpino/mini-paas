mod common;

use common::{TestApp, TestUser};
use mini_paas::db::delete_expired_sessions;
use mini_paas::runtime::{AppRuntime, mock::LocalMockRuntime};
use reqwest::StatusCode;
use sqlx::{query, query_scalar};

const HOST: &str = "panel-app.localhost";

struct Fixture {
    app: TestApp<LocalMockRuntime>,
    owner: TestUser,
    other: TestUser,
    path: String,
}

impl Fixture {
    /// One running app, its owner, and an unrelated non-admin user.
    async fn new() -> Option<Self> {
        let app = TestApp::start(LocalMockRuntime::new()).await?;
        let owner = app.create_user(false).await;
        let other = app.create_user(false).await;
        let id = app.insert_sleeping_app(Some(&owner), HOST, "img").await;
        assert_eq!(app.visit(HOST).await.status(), StatusCode::OK);
        Some(Self {
            path: format!("/panel/deployments/{id}"),
            app,
            owner,
            other,
        })
    }

    async fn status(&self) -> Option<String> {
        self.app.deployment(HOST).await.map(|d| d.status)
    }

    async fn secret_count(&self) -> i64 {
        query_scalar("SELECT COUNT(*) FROM environment_variables")
            .fetch_one(&self.app.db.pool)
            .await
            .unwrap()
    }

    async fn page(&self, user: &TestUser, path: &str) -> (StatusCode, String) {
        let response = self
            .app
            .get(path)
            .header("Cookie", &user.cookie)
            .send()
            .await
            .unwrap();
        (response.status(), response.text().await.unwrap())
    }
}

#[tokio::test]
async fn test_dashboard_requires_login() {
    let Some(app) = TestApp::start(LocalMockRuntime::new()).await else {
        return;
    };
    let response = app.get("/panel").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], "/panel/login");
}

#[tokio::test]
async fn test_owner_can_manage_app() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    assert!(f.page(&f.owner, "/panel").await.1.contains(HOST));

    let secrets = format!("{}/secrets", f.path);
    f.app
        .submit(&f.owner, &secrets, "key_name=TOKEN&secret_value=x")
        .await;
    assert_eq!(f.secret_count().await, 1);
    assert!(f.page(&f.owner, &secrets).await.1.contains("TOKEN"));

    let stop = format!("{}/stop", f.path);
    assert_eq!(
        f.app.submit(&f.owner, &stop, "").await.status(),
        StatusCode::OK
    );
    assert_eq!(f.status().await.as_deref(), Some("SLEEPING"));
    assert_eq!(f.app.runtime.active_instances_count().await, 0);

    // Deleting an app that is not running must work too
    let delete = format!("{}/delete", f.path);
    assert_eq!(
        f.app.submit(&f.owner, &delete, "").await.status(),
        StatusCode::OK
    );
    assert_eq!(f.status().await, None);
}

#[tokio::test]
async fn test_admin_can_manage_any_app() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let admin = f.app.create_user(true).await;
    assert!(f.page(&admin, "/panel").await.1.contains(HOST));
    f.app
        .submit(&admin, &format!("{}/delete", f.path), "")
        .await;
    assert_eq!(f.status().await, None);
}

#[tokio::test]
async fn test_non_owner_cannot_see_or_change_app() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let secrets = format!("{}/secrets", f.path);
    f.app
        .submit(&f.owner, &secrets, "key_name=TOKEN&secret_value=x")
        .await;
    let secret_id: String = query_scalar("SELECT id::text FROM environment_variables")
        .fetch_one(&f.app.db.pool)
        .await
        .unwrap();

    let (status, dashboard) = f.page(&f.other, "/panel").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!dashboard.contains(HOST));
    assert!(!f.page(&f.other, &secrets).await.0.is_success());
    let logs = f.page(&f.other, &format!("{}/logs", f.path)).await;
    assert!(!logs.0.is_success() && !logs.1.contains("Output of"));

    for (path, form) in [
        (format!("{}/stop", f.path), ""),
        (secrets.clone(), "key_name=INJECTED&secret_value=x"),
        (
            format!("{}/settings", f.path),
            "memory_mb=256&start_timeout_secs=9",
        ),
        (format!("{secrets}/{secret_id}/delete"), ""),
        (format!("{}/delete", f.path), ""),
    ] {
        let response = f.app.submit(&f.other, &path, form).await;
        assert!(
            response.status().is_server_error() || response.status().is_client_error(),
            "{path} returned {}",
            response.status()
        );
    }

    // A secret cannot be deleted through an app the user does own either
    let own_id = f
        .app
        .insert_sleeping_app(Some(&f.other), "other.localhost", "img")
        .await;
    f.app
        .submit(
            &f.other,
            &format!("/panel/deployments/{own_id}/secrets/{secret_id}/delete"),
            "",
        )
        .await;

    assert_eq!(f.status().await.as_deref(), Some("RUNNING"));
    assert_eq!(f.secret_count().await, 1);
    assert_eq!(f.app.runtime.active_instances_count().await, 1);

    let container = f.app.deployment(HOST).await.unwrap().container_id.unwrap();
    f.app.runtime.stop_app(&container).await.unwrap();
}

#[tokio::test]
async fn test_logs_stay_readable_after_the_app_stops() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let logs = format!("{}/logs", f.path);
    let (_, running) = f.page(&f.owner, &logs).await;
    // Apps print what visitors send them, so it must not become HTML
    assert!(running.contains("Output of &#60;mock-"), "{running}");
    assert!(running.contains("Nothing yet."));

    f.app
        .submit(&f.owner, &format!("{}/stop", f.path), "")
        .await;
    let (_, stopped) = f.page(&f.owner, &logs).await;
    assert!(stopped.contains("Not running."));
    assert!(stopped.contains("Output of &#60;mock-"), "{stopped}");

    f.app
        .submit(&f.owner, &format!("{}/delete", f.path), "")
        .await;
    let kept: i64 = query_scalar("SELECT COUNT(*) FROM instance_logs")
        .fetch_one(&f.app.db.pool)
        .await
        .unwrap();
    assert_eq!(kept, 0);
}

#[tokio::test]
async fn test_settings_apply_from_the_next_start() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let path = format!("{}/settings", f.path);
    let (_, page) = f.page(&f.owner, &path).await;
    assert!(page.contains(r#"value="128""#) && page.contains(r#"value="5""#));

    let rejected = f
        .app
        .submit(&f.owner, &path, "memory_mb=1&start_timeout_secs=9")
        .await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let page = rejected.text().await.unwrap();
    assert!(page.contains("Memory must be between"), "{page}");

    // The timeout only matters at the next start, so it is no reason to stop the app
    f.app
        .submit(&f.owner, &path, "memory_mb=128&start_timeout_secs=9")
        .await;
    assert_eq!(f.status().await.as_deref(), Some("RUNNING"));

    f.app
        .submit(&f.owner, &path, "memory_mb=512&start_timeout_secs=9")
        .await;
    let deployment = f.app.deployment(HOST).await.unwrap();
    assert_eq!(deployment.status, "SLEEPING");
    assert_eq!(deployment.memory_limit_mb, Some(512));
    assert_eq!(deployment.start_timeout_secs, 9);
    assert_eq!(f.app.runtime.active_instances_count().await, 0);
}

#[tokio::test]
async fn test_ended_sessions_are_deleted() {
    let Some(app) = TestApp::start(LocalMockRuntime::new()).await else {
        return;
    };
    let sessions = || async {
        query_scalar::<_, i64>("SELECT COUNT(*) FROM tower_sessions.session")
            .fetch_one(&app.db.pool)
            .await
            .unwrap()
    };
    let user = app.create_user(false).await;
    app.create_user(false).await;
    assert_eq!(sessions().await, 2);
    app.submit(&user, "/panel/logout", "").await;
    assert_eq!(sessions().await, 1);

    assert_eq!(delete_expired_sessions(&app.db.pool).await.unwrap(), 0);
    query("UPDATE tower_sessions.session SET expiry_date = NOW() - INTERVAL '1 minute'")
        .execute(&app.db.pool)
        .await
        .unwrap();
    assert_eq!(delete_expired_sessions(&app.db.pool).await.unwrap(), 1);
    assert_eq!(sessions().await, 0);
}
