//! Persistent SQLite database for assets, jobs, API keys, webhook subscriptions
//! and scheduled jobs.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteExecutor, SqlitePoolOptions};
use sqlx::{AssertSqlSafe, Row, SqlitePool};
use uuid::Uuid;

use crate::allowed_urls::AllowedUrl;
use crate::api_keys::{ApiKey, KeyGrant, RateLimitTier, Scope};
use crate::asset_tiles::{TileAccess, TileKey};
use crate::audit::{AuditAction, AuditEntry, AuditQuery};
use crate::ion_upload::{IonUpload, MOST_ASSETS_AWAITING_FILES_PER_OWNER};
use crate::organizations::OrgRole;
use crate::photogrammetry::PhotogrammetryPreset;
use crate::rfc3339;
use crate::scheduler::{Outcome, RunOutcome, Schedule, ScheduledAction, ScheduledJob};
use crate::source_options::SourceOptions;
use crate::users::{Organization, User, UserRole};
use crate::webhooks::{WebhookEvent, WebhookSubscription};
use crate::{Asset, AssetStatus, AssetType};
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::TextureCompression;
use tiletopia_core::spatial::GeodeticPosition;

/// Where a model with local coordinates sits on the globe, and which CRS its
/// coordinates are in. The uploader supplies these, the external tiler has its
/// own defaults for whatever is left out.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPlacement {
    pub longitude: Option<f64>,
    pub latitude: Option<f64>,
    pub ellipsoid_height: Option<f64>,
    pub crs: Option<String>,
    pub units: Option<String>,
    pub source_options: SourceOptions,
}

impl ModelPlacement {
    pub fn position(&self) -> Option<GeodeticPosition> {
        let (longitude_degrees, latitude_degrees) = self.longitude.zip(self.latitude)?;
        Some(GeodeticPosition {
            longitude_degrees,
            latitude_degrees,
            ellipsoid_height: self.ellipsoid_height.unwrap_or(0.0),
        })
    }
}

/// Persistent database record for a tiling job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: Uuid,
    pub asset_id: Uuid,
    pub status: JobStatus,
    pub progress: f64,
    pub input_path: String,
    pub output_format: String,
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    pub created_at: Timestamp,
    #[serde(serialize_with = "crate::rfc3339::serialize_optional")]
    pub started_at: Option<Timestamp>,
    #[serde(serialize_with = "crate::rfc3339::serialize_optional")]
    pub completed_at: Option<Timestamp>,
    pub error: Option<String>,
    pub points_processed: u64,
    pub tiles_written: u64,
    #[serde(default)]
    pub placement: ModelPlacement,
    #[serde(default)]
    pub mesh_compression: MeshCompression,
    #[serde(default)]
    pub texture_compression: TextureCompression,
    #[serde(default)]
    pub photogrammetry_preset: PhotogrammetryPreset,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct QueuedJob {
    pub job: JobRecord,
    pub owner_id: Option<String>,
    pub starts: u32,
    pub has_given_way: bool,
}

/// Registry row for one vector tileset: the PMTiles archive manby built,
/// the martin source serving it, and the run that produced it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TilesetRecord {
    pub id: Uuid,
    pub name: String,
    pub status: TilesetStatus,
    /// The `/martin/{source}` id the archive is registered under.
    pub source_id: String,
    /// The archive's key inside the tileset directory.
    pub object_key: String,
    pub original_filename: String,
    /// The layer name inside the archive, passed to manby as `-l`.
    pub layer_name: String,
    /// The manby argv this archive was built with.
    pub argv: Vec<String>,
    /// The built archive's size. 0 until the build succeeds.
    pub size_bytes: u64,
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    pub created_at: Timestamp,
    #[serde(serialize_with = "crate::rfc3339::serialize_optional")]
    pub built_at: Option<Timestamp>,
    /// The tail of manby's stderr when the build failed.
    pub error: Option<String>,
    /// JWT `sub` of the uploader. Never serialized: it is an authz field and
    /// would leak user ids to every reader of the tileset list.
    #[serde(skip_serializing)]
    pub owner_id: String,
    #[serde(skip_serializing)]
    pub tile_key: TileKey,
    /// When the builder claimed this row. Set means a build already started,
    /// which is what keeps the worker from picking one row up twice.
    #[serde(skip_serializing)]
    pub started_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum TilesetStatus {
    Building,
    Ready,
    Failed,
}

/// Persistent record for an annotation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnotationRecord {
    pub id: Uuid,
    pub asset_id: Uuid,
    pub text: String,
    pub longitude: f64,
    pub latitude: f64,
    pub height: f64,
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    pub created_at: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

pub struct DeletedAsset {
    pub change_report_ids: Vec<Uuid>,
    pub base_asset_id_without_versions: Option<Uuid>,
}

pub struct Database {
    pub pool: SqlitePool,
    pub(crate) session_changes: tokio::sync::watch::Sender<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignupOutcome {
    Created,
    Full { max_users: u64 },
    RateLimited { signups_per_hour: u64 },
    AddressRateLimited { signups_per_address_per_hour: u64 },
}

const ASSET_COLUMNS: &str = "id, name, asset_type, status, created_at, tile_count, size_bytes, description, tags, owner_id, public, tile_key, converted_from";

const JOB_COLUMNS: &str = "id, asset_id, status, progress, input_path, output_format, created_at, started_at, completed_at, error, points_processed, tiles_written, longitude, latitude, crs, mesh_compression, texture_compression, units, photogrammetry_preset, ellipsoid_height, source_options";

const TILESET_COLUMNS: &str = "id, name, status, source_id, object_key, original_filename, layer_name, argv, size_bytes, created_at, started_at, built_at, error, owner_id, tile_key";

// cesiumjs asks for world terrain as asset 1 and for world imagery as 2, 3 and 4
const LAST_CESIUM_DEFAULT_LAYER_ION_ID: i64 = 4;

const API_KEY_COLUMNS: &str = "id, name, key_hash, scopes, asset_ids, allowed_urls, tier, is_default, created_by, created_at, modified_at, expires_at, last_used_at";

const WEBHOOK_COLUMNS: &str = "id, url, events, secret, created_by, active, created_at";

const SCHEDULED_JOB_COLUMNS: &str = "id, name, action, schedule, enabled, created_by, created_at, next_run, last_run, last_outcome, last_detail, run_count, consecutive_failures";

const AUDIT_COLUMNS: &str = "id, timestamp, user_id, action, resource_type, resource_id, details, ip_address, org_id, success";

const ION_UPLOAD_COLUMNS: &str =
    "asset_id, access_key, secret_access_key, session_token, expires_at, tiling";

fn enum_to_str<T: Serialize>(val: &T) -> String {
    serde_json::to_string(val)
        .unwrap_or_default()
        .trim_matches('"')
        .to_string()
}

fn parse_datetime(s: &str) -> Timestamp {
    s.parse()
        .unwrap_or_else(|error| panic!("timestamp column holds {s:?}, not RFC 3339: {error}"))
}

fn parse_optional_datetime(s: Option<String>) -> Option<Timestamp> {
    s.map(|s| parse_datetime(&s))
}

async fn write_asset(
    connection: impl SqliteExecutor<'_>,
    asset: &Asset,
) -> Result<(), sqlx::Error> {
    let id = asset.id.to_string();
    let asset_type = enum_to_str(&asset.asset_type);
    let status = enum_to_str(&asset.status);
    let tags = serde_json::to_string(&asset.tags).unwrap_or_else(|_| "[]".into());

    // owner_id is set once at create and deliberately left out here, so an
    // update carrying a stale Asset can never reassign or clear ownership.
    // name and description are left out for a rename during a tiling job
    sqlx::query(
        "UPDATE assets SET asset_type = ?, status = ?, tile_count = ?, size_bytes = ?, tags = ? WHERE id = ?",
    )
    .bind(&asset_type)
    .bind(&status)
    .bind(asset.tile_count as i64)
    .bind(asset.size_bytes as i64)
    .bind(&tags)
    .bind(&id)
    .execute(connection)
    .await?;

    Ok(())
}

async fn write_job(
    connection: impl SqliteExecutor<'_>,
    job: &JobRecord,
) -> Result<(), sqlx::Error> {
    let id = job.id.to_string();
    let asset_id = job.asset_id.to_string();
    let status = enum_to_str(&job.status);
    let started_at = job.started_at.map(rfc3339::format);
    let completed_at = job.completed_at.map(rfc3339::format);

    sqlx::query(
        "UPDATE jobs SET asset_id = ?, status = ?, progress = ?, input_path = ?, output_format = ?, started_at = ?, completed_at = ?, error = ?, points_processed = ?, tiles_written = ? WHERE id = ?",
    )
    .bind(&asset_id)
    .bind(&status)
    .bind(job.progress)
    .bind(&job.input_path)
    .bind(&job.output_format)
    .bind(&started_at)
    .bind(&completed_at)
    .bind(&job.error)
    .bind(job.points_processed as i64)
    .bind(job.tiles_written as i64)
    .bind(&id)
    .execute(connection)
    .await?;

    Ok(())
}

impl Database {
    pub async fn new(url: &str) -> Result<Self, sqlx::Error> {
        // sqlx gives up on a locked file after 5 seconds, and a commit on a busy disk can take longer
        const LONGEST_WAIT_FOR_A_LOCK: Duration = Duration::from_secs(30);
        let options = SqliteConnectOptions::from_str(url)?.busy_timeout(LONGEST_WAIT_FOR_A_LOCK);
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;
        Ok(Self {
            pool,
            session_changes: tokio::sync::watch::Sender::new(()),
        })
    }

    pub async fn migrate(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS assets (
                id TEXT PRIMARY KEY,
                ion_id INTEGER,
                name TEXT NOT NULL,
                asset_type TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL,
                tile_count INTEGER DEFAULT 0,
                size_bytes INTEGER DEFAULT 0,
                description TEXT DEFAULT '',
                attribution TEXT NOT NULL DEFAULT '',
                tags TEXT DEFAULT '[]',
                owner_id TEXT,
                public INTEGER NOT NULL CHECK (public IN (0, 1)),
                tile_key TEXT NOT NULL CHECK (length(tile_key) = 32),
                org_id TEXT,
                tiling_id TEXT,
                converted_from TEXT CHECK (converted_from IN ('revit', 'navisworks', 'dgn'))
            )",
        )
        .execute(&self.pool)
        .await?;

        // assets predates owner_id, so existing databases need it added. sqlite
        // has no ADD COLUMN IF NOT EXISTS; rows created before this stay NULL.
        let has_owner_id =
            sqlx::query("SELECT 1 FROM pragma_table_info('assets') WHERE name = 'owner_id'")
                .fetch_optional(&self.pool)
                .await?
                .is_some();
        if !has_owner_id {
            sqlx::query("ALTER TABLE assets ADD COLUMN owner_id TEXT")
                .execute(&self.pool)
                .await?;
        }

