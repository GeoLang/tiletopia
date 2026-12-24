use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, COOKIE, LOCATION, REFERRER_POLICY, SET_COOKIE};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use jiff::{SignedDuration, Timestamp};
use reqwest::Url;
use serde::Deserialize;
use sqlx::Row;
use std::sync::Arc;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::AppState;
use crate::db::Database;
use crate::link_tokens::{self, is_pkce_challenge, pkce_challenge, stored_digest};
use crate::oidc::{AuthorizationRequest, Identity, Provider};
use crate::organizations::{OrgRole, end_credentials_of};
use crate::request_limits::{LimitedRequest, caller_address, limit_by_address};
use crate::rfc3339;
use crate::sessions::{SignInProof, signed_in_caller, start_session};
use crate::sign_in::page_with_result;
use crate::users::{AccountError, AuthResponse, User, UserRole, check_password};

pub(crate) const START_PATH: &str = "/api/v1/auth/sso/start";

const ATTEMPT_LIFETIME: SignedDuration = SignedDuration::from_mins(10);
const RESULT_LIFETIME: SignedDuration = SignedDuration::from_mins(1);
const MOST_OPEN_ATTEMPTS: i64 = 10_000;
const CODE_PARAMETER: &str = "sso_code";
const ERROR_PARAMETER: &str = "sso_error";

fn refused(status: StatusCode, code: &'static str, reason: &str) -> AccountError {
    AccountError::Coded {
        status,
        code,
        reason: reason.to_string(),
    }
}

fn configured_provider(state: &AppState) -> Result<&Provider, AccountError> {
    state.sign_in.provider.as_ref().ok_or_else(|| {
        refused(
            StatusCode::NOT_FOUND,
            "sso_not_configured",
            "this server has no single sign-on",
        )
    })
}

fn cookie_name(state: &str) -> String {
    format!("tiletopia_sso_{}", &stored_digest(state)[..16])
}

fn cookie(provider: &Provider, state: &str, value: &str, max_age_seconds: i64) -> String {
    let redirect_url = provider.redirect_url();
    let secure = if redirect_url.scheme() == "https" {
        "; Secure"
    } else {
        ""
    };
    format!(
        "{}={value}; Path={}; Max-Age={max_age_seconds}; HttpOnly; SameSite=Lax{secure}",
        cookie_name(state),
        redirect_url.path()
    )
}

fn presented_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(presented, _)| *presented == name)
        .map(|(_, value)| value)
}

fn redirect(location: &str, set_cookie: &str) -> Response {
    (
        StatusCode::SEE_OTHER,
        [
            (LOCATION, location),
            (SET_COOKIE, set_cookie),
            (CACHE_CONTROL, "no-store"),
            (REFERRER_POLICY, "no-referrer"),
        ],
    )
        .into_response()
}

#[derive(Deserialize)]
pub(crate) struct StartQuery {
    return_to: String,
    code_challenge: String,
}

struct Attempt {
    browser_secret_digest: String,
    nonce: String,
    code_verifier: String,
    return_to: String,
    page_challenge: String,
}

