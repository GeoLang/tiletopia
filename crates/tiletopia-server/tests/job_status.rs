mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, token};
use serde_json::Value;
use sqlx::{Connection, SqliteConnection};
use tiletopia_server::{AppState, router};
use tower::ServiceExt;
use uuid::Uuid;

async fn poll_job(state: &Arc<AppState>, bearer: Option<&str>) -> (StatusCode, String) {
    let mut request = Request::builder().uri(format!("/api/v1/jobs/{}", Uuid::new_v4()));
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    let response = router(Arc::clone(state))
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("{status} with a body that is no JSON: {error}"));
    (status, body["error"].as_str().unwrap().to_string())
}

async fn database_of(state: &Arc<AppState>) -> SqliteConnection {
    let path = state.data_dir.join("tiletopia.db");
    SqliteConnection::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_job_that_cannot_be_read_is_answered_with_a_reason() {
    let state = test_state().await;
    let viewer = token("a-viewer", "viewer");

    let (status, reason) = poll_job(&state, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(reason.contains("token"), "{reason}");
    let (status, _) = poll_job(&state, Some(&viewer)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut database = database_of(&state).await;
    for table in ["jobs", "deleted_accounts"] {
        let rename = |from: &str, to: &str| {
            sqlx::AssertSqlSafe(format!("ALTER TABLE {from} RENAME TO {to}"))
        };
        sqlx::query(rename(table, "moved"))
            .execute(&mut database)
            .await
            .unwrap();
        let (status, reason) = poll_job(&state, Some(&viewer)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{table}");
        assert!(reason.contains("database"), "{reason}");
        sqlx::query(rename("moved", table))
            .execute(&mut database)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_database_locked_past_sqlites_wait_is_answered_with_a_reason() {
    let state = test_state().await;
    let viewer = token("a-viewer", "viewer");
    let mut writer = database_of(&state).await;
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut writer)
        .await
        .unwrap();

    let (status, reason) = poll_job(&state, Some(&viewer)).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(reason.contains("database"), "{reason}");
}
