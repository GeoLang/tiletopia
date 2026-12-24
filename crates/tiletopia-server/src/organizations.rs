use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use axum::routing::{delete, get, post, put};
use axum::{Extension, Router};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection};
use std::sync::Arc;
use uuid::Uuid;

use crate::AppState;
use crate::archives;
use crate::audit::AuditedResource;
use crate::db::Database;
use crate::link_tokens;
use crate::rfc3339;
use crate::sessions::{Caller, signed_in_caller};
use crate::sign_in::MAX_ACCOUNT_REQUEST_BYTES;
use crate::users::{AccountError, Organization, User};

const INVITATION_LIFETIME: SignedDuration = SignedDuration::from_hours(7 * 24);
const MOST_OPEN_INVITATIONS: i64 = 100;
const MAX_NAME_CHARACTERS: usize = 200;
pub(crate) const INVITATION_PARAMETER: &str = "invitation";

// cesium ion teams have the same two roles
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub enum OrgRole {
    Owner,
    Member,
}

#[derive(Debug, Serialize)]
pub(crate) struct Membership {
    #[serde(flatten)]
    organization: Organization,
    role: OrgRole,
}

#[derive(Debug, Serialize)]
struct Member {
    id: String,
    name: String,
    email: String,
    role: OrgRole,
}

#[derive(Debug, Serialize)]
struct Invitation {
    id: String,
    role: OrgRole,
    created_by: String,
    created_at: String,
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    expires_at: Timestamp,
}

pub(crate) enum AssetSuccessor<'a> {
    Member(Uuid),
    InstanceAdmin(&'a str),
    OldestOwner,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LeaveOutcome {
    Left { transferred_assets: u64 },
    NotAMember,
    NoSuccessor,
}

fn refused(status: StatusCode, code: &'static str, reason: &str) -> AccountError {
    AccountError::Coded {
        status,
        code,
        reason: reason.to_string(),
    }
}

fn last_owner() -> AccountError {
    refused(
        StatusCode::CONFLICT,
        "last_owner",
        "an organization needs an owner, make another member an owner first",
    )
}

pub(crate) fn checked_org_name(name: &str) -> Result<String, AccountError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARACTERS {
        return Err(AccountError::Refused(
            StatusCode::BAD_REQUEST,
            format!("an organization name has 1 to {MAX_NAME_CHARACTERS} characters"),
        ));
    }
    Ok(name.to_string())
}

struct OrgCaller {
    caller: Caller,
    organization: Organization,
}

async fn org_reader(
    state: &AppState,
    headers: &HeaderMap,
    org_id: Uuid,
) -> Result<OrgCaller, AccountError> {
    let caller = signed_in_caller(state, headers).await?;
    let organization = state
        .db
        .get_org(org_id)
        .await?
        .filter(|_| caller.is_instance_admin || caller.user.org_id == Some(org_id))
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(OrgCaller {
        caller,
        organization,
    })
}

async fn org_owner(
    state: &AppState,
    headers: &HeaderMap,
    org_id: Uuid,
) -> Result<OrgCaller, AccountError> {
    let reader = org_reader(state, headers, org_id).await?;
    let is_owner =
        state.db.role_in_org(reader.caller.user.id, org_id).await? == Some(OrgRole::Owner);
    if !is_owner && !reader.caller.is_instance_admin {
        return Err(StatusCode::FORBIDDEN.into());
    }
    Ok(reader)
}

pub(crate) fn organization_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/orgs/{id}",
            get(get_organization).patch(update_organization),
        )
        .route("/api/v1/orgs/{id}/members", get(list_members))
        .route("/api/v1/orgs/{id}/members/{user_id}", delete(remove_member))
        .route(
            "/api/v1/orgs/{id}/members/{user_id}/role",
            put(set_member_role),
        )
        .route(
            "/api/v1/orgs/{id}/invitations",
            get(list_invitations).post(create_invitation),
        )
        .route(
            "/api/v1/orgs/{id}/invitations/{invitation_id}",
            delete(delete_invitation),
        )
        .route("/api/v1/orgs/invitations/preview", post(preview_invitation))
        .route("/api/v1/orgs/invitations/accept", post(accept_invitation))
        .layer(DefaultBodyLimit::max(MAX_ACCOUNT_REQUEST_BYTES))
}