        // assets predates ion_id. sqlite cannot add a column with a UNIQUE
        // constraint, so the index below is what keeps two assets off one number
        let has_ion_id =
            sqlx::query("SELECT 1 FROM pragma_table_info('assets') WHERE name = 'ion_id'")
                .fetch_optional(&self.pool)
                .await?
                .is_some();
        if !has_ion_id {
            sqlx::query("ALTER TABLE assets ADD COLUMN ion_id INTEGER")
                .execute(&self.pool)
                .await?;
        }
        self.number_assets_without_an_ion_id().await?;
        sqlx::query("CREATE UNIQUE INDEX IF NOT EXISTS assets_ion_id ON assets(ion_id)")
            .execute(&self.pool)
            .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ion_id_counter (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                last_ion_id INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        let has_reserved_ion_id_column = sqlx::query(
            "SELECT 1 FROM pragma_table_info('ion_id_counter') WHERE name = 'reserved_ion_id'",
        )
        .fetch_optional(&self.pool)
        .await?
        .is_some();
        if has_reserved_ion_id_column {
            sqlx::query("ALTER TABLE ion_id_counter DROP COLUMN reserved_ion_id")
                .execute(&self.pool)
                .await?;
        }

        sqlx::query("CREATE TABLE IF NOT EXISTS reserved_ion_ids (ion_id INTEGER PRIMARY KEY)")
            .execute(&self.pool)
            .await?;

        // the counter only ever climbs, so deleting an asset does not put its
        // number back in circulation for a client holding a stale link
        sqlx::query(
            "INSERT INTO ion_id_counter (id, last_ion_id)
             VALUES (1, (SELECT MAX(COALESCE(MAX(ion_id), 0), ?) FROM assets))
             ON CONFLICT(id) DO UPDATE SET last_ion_id = MAX(last_ion_id, excluded.last_ion_id)",
        )
        .bind(LAST_CESIUM_DEFAULT_LAYER_ION_ID)
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY,
                asset_id TEXT NOT NULL REFERENCES assets(id),
                status TEXT NOT NULL,
                progress REAL DEFAULT 0.0,
                input_path TEXT NOT NULL,
                output_format TEXT NOT NULL,
                created_at TEXT NOT NULL,
                started_at TEXT,
                completed_at TEXT,
                error TEXT,
                points_processed INTEGER DEFAULT 0,
                tiles_written INTEGER DEFAULT 0,
                longitude REAL,
                latitude REAL,
                crs TEXT,
                mesh_compression TEXT NOT NULL DEFAULT 'none' CHECK (mesh_compression IN ('none', 'meshopt', 'draco', 'quantization')),
                texture_compression TEXT NOT NULL DEFAULT 'none'
                    CHECK (texture_compression IN ('none', 'ktx2')),
                units TEXT,
                photogrammetry_preset TEXT NOT NULL DEFAULT 'default'
                    CHECK (photogrammetry_preset IN ('fast', 'default', 'high_quality')),
                ellipsoid_height REAL,
                source_options TEXT NOT NULL DEFAULT '{}',
                starts INTEGER NOT NULL DEFAULT 0,
                has_given_way INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&self.pool)
        .await?;

