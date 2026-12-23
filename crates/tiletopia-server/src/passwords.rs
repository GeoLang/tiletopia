use axum::extract::{Path, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::Json;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

use crate::AppState;
use crate::db::Database;
use crate::link_tokens;
use crate::request_limits::{LimitedRequest, caller_address, limit_by_address};
use crate::sessions::{SignInProof, signed_in_caller, start_session};
use crate::users::{
    AccountError, AuthResponse, User, check_new_password, check_password,
    hash_password_off_runtime, require_password_sign_in,
};

const EMAILED_LINK_LIFETIME: SignedDuration = SignedDuration::from_hours(1);
const ADMIN_LINK_LIFETIME: SignedDuration = SignedDuration::from_hours(24);

pub(crate) const PASSWORD_LINK_PARAMETER: &str = "password_reset";

#[derive(Deserialize)]
pub(crate) struct ForgotRequest {
    email: String,
}

pub(crate) async fn forgot(
    State(state): State<Arc<AppState>>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(request): Json<ForgotRequest>,
) -> Result<StatusCode, AccountError> {
    require_password_sign_in(&state)?;
    if state.sign_in.mailer.is_none() {
        return Err(AccountError::Coded {
            status: StatusCode::CONFLICT,
            code: "email_not_configured",
            reason: "this server sends no email, ask an admin for a password link".to_string(),
        });
    }
    limit_by_address(
        &state,
        LimitedRequest::PasswordLinkByAddress,
        &extensions,
        &headers,
    )
    .await?;
    // the answer leaves before the lookup, so its timing is the same for every address
    tokio::spawn(async move {
        if let Err(error) = email_link(&state, request.email.trim()).await {
            tracing::error!("sending a password link failed: {error}");
        }
    });
    Ok(StatusCode::ACCEPTED)
}

async fn email_link(state: &AppState, email: &str) -> Result<(), String> {
    let Some(mailer) = &state.sign_in.mailer else {
        return Err("no mail server is configured".to_string());
    };
    let claimed = state
        .db
        .claim_request(
            LimitedRequest::PasswordLinkByEmail,
            &email.to_ascii_lowercase(),
        )
        .await
        .map_err(|error| error.to_string())?;
    let account = state
        .db
        .get_user_by_email(email)
        .await
        .map_err(|error| error.to_string())?;
    let Some((user, Some(_))) = account.filter(|_| claimed) else {
        return Ok(());
    };
    let organization = state
        .db
        .organization_of(&user)
        .await
        .map_err(|error| error.to_string())?;
    if organization.is_some_and(|organization| organization.sso_required) {
        return Ok(());
    }
    let token = state
        .db
        .create_password_link(user.id, Timestamp::now() + EMAILED_LINK_LIFETIME)
        .await
        .map_err(|error| error.to_string())?;
    let url = state
        .sign_in
        .link(PASSWORD_LINK_PARAMETER, &token)
        .ok_or("no account page is configured")?;
    mailer
        .send(
            &user.email,
            "Reset your TileTopia password",
            format!(
                "Somebody asked to reset the password of your TileTopia account.\n\n\
                 Open this link to choose a new one. It works once, for one hour:\n\n{url}\n\n\
                 If it was not you, ignore this message. Your password stays the same.\n"
            ),
        )
        .await
}

#[derive(Serialize)]
pub(crate) struct PasswordLink {
    token: String,
    url: Option<String>,
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    expires_at: Timestamp,
}

pub(crate) async fn create_link(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<PasswordLink>), AccountError> {
    require_password_sign_in(&state)?;
    let user = state.db.get_user(id).await?.ok_or(StatusCode::NOT_FOUND)?;
    let expires_at = Timestamp::now() + ADMIN_LINK_LIFETIME;
    let token = state.db.create_password_link(user.id, expires_at).await?;
    Ok((
        StatusCode::CREATED,
        Json(PasswordLink {
            url: state.sign_in.link(PASSWORD_LINK_PARAMETER, &token),
            token,
            expires_at,
        }),
    ))
}

#[derive(Deserialize)]
pub(crate) struct ResetRequest {
    token: String,
    password: String,
}

fn dead_link() -> AccountError {
    AccountError::Coded {
        status: StatusCode::BAD_REQUEST,
        code: "invalid_link",
        reason: "this link has expired or was already used".to_string(),
    }
}

pub(crate) async fn reset(
    State(state): State<Arc<AppState>>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(request): Json<ResetRequest>,
) -> Result<StatusCode, AccountError> {
    require_password_sign_in(&state)?;
    limit_by_address(&state, LimitedRequest::PasswordReset, &extensions, &headers).await?;
    // an unknown link costs no argon2 hash
    if !state.db.is_password_link_live(&request.token).await? {
        return Err(dead_link());
    }
    check_new_password(&request.password)?;
    let password_hash = hash_password_off_runtime(request.password).await;
    if !state
        .db
        .reset_password(&request.token, &password_hash)
        .await?
    {
        return Err(dead_link());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(crate) struct ChangeRequest {
    current_password: String,
    new_password: String,
}

pub(crate) async fn change(
    State(state): State<Arc<AppState>>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(request): Json<ChangeRequest>,
) -> Result<Json<AuthResponse>, AccountError> {
    require_password_sign_in(&state)?;
    let user: User = signed_in_caller(&state, &headers).await?.user;
    check_new_password(&request.new_password)?;
    let address = caller_address(&state, &extensions, &headers);
    let stored_hash = state.db.password_hash_of(user.id).await?;
    check_password(
        &state,
        &user,
        stored_hash,
        request.current_password,
        &address,
    )
    .await?;
    let password_hash = hash_password_off_runtime(request.new_password).await;
    state.db.replace_password(user.id, &password_hash).await?;
    let token = start_session(
        &state.db,
        &user,
        SignInProof::Password {
            verified_hash: &password_hash,
        },
    )
    .await?;
    Ok(Json(AuthResponse { token, user }))
}

impl Database {
    pub(crate) async fn create_password_link_tables(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS password_links (
                token_digest TEXT PRIMARY KEY,
                user_id TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn create_password_link(
        &self,
        user_id: Uuid,
        expires_at: Timestamp,
    ) -> Result<String, sqlx::Error> {
        sqlx::query("DELETE FROM password_links WHERE expires_at <= ?")
            .bind(Timestamp::now().as_second())
            .execute(&self.pool)
            .await?;
        let token = link_tokens::generate();
        sqlx::query(
            "INSERT INTO password_links (token_digest, user_id, expires_at) VALUES (?, ?, ?)",
        )
        .bind(link_tokens::stored_digest(&token))
        .bind(user_id.to_string())
        .bind(expires_at.as_second())
        .execute(&self.pool)
        .await?;
        Ok(token)
    }

    async fn is_password_link_live(&self, token: &str) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM password_links WHERE token_digest = ? AND expires_at > ?)",
        )
        .bind(link_tokens::stored_digest(token))
        .bind(Timestamp::now().as_second())
        .fetch_one(&self.pool)
        .await
    }

    async fn reset_password(&self, token: &str, password_hash: &str) -> Result<bool, sqlx::Error> {
        let user_id: Option<String> = sqlx::query_scalar(
            "DELETE FROM password_links WHERE token_digest = ? AND expires_at > ? RETURNING user_id",
        )
        .bind(link_tokens::stored_digest(token))
        .bind(Timestamp::now().as_second())
        .fetch_optional(&self.pool)
        .await?;
        let Some(user_id) = user_id.and_then(|id| Uuid::parse_str(&id).ok()) else {
            return Ok(false);
        };
        self.replace_password(user_id, password_hash).await
    }

    async fn replace_password(
        &self,
        user_id: Uuid,
        password_hash: &str,
    ) -> Result<bool, sqlx::Error> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let replaced = sqlx::query(
            "UPDATE users SET password_hash = ?, failed_logins = 0, login_locked_until = NULL
             WHERE id = ?",
        )
        .bind(password_hash)
        .bind(user_id.to_string())
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        for statement in [
            "DELETE FROM sessions WHERE user_id = ?",
            "DELETE FROM password_links WHERE user_id = ?",
            "DELETE FROM login_failures WHERE user_id = ?",
        ] {
            sqlx::query(statement)
                .bind(user_id.to_string())
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        self.session_changes.send_replace(());
        Ok(replaced == 1)
    }

    pub(crate) async fn password_hash_of(
        &self,
        user_id: Uuid,
    ) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?")
            .bind(user_id.to_string())
            .fetch_one(&self.pool)
            .await
    }
}