async fn get_organization(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Organization>, AccountError> {
    Ok(Json(org_reader(&state, &headers, id).await?.organization))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrganizationChanges {
    name: Option<String>,
    sso_required: Option<bool>,
}

async fn update_organization(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(changes): Json<OrganizationChanges>,
) -> Result<Json<Organization>, AccountError> {
    let OrgCaller {
        caller,
        mut organization,
    } = org_owner(&state, &headers, id).await?;
    if let Some(name) = &changes.name {
        organization.name = checked_org_name(name)?;
    }
    if changes.sso_required == Some(true) && !organization.sso_required {
        if state.sign_in.provider.is_none() {
            return Err(refused(
                StatusCode::CONFLICT,
                "sso_not_configured",
                "this server has no single sign-on",
            ));
        }
        let is_member = caller.user.org_id == Some(id);
        if is_member && !caller.used_single_sign_on(&state.db).await? {
            return Err(refused(
                StatusCode::CONFLICT,
                "sign_in_with_sso_first",
                "sign in with single sign-on before requiring it, or this change would sign you out",
            ));
        }
    }
    organization.sso_required = changes.sso_required.unwrap_or(organization.sso_required);
    state.db.update_org(&organization).await?;
    Ok(Json(organization))
}

async fn list_members(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Vec<Member>>, AccountError> {
    org_reader(&state, &headers, id).await?;
    Ok(Json(state.db.list_org_members(id).await?))
}

#[derive(Deserialize)]
struct RoleRequest {
    role: OrgRole,
}

async fn set_member_role(
    State(state): State<Arc<AppState>>,
    Path((id, user_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(request): Json<RoleRequest>,
) -> Result<StatusCode, AccountError> {
    org_owner(&state, &headers, id).await?;
    if state.db.role_in_org(user_id, id).await?.is_none() {
        return Err(StatusCode::NOT_FOUND.into());
    }
    if !state.db.set_org_role(user_id, id, request.role).await? {
        return Err(last_owner());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct RemovalQuery {
    transfer_to: Option<Uuid>,
}

#[derive(Serialize)]
struct Removal {
    transferred_assets: u64,
}

async fn remove_member(
    State(state): State<Arc<AppState>>,
    Path((id, user_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<RemovalQuery>,
    headers: HeaderMap,
) -> Result<Json<Removal>, AccountError> {
    let reader = org_reader(&state, &headers, id).await?;
    let caller_id = reader.caller.user.id;
    let is_leaving = caller_id == user_id;
    if is_leaving && query.transfer_to.is_some() {
        return Err(refused(
            StatusCode::BAD_REQUEST,
            "transfer_not_allowed",
            "the assets of a member who leaves go to the organization's oldest owner",
        ));
    }
    if !is_leaving {
        org_owner(&state, &headers, id).await?;
    }
    let caller_subject = caller_id.to_string();
    let successor = match query.transfer_to {
        _ if is_leaving => AssetSuccessor::OldestOwner,
        Some(member) if member == user_id => AssetSuccessor::OldestOwner,
        Some(member) => AssetSuccessor::Member(member),
        None if reader.caller.user.org_id == Some(id) => AssetSuccessor::Member(caller_id),
        None => AssetSuccessor::InstanceAdmin(&caller_subject),
    };
    match state.db.leave_org(user_id, id, successor).await? {
        LeaveOutcome::Left { transferred_assets } => {
            archives::remove_files_without_rows(&state).await;
            Ok(Json(Removal { transferred_assets }))
        }
        LeaveOutcome::NotAMember => Err(StatusCode::NOT_FOUND.into()),
        LeaveOutcome::NoSuccessor if query.transfer_to.is_some() => Err(refused(
            StatusCode::CONFLICT,
            "not_a_member",
            "transfer_to is not another member of this organization",
        )),
        LeaveOutcome::NoSuccessor => Err(last_owner()),
    }
}

async fn list_invitations(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Vec<Invitation>>, AccountError> {
    org_owner(&state, &headers, id).await?;
    Ok(Json(state.db.list_invitations(id).await?))
}

#[derive(Serialize)]
struct CreatedInvitation {
    #[serde(flatten)]
    invitation: Invitation,
    token: String,
    url: Option<String>,
}

async fn create_invitation(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<RoleRequest>,
) -> Result<
    (
        StatusCode,
        Extension<AuditedResource>,
        Json<CreatedInvitation>,
    ),
    AccountError,
> {
    let owner = org_owner(&state, &headers, id).await?;
    let now = Timestamp::now();
    let invitation = Invitation {
        id: Uuid::new_v4().to_string(),
        role: request.role,
        created_by: owner.caller.user.id.to_string(),
        created_at: rfc3339::format(now),
        expires_at: now + INVITATION_LIFETIME,
    };
    let token = link_tokens::generate();
    if !state.db.create_invitation(id, &invitation, &token).await? {
        return Err(refused(
            StatusCode::CONFLICT,
            "too_many_invitations",
            "this organization has 100 open invitations, delete one first",
        ));
    }
    Ok((
        StatusCode::CREATED,
        Extension(AuditedResource(invitation.id.clone())),
        Json(CreatedInvitation {
            url: state.sign_in.link(INVITATION_PARAMETER, &token),
            invitation,
            token,
        }),
    ))
}

async fn delete_invitation(
    State(state): State<Arc<AppState>>,
    Path((id, invitation_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<StatusCode, AccountError> {
    org_owner(&state, &headers, id).await?;
    if state.db.delete_invitation(id, invitation_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND.into())
    }
}

#[derive(Deserialize)]
struct InvitationToken {
    token: String,
}

#[derive(Serialize)]
struct InvitationPreview {
    organization_id: Uuid,
    organization_name: String,
    sso_required: bool,
    role: OrgRole,
}

struct OpenInvitation {
    organization: Organization,
    role: OrgRole,
}

fn dead_invitation() -> AccountError {
    refused(
        StatusCode::BAD_REQUEST,
        "invalid_link",
        "this invitation has expired, was used or was withdrawn",
    )
}

async fn preview_invitation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<InvitationToken>,
) -> Result<Json<InvitationPreview>, AccountError> {
    signed_in_caller(&state, &headers).await?;
    let open = state
        .db
        .open_invitation(&request.token)
        .await?
        .ok_or_else(dead_invitation)?;
    Ok(Json(InvitationPreview {
        organization_id: open.organization.id,
        organization_name: open.organization.name,
        sso_required: open.organization.sso_required,
        role: open.role,
    }))
}

async fn accept_invitation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<InvitationToken>,
) -> Result<Json<Membership>, AccountError> {
    let caller = signed_in_caller(&state, &headers).await?;
    let open = state
        .db
        .open_invitation(&request.token)
        .await?
        .ok_or_else(dead_invitation)?;
    if caller.user.org_id.is_some() {
        return Err(refused(
            StatusCode::CONFLICT,
            "already_in_an_organization",
            "an account is in one organization at a time, leave the current one first",
        ));
    }
    if open.organization.sso_required && !caller.used_single_sign_on(&state.db).await? {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "sso_required",
            "this organization requires single sign-on",
        ));
    }
    if !state
        .db
        .accept_invitation(&request.token, caller.user.id)
        .await?
    {
        return Err(dead_invitation());
    }
    Ok(Json(Membership {
        organization: open.organization,
        role: open.role,
    }))
}

const END_EXPORTS: &str = "UPDATE asset_exports SET status = 'ERROR',
    error = 'the account that started this export no longer has access'
    WHERE created_by = ?1 AND status IN ('QUEUED', 'IN_PROGRESS')";

async fn transfer_and_leave(
    connection: &mut SqliteConnection,
    user_id: Uuid,
    org_id: Uuid,
    successor: &str,
) -> Result<u64, sqlx::Error> {
    // upload credentials outlive the membership, and the sweep fails an upload past its expiry
    sqlx::query(
        "UPDATE ion_uploads SET expires_at = ?
         WHERE asset_id IN (SELECT id FROM assets WHERE owner_id = ? AND org_id = ?)",
    )
    .bind(Timestamp::now().as_second())
    .bind(user_id.to_string())
    .bind(org_id.to_string())
    .execute(&mut *connection)
    .await?;
    let org_assets = "FROM assets WHERE owner_id = ?1 AND org_id = ?2";
    for statement in [
        format!(
            "DELETE FROM ion_archives WHERE owner_id = ?1 AND EXISTS (SELECT 1
             FROM json_each(ion_archives.asset_ids) AS member
             WHERE member.value IN (SELECT ion_id {org_assets}))"
        ),
        format!("{END_EXPORTS} AND asset_id IN (SELECT id {org_assets})"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .bind(user_id.to_string())
            .bind(org_id.to_string())
            .execute(&mut *connection)
            .await?;
    }
    let mut transferred = 0;
    for statement in [
        "UPDATE assets SET owner_id = ? WHERE owner_id = ? AND org_id = ?",
        "UPDATE tilesets SET owner_id = ? WHERE owner_id = ? AND org_id = ?",
    ] {
        transferred += sqlx::query(statement)
            .bind(successor)
            .bind(user_id.to_string())
            .bind(org_id.to_string())
            .execute(&mut *connection)
            .await?
            .rows_affected();
    }
    sqlx::query("DELETE FROM org_invitations WHERE org_id = ? AND created_by = ?")
        .bind(org_id.to_string())
        .bind(user_id.to_string())
        .execute(&mut *connection)
        .await?;
    sqlx::query("UPDATE users SET org_id = NULL, org_role = NULL WHERE id = ?")
        .bind(user_id.to_string())
        .execute(&mut *connection)
        .await?;
    Ok(transferred)
}

pub(crate) async fn end_credentials_of(
    connection: &mut SqliteConnection,
    user_id: Uuid,
) -> Result<(), sqlx::Error> {
    for statement in [
        "UPDATE ion_uploads SET expires_at = 0
         WHERE asset_id IN (SELECT id FROM assets WHERE owner_id = ?)",
        "UPDATE webhook_subscriptions SET active = 0 WHERE created_by = ?",
        "UPDATE scheduled_jobs SET enabled = 0 WHERE created_by = ?",
        "DELETE FROM api_key_usage WHERE key_id IN (SELECT id FROM api_keys WHERE created_by = ?)",
        "DELETE FROM api_keys WHERE created_by = ?",
        "DELETE FROM org_invitations WHERE created_by = ?",
        "DELETE FROM sessions WHERE user_id = ?",
        "DELETE FROM password_links WHERE user_id = ?",
        END_EXPORTS,
    ] {
        sqlx::query(statement)
            .bind(user_id.to_string())
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

const OPEN_INVITATION_CONDITION: &str = "token_digest = ? AND expires_at > ?
    AND EXISTS (SELECT 1 FROM users WHERE users.id = org_invitations.created_by
                AND (users.role = 'admin'
                     OR (users.org_id = org_invitations.org_id AND users.org_role = 'owner')))";

impl Database {
    pub(crate) async fn create_organization_tables(&self) -> Result<(), sqlx::Error> {
        for statement in [
            "CREATE TABLE IF NOT EXISTS org_invitations (
                id TEXT PRIMARY KEY,
                org_id TEXT NOT NULL REFERENCES organizations(id),
                role TEXT NOT NULL CHECK (role IN ('owner', 'member')),
                token_digest TEXT NOT NULL UNIQUE,
                created_by TEXT NOT NULL,
                created_at TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            )",
            "CREATE TRIGGER IF NOT EXISTS assets_get_the_org_of_their_owner
             AFTER INSERT ON assets BEGIN
                UPDATE assets SET org_id = (SELECT org_id FROM users WHERE id = NEW.owner_id)
                WHERE id = NEW.id;
             END",
            "CREATE TRIGGER IF NOT EXISTS tilesets_get_the_org_of_their_owner
             AFTER INSERT ON tilesets BEGIN
                UPDATE tilesets SET org_id = (SELECT org_id FROM users WHERE id = NEW.owner_id)
                WHERE id = NEW.id;
             END",
        ] {
            sqlx::query(statement).execute(&self.pool).await?;
        }
        Ok(())
    }

    pub(crate) async fn organization_of(
        &self,
        user: &User,
    ) -> Result<Option<Organization>, sqlx::Error> {
        match user.org_id {
            Some(org_id) => self.get_org(org_id).await,
            None => Ok(None),
        }
    }

    pub(crate) async fn membership_of(
        &self,
        user: &User,
    ) -> Result<Option<Membership>, sqlx::Error> {
        let Some(organization) = self.organization_of(user).await? else {
            return Ok(None);
        };
        let role = self.role_in_org(user.id, organization.id).await?;
        Ok(role.map(|role| Membership { organization, role }))
    }

    async fn role_in_org(
        &self,
        user_id: Uuid,
        org_id: Uuid,
    ) -> Result<Option<OrgRole>, sqlx::Error> {
        sqlx::query_scalar("SELECT org_role FROM users WHERE id = ? AND org_id = ?")
            .bind(user_id.to_string())
            .bind(org_id.to_string())
            .fetch_optional(&self.pool)
            .await
    }

    async fn update_org(&self, organization: &Organization) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE organizations SET name = ?, sso_required = ? WHERE id = ?")
            .bind(&organization.name)
            .bind(organization.sso_required)
            .bind(organization.id.to_string())
            .execute(&self.pool)
            .await?;
        self.session_changes.send_replace(());
        Ok(())
    }

    async fn list_org_members(&self, org_id: Uuid) -> Result<Vec<Member>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, name, email, org_role FROM users WHERE org_id = ? ORDER BY created_at, id",
        )
        .bind(org_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| Member {
                id: row.get("id"),
                name: row.get("name"),
                email: row.get("email"),
                role: row.get("org_role"),
            })
            .collect())
    }

    pub(crate) async fn set_org_role(
        &self,
        user_id: Uuid,
        org_id: Uuid,
        role: OrgRole,
    ) -> Result<bool, sqlx::Error> {
        let changed = sqlx::query(
            "UPDATE users SET org_role = ?1 WHERE id = ?2 AND org_id = ?3
               AND (?1 = 'owner' OR org_role = 'member' OR EXISTS (
                   SELECT 1 FROM users AS other
                   WHERE other.org_id = ?3 AND other.org_role = 'owner' AND other.id <> ?2))",
        )
        .bind(role)
        .bind(user_id.to_string())
        .bind(org_id.to_string())
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(changed == 1)
    }

    pub(crate) async fn leave_org(
        &self,
        user_id: Uuid,
        org_id: Uuid,
        successor: AssetSuccessor<'_>,
    ) -> Result<LeaveOutcome, sqlx::Error> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let is_member: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = ? AND org_id = ?)")
                .bind(user_id.to_string())
                .bind(org_id.to_string())
                .fetch_one(&mut *transaction)
                .await?;
        if !is_member {
            return Ok(LeaveOutcome::NotAMember);
        }
        let successor: Option<String> = match successor {
            AssetSuccessor::InstanceAdmin(subject) => Some(subject.to_string()),
            AssetSuccessor::Member(member) => {
                sqlx::query_scalar(
                    "SELECT id FROM users WHERE id = ?1 AND org_id = ?2 AND id <> ?3",
                )
                .bind(member.to_string())
                .bind(org_id.to_string())
                .bind(user_id.to_string())
                .fetch_optional(&mut *transaction)
                .await?
            }
            AssetSuccessor::OldestOwner => {
                sqlx::query_scalar(
                    "SELECT id FROM users WHERE org_id = ? AND org_role = 'owner' AND id <> ?
                     ORDER BY created_at, id LIMIT 1",
                )
                .bind(org_id.to_string())
                .bind(user_id.to_string())
                .fetch_optional(&mut *transaction)
                .await?
            }
        };
        let Some(successor) = successor else {
            return Ok(LeaveOutcome::NoSuccessor);
        };
        let transferred_assets =
            transfer_and_leave(&mut transaction, user_id, org_id, &successor).await?;
        transaction.commit().await?;
        Ok(LeaveOutcome::Left { transferred_assets })
    }

    pub(crate) async fn leave_org_for_oldest_owner(
        &self,
        user_id: Uuid,
        org_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let outcome = self
            .leave_org(user_id, org_id, AssetSuccessor::OldestOwner)
            .await?;
        Ok(outcome != LeaveOutcome::NoSuccessor)
    }

    pub(crate) async fn join_org(
        &self,
        user_id: Uuid,
        org_id: Uuid,
        role: OrgRole,
    ) -> Result<bool, sqlx::Error> {
        let joined = sqlx::query(
            "UPDATE users SET org_id = ?1, org_role = ?2
             WHERE id = ?3 AND org_id IS NULL
               AND EXISTS (SELECT 1 FROM organizations WHERE id = ?1)",
        )
        .bind(org_id.to_string())
        .bind(role)
        .bind(user_id.to_string())
        .execute(&self.pool)
        .await?
        .rows_affected();
        self.session_changes.send_replace(());
        Ok(joined == 1)
    }

    async fn create_invitation(
        &self,
        org_id: Uuid,
        invitation: &Invitation,
        token: &str,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query("DELETE FROM org_invitations WHERE expires_at <= ?")
            .bind(Timestamp::now().as_second())
            .execute(&self.pool)
            .await?;
        let created = sqlx::query(
            "INSERT INTO org_invitations (id, org_id, role, token_digest, created_by, created_at, expires_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
             WHERE (SELECT COUNT(*) FROM org_invitations WHERE org_id = ?2) < ?8",
        )
        .bind(&invitation.id)
        .bind(org_id.to_string())
        .bind(invitation.role)
        .bind(link_tokens::stored_digest(token))
        .bind(&invitation.created_by)
        .bind(&invitation.created_at)
        .bind(invitation.expires_at.as_second())
        .bind(MOST_OPEN_INVITATIONS)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(created == 1)
    }

    async fn list_invitations(&self, org_id: Uuid) -> Result<Vec<Invitation>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, role, created_by, created_at, expires_at FROM org_invitations
             WHERE org_id = ? AND expires_at > ? ORDER BY created_at DESC",
        )
        .bind(org_id.to_string())
        .bind(Timestamp::now().as_second())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(Invitation {
                    id: row.get("id"),
                    role: row.get("role"),
                    created_by: row.get("created_by"),
                    created_at: row.get("created_at"),
                    expires_at: Timestamp::from_second(row.get("expires_at"))
                        .map_err(|error| sqlx::Error::Decode(error.into()))?,
                })
            })
            .collect()
    }

    async fn delete_invitation(
        &self,
        org_id: Uuid,
        invitation_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let deleted = sqlx::query("DELETE FROM org_invitations WHERE org_id = ? AND id = ?")
            .bind(org_id.to_string())
            .bind(invitation_id.to_string())
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(deleted == 1)
    }

    async fn open_invitation(&self, token: &str) -> Result<Option<OpenInvitation>, sqlx::Error> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT org_id, role FROM org_invitations WHERE {OPEN_INVITATION_CONDITION}"
        )))
        .bind(link_tokens::stored_digest(token))
        .bind(Timestamp::now().as_second())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let org_id = Uuid::parse_str(row.get("org_id"))
            .map_err(|error| sqlx::Error::Decode(error.into()))?;
        let role = row.get("role");
        Ok(self
            .get_org(org_id)
            .await?
            .map(|organization| OpenInvitation { organization, role }))
    }

    async fn accept_invitation(&self, token: &str, user_id: Uuid) -> Result<bool, sqlx::Error> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let invitation = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM org_invitations WHERE {OPEN_INVITATION_CONDITION} RETURNING org_id, role"
        )))
        .bind(link_tokens::stored_digest(token))
        .bind(Timestamp::now().as_second())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(invitation) = invitation else {
            return Ok(false);
        };
        let joined = sqlx::query(
            "UPDATE users SET org_id = ?, org_role = ? WHERE id = ? AND org_id IS NULL",
        )
        .bind(invitation.get::<String, _>("org_id"))
        .bind(invitation.get::<OrgRole, _>("role"))
        .bind(user_id.to_string())
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        if joined == 0 {
            return Ok(false);
        }
        transaction.commit().await?;
        Ok(true)
    }

    pub async fn delete_user(
        &self,
        user_id: Uuid,
        asset_successor: &str,
    ) -> Result<(), sqlx::Error> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let org_id: Option<String> =
            sqlx::query_scalar("SELECT org_id FROM users WHERE id = ? AND org_id IS NOT NULL")
                .bind(user_id.to_string())
                .fetch_optional(&mut *transaction)
                .await?;
        if let Some(org_id) = org_id {
            let org_id =
                Uuid::parse_str(&org_id).map_err(|error| sqlx::Error::Decode(error.into()))?;
            transfer_and_leave(&mut transaction, user_id, org_id, asset_successor).await?;
        }
        end_credentials_of(&mut transaction, user_id).await?;
        for statement in [
            "DELETE FROM ion_archives WHERE owner_id = ?",
            "DELETE FROM login_failures WHERE user_id = ?",
            "DELETE FROM sso_identities WHERE user_id = ?",
            "INSERT INTO deleted_accounts (user_id) SELECT id FROM users WHERE id = ?",
            "DELETE FROM users WHERE id = ?",
        ] {
            sqlx::query(statement)
                .bind(user_id.to_string())
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        self.session_changes.send_replace(());
        Ok(())
    }
}
