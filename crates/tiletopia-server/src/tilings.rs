use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use sqlx::Row;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::AppState;
use crate::asset_files::files_below;
use crate::db::{Database, parse_uuid};
use crate::element_store;
use crate::ion_upload::remove_dir_if_present;

const TILINGS_DIRECTORY: &str = "tilings";

// a sweep that runs while a repeated job puts its folder back deletes the new tiles
static TILING_FOLDERS: Mutex<()> = Mutex::const_new(());

pub(crate) async fn create_table(db: &Database) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tilings (
            id TEXT PRIMARY KEY,
            asset_id TEXT NOT NULL,
            bytes INTEGER NOT NULL,
            is_settled INTEGER NOT NULL DEFAULT 0 CHECK (is_settled IN (0, 1))
        )",
    )
    .execute(&db.pool)
    .await?;
    Ok(())
}

fn tilings_of_asset(data_dir: &Path, asset_id: Uuid) -> PathBuf {
    data_dir.join(TILINGS_DIRECTORY).join(asset_id.to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveTiling {
    pub id: Uuid,
    pub asset_id: Uuid,
    pub directory: PathBuf,
}

pub async fn live_tiling(
    db: &Database,
    data_dir: &Path,
    asset_id: Uuid,
) -> Result<Option<LiveTiling>, sqlx::Error> {
    let tiling_id: Option<Option<String>> =
        sqlx::query_scalar("SELECT tiling_id FROM assets WHERE id = ?")
            .bind(asset_id.to_string())
            .fetch_optional(&db.pool)
            .await?;
    let Some(tiling_id) = tiling_id.flatten() else {
        return Ok(None);
    };
    let id = parse_uuid(&tiling_id)?;
    Ok(Some(LiveTiling {
        id,
        asset_id,
        directory: tilings_of_asset(data_dir, asset_id).join(id.to_string()),
    }))
}

pub(crate) async fn tiled_assets(db: &Database) -> Result<HashSet<Uuid>, sqlx::Error> {
    let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM assets WHERE tiling_id IS NOT NULL")
        .fetch_all(&db.pool)
        .await?;
    ids.iter().map(|id| parse_uuid(id)).collect()
}

pub(crate) async fn read_live_file(
    state: &AppState,
    asset_id: Uuid,
    path: &Path,
) -> Result<Vec<u8>, StatusCode> {
    let mut failed_read: Option<(Uuid, std::io::Error)> = None;
    loop {
        let tiling = live_tiling(&state.db, &state.data_dir, asset_id)
            .await
            .map_err(|error| {
                tracing::error!("reading the tiling of asset {asset_id} failed: {error}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?
            .ok_or(StatusCode::NOT_FOUND)?;
        if let Some((_, error)) = failed_read.take_if(|(id, _)| *id == tiling.id) {
            if matches!(
                error.kind(),
                ErrorKind::NotFound
                    | ErrorKind::IsADirectory
                    | ErrorKind::NotADirectory
                    | ErrorKind::InvalidFilename
            ) {
                return Err(StatusCode::NOT_FOUND);
            }
            tracing::error!(
                "reading {} of asset {asset_id} failed: {error}",
                path.display()
            );
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        match tokio::fs::read(tiling.directory.join(path)).await {
            Ok(contents) => return Ok(contents),
            // windows answers access denied, not missing, for a file in a folder that is being removed
            Err(error) => failed_read = Some((tiling.id, error)),
        }
    }
}

pub(crate) async fn live_tiling_bytes(db: &Database, asset_id: Uuid) -> Result<u64, sqlx::Error> {
    let bytes: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(tilings.bytes), 0) FROM assets \
         JOIN tilings ON tilings.id = assets.tiling_id WHERE assets.id = ?",
    )
    .bind(asset_id.to_string())
    .fetch_one(&db.pool)
    .await?;
    Ok(bytes as u64)
}

pub(crate) async fn refuse_replaced_tiling(
    db: &Database,
    read: Option<&LiveTiling>,
) -> Result<(), String> {
    let Some(read) = read else {
        return Ok(());
    };
    let is_live: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM assets WHERE id = ? AND tiling_id = ?)")
            .bind(read.asset_id.to_string())
            .bind(read.id.to_string())
            .fetch_one(&db.pool)
            .await
            .map_err(|error| {
                format!(
                    "reading the tiling of asset {} failed: {error}",
                    read.asset_id
                )
            })?;
    if is_live {
        return Ok(());
    }
    Err(format!(
        "asset {} was tiled again while its tiles were read, send the request again",
        read.asset_id
    ))
}

fn tile_bytes(staged: &Path) -> std::io::Result<u64> {
    let store = element_store::store_path(staged);
    Ok(files_below(staged)?
        .iter()
        .filter(|file| file.path != store)
        .map(|file| file.bytes)
        .sum())
}

pub(crate) async fn put_in_place(
    db: &Database,
    data_dir: &Path,
    staged: PathBuf,
    asset_id: Uuid,
    tiling_id: Uuid,
) -> Result<(), String> {
    let asset_tilings = tilings_of_asset(data_dir, asset_id);
    let directory = asset_tilings.join(tiling_id.to_string());
    let measured = staged.clone();
    let bytes = tokio::task::spawn_blocking(move || tile_bytes(&measured))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("could not measure {}: {error}", staged.display()))?;

    let _no_sweep = TILING_FOLDERS.lock().await;
    // a job that a restart interrupted runs again under the same id
    sqlx::query(
        "INSERT INTO tilings (id, asset_id, bytes) VALUES (?, ?, ?) \
         ON CONFLICT (id) DO UPDATE SET bytes = excluded.bytes, is_settled = 0",
    )
    .bind(tiling_id.to_string())
    .bind(asset_id.to_string())
    .bind(bytes as i64)
    .execute(&db.pool)
    .await
    .map_err(|error| format!("recording tiling {tiling_id} failed: {error}"))?;
    remove_dir_if_present(&directory).await?;
    let move_failed =
        |error: std::io::Error| format!("could not create {}: {error}", directory.display());
    tokio::fs::create_dir_all(&asset_tilings)
        .await
        .map_err(move_failed)?;
    tokio::fs::rename(&staged, &directory)
        .await
        .map_err(move_failed)?;
    element_store::move_store(&directory, &data_dir.join(asset_id.to_string()))
}

pub(crate) async fn settle(db: &Database, tiling_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE tilings SET is_settled = 1 WHERE id = ?")
        .bind(tiling_id.to_string())
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub(crate) async fn settle_all(db: &Database) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE tilings SET is_settled = 1")
        .execute(&db.pool)
        .await?;
    Ok(())
}

async fn remove_tiling(
    db: &Database,
    data_dir: &Path,
    tiling_id: Uuid,
    asset_id: Uuid,
) -> Result<(), String> {
    let asset_tilings = tilings_of_asset(data_dir, asset_id);
    remove_dir_if_present(&asset_tilings.join(tiling_id.to_string())).await?;
    match tokio::fs::remove_dir(&asset_tilings).await {
        Err(error)
            if !matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            ) =>
        {
            return Err(format!(
                "removing {} failed: {error}",
                asset_tilings.display()
            ));
        }
        _ => {}
    }
    sqlx::query("DELETE FROM tilings WHERE id = ?")
        .bind(tiling_id.to_string())
        .execute(&db.pool)
        .await
        .map_err(|error| format!("removing the row of tiling {tiling_id} failed: {error}"))?;
    Ok(())
}

async fn replaced_tilings(db: &Database) -> Result<Vec<(Uuid, Uuid)>, sqlx::Error> {
    // a running job reads its base terrain until it ends
    sqlx::query(
        "SELECT id, asset_id FROM tilings WHERE is_settled = 1 AND NOT EXISTS \
         (SELECT 1 FROM assets WHERE assets.id = tilings.asset_id AND assets.tiling_id = tilings.id) \
         AND NOT EXISTS (SELECT 1 FROM jobs WHERE jobs.status = 'running' \
         AND json_extract(jobs.source_options, '$.base_terrain.Asset') = tilings.asset_id)",
    )
    .fetch_all(&db.pool)
    .await?
    .iter()
    .map(|row| {
        Ok((
            parse_uuid(row.try_get("id")?)?,
            parse_uuid(row.try_get("asset_id")?)?,
        ))
    })
    .collect()
}

pub(crate) async fn sweep(db: &Database, data_dir: &Path) {
    let _no_new_folder = TILING_FOLDERS.lock().await;
    let replaced = match replaced_tilings(db).await {
        Ok(replaced) => replaced,
        Err(error) => {
            tracing::error!("reading the replaced tilings failed: {error}");
            return;
        }
    };
    for (tiling_id, asset_id) in replaced {
        if let Err(error) = remove_tiling(db, data_dir, tiling_id, asset_id).await {
            tracing::error!("{error}, the next sweep tries again");
        }
    }
}

#[cfg(test)]
pub(crate) mod seeded {
    use super::*;
    use crate::{Asset, AssetStatus, AssetType};

    pub(crate) fn tiling_in(directory: &Path) -> LiveTiling {
        LiveTiling {
            id: Uuid::new_v4(),
            asset_id: Uuid::new_v4(),
            directory: directory.to_path_buf(),
        }
    }

    pub(crate) async fn database(directory: &Path) -> Database {
        let url = format!("sqlite://{}?mode=rwc", directory.join("test.db").display());
        let db = Database::new(&url).await.unwrap();
        db.migrate().await.unwrap();
        db
    }

    pub(crate) async fn live_tileset_dir(
        db: &Database,
        data_dir: &Path,
        asset_id: Uuid,
    ) -> PathBuf {
        db.create_asset(&Asset {
            id: asset_id,
            name: "tiled".to_string(),
            asset_type: AssetType::PointCloud,
            status: AssetStatus::Tiling,
            created_at: jiff::Timestamp::now(),
            tile_count: 0,
            size_bytes: 0,
            description: String::new(),
            tags: Vec::new(),
            owner_id: None,
            tile_access: crate::asset_tiles::TileAccess::private(),
            converted_from_revit: false,
        })
        .await
        .unwrap();
        next_tileset_dir(db, data_dir, asset_id).await
    }

    pub(crate) async fn next_tileset_dir(
        db: &Database,
        data_dir: &Path,
        asset_id: Uuid,
    ) -> PathBuf {
        let staged = data_dir.join("staged");
        std::fs::create_dir_all(staged.join("tiles")).unwrap();
        let job_id = Uuid::new_v4();
        std::fs::create_dir_all(data_dir.join(asset_id.to_string())).unwrap();
        std::fs::write(
            staged.join("tileset.json"),
            r#"{"asset":{"version":"1.1"}}"#,
        )
        .unwrap();
        std::fs::write(staged.join("tiles/0.glb"), b"tile bytes").unwrap();
        put_in_place(db, data_dir, staged, asset_id, job_id)
            .await
            .unwrap();
        db.record_tiled_asset(asset_id, job_id, 1).await.unwrap();
        settle(db, job_id).await.unwrap();
        live_tiling(db, data_dir, asset_id)
            .await
            .unwrap()
            .unwrap()
            .directory
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn row_count(db: &Database) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM tilings")
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_element_store_moves_to_the_asset_and_is_not_counted_as_tiles() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded::database(dir.path()).await;
        let asset_id = Uuid::new_v4();
        let asset_dir = dir.path().join(asset_id.to_string());
        let staged = dir.path().join("staged");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(element_store::store_path(&staged), "a store").unwrap();

        let tileset_dir = seeded::live_tileset_dir(&db, dir.path(), asset_id).await;

        let store = element_store::store_path(&asset_dir);
        assert_eq!(std::fs::read_to_string(&store).unwrap(), "a store");
        assert!(!element_store::store_path(&tileset_dir).exists());
        let tile_bytes: u64 = files_below(&tileset_dir)
            .unwrap()
            .iter()
            .map(|file| file.bytes)
            .sum();
        assert_eq!(live_tiling_bytes(&db, asset_id).await.unwrap(), tile_bytes);

        seeded::next_tileset_dir(&db, dir.path(), asset_id).await;
        assert!(!store.exists());
    }

    #[tokio::test]
    async fn a_job_that_runs_again_replaces_the_folder_it_left() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded::database(dir.path()).await;
        let (asset_id, job_id) = (Uuid::new_v4(), Uuid::new_v4());
        std::fs::create_dir_all(dir.path().join(asset_id.to_string())).unwrap();
        for name in ["first.glb", "second.glb"] {
            let staged = dir.path().join("staged");
            std::fs::create_dir_all(&staged).unwrap();
            std::fs::write(staged.join(name), name).unwrap();
            put_in_place(&db, dir.path(), staged, asset_id, job_id)
                .await
                .unwrap();
            settle(&db, job_id).await.unwrap();
        }
        let folder = tilings_of_asset(dir.path(), asset_id).join(job_id.to_string());
        let names: Vec<String> = files_below(&folder)
            .unwrap()
            .into_iter()
            .map(|file| file.name)
            .collect();
        assert_eq!(names, ["second.glb"]);
        assert_eq!(row_count(&db).await, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_that_could_not_be_removed_goes_with_the_next_sweep() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let db = seeded::database(dir.path()).await;
        let asset_id = Uuid::new_v4();
        let replaced = seeded::live_tileset_dir(&db, dir.path(), asset_id).await;
        let live = seeded::next_tileset_dir(&db, dir.path(), asset_id).await;
        let set_mode = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(replaced.join("tiles"), permissions).unwrap();
        };

        set_mode(0o555);
        sweep(&db, dir.path()).await;
        assert!(replaced.exists());
        assert_eq!(row_count(&db).await, 2);

        set_mode(0o755);
        sweep(&db, dir.path()).await;
        assert!(!replaced.exists());
        assert!(live.exists());
        assert_eq!(row_count(&db).await, 1);
    }

    #[tokio::test]
    async fn a_sweep_leaves_the_folder_of_a_job_that_has_not_ended() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded::database(dir.path()).await;
        let (asset_id, job_id) = (Uuid::new_v4(), Uuid::new_v4());
        std::fs::create_dir_all(dir.path().join(asset_id.to_string())).unwrap();
        let staged = dir.path().join("staged");
        std::fs::create_dir_all(&staged).unwrap();
        put_in_place(&db, dir.path(), staged, asset_id, job_id)
            .await
            .unwrap();

        sweep(&db, dir.path()).await;
        assert!(tilings_of_asset(dir.path(), asset_id).exists());

        settle(&db, job_id).await.unwrap();
        sweep(&db, dir.path()).await;
        assert!(!tilings_of_asset(dir.path(), asset_id).exists());
        assert_eq!(row_count(&db).await, 0);
    }
}
