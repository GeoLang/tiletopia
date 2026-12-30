//! Admin dashboard API — statistics, health, user management.

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Json,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

use crate::db::JobRecord;
use crate::organizations::{AssetSuccessor, OrgRole};
use crate::users::{AccountError, User, UserRole, claims_from_headers};
use crate::{AppState, Asset};

#[derive(Debug, Serialize)]
pub struct DashboardStats {
    pub total_assets: u64,
    pub total_users: u64,
    pub total_storage_bytes: u64,
    pub total_tiles: u64,
    pub active_jobs: u64,
    pub recent_uploads: Vec<Asset>,
    pub storage_by_type: HashMap<String, u64>,
}

#[derive(Debug, Serialize)]
pub struct SystemHealth {
    pub uptime_seconds: u64,
    pub memory_used_bytes: u64,
    pub cpu_usage_percent: f32,
    pub disk_free_bytes: u64,
    pub version: String,
}

pub async fn get_stats(
    State(state): State<Arc<AppState>>,
) -> Result<Json<DashboardStats>, StatusCode> {
    let total_assets = state
        .db
        .count_assets()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let total_users = state
        .db
        .count_users()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let total_storage_bytes = state
        .storage
        .used_bytes_by_owner()
        .await
        .map_err(|error| error.status())?
        .values()
        .sum();
    let recent_uploads = state
        .db
        .recent_assets(10)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    // Count active (running) jobs
    let jobs = state
        .db
        .list_recent_jobs(100)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let active_jobs = jobs
        .iter()
        .filter(|j| j.status == crate::db::JobStatus::Running)
        .count() as u64;
    let total_tiles: u64 = recent_uploads.iter().map(|a| a.tile_count).sum();

    Ok(Json(DashboardStats {
        total_assets,
        total_users,
        total_storage_bytes,
        total_tiles,
        active_jobs,
        recent_uploads,
        storage_by_type: HashMap::new(),
    }))
}

pub async fn get_health(
    State(state): State<Arc<AppState>>,
) -> Result<Json<SystemHealth>, StatusCode> {
    let uptime = state.started_at.elapsed().as_secs();

    // Best-effort system stats
    let memory_used_bytes = {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string("/proc/self/statm")
                .ok()
                .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
                .map(|pages| pages * 4096)
                .unwrap_or(0)
        }
        #[cfg(not(target_os = "linux"))]
        {
            0u64
        }
    };

    Ok(Json(SystemHealth {
        uptime_seconds: uptime,
        memory_used_bytes,
        cpu_usage_percent: 0.0,
        disk_free_bytes: 0,
        version: env!("CARGO_PKG_VERSION").to_string(),
    }))
}

pub async fn list_users(State(state): State<Arc<AppState>>) -> Result<Json<Vec<User>>, StatusCode> {
    let users = state
        .db
        .list_users()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(users))
}

pub async fn list_jobs(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<JobRecord>>, StatusCode> {
    let jobs = state
        .db
        .list_recent_jobs(50)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(jobs))
}

#[derive(Debug, Deserialize)]
pub struct SetRoleRequest {
    pub role: UserRole,
}

/// Admin-only: set a user's role. Behind `require_admin`, so a viewer can never
/// promote itself; the only self-service escalation path stays closed.
pub async fn set_user_role(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<SetRoleRequest>,
) -> Result<Json<User>, StatusCode> {
    let mut user = state
        .db
        .get_user(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;

    user.role = req.role;
    state
        .db
        .set_user_role(id, &user.role)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(user))
}

#[derive(Debug, Deserialize)]
pub struct SetOrgRequest {
    pub org_id: Option<Uuid>,
    #[serde(default = "member_role")]
    pub org_role: OrgRole,
}

fn member_role() -> OrgRole {
    OrgRole::Member
}

pub async fn set_user_org(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<SetOrgRequest>,
) -> Result<Json<User>, AccountError> {
    let caller = claims_from_headers(&headers)?.sub;
    let mut user = state.db.get_user(id).await?.ok_or(StatusCode::NOT_FOUND)?;
    if let Some(org_id) = req.org_id {
        state
            .db
            .get_org(org_id)
            .await?
            .ok_or(StatusCode::NOT_FOUND)?;
    }
    if let Some(current) = user.org_id
        && req.org_id != Some(current)
    {
        state
            .db
            .leave_org(id, current, AssetSuccessor::InstanceAdmin(&caller))
            .await?;
        crate::archives::remove_files_without_rows(&state).await;
    }
    if let Some(org_id) = req.org_id {
        let changed = if user.org_id == Some(org_id) {
            state.db.set_org_role(id, org_id, req.org_role).await?
        } else {
            state.db.join_org(id, org_id, req.org_role).await?
        };
        if !changed {
            return Err(AccountError::Refused(
                StatusCode::CONFLICT,
                "the membership changed meanwhile, or this is the organization's last owner"
                    .to_string(),
            ));
        }
    }
    user.org_id = req.org_id;
    Ok(Json(user))
}

pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, AccountError> {
    let caller = claims_from_headers(&headers)?.sub;
    if caller == id.to_string() {
        return Err(AccountError::Refused(
            StatusCode::CONFLICT,
            "an admin cannot delete the account they are signed in to".to_string(),
        ));
    }
    state.db.delete_user(id, &caller).await?;
    crate::archives::remove_files_without_rows(&state).await;
    Ok(StatusCode::NO_CONTENT)
}