        // jobs predates the placement the external tiler takes. same
        // ADD COLUMN dance as assets above; rows written before this stay NULL,
        // which is what "the uploader gave no placement" already means
        for column in [
            "longitude REAL",
            "latitude REAL",
            "crs TEXT",
            "mesh_compression TEXT NOT NULL DEFAULT 'none' CHECK (mesh_compression IN ('none', 'meshopt', 'draco', 'quantization'))",
            "texture_compression TEXT NOT NULL DEFAULT 'none' \
             CHECK (texture_compression IN ('none', 'ktx2'))",
            "units TEXT",
            "photogrammetry_preset TEXT NOT NULL DEFAULT 'default' \
             CHECK (photogrammetry_preset IN ('fast', 'default', 'high_quality'))",
            "ellipsoid_height REAL",
            "source_options TEXT NOT NULL DEFAULT '{}'",
        ] {
            let name = column.split(' ').next().unwrap_or_default();
            let present = sqlx::query("SELECT 1 FROM pragma_table_info('jobs') WHERE name = ?")
                .bind(name)
                .fetch_optional(&self.pool)
                .await?
                .is_some();
            if !present {
                sqlx::query(AssertSqlSafe(format!(
                    "ALTER TABLE jobs ADD COLUMN {column}"
                )))
                .execute(&self.pool)
                .await?;
            }
        }

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS tilesets (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                status TEXT NOT NULL,
                source_id TEXT NOT NULL UNIQUE,
                object_key TEXT NOT NULL,
                original_filename TEXT NOT NULL,
                layer_name TEXT NOT NULL,
                argv TEXT NOT NULL DEFAULT '[]',
                size_bytes INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                started_at TEXT,
                built_at TEXT,
                error TEXT,
                owner_id TEXT NOT NULL,
                tile_key TEXT NOT NULL CHECK (length(tile_key) = 32),
                org_id TEXT
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS api_keys (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                key_hash TEXT NOT NULL UNIQUE,
                scopes TEXT NOT NULL,
                asset_ids TEXT,
                allowed_urls TEXT,
                tier TEXT NOT NULL,
                is_default INTEGER NOT NULL CHECK (is_default IN (0, 1)),
                created_by TEXT NOT NULL,
                created_at TEXT NOT NULL,
                modified_at TEXT NOT NULL,
                expires_at TEXT,
                last_used_at TEXT
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS api_keys_default ON api_keys(created_by) WHERE is_default = 1",
        )
        .execute(&self.pool)
        .await?;
        crate::key_usage::create_table(&self.pool).await?;
        crate::labels::create_tables(&self.pool).await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS webhook_subscriptions (
                id TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                events TEXT NOT NULL DEFAULT '[]',
                secret TEXT NOT NULL,
                created_by TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS scheduled_jobs (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                action TEXT NOT NULL,
                schedule TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                created_by TEXT NOT NULL,
                created_at TEXT NOT NULL,
                next_run TEXT,
                last_run TEXT,
                last_outcome TEXT,
                last_detail TEXT,
                run_count INTEGER NOT NULL DEFAULT 0,
                consecutive_failures INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS users (
                id TEXT PRIMARY KEY,
                email TEXT NOT NULL UNIQUE COLLATE NOCASE,
                name TEXT NOT NULL,
                password_hash TEXT,
                role TEXT NOT NULL DEFAULT 'viewer',
                org_id TEXT,
                org_role TEXT CHECK (org_role IN ('owner', 'member')),
                created_at TEXT NOT NULL,
                last_login TEXT,
                CHECK ((org_id IS NULL) = (org_role IS NULL))
            )",
        )
        .execute(&self.pool)
        .await?;

        // users predates the login lockout, login_locked_until is unix seconds
        for column in [
            "failed_logins INTEGER NOT NULL DEFAULT 0",
            "login_locked_until INTEGER",
            "signup_address TEXT",
        ] {
            let name = column.split(' ').next().unwrap_or_default();
            let present = sqlx::query("SELECT 1 FROM pragma_table_info('users') WHERE name = ?")
                .bind(name)
                .fetch_optional(&self.pool)
                .await?
                .is_some();
            if !present {
                sqlx::query(AssertSqlSafe(format!(
                    "ALTER TABLE users ADD COLUMN {column}"
                )))
                .execute(&self.pool)
                .await?;
            }
        }

        // locked_until and updated_at are unix seconds
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS login_failures (
                user_id TEXT NOT NULL,
                client_address TEXT NOT NULL,
                failures INTEGER NOT NULL DEFAULT 0,
                locked_until INTEGER,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (user_id, client_address)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS organizations (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                created_at TEXT NOT NULL,
                max_storage_bytes INTEGER DEFAULT 10737418240,
                max_assets INTEGER DEFAULT 100,
                sso_required INTEGER NOT NULL DEFAULT 0 CHECK (sso_required IN (0, 1))
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS annotations (
                id TEXT PRIMARY KEY,
                asset_id TEXT NOT NULL REFERENCES assets(id),
                text TEXT NOT NULL,
                longitude REAL NOT NULL,
                latitude REAL NOT NULL,
                height REAL DEFAULT 0,
                created_at TEXT NOT NULL,
                created_by TEXT
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS stories (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                description TEXT DEFAULT '',
                author_id TEXT,
                slides TEXT NOT NULL DEFAULT '[]',
                is_public INTEGER DEFAULT 0,
                share_token TEXT UNIQUE,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS audit_entries (
                id TEXT PRIMARY KEY,
                timestamp TEXT NOT NULL,
                user_id TEXT NOT NULL,
                action TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                resource_id TEXT NOT NULL,
                details TEXT NOT NULL,
                ip_address TEXT,
                org_id TEXT,
                success INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        // both the read route and the retention sweep work on this column
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS audit_entries_timestamp ON audit_entries(timestamp)",
        )
        .execute(&self.pool)
        .await?;

        // expires_at is unix seconds
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ion_uploads (
                asset_id TEXT PRIMARY KEY REFERENCES assets(id),
                access_key TEXT NOT NULL UNIQUE,
                secret_access_key TEXT NOT NULL,
                session_token TEXT NOT NULL,
                expires_at INTEGER NOT NULL,
                tiling TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS asset_versions (
                asset_id TEXT PRIMARY KEY,
                base_asset_id TEXT NOT NULL,
                version_number INTEGER NOT NULL,
                UNIQUE (base_asset_id, version_number)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS change_reports (
                id TEXT PRIMARY KEY,
                from_asset_id TEXT NOT NULL,
                to_asset_id TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL,
                added INTEGER NOT NULL DEFAULT 0,
                removed INTEGER NOT NULL DEFAULT 0,
                changed INTEGER NOT NULL DEFAULT 0,
                unchanged INTEGER NOT NULL DEFAULT 0,
                error TEXT,
                UNIQUE (from_asset_id, to_asset_id)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS bcf_topics (
                base_asset_id TEXT NOT NULL,
                guid TEXT NOT NULL,
                topic TEXT NOT NULL,
                PRIMARY KEY (base_asset_id, guid)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS bcf_projects (
                base_asset_id TEXT PRIMARY KEY,
                project TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS quantity_groupings (
                base_asset_id TEXT NOT NULL,
                grouping_id TEXT NOT NULL,
                grouping TEXT NOT NULL,
                PRIMARY KEY (base_asset_id, grouping_id)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS carbon_factors (
                base_asset_id TEXT PRIMARY KEY,
                factors TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS schedules (
                base_asset_id TEXT PRIMARY KEY,
                file_name TEXT NOT NULL,
                tasks TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS schedule_links (
                base_asset_id TEXT PRIMARY KEY,
                links TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS combined_models (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                owner_id TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS combined_model_members (
                combined_model_id TEXT NOT NULL,
                base_asset_id TEXT NOT NULL,
                position INTEGER NOT NULL,
                PRIMARY KEY (combined_model_id, base_asset_id)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS combined_model_groupings (
                combined_model_id TEXT NOT NULL,
                grouping_id TEXT NOT NULL,
                grouping TEXT NOT NULL,
                PRIMARY KEY (combined_model_id, grouping_id)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS combined_schedules (
                combined_model_id TEXT PRIMARY KEY,
                file_name TEXT NOT NULL,
                tasks TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS combined_schedule_links (
                combined_model_id TEXT PRIMARY KEY,
                links TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS clash_tests (
                base_asset_id TEXT NOT NULL,
                test_id TEXT NOT NULL,
                test TEXT NOT NULL,
                PRIMARY KEY (base_asset_id, test_id)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS clash_runs (
                id TEXT PRIMARY KEY,
                base_asset_id TEXT NOT NULL,
                test_id TEXT NOT NULL,
                first_asset_id TEXT NOT NULL,
                second_asset_id TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL,
                clashes TEXT NOT NULL DEFAULT '[]',
                error TEXT,
                UNIQUE (base_asset_id, test_id, first_asset_id)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS accepted_clashes (
                base_asset_id TEXT NOT NULL,
                test_id TEXT NOT NULL,
                lower_element_id TEXT NOT NULL,
                higher_element_id TEXT NOT NULL,
                PRIMARY KEY (base_asset_id, test_id, lower_element_id, higher_element_id)
            )",
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ids_checks (
                asset_id TEXT PRIMARY KEY,
                ids_file_name TEXT NOT NULL,
                status TEXT NOT NULL,
                checked_at TEXT,
                error TEXT
            )",
        )
        .execute(&self.pool)
        .await?;

        self.create_session_tables().await?;
        self.create_password_link_tables().await?;
        self.create_single_sign_on_tables().await?;
        self.create_organization_tables().await?;
        self.create_request_limit_tables().await?;
        crate::archives::create_table(self).await?;
        crate::asset_exports::create_table(self).await?;
        crate::tilings::create_table(self).await?;

        Ok(())
    }

    /// Gives an ion id to every asset row that has none, so a database written
    /// before ion ids existed answers the Ion API the same as a fresh one.
    async fn number_assets_without_an_ion_id(&self) -> Result<(), sqlx::Error> {
        let unnumbered: Vec<String> =
            sqlx::query_scalar("SELECT id FROM assets WHERE ion_id IS NULL ORDER BY created_at")
                .fetch_all(&self.pool)
                .await?;

        let mut next: i64 =
            sqlx::query_scalar("SELECT MAX(COALESCE(MAX(ion_id), 0), ?) FROM assets")
                .bind(LAST_CESIUM_DEFAULT_LAYER_ION_ID)
                .fetch_one(&self.pool)
                .await?;

        for id in unnumbered {
            next += 1;
            sqlx::query("UPDATE assets SET ion_id = ? WHERE id = ?")
                .bind(next)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }

        Ok(())
    }

    // -- Asset CRUD --

    /// Returns the asset's ion id. Ion asset ids are numbers, so every asset
    /// gets one at creation: a client that read an id off the Ion asset list
    /// has nothing else to ask for the asset by.
    pub async fn create_asset(&self, asset: &Asset) -> Result<i64, sqlx::Error> {
        let id = asset.id.to_string();
        let asset_type = enum_to_str(&asset.asset_type);
        let status = enum_to_str(&asset.status);
        let created_at = rfc3339::format(asset.created_at);
        let tags = serde_json::to_string(&asset.tags).unwrap_or_else(|_| "[]".into());

        // one statement, so two creates at once take different numbers, and the
        // unique index on ion_id refuses a repeat rather than leaving two assets
        // a client cannot tell apart. past a reserved run of ids, the first free id
        // is one above a reserved id
        let ion_id: i64 = sqlx::query_scalar(
            "UPDATE ion_id_counter
             SET last_ion_id = CASE
                 WHEN last_ion_id + 1 NOT IN (SELECT ion_id FROM reserved_ion_ids)
                     THEN last_ion_id + 1
                 ELSE (SELECT MIN(reserved.ion_id + 1) FROM reserved_ion_ids AS reserved
                       WHERE reserved.ion_id > last_ion_id
                         AND reserved.ion_id + 1 NOT IN (SELECT ion_id FROM reserved_ion_ids))
             END
             WHERE id = 1 RETURNING last_ion_id",
        )
        .fetch_one(&self.pool)
        .await?;

        sqlx::query(
            "INSERT INTO assets (id, ion_id, name, asset_type, status, created_at, tile_count, size_bytes, description, tags, owner_id, public, tile_key)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(ion_id)
        .bind(&asset.name)
        .bind(&asset_type)
        .bind(&status)
        .bind(&created_at)
        .bind(asset.tile_count as i64)
        .bind(asset.size_bytes as i64)
        .bind(&asset.description)
        .bind(&tags)
        .bind(&asset.owner_id)
        .bind(asset.tile_access.public)
        .bind(asset.tile_access.tile_key.as_str())
        .execute(&self.pool)
        .await?;

        Ok(ion_id)
    }

    pub async fn set_asset_public(&self, id: Uuid, public: bool) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE assets SET public = ? WHERE id = ?")
            .bind(public)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_tile_key(&self, id: Uuid, tile_key: &TileKey) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE assets SET tile_key = ? WHERE id = ?")
            .bind(tile_key.as_str())
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_reserved_ion_ids(&self, ion_ids: &[i64]) -> Result<(), sqlx::Error> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("DELETE FROM reserved_ion_ids")
            .execute(&mut *transaction)
            .await?;
        for ion_id in ion_ids {
            sqlx::query("INSERT INTO reserved_ion_ids (ion_id) VALUES (?)")
                .bind(ion_id)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await
    }

    pub async fn get_asset(&self, id: Uuid) -> Result<Option<Asset>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {ASSET_COLUMNS} FROM assets WHERE id = ?"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_asset(&r)))
    }

    pub async fn get_asset_with_ion_id(
        &self,
        id: Uuid,
    ) -> Result<Option<(Asset, i64)>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {ASSET_COLUMNS}, ion_id FROM assets WHERE id = ?"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| (row_to_asset(&r), r.get("ion_id"))))
    }

    pub async fn get_asset_by_ion_id(
        &self,
        ion_id: i64,
    ) -> Result<Option<(Asset, i64)>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {ASSET_COLUMNS}, ion_id FROM assets WHERE ion_id = ?"
        )))
        .bind(ion_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| (row_to_asset(&r), r.get("ion_id"))))
    }

    pub async fn list_assets(&self) -> Result<Vec<Asset>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {ASSET_COLUMNS} FROM assets ORDER BY created_at DESC"
        )))
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_asset).collect())
    }

    pub async fn list_assets_with_ion_ids(&self) -> Result<Vec<(Asset, i64)>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {ASSET_COLUMNS}, ion_id FROM assets ORDER BY created_at DESC"
        )))
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|r| (row_to_asset(r), r.get("ion_id")))
            .collect())
    }

    pub async fn update_asset(&self, asset: &Asset) -> Result<(), sqlx::Error> {
        write_asset(&self.pool, asset).await
    }

    pub(crate) async fn set_asset_size(
        &self,
        id: Uuid,
        size_bytes: u64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE assets SET size_bytes = ? WHERE id = ?")
            .bind(size_bytes as i64)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn record_tiled_asset(
        &self,
        id: Uuid,
        job_id: Uuid,
        tiles_written: u64,
    ) -> Result<(), sqlx::Error> {
        // imagery jobs have no tilings row
        sqlx::query(
            "UPDATE assets SET status = ?, tile_count = ?, \
             tiling_id = COALESCE((SELECT id FROM tilings WHERE id = ?), tiling_id) WHERE id = ?",
        )
        .bind(enum_to_str(&AssetStatus::Ready))
        .bind(tiles_written as i64)
        .bind(job_id.to_string())
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_asset(&self, id: Uuid) -> Result<DeletedAsset, sqlx::Error> {
        // sqlite answers a deferred transaction's first write with SQLITE_BUSY while another connection writes, without waiting
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let change_report_ids: Vec<String> = sqlx::query_scalar(
            "DELETE FROM change_reports WHERE from_asset_id = ?1 OR to_asset_id = ?1 RETURNING id",
        )
        .bind(id.to_string())
        .fetch_all(&mut *transaction)
        .await?;
        // assets with no re-upload have no version row
        let base_asset_id: String = sqlx::query_scalar(
            "DELETE FROM asset_versions WHERE asset_id = ? RETURNING base_asset_id",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *transaction)
        .await?
        .unwrap_or_else(|| id.to_string());
        let remaining_versions: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM asset_versions WHERE base_asset_id = ?")
                .bind(&base_asset_id)
                .fetch_one(&mut *transaction)
                .await?;
        if remaining_versions == 0 {
            for statement in [
                "DELETE FROM bcf_topics WHERE base_asset_id = ?",
                "DELETE FROM bcf_projects WHERE base_asset_id = ?",
                "DELETE FROM quantity_groupings WHERE base_asset_id = ?",
                "DELETE FROM carbon_factors WHERE base_asset_id = ?",
                "DELETE FROM schedules WHERE base_asset_id = ?",
                "DELETE FROM schedule_links WHERE base_asset_id = ?",
                "DELETE FROM clash_tests WHERE base_asset_id = ?",
                "DELETE FROM accepted_clashes WHERE base_asset_id = ?",
                "DELETE FROM combined_model_members WHERE base_asset_id = ?",
            ] {
                sqlx::query(statement)
                    .bind(&base_asset_id)
                    .execute(&mut *transaction)
                    .await?;
            }
            for statement in [
                "DELETE FROM combined_models \
                 WHERE id NOT IN (SELECT combined_model_id FROM combined_model_members)",
                "DELETE FROM combined_model_groupings \
                 WHERE combined_model_id NOT IN (SELECT id FROM combined_models)",
                "DELETE FROM combined_schedules \
                 WHERE combined_model_id NOT IN (SELECT id FROM combined_models)",
                "DELETE FROM combined_schedule_links \
                 WHERE combined_model_id NOT IN (SELECT id FROM combined_models)",
            ] {
                sqlx::query(statement).execute(&mut *transaction).await?;
            }
        }
        for statement in [
            "DELETE FROM clash_runs WHERE ? IN (first_asset_id, second_asset_id)",
            "DELETE FROM ids_checks WHERE asset_id = ?",
            "DELETE FROM asset_exports WHERE asset_id = ?",
            "DELETE FROM annotations WHERE asset_id = ?",
            "DELETE FROM asset_labels WHERE asset_id = ?",
            "DELETE FROM jobs WHERE asset_id = ?",
            "DELETE FROM ion_uploads WHERE asset_id = ?",
            "DELETE FROM assets WHERE id = ?",
        ] {
            sqlx::query(statement)
                .bind(id.to_string())
                .execute(&mut *transaction)
                .await?;
        }
        let deleted = DeletedAsset {
            change_report_ids: change_report_ids
                .iter()
                .map(|report_id| parse_uuid(report_id))
                .collect::<Result<_, _>>()?,
            base_asset_id_without_versions: (remaining_versions == 0)
                .then(|| parse_uuid(&base_asset_id))
                .transpose()?,
        };
        transaction.commit().await?;
        Ok(deleted)
    }

    // -- Job CRUD --

    pub async fn create_job(&self, job: &JobRecord) -> Result<(), sqlx::Error> {
        let id = job.id.to_string();
        let asset_id = job.asset_id.to_string();
        let status = enum_to_str(&job.status);
        let created_at = rfc3339::format(job.created_at);
        let started_at = job.started_at.map(rfc3339::format);
        let completed_at = job.completed_at.map(rfc3339::format);

        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO jobs ({JOB_COLUMNS})
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )))
        .bind(&id)
        .bind(&asset_id)
        .bind(&status)
        .bind(job.progress)
        .bind(&job.input_path)
        .bind(&job.output_format)
        .bind(&created_at)
        .bind(&started_at)
        .bind(&completed_at)
        .bind(&job.error)
        .bind(job.points_processed as i64)
        .bind(job.tiles_written as i64)
        .bind(job.placement.longitude)
        .bind(job.placement.latitude)
        .bind(&job.placement.crs)
        .bind(enum_to_str(&job.mesh_compression))
        .bind(enum_to_str(&job.texture_compression))
        .bind(&job.placement.units)
        .bind(enum_to_str(&job.photogrammetry_preset))
        .bind(job.placement.ellipsoid_height)
        .bind(to_json(&job.placement.source_options))
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn get_job(&self, id: Uuid) -> Result<Option<JobRecord>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE id = ?"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_job(&r)))
    }

    pub async fn list_jobs_for_asset(&self, asset_id: Uuid) -> Result<Vec<JobRecord>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE asset_id = ? ORDER BY created_at DESC"
        )))
        .bind(asset_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_job).collect())
    }

    pub async fn update_job(&self, job: &JobRecord) -> Result<(), sqlx::Error> {
        write_job(&self.pool, job).await
    }

    pub async fn update_asset_and_job(
        &self,
        asset: &Asset,
        job: &JobRecord,
    ) -> Result<(), sqlx::Error> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        write_asset(&mut *transaction, asset).await?;
        write_job(&mut *transaction, job).await?;
        transaction.commit().await
    }

    pub async fn record_conversion(
        &self,
        job: &JobRecord,
        converted_from: crate::converted_models::ConvertedFrom,
    ) -> Result<(), sqlx::Error> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("UPDATE assets SET converted_from = ? WHERE id = ?")
            .bind(converted_from)
            .bind(job.asset_id.to_string())
            .execute(&mut *transaction)
            .await?;
        write_job(&mut *transaction, job).await?;
        transaction.commit().await
    }

    pub async fn queued_jobs(&self) -> Result<Vec<QueuedJob>, sqlx::Error> {
        self.jobs_with_owners(JobStatus::Queued).await
    }

    pub async fn running_jobs(&self) -> Result<Vec<QueuedJob>, sqlx::Error> {
        self.jobs_with_owners(JobStatus::Running).await
    }

    async fn jobs_with_owners(&self, status: JobStatus) -> Result<Vec<QueuedJob>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS}, starts, has_given_way, \
             (SELECT owner_id FROM assets WHERE assets.id = jobs.asset_id) AS owner_id \
             FROM jobs WHERE status = ? ORDER BY created_at, rowid"
        )))
        .bind(enum_to_str(&status))
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|row| QueuedJob {
                job: row_to_job(row),
                owner_id: row.get("owner_id"),
                starts: row.get("starts"),
                has_given_way: row.get("has_given_way"),
            })
            .collect())
    }

    pub async fn start_queued_job(
        &self,
        id: Uuid,
        started_at: Timestamp,
    ) -> Result<Option<JobRecord>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "UPDATE jobs SET status = 'running', progress = 0, started_at = ?, starts = starts + 1 \
             WHERE id = ? AND status = 'queued' RETURNING {JOB_COLUMNS}"
        )))
        .bind(rfc3339::format(started_at))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_job(&r)))
    }

    pub async fn requeue_running_job(&self, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE jobs SET status = 'queued', progress = 0, started_at = NULL \
             WHERE id = ? AND status = 'running'",
        )
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn requeue_downloaded_job(&self, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE jobs SET status = 'queued', progress = 1, started_at = NULL, starts = starts - 1 \
             WHERE id = ? AND status = 'running'",
        )
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn requeue_job_that_gave_way(&self, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE jobs SET status = 'queued', progress = 0, started_at = NULL, \
             starts = starts - 1, has_given_way = 1 \
             WHERE id = ? AND status = 'running'",
        )
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn requeue_op_as_tiling(
        &self,
        id: Uuid,
        input_path: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE jobs SET status = 'queued', progress = 0, started_at = NULL, \
             starts = starts - 1, output_format = '3dtiles', input_path = ? \
             WHERE id = ? AND status = 'running'",
        )
        .bind(input_path)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn cancel_queued_job(&self, id: Uuid) -> Result<Option<JobRecord>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "UPDATE jobs SET status = 'cancelled' \
             WHERE id = ? AND status = 'queued' RETURNING {JOB_COLUMNS}"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_job(&r)))
    }

    pub async fn set_running_job_progress(
        &self,
        id: Uuid,
        progress: f64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE jobs SET progress = ? WHERE id = ? AND status = 'running'")
            .bind(progress)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    // -- Tileset registry --

    pub async fn create_tileset(&self, tileset: &TilesetRecord) -> Result<(), sqlx::Error> {
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO tilesets ({TILESET_COLUMNS})
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )))
        .bind(tileset.id.to_string())
        .bind(&tileset.name)
        .bind(enum_to_str(&tileset.status))
        .bind(&tileset.source_id)
        .bind(&tileset.object_key)
        .bind(&tileset.original_filename)
        .bind(&tileset.layer_name)
        .bind(serde_json::to_string(&tileset.argv).unwrap_or_else(|_| "[]".into()))
        .bind(tileset.size_bytes as i64)
        .bind(rfc3339::format(tileset.created_at))
        .bind(tileset.started_at.map(rfc3339::format))
        .bind(tileset.built_at.map(rfc3339::format))
        .bind(&tileset.error)
        .bind(&tileset.owner_id)
        .bind(tileset.tile_key.as_str())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn get_tileset(&self, id: Uuid) -> Result<Option<TilesetRecord>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {TILESET_COLUMNS} FROM tilesets WHERE id = ?"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_tileset(&r)))
    }

    pub async fn tileset_of_source(
        &self,
        source_id: &str,
    ) -> Result<Option<TilesetRecord>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {TILESET_COLUMNS} FROM tilesets WHERE source_id = ?"
        )))
        .bind(source_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_tileset(&r)))
    }

    pub async fn list_tilesets(&self) -> Result<Vec<TilesetRecord>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {TILESET_COLUMNS} FROM tilesets ORDER BY created_at DESC"
        )))
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_tileset).collect())
    }

    /// Every archive that finished building, which is what a restart
    /// re-registers with the martin backend.
    pub async fn list_ready_tilesets(&self) -> Result<Vec<TilesetRecord>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {TILESET_COLUMNS} FROM tilesets WHERE status = 'ready' ORDER BY created_at"
        )))
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_tileset).collect())
    }

    /// Mark the oldest unclaimed build as started and hand it back. The claim
    /// and the read are one statement, so two workers cannot take one row.
    pub async fn claim_tileset_build(&self) -> Result<Option<TilesetRecord>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "UPDATE tilesets SET started_at = ?
             WHERE id = (
                 SELECT id FROM tilesets
                 WHERE status = 'building' AND started_at IS NULL
                 ORDER BY created_at LIMIT 1
             )
             RETURNING {TILESET_COLUMNS}"
        )))
        .bind(rfc3339::format(Timestamp::now()))
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_tileset(&r)))
    }

    /// Put every build that was running when the server stopped back in the
    /// queue. The uploaded input is still on disk until a build reaches a
    /// terminal state, so the retry has something to read.
    pub async fn requeue_claimed_tileset_builds(&self) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE tilesets SET started_at = NULL WHERE status = 'building' AND started_at IS NOT NULL",
        )
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    /// Write back the build's outcome, reporting whether the row was still
    /// there. Identity and build parameters are set once at creation and left
    /// out here, so they cannot drift from the archive the row names.
    pub async fn finish_tileset(&self, tileset: &TilesetRecord) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE tilesets SET status = ?, size_bytes = ?, built_at = ?, error = ? WHERE id = ?",
        )
        .bind(enum_to_str(&tileset.status))
        .bind(tileset.size_bytes as i64)
        .bind(tileset.built_at.map(rfc3339::format))
        .bind(&tileset.error)
        .bind(tileset.id.to_string())
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    pub async fn delete_tileset(&self, id: Uuid) -> Result<u64, sqlx::Error> {
        let result = sqlx::query("DELETE FROM tilesets WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected())
    }

    // -- API Key management --

    pub async fn create_api_key(&self, key: &ApiKey) -> Result<(), sqlx::Error> {
        // an account has one default key, so a second insert of it changes nothing
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO api_keys ({API_KEY_COLUMNS})
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(created_by) WHERE is_default = 1 DO NOTHING"
        )))
        .bind(key.id.to_string())
        .bind(&key.name)
        .bind(&key.key_hash)
        .bind(serde_json::json!(key.grant.scopes).to_string())
        .bind(asset_ids_to_json(&key.grant))
        .bind(allowed_urls_to_json(&key.grant))
        .bind(key.tier.name())
        .bind(key.is_default)
        .bind(key.created_by.to_string())
        .bind(rfc3339::format(key.created_at))
        .bind(rfc3339::format(key.modified_at))
        .bind(key.grant.expires_at.map(rfc3339::format))
        .bind(key.last_used_at.map(rfc3339::format))
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn api_key_by_hash(&self, key_hash: &str) -> Result<Option<ApiKey>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {API_KEY_COLUMNS} FROM api_keys WHERE key_hash = ?"
        )))
        .bind(key_hash)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|row| row_to_api_key(&row)).transpose()
    }

    pub async fn api_key_by_id(&self, id: Uuid) -> Result<Option<ApiKey>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {API_KEY_COLUMNS} FROM api_keys WHERE id = ?"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.map(|row| row_to_api_key(&row)).transpose()
    }

    pub async fn list_api_keys(&self) -> Result<Vec<ApiKey>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {API_KEY_COLUMNS} FROM api_keys ORDER BY created_at, id"
        )))
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_api_key).collect()
    }

    pub async fn api_keys_of(&self, account: Uuid) -> Result<Vec<ApiKey>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {API_KEY_COLUMNS} FROM api_keys WHERE created_by = ? ORDER BY created_at, id"
        )))
        .bind(account.to_string())
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_api_key).collect()
    }

    pub async fn replace_api_key(
        &self,
        read: &ApiKey,
        changed: &ApiKey,
    ) -> Result<bool, sqlx::Error> {
        // a change made since the read would be undone, and could give back a scope it removed
        let result = sqlx::query(
            "UPDATE api_keys SET name = ?, key_hash = ?, scopes = ?, asset_ids = ?, allowed_urls = ?,
                 tier = ?, modified_at = ?, expires_at = ?
             WHERE id = ? AND key_hash = ? AND modified_at = ?",
        )
        .bind(&changed.name)
        .bind(&changed.key_hash)
        .bind(serde_json::json!(changed.grant.scopes).to_string())
        .bind(asset_ids_to_json(&changed.grant))
        .bind(allowed_urls_to_json(&changed.grant))
        .bind(changed.tier.name())
        .bind(rfc3339::format(changed.modified_at))
        .bind(changed.grant.expires_at.map(rfc3339::format))
        .bind(read.id.to_string())
        .bind(&read.key_hash)
        .bind(rfc3339::format(read.modified_at))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn delete_api_key(&self, id: Uuid) -> Result<(), sqlx::Error> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for statement in [
            "DELETE FROM api_key_usage WHERE key_id = ?",
            "DELETE FROM api_keys WHERE id = ?",
        ] {
            sqlx::query(statement)
                .bind(id.to_string())
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await
    }

    // -- Webhook subscriptions --

    pub async fn create_webhook_subscription(
        &self,
        subscription: &WebhookSubscription,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO webhook_subscriptions \
             (id, url, events, secret, created_by, active, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(subscription.id.to_string())
        .bind(&subscription.url)
        .bind(webhook_events_to_json(&subscription.events))
        .bind(&subscription.secret)
        .bind(&subscription.created_by)
        .bind(subscription.active as i64)
        .bind(rfc3339::format(subscription.created_at))
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Every subscription the server holds, newest first. Both the listing route
    /// and the delivery queue read this and filter it themselves: the route by
    /// who is asking, the queue by event type.
    pub async fn list_webhook_subscriptions(
        &self,
    ) -> Result<Vec<WebhookSubscription>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {WEBHOOK_COLUMNS} FROM webhook_subscriptions ORDER BY created_at DESC"
        )))
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_webhook_subscription).collect())
    }

    pub async fn get_webhook_subscription(
        &self,
        id: Uuid,
    ) -> Result<Option<WebhookSubscription>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {WEBHOOK_COLUMNS} FROM webhook_subscriptions WHERE id = ?"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|row| row_to_webhook_subscription(&row)))
    }

    /// Point a subscription somewhere else, or at other events, or pause it. The
    /// secret and the creator are not writable: a rotation is a new
    /// subscription, and the creator is what scopes the listing. Returns the rows
    /// changed.
    pub async fn update_webhook_subscription(
        &self,
        id: Uuid,
        url: &str,
        events: &[WebhookEvent],
        active: bool,
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE webhook_subscriptions SET url = ?, events = ?, active = ? WHERE id = ?",
        )
        .bind(url)
        .bind(webhook_events_to_json(events))
        .bind(active as i64)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    pub async fn delete_webhook_subscription(&self, id: Uuid) -> Result<u64, sqlx::Error> {
        let result = sqlx::query("DELETE FROM webhook_subscriptions WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected())
    }

    // -- Scheduled jobs --

    pub async fn create_scheduled_job(&self, job: &ScheduledJob) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO scheduled_jobs \
             (id, name, action, schedule, enabled, created_by, created_at, next_run, \
              last_run, last_outcome, last_detail, run_count, consecutive_failures) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, 0, 0)",
        )
        .bind(job.id.to_string())
        .bind(&job.name)
        .bind(to_json(&job.action))
        .bind(to_json(&job.schedule))
        .bind(job.enabled as i64)
        .bind(&job.created_by)
        .bind(rfc3339::format(job.created_at))
        .bind(job.next_run.map(rfc3339::format))
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Every scheduled job, newest first. The listing route reads this and
    /// filters it by who is asking.
    pub async fn list_scheduled_jobs(&self) -> Result<Vec<ScheduledJob>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SCHEDULED_JOB_COLUMNS} FROM scheduled_jobs ORDER BY created_at DESC"
        )))
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_scheduled_job).collect()
    }

    pub async fn get_scheduled_job(&self, id: Uuid) -> Result<Option<ScheduledJob>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SCHEDULED_JOB_COLUMNS} FROM scheduled_jobs WHERE id = ?"
        )))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(row_to_scheduled_job).transpose()
    }

    /// The jobs the worker should run now: enabled, and with a next run that has
    /// arrived. Oldest due first, so a backlog comes out in the order it built up.
    pub async fn due_scheduled_jobs(
        &self,
        now: Timestamp,
    ) -> Result<Vec<ScheduledJob>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SCHEDULED_JOB_COLUMNS} FROM scheduled_jobs \
             WHERE enabled = 1 AND next_run IS NOT NULL AND next_run <= ? \
             ORDER BY next_run"
        )))
        .bind(rfc3339::format(now))
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_scheduled_job).collect()
    }

    /// Write back what a run did. The name, action, schedule and creator are not
    /// writable here: a run only moves the schedule on.
    pub async fn record_scheduled_run(&self, job: &ScheduledJob) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE scheduled_jobs SET enabled = ?, next_run = ?, last_run = ?, \
             last_outcome = ?, last_detail = ?, run_count = ?, consecutive_failures = ? \
             WHERE id = ?",
        )
        .bind(job.enabled as i64)
        .bind(job.next_run.map(rfc3339::format))
        .bind(job.last_run.map(rfc3339::format))
        .bind(job.last_outcome.as_ref().map(|last| last.outcome.name()))
        .bind(job.last_outcome.as_ref().map(|last| last.detail.clone()))
        .bind(job.run_count as i64)
        .bind(job.consecutive_failures as i64)
        .bind(job.id.to_string())
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    /// Enable or disable a job, and set when it next runs. Returns the rows
    /// changed.
    pub async fn set_scheduled_job_enabled(
        &self,
        id: Uuid,
        enabled: bool,
        next_run: Option<Timestamp>,
    ) -> Result<u64, sqlx::Error> {
        let result =
            sqlx::query("UPDATE scheduled_jobs SET enabled = ?, next_run = ? WHERE id = ?")
                .bind(enabled as i64)
                .bind(next_run.map(rfc3339::format))
                .bind(id.to_string())
                .execute(&self.pool)
                .await?;

        Ok(result.rows_affected())
    }

    pub async fn delete_scheduled_job(&self, id: Uuid) -> Result<u64, sqlx::Error> {
        let result = sqlx::query("DELETE FROM scheduled_jobs WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected())
    }

    /// Remove settled tiling job rows that finished before `cutoff`, which is
    /// what keeps the table from growing with every re-tile. Returns the rows
    /// removed.
    pub async fn delete_finished_jobs_before(&self, cutoff: Timestamp) -> Result<u64, sqlx::Error> {
        // an asset's placement is stored only in its newest job
        let result = sqlx::query(
            "DELETE FROM jobs WHERE status IN ('done', 'failed', 'cancelled') \
             AND completed_at IS NOT NULL AND completed_at < ? \
             AND EXISTS (SELECT 1 FROM jobs AS newer WHERE newer.asset_id = jobs.asset_id \
                         AND (newer.created_at, newer.rowid) > (jobs.created_at, jobs.rowid))",
        )
        .bind(rfc3339::format(cutoff))
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    // -- Ion uploads --

    pub async fn create_ion_upload(&self, upload: &IonUpload) -> Result<bool, sqlx::Error> {
        // sqlite holds its write lock across one statement, so two creates cannot both take the last place
        let result = sqlx::query(
            "INSERT INTO ion_uploads \
             (asset_id, access_key, secret_access_key, session_token, expires_at, tiling) \
             SELECT ?, ?, ?, ?, ?, ? \
             WHERE (SELECT COUNT(*) FROM ion_uploads \
                    JOIN assets ON assets.id = ion_uploads.asset_id \
                    WHERE assets.owner_id = (SELECT owner_id FROM assets WHERE id = ?)) < ?",
        )
        .bind(upload.asset_id.to_string())
        .bind(&upload.access_key)
        .bind(&upload.secret_access_key)
        .bind(&upload.session_token)
        .bind(upload.expires_at.as_second())
        .bind(to_json(&upload.tiling))
        .bind(upload.asset_id.to_string())
        .bind(MOST_ASSETS_AWAITING_FILES_PER_OWNER)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() == 1)
    }

    pub async fn ion_upload_by_access_key(
        &self,
        access_key: &str,
    ) -> Result<Option<IonUpload>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {ION_UPLOAD_COLUMNS} FROM ion_uploads WHERE access_key = ?"
        )))
        .bind(access_key)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(row_to_ion_upload).transpose()
    }

    pub async fn take_ion_upload(&self, asset_id: Uuid) -> Result<Option<IonUpload>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM ion_uploads WHERE asset_id = ? RETURNING {ION_UPLOAD_COLUMNS}"
        )))
        .bind(asset_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(row_to_ion_upload).transpose()
    }

    pub async fn take_expired_ion_uploads(&self, now: Timestamp) -> Result<Vec<Uuid>, sqlx::Error> {
        let asset_ids: Vec<String> =
            sqlx::query_scalar("DELETE FROM ion_uploads WHERE expires_at <= ? RETURNING asset_id")
                .bind(now.as_second())
                .fetch_all(&self.pool)
                .await?;

        asset_ids.iter().map(|id| parse_uuid(id)).collect()
    }

    pub async fn fail_stranded_uploads(&self) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE assets SET status = ? WHERE status = ? \
             AND id NOT IN (SELECT asset_id FROM jobs) \
             AND id NOT IN (SELECT asset_id FROM ion_uploads)",
        )
        .bind(enum_to_str(&AssetStatus::Error))
        .bind(enum_to_str(&AssetStatus::Uploading))
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    pub async fn asset_ids_awaiting_files(&self) -> Result<HashSet<Uuid>, sqlx::Error> {
        let asset_ids: Vec<String> = sqlx::query_scalar("SELECT asset_id FROM ion_uploads")
            .fetch_all(&self.pool)
            .await?;

        asset_ids.iter().map(|id| parse_uuid(id)).collect()
    }

    pub async fn running_job_progress(&self) -> Result<HashMap<Uuid, f64>, sqlx::Error> {
        let rows = sqlx::query("SELECT asset_id, progress FROM jobs WHERE status = ?")
            .bind(enum_to_str(&JobStatus::Running))
            .fetch_all(&self.pool)
            .await?;

        rows.iter()
            .map(|row| {
                let asset_id: String = row.get("asset_id");
                let progress: f64 = row.get("progress");
                Ok((parse_uuid(&asset_id)?, progress))
            })
            .collect()
    }

    // -- Audit trail --

    pub async fn create_audit_entry(&self, entry: &AuditEntry) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO audit_entries \
             (id, timestamp, user_id, action, resource_type, resource_id, details, \
              ip_address, org_id, success) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&entry.id)
        .bind(rfc3339::format(entry.timestamp))
        .bind(&entry.user_id)
        .bind(entry.action.name())
        .bind(&entry.resource_type)
        .bind(&entry.resource_id)
        .bind(&entry.details)
        .bind(entry.ip_address.as_deref())
        .bind(entry.org_id.as_deref())
        .bind(entry.success as i64)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Matching audit entries, newest first. Every filter is a bind, never
    /// interpolated text, and the row count is capped by
    /// [`AuditQuery::effective_limit`].
    pub async fn query_audit_entries(
        &self,
        filter: &AuditQuery,
    ) -> Result<Vec<AuditEntry>, sqlx::Error> {
        let mut sql = format!("SELECT {AUDIT_COLUMNS} FROM audit_entries WHERE 1 = 1");
        if filter.user_id.is_some() {
            sql.push_str(" AND user_id = ?");
        }
        if filter.action.is_some() {
            sql.push_str(" AND action = ?");
        }
        if filter.resource_type.is_some() {
            sql.push_str(" AND resource_type = ?");
        }
        if filter.from.is_some() {
            sql.push_str(" AND timestamp >= ?");
        }
        if filter.to.is_some() {
            sql.push_str(" AND timestamp <= ?");
        }
        sql.push_str(" ORDER BY timestamp DESC LIMIT ?");

        let mut query = sqlx::query(AssertSqlSafe(sql));
        if let Some(user_id) = &filter.user_id {
            query = query.bind(user_id.clone());
        }
        if let Some(action) = &filter.action {
            query = query.bind(action.name());
        }
        if let Some(resource_type) = &filter.resource_type {
            query = query.bind(resource_type.clone());
        }
        if let Some(from) = filter.from {
            query = query.bind(rfc3339::format(from));
        }
        if let Some(to) = filter.to {
            query = query.bind(rfc3339::format(to));
        }
        let rows = query
            .bind(filter.effective_limit())
            .fetch_all(&self.pool)
            .await?;

        rows.iter().map(row_to_audit_entry).collect()
    }

    pub async fn count_audit_entries(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_entries")
            .fetch_one(&self.pool)
            .await
    }

    /// Remove up to `batch` audit entries older than `cutoff`. Returns the rows
    /// removed, which is short of `batch` when there is no more to take.
    pub async fn delete_audit_entries_before(
        &self,
        cutoff: Timestamp,
        batch: i64,
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "DELETE FROM audit_entries WHERE id IN \
             (SELECT id FROM audit_entries WHERE timestamp < ? LIMIT ?)",
        )
        .bind(rfc3339::format(cutoff))
        .bind(batch)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    // -- User management --

    // one statement, so two signups racing for the last place cannot both get it
    pub async fn create_user_within_signup_limits(
        &self,
        user: &User,
        password_hash: &str,
        max_users: Option<u64>,
        signups_per_hour: Option<u64>,
        signups_per_address_per_hour: Option<(&str, u64)>,
        rate_window_start: Timestamp,
    ) -> Result<SignupOutcome, sqlx::Error> {
        let no_limit = |limit: Option<u64>| {
            limit
                .and_then(|limit| i64::try_from(limit).ok())
                .unwrap_or(i64::MAX)
        };
        let id = user.id.to_string();
        let role = enum_to_str(&user.role);
        let created_at = rfc3339::format(user.created_at);
        let last_login = user.last_login.map(rfc3339::format);
        let org_id = user.org_id.map(|id| id.to_string());
        let rate_window_start = rfc3339::format(rate_window_start);
        let signup_address = signups_per_address_per_hour.map(|(address, _)| address);

        // an address is kept only while it counts toward the hourly limit
        sqlx::query(
            "UPDATE users SET signup_address = NULL
             WHERE signup_address IS NOT NULL AND created_at <= ?",
        )
        .bind(&rate_window_start)
        .execute(&self.pool)
        .await?;

        // created_at is rfc3339 in utc, which sorts as text
        let inserted = sqlx::query(
            "INSERT INTO users (id, email, name, password_hash, role, org_id, created_at, last_login, signup_address)
             SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?
             WHERE (SELECT COUNT(*) FROM users) < ?
               AND (SELECT COUNT(*) FROM users WHERE created_at > ? AND signup_address = ?) < ?
               AND (SELECT COUNT(*) FROM users WHERE created_at > ?) < ?",
        )
        .bind(&id)
        .bind(&user.email)
        .bind(&user.name)
        .bind(password_hash)
        .bind(&role)
        .bind(&org_id)
        .bind(&created_at)
        .bind(&last_login)
        .bind(signup_address)
        .bind(no_limit(max_users))
        .bind(&rate_window_start)
        .bind(signup_address)
        .bind(no_limit(
            signups_per_address_per_hour.map(|(_, limit)| limit),
        ))
        .bind(&rate_window_start)
        .bind(no_limit(signups_per_hour))
        .execute(&self.pool)
        .await?
        .rows_affected();
        if inserted == 1 {
            return Ok(SignupOutcome::Created);
        }
        if let Some(max_users) = max_users
            && self.count_users().await? >= max_users
        {
            return Ok(SignupOutcome::Full { max_users });
        }
        if let Some((address, signups_per_address_per_hour)) = signups_per_address_per_hour {
            let from_address: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM users WHERE created_at > ? AND signup_address = ?",
            )
            .bind(&rate_window_start)
            .bind(address)
            .fetch_one(&self.pool)
            .await?;
            if from_address as u64 >= signups_per_address_per_hour {
                return Ok(SignupOutcome::AddressRateLimited {
                    signups_per_address_per_hour,
                });
            }
        }
        match signups_per_hour {
            Some(signups_per_hour) => Ok(SignupOutcome::RateLimited { signups_per_hour }),
            None => Err(sqlx::Error::RowNotFound),
        }
    }

    // false while the account is locked, the failure that reaches the limit starts the lockout
    pub async fn claim_login_attempt(
        &self,
        id: Uuid,
        now: Timestamp,
        failures_to_lock: u32,
        lockout: SignedDuration,
    ) -> Result<bool, sqlx::Error> {
        let claimed = sqlx::query(
            "UPDATE users SET
                 failed_logins = CASE WHEN failed_logins + 1 >= ? THEN 0 ELSE failed_logins + 1 END,
                 login_locked_until = CASE WHEN failed_logins + 1 >= ? THEN ? ELSE login_locked_until END
             WHERE id = ? AND (login_locked_until IS NULL OR login_locked_until <= ?)",
        )
        .bind(failures_to_lock)
        .bind(failures_to_lock)
        .bind((now + lockout).as_second())
        .bind(id.to_string())
        .bind(now.as_second())
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(claimed == 1)
    }

    // idle rows are dropped once the lockout window has passed
    pub async fn claim_address_login_attempt(
        &self,
        id: Uuid,
        client_address: &str,
        now: Timestamp,
        failures_to_lock: u32,
        lockout: SignedDuration,
    ) -> Result<bool, sqlx::Error> {
        let now_seconds = now.as_second();
        sqlx::query(
            "DELETE FROM login_failures
             WHERE updated_at <= ? AND (locked_until IS NULL OR locked_until <= ?)",
        )
        .bind((now - lockout).as_second())
        .bind(now_seconds)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO login_failures (user_id, client_address, failures, updated_at)
             VALUES (?, ?, 0, ?)
             ON CONFLICT (user_id, client_address) DO NOTHING",
        )
        .bind(id.to_string())
        .bind(client_address)
        .bind(now_seconds)
        .execute(&self.pool)
        .await?;
        let claimed = sqlx::query(
            "UPDATE login_failures SET
                 failures = CASE WHEN failures + 1 >= ? THEN 0 ELSE failures + 1 END,
                 locked_until = CASE WHEN failures + 1 >= ? THEN ? ELSE locked_until END,
                 updated_at = ?
             WHERE user_id = ? AND client_address = ?
                 AND (locked_until IS NULL OR locked_until <= ?)",
        )
        .bind(failures_to_lock)
        .bind(failures_to_lock)
        .bind((now + lockout).as_second())
        .bind(now_seconds)
        .bind(id.to_string())
        .bind(client_address)
        .bind(now_seconds)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(claimed == 1)
    }

    pub async fn clear_address_failed_logins(
        &self,
        id: Uuid,
        client_address: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM login_failures WHERE user_id = ? AND client_address = ?")
            .bind(id.to_string())
            .bind(client_address)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn clear_failed_logins(&self, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE users SET failed_logins = 0, login_locked_until = NULL WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn create_user(&self, user: &User, password_hash: &str) -> Result<(), sqlx::Error> {
        let id = user.id.to_string();
        let role = enum_to_str(&user.role);
        let created_at = rfc3339::format(user.created_at);
        let last_login = user.last_login.map(rfc3339::format);
        let org_id = user.org_id.map(|id| id.to_string());

        sqlx::query(
            "INSERT INTO users (id, email, name, password_hash, role, org_id, org_role, created_at, last_login)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&user.email)
        .bind(&user.name)
        .bind(password_hash)
        .bind(&role)
        .bind(&org_id)
        .bind(user.org_id.map(|_| OrgRole::Member))
        .bind(&created_at)
        .bind(&last_login)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn get_user_by_email(
        &self,
        email: &str,
    ) -> Result<Option<(User, Option<String>)>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, email, name, password_hash, role, org_id, created_at, last_login FROM users WHERE email = ?",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| {
            let pw: Option<String> = r.get("password_hash");
            (row_to_user(&r), pw)
        }))
    }

    pub async fn get_user(&self, id: Uuid) -> Result<Option<User>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, email, name, password_hash, role, org_id, created_at, last_login FROM users WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_user(&r)))
    }

    pub async fn users_with_ids(&self, ids: &[&str]) -> Result<Vec<User>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, email, name, password_hash, role, org_id, created_at, last_login FROM users
             WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::json!(ids).to_string())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_user).collect())
    }

    pub(crate) async fn set_user_name(&self, id: Uuid, name: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE users SET name = ? WHERE id = ?")
            .bind(name)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn record_login(&self, id: Uuid, at: Timestamp) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE users SET last_login = ? WHERE id = ?")
            .bind(rfc3339::format(at))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_user_role(&self, id: Uuid, role: &UserRole) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE users SET role = ? WHERE id = ?")
            .bind(role.claim_name())
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if *role == UserRole::Viewer {
            // a viewer may not upload, and upload credentials last 12 hours on their own
            sqlx::query(
                "UPDATE ion_uploads SET expires_at = 0
                 WHERE asset_id IN (SELECT id FROM assets WHERE owner_id = ?)",
            )
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        }
        self.session_changes.send_replace(());
        Ok(())
    }

    pub(crate) async fn upgrade_password_hash(
        &self,
        id: Uuid,
        verified_hash: &str,
        new_hash: &str,
    ) -> Result<(), sqlx::Error> {
        // a reset can finish between the password check and this write
        sqlx::query("UPDATE users SET password_hash = ? WHERE id = ? AND password_hash = ?")
            .bind(new_hash)
            .bind(id.to_string())
            .bind(verified_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_users(&self) -> Result<Vec<User>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, email, name, password_hash, role, org_id, created_at, last_login FROM users ORDER BY created_at DESC",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_user).collect())
    }

    // -- Organization management --

    pub async fn create_org(&self, org: &Organization) -> Result<(), sqlx::Error> {
        let id = org.id.to_string();
        let created_at = rfc3339::format(org.created_at);

        sqlx::query(
            "INSERT INTO organizations (id, name, created_at, max_storage_bytes, max_assets, sso_required)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&org.name)
        .bind(&created_at)
        .bind(org.max_storage_bytes as i64)
        .bind(org.max_assets as i64)
        .bind(org.sso_required)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn list_orgs(&self) -> Result<Vec<Organization>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, name, created_at, max_storage_bytes, max_assets, sso_required FROM organizations ORDER BY created_at DESC",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_org).collect())
    }

    pub async fn get_org(&self, id: Uuid) -> Result<Option<Organization>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, name, created_at, max_storage_bytes, max_assets, sso_required FROM organizations WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.as_ref().map(row_to_org))
    }

    // -- Admin stats --

    pub async fn count_assets(&self) -> Result<u64, sqlx::Error> {
        let row = sqlx::query("SELECT COUNT(*) as cnt FROM assets")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get::<i64, _>("cnt") as u64)
    }

    pub async fn count_users(&self) -> Result<u64, sqlx::Error> {
        let row = sqlx::query("SELECT COUNT(*) as cnt FROM users")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get::<i64, _>("cnt") as u64)
    }

    pub async fn total_storage_bytes(&self) -> Result<u64, sqlx::Error> {
        let row = sqlx::query("SELECT COALESCE(SUM(size_bytes), 0) as total FROM assets")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get::<i64, _>("total") as u64)
    }

    pub async fn recent_assets(&self, limit: u32) -> Result<Vec<Asset>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {ASSET_COLUMNS} FROM assets ORDER BY created_at DESC LIMIT ?"
        )))
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_asset).collect())
    }

    pub async fn list_recent_jobs(&self, limit: u32) -> Result<Vec<JobRecord>, sqlx::Error> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS} FROM jobs ORDER BY created_at DESC LIMIT ?"
        )))
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_job).collect())
    }

    // -- Asset search --

    pub async fn search_assets(
        &self,
        q: Option<&str>,
        tag: Option<&str>,
        asset_type: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<Asset>, sqlx::Error> {
        let mut sql = format!("SELECT {ASSET_COLUMNS} FROM assets WHERE 1=1");
        let mut binds: Vec<String> = Vec::new();

        if let Some(q) = q {
            sql.push_str(" AND (name LIKE ? OR description LIKE ?)");
            let pattern = format!("%{}%", q);
            binds.push(pattern.clone());
            binds.push(pattern);
        }
        if let Some(tag) = tag {
            sql.push_str(" AND tags LIKE ?");
            binds.push(format!("%\"{}\"%%", tag));
        }
        if let Some(at) = asset_type {
            sql.push_str(" AND asset_type = ?");
            binds.push(at.to_string());
        }
        if let Some(st) = status {
            sql.push_str(" AND status IN (?, ?)");
            binds.push(st.to_string());
            // Asset is serialized with status error for both failures
            let also_listed = if st == "error" { "data_error" } else { st };
            binds.push(also_listed.to_string());
        }
        sql.push_str(" ORDER BY created_at DESC");

        let mut query = sqlx::query(AssertSqlSafe(sql));
        for b in &binds {
            query = query.bind(b);
        }

        let rows = query.fetch_all(&self.pool).await?;
        Ok(rows.iter().map(row_to_asset).collect())
    }

    // -- Annotation CRUD --

    pub async fn create_annotation(&self, ann: &AnnotationRecord) -> Result<(), sqlx::Error> {
        let id = ann.id.to_string();
        let asset_id = ann.asset_id.to_string();
        let created_at = rfc3339::format(ann.created_at);

        sqlx::query(
            "INSERT INTO annotations (id, asset_id, text, longitude, latitude, height, created_at, created_by)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&asset_id)
        .bind(&ann.text)
        .bind(ann.longitude)
        .bind(ann.latitude)
        .bind(ann.height)
        .bind(&created_at)
        .bind(&ann.created_by)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn list_annotations(
        &self,
        asset_id: Uuid,
    ) -> Result<Vec<AnnotationRecord>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, asset_id, text, longitude, latitude, height, created_at, created_by FROM annotations WHERE asset_id = ? ORDER BY created_at DESC",
        )
        .bind(asset_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_annotation).collect())
    }

    /// Delete an annotation belonging to `asset_id`. Returns how many rows went,
    /// so a caller that authorized against one asset cannot delete an annotation
    /// hanging off another. Zero means no such annotation on that asset.
    pub async fn delete_annotation(
        &self,
        asset_id: Uuid,
        annotation_id: Uuid,
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query("DELETE FROM annotations WHERE id = ? AND asset_id = ?")
            .bind(annotation_id.to_string())
            .bind(asset_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    // -- Story CRUD --

    pub async fn create_story(&self, story: &crate::stories_api::Story) -> Result<(), sqlx::Error> {
        let id = story.id.to_string();
        let slides = serde_json::to_string(&story.slides).unwrap_or_else(|_| "[]".into());
        let author_id = story.author_id.clone();
        let created_at = rfc3339::format(story.created_at);
        let updated_at = rfc3339::format(story.updated_at);

        sqlx::query(
            "INSERT INTO stories (id, title, description, author_id, slides, is_public, share_token, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&story.title)
        .bind(&story.description)
        .bind(&author_id)
        .bind(&slides)
        .bind(story.is_public as i32)
        .bind(&story.share_token)
        .bind(&created_at)
        .bind(&updated_at)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn get_story(
        &self,
        id: Uuid,
    ) -> Result<Option<crate::stories_api::Story>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, title, description, author_id, slides, is_public, share_token, created_at, updated_at FROM stories WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_story(&r)))
    }

    pub async fn list_stories(&self) -> Result<Vec<crate::stories_api::Story>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, title, description, author_id, slides, is_public, share_token, created_at, updated_at FROM stories ORDER BY updated_at DESC",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(row_to_story).collect())
    }

    pub async fn update_story(&self, story: &crate::stories_api::Story) -> Result<(), sqlx::Error> {
        let id = story.id.to_string();
        let slides = serde_json::to_string(&story.slides).unwrap_or_else(|_| "[]".into());
        let author_id = story.author_id.clone();
        let updated_at = rfc3339::format(story.updated_at);

        sqlx::query(
            "UPDATE stories SET title = ?, description = ?, author_id = ?, slides = ?, is_public = ?, share_token = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&story.title)
        .bind(&story.description)
        .bind(&author_id)
        .bind(&slides)
        .bind(story.is_public as i32)
        .bind(&story.share_token)
        .bind(&updated_at)
        .bind(&id)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn delete_story(&self, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM stories WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_story_by_share_token(
        &self,
        token: &str,
    ) -> Result<Option<crate::stories_api::Story>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, title, description, author_id, slides, is_public, share_token, created_at, updated_at FROM stories WHERE share_token = ? AND is_public = 1",
        )
        .bind(token)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_story(&r)))
    }
}

