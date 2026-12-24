mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{PLY_FIXTURE, live_tileset_dir, test_state, token};
use tiletopia_server::db::{JobRecord, JobStatus};
use tiletopia_server::{AppState, router};
use tower::ServiceExt;
use uuid::Uuid;

const OWNER: &str = "tilings-owner";
const JOB_DEADLINE: Duration = Duration::from_secs(120);

struct Answer {
    status: StatusCode,
    body: Vec<u8>,
}

async fn send(state: &Arc<AppState>, method: &str, uri: &str, body: Body) -> Answer {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "multipart/form-data; boundary=cut")
        .header(
            "authorization",
            format!("Bearer {}", token(OWNER, "editor")),
        )
        .body(body)
        .unwrap();
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Answer { status, body }
}

async fn get(state: &Arc<AppState>, asset_id: Uuid, path: &str) -> Answer {
    let uri = format!("/api/v1/assets/{asset_id}/{path}");
    send(state, "GET", &uri, Body::empty()).await
}

async fn ended_job(state: &Arc<AppState>, asset_id: Uuid) -> JobRecord {
    let deadline = Instant::now() + JOB_DEADLINE;
    loop {
        let job = state
            .db
            .list_jobs_for_asset(asset_id)
            .await
            .unwrap()
            .remove(0);
        if !matches!(job.status, JobStatus::Queued | JobStatus::Running) {
            return job;
        }
        assert!(Instant::now() < deadline, "{job:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn tiled_cloud(state: &Arc<AppState>) -> Uuid {
    let body = format!(
        "--cut\r\nContent-Disposition: form-data; name=\"crs\"\r\n\r\nEPSG:4978\r\n\
         --cut\r\nContent-Disposition: form-data; name=\"file\"; filename=\"cloud.ply\"\r\n\r\n\
         {PLY_FIXTURE}\r\n--cut--\r\n"
    );
    let uploaded = send(state, "POST", "/api/v1/assets", Body::from(body)).await;
    assert_eq!(uploaded.status, StatusCode::CREATED);
    let asset: serde_json::Value = serde_json::from_slice(&uploaded.body).unwrap();
    let asset_id = asset["id"].as_str().unwrap().parse().unwrap();
    let job = ended_job(state, asset_id).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    asset_id
}

async fn tile_again(state: &Arc<AppState>, asset_id: Uuid) -> JobRecord {
    let uri = format!("/api/v1/assets/{asset_id}/tile");
    let started = send(state, "POST", &uri, Body::empty()).await;
    assert_eq!(started.status, StatusCode::ACCEPTED);
    ended_job(state, asset_id).await
}

fn folder_of_asset(state: &AppState, asset_id: Uuid) -> PathBuf {
    state.data_dir.join("tilings").join(asset_id.to_string())
}

async fn tilings_of(state: &AppState, asset_id: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT id FROM tilings WHERE asset_id = ? ORDER BY id")
        .bind(asset_id.to_string())
        .fetch_all(&state.db.pool)
        .await
        .unwrap()
}

async fn wait_for_one_tiling(state: &AppState, asset_id: Uuid) -> String {
    let deadline = Instant::now() + JOB_DEADLINE;
    loop {
        let mut tilings = tilings_of(state, asset_id).await;
        if tilings.len() == 1 {
            return tilings.remove(0);
        }
        assert!(Instant::now() < deadline, "{tilings:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_re_tile_leaves_the_old_tiles_served() {
    let state = test_state().await;
    let _worker = Arc::clone(&state.job_queue).start().await;
    let asset_id = tiled_cloud(&state).await;
    let before = get(&state, asset_id, "tiles/root.pnts").await;
    assert_eq!(before.status, StatusCode::OK);
    let live = live_tileset_dir(&state, asset_id).await;
    let input = state
        .data_dir
        .join(asset_id.to_string())
        .join("input/cloud.ply");
    std::fs::write(input, "no longer a point cloud").unwrap();

    let job = tile_again(&state, asset_id).await;

    assert_eq!(job.status, JobStatus::Failed);
    assert_eq!(live_tileset_dir(&state, asset_id).await, live);
    let after = get(&state, asset_id, "tiles/root.pnts").await;
    assert_eq!(after.status, StatusCode::OK);
    assert_eq!(after.body, before.body);
    assert_eq!(tilings_of(&state, asset_id).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn re_tiling_switches_while_tiles_are_read_and_removes_the_old_folder() {
    let state = test_state().await;
    let _worker = Arc::clone(&state.job_queue).start().await;
    let asset_id = tiled_cloud(&state).await;
    let first = live_tileset_dir(&state, asset_id).await;
    let is_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (state, is_done) = (Arc::clone(&state), Arc::clone(&is_done));
            tokio::spawn(async move {
                let mut reads = 0;
                while !is_done.load(std::sync::atomic::Ordering::Relaxed) {
                    for path in ["tileset.json", "tiles/root.pnts"] {
                        let answer = get(&state, asset_id, path).await;
                        assert_eq!(answer.status, StatusCode::OK, "{path} after {reads} reads");
                        reads += 1;
                    }
                }
                reads
            })
        })
        .collect();

    let mut newest = String::new();
    for _ in 0..10 {
        let job = tile_again(&state, asset_id).await;
        assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
        newest = job.id.to_string();
        assert!(live_tileset_dir(&state, asset_id).await.ends_with(&newest));
    }
    is_done.store(true, std::sync::atomic::Ordering::Relaxed);
    for reader in readers {
        assert!(reader.await.unwrap() > 0);
    }

    assert_eq!(wait_for_one_tiling(&state, asset_id).await, newest);
    assert!(!first.exists());
    let folders = std::fs::read_dir(folder_of_asset(&state, asset_id)).unwrap();
    assert_eq!(folders.count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_whose_folder_is_removed_first_answers_from_the_new_one() {
    let state = test_state().await;
    let worker = Arc::clone(&state.job_queue).start().await;
    let asset_id = tiled_cloud(&state).await;
    worker.abort();
    let _ = worker.await;
    let mut live = live_tileset_dir(&state, asset_id).await;
    let is_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let readers: Vec<_> = (0..8)
        .map(|_| {
            let (state, is_done) = (Arc::clone(&state), Arc::clone(&is_done));
            tokio::spawn(async move {
                while !is_done.load(std::sync::atomic::Ordering::Relaxed) {
                    let tile = get(&state, asset_id, "tiles/root.pnts").await;
                    assert_eq!(tile.status, StatusCode::OK);
                }
            })
        })
        .collect();

    for _ in 0..500 {
        let tiling_id = Uuid::new_v4().to_string();
        let next = folder_of_asset(&state, asset_id).join(&tiling_id);
        std::fs::create_dir_all(next.join("tiles")).unwrap();
        std::fs::write(next.join("tiles/root.pnts"), "tile").unwrap();
        sqlx::query("UPDATE assets SET tiling_id = ? WHERE id = ?")
            .bind(tiling_id)
            .bind(asset_id.to_string())
            .execute(&state.db.pool)
            .await
            .unwrap();
        std::fs::remove_dir_all(live).unwrap();
        live = next;
    }
    is_done.store(true, std::sync::atomic::Ordering::Relaxed);
    for reader in readers {
        reader.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_the_asset_leaves_no_folder_and_no_row() {
    let state = test_state().await;
    let _worker = Arc::clone(&state.job_queue).start().await;
    let asset_id = tiled_cloud(&state).await;
    // the row is settled just after the job reads done
    let settled = "SELECT is_settled FROM tilings WHERE asset_id = ?";
    let deadline = Instant::now() + JOB_DEADLINE;
    while !sqlx::query_scalar::<_, bool>(settled)
        .bind(asset_id.to_string())
        .fetch_one(&state.db.pool)
        .await
        .unwrap()
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(folder_of_asset(&state, asset_id).exists());

    let uri = format!("/api/v1/assets/{asset_id}");
    let deleted = send(&state, "DELETE", &uri, Body::empty()).await;

    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert!(!folder_of_asset(&state, asset_id).exists());
    assert!(tilings_of(&state, asset_id).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_removes_a_folder_no_asset_names_and_runs_its_job_again() {
    let state = test_state().await;
    let worker = Arc::clone(&state.job_queue).start().await;
    let asset_id = tiled_cloud(&state).await;
    wait_for_one_tiling(&state, asset_id).await;
    let live = live_tileset_dir(&state, asset_id).await;
    worker.abort();
    let _ = worker.await;

    // what a stop between the rename and the write of tiling_id leaves
    let uri = format!("/api/v1/assets/{asset_id}/tile");
    let started = send(&state, "POST", &uri, Body::empty()).await;
    assert_eq!(started.status, StatusCode::ACCEPTED);
    let job: serde_json::Value = serde_json::from_slice(&started.body).unwrap();
    let job_id: Uuid = job["id"].as_str().unwrap().parse().unwrap();
    let now = jiff::Timestamp::now();
    assert!(
        state
            .db
            .start_queued_job(job_id, now)
            .await
            .unwrap()
            .is_some()
    );
    sqlx::query("INSERT INTO tilings (id, asset_id, bytes) VALUES (?, ?, 1)")
        .bind(job_id.to_string())
        .bind(asset_id.to_string())
        .execute(&state.db.pool)
        .await
        .unwrap();
    let left = folder_of_asset(&state, asset_id).join(job_id.to_string());
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("tileset.json"), "{}").unwrap();

    let recovered = state.job_queue.recover_interrupted_jobs().await.unwrap();

    assert_eq!(recovered.requeued, 1);
    assert!(!left.exists());
    assert_eq!(live_tileset_dir(&state, asset_id).await, live);
    assert!(live.exists());
    assert_eq!(tilings_of(&state, asset_id).await.len(), 1);

    let _worker = Arc::clone(&state.job_queue).start().await;
    let job = ended_job(&state, asset_id).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    assert_eq!(live_tileset_dir(&state, asset_id).await, left);
    assert_eq!(
        wait_for_one_tiling(&state, asset_id).await,
        job_id.to_string()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tile_path_stays_in_the_folder_and_names_a_file() {
    let state = test_state().await;
    let _worker = Arc::clone(&state.job_queue).start().await;
    let asset_id = tiled_cloud(&state).await;
    let live = live_tileset_dir(&state, asset_id).await;
    for directory in [live.parent().unwrap(), state.data_dir.as_path()] {
        std::fs::write(directory.join("private.txt"), "private").unwrap();
    }
    let absolute = state.data_dir.join("private.txt");
    let absolute = absolute.to_str().unwrap().replace('/', "%2F");
    for path in [
        "tiles/..%2F..%2Fprivate.txt".to_string(),
        "data/..%2F..%2F..%2F..%2Fprivate.txt".to_string(),
        "mesh-batches/../../private.txt".to_string(),
        "mesh-batches/%2E%2E/%2E%2E/private.txt".to_string(),
        "ifc-pieces/0/..%2F..%2F..%2Fprivate.txt".to_string(),
        "tiles/root.pnts%00".to_string(),
        format!("tiles/{absolute}"),
        format!("mesh-batches/{absolute}"),
    ] {
        let answer = get(&state, asset_id, &path).await;
        assert!(answer.status.is_client_error(), "{path}: {}", answer.status);
        assert_ne!(answer.body, b"private", "{path}");
    }

    let too_long_name = format!("tiles/{}", "a".repeat(300));
    for path in ["tiles/absent.pnts", "tiles/root.pnts/below", &too_long_name] {
        let missing = get(&state, asset_id, path).await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_is_not_found_and_a_tile_that_cannot_be_read_is_a_server_error() {
    use std::os::unix::fs::PermissionsExt;

    let state = test_state().await;
    let _worker = Arc::clone(&state.job_queue).start().await;
    let asset_id = tiled_cloud(&state).await;
    let tiles = live_tileset_dir(&state, asset_id).await.join("tiles");
    std::fs::create_dir(tiles.join("folder")).unwrap();
    let folder = get(&state, asset_id, "tiles/folder").await;
    assert_eq!(folder.status, StatusCode::NOT_FOUND);

    let tile = tiles.join("root.pnts");
    std::fs::set_permissions(&tile, std::fs::Permissions::from_mode(0o000)).unwrap();

    let unreadable = get(&state, asset_id, "tiles/root.pnts").await;
    assert_eq!(unreadable.status, StatusCode::INTERNAL_SERVER_ERROR);
}
