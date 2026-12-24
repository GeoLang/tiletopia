use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::sync::Arc;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{
    AuthenticatedClaims, RefusedWithReason, request_token, verify_token_with_secret,
};
use crate::db::Database;
use crate::users::{AccountError, User, UserRole, jwt_secret};

const SESSION_LIFETIME: SignedDuration = SignedDuration::from_hours(24);

const PASSWORD_METHOD: &str = "password";
const SINGLE_SIGN_ON_METHOD: &str = "sso";

pub(crate) enum SignInProof<'a> {
    Password { verified_hash: &'a str },
    SingleSignOn,
}

#[derive(Serialize)]
struct SignedClaims<'a> {
    sub: String,
    exp: i64,
    role: &'static str,
    sid: &'a str,
}

#[derive(Deserialize)]
struct SessionId {
    #[serde(default)]
    sid: Option<String>,
}

pub(crate) async fn start_session(
    db: &Database,
    user: &User,
    proof: SignInProof<'_>,
) -> Result<String, StatusCode> {
    let session_id = Uuid::new_v4().to_string();
    let expires_at = (Timestamp::now() + SESSION_LIFETIME).as_second();
    let created = db
        .create_session(&session_id, user.id, &proof, expires_at)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !created {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let claims = SignedClaims {
        sub: user.id.to_string(),
        exp: expires_at,
        role: user.role.claim_name(),
        sid: &session_id,
    };
    jsonwebtoken::EncodingKey::from_secret(jwt_secret().as_bytes())
        .and_then(|key| jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &key))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(crate) struct Caller {
    pub(crate) user: User,
    pub(crate) is_instance_admin: bool,
    session_id: Option<String>,
}

fn session_id_of(token: &str) -> Result<Option<String>, StatusCode> {
    platform_auth::decode_token::<SessionId>(token, &jwt_secret())
        .map(|claims| claims.sid)
        .map_err(|_| StatusCode::UNAUTHORIZED)
}

pub(crate) async fn signed_in_caller(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Caller, StatusCode> {
    let token = platform_auth::bearer_token(headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let authenticated = verify_token_with_secret(token, &jwt_secret())?;
    if authenticated.is_tool() {
        return Err(StatusCode::FORBIDDEN);
    }
    let user_id =
        Uuid::parse_str(&authenticated.claims.sub).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let user = state
        .db
        .get_user(user_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(Caller {
        user,
        is_instance_admin: authenticated.can_admin(),
        session_id: session_id_of(token)?,
    })
}

impl Caller {
    pub(crate) async fn used_single_sign_on(&self, db: &Database) -> Result<bool, sqlx::Error> {
        let method: Option<String> = sqlx::query_scalar("SELECT method FROM sessions WHERE id = ?")
            .bind(&self.session_id)
            .fetch_optional(&db.pool)
            .await?;
        Ok(method.as_deref() == Some(SINGLE_SIGN_ON_METHOD))
    }
}

pub(crate) async fn is_token_live(state: &AppState, token: &str) -> Result<bool, sqlx::Error> {
    let Ok(authenticated) = verify_token_with_secret(token, &jwt_secret()) else {
        return Ok(false);
    };
    let Ok(session_id) = session_id_of(token) else {
        return Ok(false);
    };
    let single_sign_on_only = state.sign_in.single_sign_on_only;
    match session_id {
        Some(session_id) => {
            state
                .db
                .session_allows(&session_id, &authenticated, single_sign_on_only)
                .await
        }
        None => {
            state
                .db
                .account_allows_token_without_session(&authenticated, single_sign_on_only)
                .await
        }
    }
}

pub(crate) async fn drop_ended_credentials(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Result<Response, RefusedWithReason> {
    let Some(token) = request_token(request.headers(), request.uri()).map(str::to_owned) else {
        return Ok(next.run(request).await);
    };
    let live = is_token_live(&state, &token).await.map_err(|error| {
        tracing::error!("reading the session of a request failed: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    // a token with a bad signature stays on the request, so its refusal is the one auth_middleware gives
    if !live && verify_token_with_secret(&token, &jwt_secret()).is_ok() {
        request.headers_mut().remove(AUTHORIZATION);
        request.headers_mut().remove(SEC_WEBSOCKET_PROTOCOL);
    }
    Ok(next.run(request).await)
}

pub(crate) async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<StatusCode, AccountError> {
    let caller = signed_in_caller(&state, &headers).await?;
    let session_id = caller.session_id.ok_or_else(|| {
        AccountError::Refused(
            StatusCode::BAD_REQUEST,
            "this token was not issued by a sign-in on this server".to_string(),
        )
    })?;
    state.db.end_session(&session_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn logout_all(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<StatusCode, AccountError> {
    let caller = signed_in_caller(&state, &headers).await?;
    state.db.end_sessions_of(caller.user.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn role_covers_token(stored_role: &str, authenticated: &AuthenticatedClaims) -> bool {
    let Some(stored_role) = UserRole::from_claim(stored_role) else {
        return false;
    };
    if authenticated.is_tool() {
        return !authenticated.can_write() || stored_role != UserRole::Viewer;
    }
    authenticated
        .claims
        .parsed_role()
        .is_some_and(|token_role| stored_role.covers(&token_role))
}

impl Database {
    pub(crate) async fn create_session_tables(&self) -> Result<(), sqlx::Error> {
        for statement in [
            "CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                user_id TEXT NOT NULL,
                method TEXT NOT NULL CHECK (method IN ('password', 'sso')),
                expires_at INTEGER NOT NULL
            )",
            "CREATE INDEX IF NOT EXISTS sessions_user_id ON sessions(user_id)",
            "CREATE TABLE IF NOT EXISTS deleted_accounts (user_id TEXT PRIMARY KEY)",
        ] {
            sqlx::query(statement).execute(&self.pool).await?;
        }
        Ok(())
    }

    async fn create_session(
        &self,
        session_id: &str,
        user_id: Uuid,
        proof: &SignInProof<'_>,
        expires_at: i64,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
            .bind(Timestamp::now().as_second())
            .execute(&self.pool)
            .await?;
        let (method, verified_hash) = match proof {
            SignInProof::Password { verified_hash } => (PASSWORD_METHOD, Some(*verified_hash)),
            SignInProof::SingleSignOn => (SINGLE_SIGN_ON_METHOD, None),
        };
        // a reset can finish between the password check and this insert
        let created = sqlx::query(
            "INSERT INTO sessions (id, user_id, method, expires_at)
             SELECT ?1, id, ?2, ?3 FROM users
             WHERE id = ?4 AND (?5 IS NULL OR password_hash = ?5)",
        )
        .bind(session_id)
        .bind(method)
        .bind(expires_at)
        .bind(user_id.to_string())
        .bind(verified_hash)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(created == 1)
    }

    async fn end_session(&self, session_id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        self.session_changes.send_replace(());
        Ok(())
    }

    async fn end_sessions_of(&self, user_id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM sessions WHERE user_id = ?")
            .bind(user_id.to_string())
            .execute(&self.pool)
            .await?;
        self.session_changes.send_replace(());
        Ok(())
    }

    async fn session_allows(
        &self,
        session_id: &str,
        authenticated: &AuthenticatedClaims,
        single_sign_on_only: bool,
    ) -> Result<bool, sqlx::Error> {
        let stored_role: Option<String> = sqlx::query_scalar(
            "SELECT users.role FROM sessions
             JOIN users ON users.id = sessions.user_id
             LEFT JOIN organizations ON organizations.id = users.org_id
             WHERE sessions.id = ? AND sessions.user_id = ? AND sessions.expires_at > ?
               AND (sessions.method = ?
                    OR NOT (? OR COALESCE(organizations.sso_required, 0)))",
        )
        .bind(session_id)
        .bind(&authenticated.claims.sub)
        .bind(Timestamp::now().as_second())
        .bind(SINGLE_SIGN_ON_METHOD)
        .bind(single_sign_on_only)
        .fetch_optional(&self.pool)
        .await?;
        Ok(stored_role.is_some_and(|role| role_covers_token(&role, authenticated)))
    }

    // geolang's tool tokens and tokens other services sign have no sid
    async fn account_allows_token_without_session(
        &self,
        authenticated: &AuthenticatedClaims,
        single_sign_on_only: bool,
    ) -> Result<bool, sqlx::Error> {
        let account = sqlx::query(
            "SELECT EXISTS (SELECT 1 FROM deleted_accounts WHERE user_id = ?1) AS deleted,
                    (SELECT role FROM users WHERE id = ?1) AS role,
                    EXISTS (SELECT 1 FROM users
                            JOIN organizations ON organizations.id = users.org_id
                            WHERE users.id = ?1 AND organizations.sso_required) AS sso_required",
        )
        .bind(&authenticated.claims.sub)
        .fetch_one(&self.pool)
        .await?;
        if account.get::<bool, _>("deleted") {
            return Ok(false);
        }
        if authenticated.is_tool() {
            let stored_role: Option<String> = account.get("role");
            return Ok(stored_role.is_none_or(|role| role_covers_token(&role, authenticated)));
        }
        Ok(!single_sign_on_only && !account.get::<bool, _>("sso_required"))
    }
}