pub(crate) async fn start(
    State(state): State<Arc<AppState>>,
    extensions: Extensions,
    headers: HeaderMap,
    Query(query): Query<StartQuery>,
) -> Result<Response, AccountError> {
    let provider = configured_provider(&state)?;
    limit_by_address(
        &state,
        LimitedRequest::SingleSignOnStart,
        &extensions,
        &headers,
    )
    .await?;
    let return_to = Url::parse(&query.return_to)
        .ok()
        .filter(|page| state.sign_in.account_pages.contains(page))
        .ok_or_else(|| {
            refused(
                StatusCode::BAD_REQUEST,
                "unknown_page",
                "return_to is not one of this server's account pages",
            )
        })?;
    if !is_pkce_challenge(&query.code_challenge) {
        return Err(refused(
            StatusCode::BAD_REQUEST,
            "bad_challenge",
            "code_challenge is not a base64url SHA-256 digest",
        ));
    }

    let attempt_state = link_tokens::generate();
    let browser_secret = link_tokens::generate();
    let attempt = Attempt {
        browser_secret_digest: stored_digest(&browser_secret),
        nonce: link_tokens::generate(),
        code_verifier: link_tokens::generate(),
        return_to: return_to.to_string(),
        page_challenge: query.code_challenge,
    };
    let authorization_url = provider
        .authorization_url(AuthorizationRequest {
            state: &attempt_state,
            nonce: &attempt.nonce,
            code_verifier: &attempt.code_verifier,
        })
        .await
        .map_err(|error| {
            tracing::error!("starting a single sign-on failed: {error}");
            refused(
                StatusCode::BAD_GATEWAY,
                "provider_unavailable",
                "the sign-in provider did not answer",
            )
        })?;
    if !state.db.create_attempt(&attempt_state, &attempt).await? {
        return Err(StatusCode::TOO_MANY_REQUESTS.into());
    }
    Ok(redirect(
        authorization_url.as_str(),
        &cookie(
            provider,
            &attempt_state,
            &browser_secret,
            ATTEMPT_LIFETIME.as_secs(),
        ),
    ))
}

#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    state: String,
    code: Option<String>,
    iss: Option<String>,
    error: Option<String>,
}

pub(crate) async fn callback(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Result<Response, AccountError> {
    let provider = configured_provider(&state)?;
    let unknown_attempt = || {
        refused(
            StatusCode::BAD_REQUEST,
            "unknown_attempt",
            "this sign-in has expired, was already used or started in another browser",
        )
    };
    let browser_secret_digest = presented_cookie(&headers, &cookie_name(&query.state))
        .map(stored_digest)
        .ok_or_else(unknown_attempt)?;
    let attempt = state
        .db
        .take_attempt(&query.state)
        .await?
        .filter(|attempt| attempt.browser_secret_digest == browser_secret_digest)
        .ok_or_else(unknown_attempt)?;
    let return_to =
        Url::parse(&attempt.return_to).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let (parameter, value) = match finish_attempt(&state, provider, &attempt, &query).await? {
        Ok(result_code) => (CODE_PARAMETER, result_code),
        Err(error_code) => (ERROR_PARAMETER, error_code.to_string()),
    };
    Ok(redirect(
        &page_with_result(&return_to, parameter, &value),
        &cookie(provider, &query.state, "", 0),
    ))
}

async fn finish_attempt(
    state: &AppState,
    provider: &Provider,
    attempt: &Attempt,
    query: &CallbackQuery,
) -> Result<Result<String, &'static str>, AccountError> {
    match provider.is_answer_from_issuer(query.iss.as_deref()).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!("a single sign-on answer named another issuer");
            return Ok(Err("provider_error"));
        }
        Err(error) => {
            tracing::error!("finishing a single sign-on failed: {error}");
            return Ok(Err("provider_error"));
        }
    }
    if query.error.as_deref() == Some("access_denied") {
        return Ok(Err("access_denied"));
    }
    let Some(code) = query.code.as_deref().filter(|_| query.error.is_none()) else {
        return Ok(Err("provider_error"));
    };
    match provider
        .redeem(code, &attempt.code_verifier, &attempt.nonce)
        .await
    {
        Ok(identity) => Ok(Ok(state
            .db
            .create_result(&attempt.page_challenge, &identity)
            .await?)),
        Err(error) => {
            tracing::warn!("a single sign-on was refused: {error}");
            Ok(Err("provider_error"))
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct ExchangeRequest {
    code: String,
    code_verifier: String,
}

async fn redeem_result(
    state: &AppState,
    code: &str,
    code_verifier: &str,
) -> Result<Identity, AccountError> {
    let identity = state
        .db
        .take_result(code)
        .await?
        .filter(|(page_challenge, _)| {
            pkce_challenge(code_verifier)
                .as_bytes()
                .ct_eq(page_challenge.as_bytes())
                .into()
        })
        .map(|(_, identity)| identity)
        .ok_or_else(|| {
            refused(
                StatusCode::BAD_REQUEST,
                "invalid_code",
                "this sign-in code has expired, was already used or belongs to another page",
            )
        })?;
    let provider = configured_provider(state)?;
    let has_served_email = identity.email_verified
        && identity
            .email
            .as_deref()
            .is_some_and(|email| provider.serves_email(email));
    if provider.has_email_domains() && !has_served_email {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "email_not_allowed",
            "this server accepts single sign-on only with a verified email address of its own domains",
        ));
    }
    Ok(identity)
}