fn row_to_asset(row: &sqlx::sqlite::SqliteRow) -> Asset {
    let id_str: String = row.get("id");
    let asset_type_str: String = row.get("asset_type");
    let status_str: String = row.get("status");
    let created_at_str: String = row.get("created_at");
    let tags_str: String = row.get("tags");

    Asset {
        id: Uuid::parse_str(&id_str).unwrap_or_default(),
        name: row.get("name"),
        asset_type: serde_json::from_str(&format!("\"{}\"", asset_type_str))
            .unwrap_or(AssetType::PointCloud),
        status: serde_json::from_str(&format!("\"{}\"", status_str))
            .unwrap_or(AssetStatus::Uploading),
        created_at: parse_datetime(&created_at_str),
        tile_count: row.get::<i64, _>("tile_count") as u64,
        size_bytes: row.get::<i64, _>("size_bytes") as u64,
        description: row.get("description"),
        tags: serde_json::from_str(&tags_str).unwrap_or_default(),
        owner_id: row.get("owner_id"),
        tile_access: TileAccess {
            public: row.get("public"),
            tile_key: TileKey::stored(row.get("tile_key")),
        },
        converted_from: row.get("converted_from"),
    }
}

fn row_to_job(row: &sqlx::sqlite::SqliteRow) -> JobRecord {
    let id_str: String = row.get("id");
    let asset_id_str: String = row.get("asset_id");
    let status_str: String = row.get("status");
    let created_at_str: String = row.get("created_at");
    let started_at: Option<String> = row.get("started_at");
    let completed_at: Option<String> = row.get("completed_at");
    let mesh_compression: String = row.get("mesh_compression");

    JobRecord {
        id: Uuid::parse_str(&id_str).unwrap_or_default(),
        asset_id: Uuid::parse_str(&asset_id_str).unwrap_or_default(),
        status: serde_json::from_str(&format!("\"{}\"", status_str)).unwrap_or(JobStatus::Queued),
        progress: row.get("progress"),
        input_path: row.get("input_path"),
        output_format: row.get("output_format"),
        created_at: parse_datetime(&created_at_str),
        started_at: parse_optional_datetime(started_at),
        completed_at: parse_optional_datetime(completed_at),
        error: row.get("error"),
        points_processed: row.get::<i64, _>("points_processed") as u64,
        tiles_written: row.get::<i64, _>("tiles_written") as u64,
        placement: ModelPlacement {
            longitude: row.get("longitude"),
            latitude: row.get("latitude"),
            ellipsoid_height: row.get("ellipsoid_height"),
            crs: row.get("crs"),
            units: row.get("units"),
            source_options: serde_json::from_str(row.get("source_options"))
                .expect("create_job writes source_options as JSON"),
        },
        mesh_compression: serde_json::from_str(&format!("\"{mesh_compression}\""))
            .expect("the jobs table CHECK allows only MeshCompression names"),
        texture_compression: serde_json::from_value(serde_json::Value::String(
            row.get("texture_compression"),
        ))
        .expect("texture_compression is limited by a CHECK constraint"),
        photogrammetry_preset: serde_json::from_value(serde_json::Value::String(
            row.get("photogrammetry_preset"),
        ))
        .expect("photogrammetry_preset is limited by a CHECK constraint"),
    }
}

fn asset_ids_to_json(grant: &KeyGrant) -> Option<String> {
    let asset_ids = grant.asset_ids.as_ref()?;
    Some(serde_json::json!(asset_ids).to_string())
}

fn allowed_urls_to_json(grant: &KeyGrant) -> Option<String> {
    let allowed_urls = grant.allowed_urls.as_ref()?;
    let texts: Vec<&str> = allowed_urls.iter().map(AllowedUrl::as_str).collect();
    Some(serde_json::json!(texts).to_string())
}

fn undecodable<E: Into<Box<dyn std::error::Error + Send + Sync>>>(error: E) -> sqlx::Error {
    sqlx::Error::Decode(error.into())
}

fn row_to_api_key(row: &sqlx::sqlite::SqliteRow) -> Result<ApiKey, sqlx::Error> {
    let id: String = row.get("id");
    let created_by: String = row.get("created_by");
    let scopes: String = row.get("scopes");
    let asset_ids: Option<String> = row.get("asset_ids");
    let allowed_urls: Option<String> = row.get("allowed_urls");
    let tier: String = row.get("tier");
    let scopes: Vec<Scope> = serde_json::from_str(&scopes).map_err(undecodable)?;
    let asset_ids = asset_ids
        .map(|text| serde_json::from_str(&text))
        .transpose()
        .map_err(undecodable)?;
    let allowed_urls = allowed_urls
        .map(|text| serde_json::from_str::<Vec<String>>(&text))
        .transpose()
        .map_err(undecodable)?
        .map(|texts| texts.iter().map(|text| AllowedUrl::parse(text)).collect())
        .transpose()
        .map_err(undecodable::<String>)?;

    Ok(ApiKey {
        id: Uuid::parse_str(&id).map_err(undecodable)?,
        name: row.get("name"),
        key_hash: row.get("key_hash"),
        grant: KeyGrant {
            scopes,
            asset_ids,
            allowed_urls,
            expires_at: parse_optional_datetime(row.get("expires_at")),
        },
        tier: RateLimitTier::from_name(&tier)
            .ok_or_else(|| undecodable(format!("unknown tier {tier}")))?,
        is_default: row.get("is_default"),
        created_by: Uuid::parse_str(&created_by).map_err(undecodable)?,
        created_at: parse_datetime(row.get("created_at")),
        modified_at: parse_datetime(row.get("modified_at")),
        last_used_at: parse_optional_datetime(row.get("last_used_at")),
    })
}