pub(crate) async fn exchange(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ExchangeRequest>,
) -> Result<Json<AuthResponse>, AccountError> {
    let identity = redeem_result(&state, &request.code, &request.code_verifier).await?;
    let user_id = account_for(&state, &identity).await?;
    apply_assignments(&state, user_id, &identity).await?;
    state.db.record_login(user_id, Timestamp::now()).await?;
    let user = state
        .db
        .get_user(user_id)
        .await?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let token = start_session(&state.db, &user, SignInProof::SingleSignOn).await?;
    Ok(Json(AuthResponse { token, user }))
}

async fn account_for(state: &AppState, identity: &Identity) -> Result<Uuid, AccountError> {
    let issuer = configured_provider(state)?.issuer();
    if let Some(user_id) = state.db.linked_account(issuer, &identity.subject).await? {
        return Ok(user_id);
    }
    let Some(email) = identity
        .email
        .as_deref()
        .filter(|email| identity.email_verified && email.contains('@'))
    else {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "email_not_verified",
            "the sign-in provider has not verified this account's email address",
        ));
    };
    let Some((user, _)) = state.db.get_user_by_email(email).await? else {
        return create_account(state, issuer, identity, email).await;
    };
    if state.db.has_linked_identity(user.id).await? {
        return Err(refused(
            StatusCode::CONFLICT,
            "account_linked_elsewhere",
            "the account with this email address belongs to another single sign-on identity, ask an admin",
        ));
    }
    let password_is_unusable = state.sign_in.single_sign_on_only
        || state
            .db
            .organization_of(&user)
            .await?
            .is_some_and(|organization| organization.sso_required);
    if !password_is_unusable {
        return Err(refused(
            StatusCode::CONFLICT,
            "account_exists",
            "an account with this email address already exists, sign in with its password and connect single sign-on from there",
        ));
    }
    // signup never checked who has this address, so whoever set the password loses it
    state
        .db
        .hand_account_to_identity(user.id, issuer, &identity.subject)
        .await?;
    Ok(user.id)
}

async fn create_account(
    state: &AppState,
    issuer: &str,
    identity: &Identity,
    email: &str,
) -> Result<Uuid, AccountError> {
    let user = User {
        id: Uuid::new_v4(),
        email: email.to_string(),
        name: identity.name.clone().unwrap_or_else(|| email.to_string()),
        role: UserRole::Viewer,
        org_id: None,
        created_at: Timestamp::now(),
        last_login: None,
    };
    let created = state
        .db
        .create_linked_account(
            &user,
            issuer,
            &identity.subject,
            state.account_limits.max_users,
        )
        .await?;
    if !created {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "server_full",
            "this server takes no more accounts",
        ));
    }
    Ok(user.id)
}