fn webhook_events_to_json(events: &[WebhookEvent]) -> String {
    let names: Vec<&str> = events.iter().map(|event| event.name()).collect();
    serde_json::to_string(&names).unwrap_or_else(|_| "[]".into())
}

/// A stored subscription. An unreadable event name is dropped, so a hand-edited
/// row can only ever fire for fewer events than it says.
fn row_to_webhook_subscription(row: &sqlx::sqlite::SqliteRow) -> WebhookSubscription {
    let id_str: String = row.get("id");
    let events_str: String = row.get("events");
    let created_at_str: String = row.get("created_at");
    let event_names: Vec<String> = serde_json::from_str(&events_str).unwrap_or_default();

    WebhookSubscription {
        id: Uuid::parse_str(&id_str).unwrap_or_default(),
        url: row.get("url"),
        events: event_names
            .iter()
            .filter_map(|name| WebhookEvent::from_name(name))
            .collect(),
        secret: row.get("secret"),
        created_by: row.get("created_by"),
        active: row.get::<i64, _>("active") != 0,
        created_at: parse_datetime(&created_at_str),
    }
}

fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

pub(crate) fn parse_uuid(text: &str) -> Result<Uuid, sqlx::Error> {
    Uuid::parse_str(text).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

fn row_to_ion_upload(row: &sqlx::sqlite::SqliteRow) -> Result<IonUpload, sqlx::Error> {
    let expires_at_seconds: i64 = row.get("expires_at");
    let tiling_json: String = row.get("tiling");

    let expires_at = Timestamp::from_second(expires_at_seconds).map_err(|_| {
        sqlx::Error::Decode(format!("expires_at {expires_at_seconds} is out of range").into())
    })?;
    let tiling =
        serde_json::from_str(&tiling_json).map_err(|error| sqlx::Error::Decode(Box::new(error)))?;

    Ok(IonUpload {
        asset_id: parse_uuid(&row.get::<String, _>("asset_id"))?,
        access_key: row.get("access_key"),
        secret_access_key: row.get("secret_access_key"),
        session_token: row.get("session_token"),
        expires_at,
        tiling,
    })
}

/// A stored scheduled job. Its action and its schedule have no narrowest thing
/// to fall back to, so a row holding something this build cannot read is a
/// decode error rather than a job that quietly does something else.
fn row_to_scheduled_job(row: &sqlx::sqlite::SqliteRow) -> Result<ScheduledJob, sqlx::Error> {
    let action_json: String = row.get("action");
    let schedule_json: String = row.get("schedule");
    let created_at_str: String = row.get("created_at");
    let last_outcome: Option<String> = row.get("last_outcome");

    let decode = |error: serde_json::Error| sqlx::Error::Decode(Box::new(error));
    let action: ScheduledAction = serde_json::from_str(&action_json).map_err(decode)?;
    let schedule: Schedule = serde_json::from_str(&schedule_json).map_err(decode)?;

    Ok(ScheduledJob {
        id: Uuid::parse_str(&row.get::<String, _>("id")).unwrap_or_default(),
        name: row.get("name"),
        action,
        schedule,
        enabled: row.get::<i64, _>("enabled") != 0,
        created_by: row.get("created_by"),
        created_at: parse_datetime(&created_at_str),
        next_run: parse_optional_datetime(row.get("next_run")),
        last_run: parse_optional_datetime(row.get("last_run")),
        last_outcome: last_outcome
            .as_deref()
            .and_then(Outcome::from_name)
            .map(|outcome| RunOutcome {
                outcome,
                detail: row
                    .get::<Option<String>, _>("last_detail")
                    .unwrap_or_default(),
            }),
        run_count: row.get::<i64, _>("run_count") as u64,
        consecutive_failures: row.get::<i64, _>("consecutive_failures") as u32,
    })
}

/// A stored audit entry. An action name this build cannot read is a decode
/// error rather than a row quietly dropped from the trail: only this code writes
/// that column, so an unreadable one means the database was edited by hand.
fn row_to_audit_entry(row: &sqlx::sqlite::SqliteRow) -> Result<AuditEntry, sqlx::Error> {
    let action_name: String = row.get("action");
    let action = AuditAction::from_name(&action_name).ok_or_else(|| {
        sqlx::Error::Decode(format!("unknown audit action {action_name:?}").into())
    })?;

    Ok(AuditEntry {
        id: row.get("id"),
        timestamp: parse_datetime(&row.get::<String, _>("timestamp")),
        user_id: row.get("user_id"),
        action,
        resource_type: row.get("resource_type"),
        resource_id: row.get("resource_id"),
        details: row.get("details"),
        ip_address: row.get("ip_address"),
        org_id: row.get("org_id"),
        success: row.get::<i64, _>("success") != 0,
    })
}

fn row_to_user(row: &sqlx::sqlite::SqliteRow) -> User {
    let id_str: String = row.get("id");
    let role_str: String = row.get("role");
    let created_at_str: String = row.get("created_at");
    let last_login: Option<String> = row.get("last_login");
    let org_id: Option<String> = row.get("org_id");

    User {
        id: Uuid::parse_str(&id_str).unwrap_or_default(),
        email: row.get("email"),
        name: row.get("name"),
        role: serde_json::from_str(&format!("\"{}\"", role_str)).unwrap_or(UserRole::Viewer),
        org_id: org_id.and_then(|s| Uuid::parse_str(&s).ok()),
        created_at: parse_datetime(&created_at_str),
        last_login: parse_optional_datetime(last_login),
    }
}

fn row_to_tileset(row: &sqlx::sqlite::SqliteRow) -> TilesetRecord {
    let id_str: String = row.get("id");
    let status_str: String = row.get("status");
    let argv_str: String = row.get("argv");
    let created_at_str: String = row.get("created_at");

    TilesetRecord {
        id: Uuid::parse_str(&id_str).unwrap_or_default(),
        name: row.get("name"),
        status: serde_json::from_str(&format!("\"{status_str}\"")).unwrap_or(TilesetStatus::Failed),
        source_id: row.get("source_id"),
        object_key: row.get("object_key"),
        original_filename: row.get("original_filename"),
        layer_name: row.get("layer_name"),
        argv: serde_json::from_str(&argv_str).unwrap_or_default(),
        size_bytes: row.get::<i64, _>("size_bytes") as u64,
        created_at: parse_datetime(&created_at_str),
        started_at: parse_optional_datetime(row.get("started_at")),
        built_at: parse_optional_datetime(row.get("built_at")),
        error: row.get("error"),
        owner_id: row.get("owner_id"),
        tile_key: TileKey::stored(row.get("tile_key")),
    }
}

fn row_to_org(row: &sqlx::sqlite::SqliteRow) -> Organization {
    let id_str: String = row.get("id");
    let created_at_str: String = row.get("created_at");

    Organization {
        id: Uuid::parse_str(&id_str).unwrap_or_default(),
        name: row.get("name"),
        created_at: parse_datetime(&created_at_str),
        max_storage_bytes: row.get::<i64, _>("max_storage_bytes") as u64,
        max_assets: row.get::<i64, _>("max_assets") as u32,
        sso_required: row.get("sso_required"),
    }
}

fn row_to_annotation(row: &sqlx::sqlite::SqliteRow) -> AnnotationRecord {
    let id_str: String = row.get("id");
    let asset_id_str: String = row.get("asset_id");
    let created_at_str: String = row.get("created_at");

    AnnotationRecord {
        id: Uuid::parse_str(&id_str).unwrap_or_default(),
        asset_id: Uuid::parse_str(&asset_id_str).unwrap_or_default(),
        text: row.get("text"),
        longitude: row.get("longitude"),
        latitude: row.get("latitude"),
        height: row.get("height"),
        created_at: parse_datetime(&created_at_str),
        created_by: row.get("created_by"),
    }
}

fn row_to_story(row: &sqlx::sqlite::SqliteRow) -> crate::stories_api::Story {
    let id_str: String = row.get("id");
    let author_id: Option<String> = row.get("author_id");
    let slides_str: String = row.get("slides");
    let created_at_str: String = row.get("created_at");
    let updated_at_str: String = row.get("updated_at");
    let is_public: i32 = row.get("is_public");

    crate::stories_api::Story {
        id: Uuid::parse_str(&id_str).unwrap_or_default(),
        title: row.get("title"),
        description: row.get("description"),
        author_id,
        slides: serde_json::from_str(&slides_str).unwrap_or_default(),
        is_public: is_public != 0,
        share_token: row.get("share_token"),
        created_at: parse_datetime(&created_at_str),
        updated_at: parse_datetime(&updated_at_str),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_read_waits_for_a_commit_of_six_seconds() {
        let directory = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("test.db").display()
        );
        let database = Database::new(&url).await.unwrap();
        database.migrate().await.unwrap();
        let mut writer = database.pool.acquire().await.unwrap();
        sqlx::query("BEGIN EXCLUSIVE")
            .execute(&mut *writer)
            .await
            .unwrap();

        let commit = async {
            tokio::time::sleep(Duration::from_secs(6)).await;
            sqlx::query("COMMIT").execute(&mut *writer).await.unwrap();
        };
        let (read, ()) = tokio::join!(database.get_job(Uuid::new_v4()), commit);

        assert!(read.unwrap().is_none());
    }

    #[test]
    fn stored_timestamps_read_back_as_written() {
        let written: Timestamp = "2026-08-04T12:30:00.5Z".parse().unwrap();
        let stored = crate::rfc3339::format(written);
        assert_eq!(parse_datetime(&stored), written);
        assert_eq!(parse_optional_datetime(Some(stored)), Some(written));
        assert_eq!(parse_optional_datetime(None), None);
    }

    #[test]
    #[should_panic(expected = "not RFC 3339")]
    fn a_stored_timestamp_that_is_not_rfc_3339_panics() {
        parse_datetime("2026-08-04 12:30:00");
    }

    #[test]
    #[should_panic(expected = "not RFC 3339")]
    fn an_optional_stored_timestamp_that_is_not_rfc_3339_panics() {
        parse_optional_datetime(Some("yesterday".to_string()));
    }
}