async fn apply_assignments(
    state: &AppState,
    user_id: Uuid,
    identity: &Identity,
) -> Result<(), AccountError> {
    if let Some(role) = &identity.role {
        state.db.set_user_role(user_id, role).await?;
    }
    let user = state
        .db
        .get_user(user_id)
        .await?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if user.org_id == identity.org_id {
        return Ok(());
    }
    let provider = configured_provider(state)?;
    if let Some(org_id) = user.org_id {
        let provider_decides = identity.org_id.is_some() || provider.assigns_org(org_id);
        if !provider_decides {
            return Ok(());
        }
        if !state.db.leave_org_for_oldest_owner(user_id, org_id).await? {
            tracing::warn!(
                "{user_id} is the last owner of organization {org_id}, single sign-on left the membership as it was"
            );
            return Ok(());
        }
        crate::archives::remove_files_without_rows(state).await;
    }
    if let Some(org_id) = identity.org_id
        && !state.db.join_org(user_id, org_id, OrgRole::Member).await?
    {
        tracing::error!("single sign-on assigns organization {org_id}, which does not exist");
    }
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct LinkRequest {
    code: String,
    code_verifier: String,
    password: String,
}

pub(crate) async fn link(
    State(state): State<Arc<AppState>>,
    extensions: Extensions,
    headers: HeaderMap,
    Json(request): Json<LinkRequest>,
) -> Result<StatusCode, AccountError> {
    let user = signed_in_caller(&state, &headers).await?.user;
    // a stolen session must not be able to add a lasting way in
    let address = caller_address(&state, &extensions, &headers);
    let stored_hash = state.db.password_hash_of(user.id).await?;
    check_password(&state, &user, stored_hash, request.password, &address).await?;
    let identity = redeem_result(&state, &request.code, &request.code_verifier).await?;
    let issuer = configured_provider(&state)?.issuer();
    let linked = state
        .db
        .link_identity(user.id, issuer, &identity.subject)
        .await?;
    if !linked {
        return Err(refused(
            StatusCode::CONFLICT,
            "already_linked",
            "this account or this single sign-on identity is already connected",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

impl Database {
    pub(crate) async fn create_single_sign_on_tables(&self) -> Result<(), sqlx::Error> {
        for statement in [
            "CREATE TABLE IF NOT EXISTS sso_identities (
                issuer TEXT NOT NULL,
                subject TEXT NOT NULL,
                user_id TEXT NOT NULL UNIQUE,
                PRIMARY KEY (issuer, subject)
            )",
            "CREATE TABLE IF NOT EXISTS sso_attempts (
                state_digest TEXT PRIMARY KEY,
                browser_secret_digest TEXT NOT NULL,
                nonce TEXT NOT NULL,
                code_verifier TEXT NOT NULL,
                return_to TEXT NOT NULL,
                page_challenge TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS sso_results (
                code_digest TEXT PRIMARY KEY,
                page_challenge TEXT NOT NULL,
                identity TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            )",
        ] {
            sqlx::query(statement).execute(&self.pool).await?;
        }
        Ok(())
    }

    async fn create_attempt(&self, state: &str, attempt: &Attempt) -> Result<bool, sqlx::Error> {
        let now = Timestamp::now();
        sqlx::query("DELETE FROM sso_attempts WHERE expires_at <= ?")
            .bind(now.as_second())
            .execute(&self.pool)
            .await?;
        let created = sqlx::query(
            "INSERT INTO sso_attempts (state_digest, browser_secret_digest, nonce, code_verifier, return_to, page_challenge, expires_at)
             SELECT ?, ?, ?, ?, ?, ?, ? WHERE (SELECT COUNT(*) FROM sso_attempts) < ?",
        )
        .bind(stored_digest(state))
        .bind(&attempt.browser_secret_digest)
        .bind(&attempt.nonce)
        .bind(&attempt.code_verifier)
        .bind(&attempt.return_to)
        .bind(&attempt.page_challenge)
        .bind((now + ATTEMPT_LIFETIME).as_second())
        .bind(MOST_OPEN_ATTEMPTS)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(created == 1)
    }

    async fn take_attempt(&self, state: &str) -> Result<Option<Attempt>, sqlx::Error> {
        let row = sqlx::query(
            "DELETE FROM sso_attempts WHERE state_digest = ? AND expires_at > ?
             RETURNING browser_secret_digest, nonce, code_verifier, return_to, page_challenge",
        )
        .bind(stored_digest(state))
        .bind(Timestamp::now().as_second())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| Attempt {
            browser_secret_digest: row.get("browser_secret_digest"),
            nonce: row.get("nonce"),
            code_verifier: row.get("code_verifier"),
            return_to: row.get("return_to"),
            page_challenge: row.get("page_challenge"),
        }))
    }

    async fn create_result(
        &self,
        page_challenge: &str,
        identity: &Identity,
    ) -> Result<String, sqlx::Error> {
        let now = Timestamp::now();
        sqlx::query("DELETE FROM sso_results WHERE expires_at <= ?")
            .bind(now.as_second())
            .execute(&self.pool)
            .await?;
        let code = link_tokens::generate();
        sqlx::query(
            "INSERT INTO sso_results (code_digest, page_challenge, identity, expires_at) VALUES (?, ?, ?, ?)",
        )
        .bind(stored_digest(&code))
        .bind(page_challenge)
        .bind(sqlx::types::Json(identity))
        .bind((now + RESULT_LIFETIME).as_second())
        .execute(&self.pool)
        .await?;
        Ok(code)
    }

    async fn take_result(&self, code: &str) -> Result<Option<(String, Identity)>, sqlx::Error> {
        let row = sqlx::query(
            "DELETE FROM sso_results WHERE code_digest = ? AND expires_at > ?
             RETURNING page_challenge, identity",
        )
        .bind(stored_digest(code))
        .bind(Timestamp::now().as_second())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| {
            let identity: sqlx::types::Json<Identity> = row.get("identity");
            (row.get("page_challenge"), identity.0)
        }))
    }

    async fn linked_account(
        &self,
        issuer: &str,
        subject: &str,
    ) -> Result<Option<Uuid>, sqlx::Error> {
        let user_id: Option<String> = sqlx::query_scalar(
            "SELECT user_id FROM sso_identities WHERE issuer = ? AND subject = ?",
        )
        .bind(issuer)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await?;
        user_id
            .map(|id| Uuid::parse_str(&id).map_err(|error| sqlx::Error::Decode(error.into())))
            .transpose()
    }

    pub(crate) async fn has_linked_identity(&self, user_id: Uuid) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sso_identities WHERE user_id = ?)")
            .bind(user_id.to_string())
            .fetch_one(&self.pool)
            .await
    }

    async fn link_identity(
        &self,
        user_id: Uuid,
        issuer: &str,
        subject: &str,
    ) -> Result<bool, sqlx::Error> {
        let linked = sqlx::query(
            "INSERT INTO sso_identities (issuer, subject, user_id) VALUES (?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(issuer)
        .bind(subject)
        .bind(user_id.to_string())
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(linked == 1)
    }

    async fn hand_account_to_identity(
        &self,
        user_id: Uuid,
        issuer: &str,
        subject: &str,
    ) -> Result<(), sqlx::Error> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("INSERT INTO sso_identities (issuer, subject, user_id) VALUES (?, ?, ?)")
            .bind(issuer)
            .bind(subject)
            .bind(user_id.to_string())
            .execute(&mut *transaction)
            .await?;
        sqlx::query("UPDATE users SET password_hash = NULL WHERE id = ?")
            .bind(user_id.to_string())
            .execute(&mut *transaction)
            .await?;
        end_credentials_of(&mut transaction, user_id).await?;
        transaction.commit().await?;
        self.session_changes.send_replace(());
        Ok(())
    }

    async fn create_linked_account(
        &self,
        user: &User,
        issuer: &str,
        subject: &str,
        max_users: Option<u64>,
    ) -> Result<bool, sqlx::Error> {
        let most_users = max_users
            .and_then(|limit| i64::try_from(limit).ok())
            .unwrap_or(i64::MAX);
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let created = sqlx::query(
            "INSERT INTO users (id, email, name, role, created_at)
             SELECT ?, ?, ?, ?, ? WHERE (SELECT COUNT(*) FROM users) < ?",
        )
        .bind(user.id.to_string())
        .bind(&user.email)
        .bind(&user.name)
        .bind(user.role.claim_name())
        .bind(rfc3339::format(user.created_at))
        .bind(most_users)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        if created == 0 {
            return Ok(false);
        }
        sqlx::query("INSERT INTO sso_identities (issuer, subject, user_id) VALUES (?, ?, ?)")
            .bind(issuer)
            .bind(subject)
            .bind(user.id.to_string())
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(true)
    }
}
