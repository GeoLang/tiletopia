use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::{StatusCode, Uri, request::Parts};
use axum::response::{IntoResponse, Json};
use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::allowed_urls::AllowedUrl;
use crate::api_keys::{
    ApiKey, KeyCaller, KeyGrant, RateLimitTier, Scope, generate_key, hash_presented_key,
};
use crate::audit::AuditedResource;
use crate::auth::{Claims, names_global_layer};
use crate::ion_account::{
    ItemList, Page, QueryParameters, bad_request, database_failed, parsed_body,
};
use crate::ion_compat::{IonError, ion_error};
use crate::key_usage::{DAYS_KEPT, first_day_of, today, usage_since};
use crate::{AppState, may_view_asset, rfc3339, users};

const MAX_NAME_CHARS: usize = 120;
const MOST_TOKENS_PER_ACCOUNT: usize = 1000;
const MOST_ASSET_IDS: usize = 1000;
const MOST_ALLOWED_URLS: usize = 100;
const DEFAULT_USAGE_DAYS: usize = 30;
const DEFAULT_TOKEN_NAME: &str = "Default Token";
const UNNAMED_TOKEN: &str = "New Token";

pub(crate) struct TokenCaller {
    account: Uuid,
    claims: Claims,
    key: Option<Arc<KeyCaller>>,
}

impl TokenCaller {
    fn is_admin_session(&self) -> bool {
        self.key.is_none() && self.claims.can_admin()
    }

    fn check_grant(&self, grant: &KeyGrant) -> Result<(), IonError> {
        let Some(caller) = &self.key else {
            return Ok(());
        };
        match grant.first_excess_over(&caller.key.grant) {
            None => Ok(()),
            Some(field) => Err(ion_error(
                StatusCode::FORBIDDEN,
                format!("{field} go past those of the token this request was made with"),
            )),
        }
    }
}

impl FromRequestParts<Arc<AppState>> for TokenCaller {
    type Rejection = IonError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, IonError> {
        let key = parts.extensions.get::<Arc<KeyCaller>>().cloned();
        let claims = match &key {
            Some(caller) => caller.claims.clone(),
            None => users::claims_from_headers(&parts.headers)
                .map_err(|status| ion_error(status, "no valid token"))?,
        };
        // tool tokens have no role, and one that could make tokens would outlive its own expiry
        if claims.parsed_role().is_none() {
            return Err(ion_error(
                StatusCode::FORBIDDEN,
                "tokens are managed with a login or an access token",
            ));
        }
        let stored = match Uuid::parse_str(&claims.sub) {
            Ok(id) => state.db.get_user(id).await.map_err(database_failed)?,
            Err(_) => None,
        };
        let account = stored.ok_or_else(|| {
            ion_error(
                StatusCode::FORBIDDEN,
                "tokens need an account on this server, and this login has none",
            )
        })?;
        Ok(Self {
            account: account.id,
            claims,
            key,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenMetadata {
    id: Uuid,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    is_default: bool,
    date_added: String,
    date_modified: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    date_last_used: Option<String>,
    scopes: Vec<Scope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    asset_ids: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_urls: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expiration: Option<String>,
    tier: RateLimitTier,
    creator_id: Uuid,
}

fn token_metadata(key: ApiKey, token: Option<String>) -> TokenMetadata {
    TokenMetadata {
        id: key.id,
        name: key.name,
        token,
        is_default: key.is_default,
        date_added: rfc3339::format_zulu(key.created_at),
        date_modified: rfc3339::format_zulu(key.modified_at),
        date_last_used: key.last_used_at.map(rfc3339::format_zulu),
        scopes: key.grant.scopes,
        asset_ids: key.grant.asset_ids,
        allowed_urls: key.grant.allowed_urls.map(|urls| {
            urls.iter()
                .map(|allowed| allowed.as_str().to_string())
                .collect()
        }),
        expiration: key.grant.expires_at.map(rfc3339::format_zulu),
        tier: key.tier,
        creator_id: key.created_by,
    }
}

fn new_credentials() -> (String, String) {
    let token = generate_key();
    let key_hash = hash_presented_key(&token).expect("a freshly generated key is well formed");
    (token, key_hash)
}

async fn default_key(state: &AppState, account: Uuid) -> Result<ApiKey, IonError> {
    let stored = async || {
        let keys = state.db.api_keys_of(account).await?;
        Ok(keys.into_iter().find(|key| key.is_default))
    };
    if let Some(key) = stored().await.map_err(database_failed)? {
        return Ok(key);
    }
    let now = Timestamp::now();
    let (_, key_hash) = new_credentials();
    let key = ApiKey {
        id: Uuid::new_v4(),
        name: DEFAULT_TOKEN_NAME.to_string(),
        key_hash,
        grant: KeyGrant {
            scopes: vec![Scope::AssetsRead, Scope::Geocode],
            asset_ids: None,
            allowed_urls: None,
            expires_at: None,
        },
        tier: RateLimitTier::Pro,
        is_default: true,
        created_by: account,
        created_at: now,
        modified_at: now,
        last_used_at: None,
    };
    state
        .db
        .create_api_key(&key)
        .await
        .map_err(database_failed)?;
    stored()
        .await
        .map_err(database_failed)?
        .ok_or_else(|| ion_error(StatusCode::NOT_FOUND, "no default token"))
}

async fn save_usage(state: &AppState) -> Result<(), IonError> {
    state
        .key_usage
        .save(&state.db)
        .await
        .map_err(database_failed)
}

async fn requested_keys(
    state: &AppState,
    caller: &TokenCaller,
    parameters: &QueryParameters,
) -> Result<Vec<ApiKey>, IonError> {
    match parameters.one("allAccounts") {
        Some("true") if caller.is_admin_session() => state.db.list_api_keys().await,
        Some("true") => {
            return Err(ion_error(
                StatusCode::FORBIDDEN,
                "allAccounts needs the login of an admin",
            ));
        }
        _ => state.db.api_keys_of(caller.account).await,
    }
    .map_err(database_failed)
}

pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    caller: TokenCaller,
) -> Result<impl IntoResponse, IonError> {
    let parameters = QueryParameters::from_uri(&uri)?;
    let page = Page::requested(&parameters)?;
    let descending = parameters.descending()?;
    let keywords = parameters.keywords();
    save_usage(&state).await?;
    default_key(&state, caller.account).await?;
    let mut keys = requested_keys(&state, &caller, &parameters).await?;
    keys.retain(|key| {
        let name = key.name.to_lowercase();
        keywords.iter().all(|keyword| name.contains(keyword))
    });
    match parameters.one("sortBy") {
        None => {}
        Some("NAME") => keys.sort_by_key(|key| key.name.to_lowercase()),
        Some("LAST_USED") => keys.sort_by_key(|key| key.last_used_at),
        Some(other) => {
            return Err(bad_request(format!(
                "sortBy {other}: accepted values are NAME and LAST_USED"
            )));
        }
    }
    if descending {
        keys.reverse();
    }
    let (keys, has_next) = page.of(keys);
    let items = keys
        .into_iter()
        .map(|key| token_metadata(key, None))
        .collect();
    Ok((
        page.links(&state, uri.path(), &parameters, has_next),
        Json(ItemList { items }),
    ))
}

fn checked_name(name: Option<String>) -> Result<String, String> {
    let Some(name) = name else {
        return Ok(UNNAMED_TOKEN.to_string());
    };
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("name takes 1 to {MAX_NAME_CHARS} characters"));
    }
    Ok(name.to_string())
}

fn checked_scopes(names: &[String]) -> Result<Vec<Scope>, String> {
    if names.is_empty() {
        return Err("scopes is empty, a token needs at least one".to_string());
    }
    let mut scopes = Vec::new();
    for name in names {
        let scope = Scope::from_name(name).ok_or_else(|| {
            let known: Vec<&str> = Scope::ALL.iter().map(|scope| scope.name()).collect();
            format!("unknown scope {name:?}, expected {}", known.join(", "))
        })?;
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    Ok(scopes)
}

fn checked_urls(texts: Option<Vec<String>>) -> Result<Option<Vec<AllowedUrl>>, String> {
    let Some(texts) = texts else {
        return Ok(None);
    };
    if texts.is_empty() || texts.len() > MOST_ALLOWED_URLS {
        return Err(format!(
            "allowedUrls takes 1 to {MOST_ALLOWED_URLS} URLs, leave it out to allow every page"
        ));
    }
    texts
        .iter()
        .map(|text| AllowedUrl::parse(text))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
        .map_err(|reason| format!("allowedUrls: {reason}"))
}

fn checked_expiration(expiration: Option<Timestamp>) -> Result<Option<Timestamp>, String> {
    match expiration {
        Some(expiry) if expiry <= Timestamp::now() => Err("expiration is in the past".to_string()),
        _ => Ok(expiration),
    }
}

fn checked_tier(name: Option<&str>) -> Result<RateLimitTier, String> {
    let Some(name) = name else {
        return Ok(RateLimitTier::Pro);
    };
    RateLimitTier::from_name(name).ok_or_else(|| {
        let known: Vec<&str> = RateLimitTier::ALL.iter().map(|tier| tier.name()).collect();
        format!("unknown tier {name:?}, expected {}", known.join(", "))
    })
}

enum AssetIdsRefusal {
    Invalid(String),
    Database(sqlx::Error),
}

async fn checked_asset_ids(
    state: &AppState,
    claims: &Claims,
    asset_ids: Option<Vec<i64>>,
) -> Result<Option<Vec<i64>>, AssetIdsRefusal> {
    let Some(asset_ids) = asset_ids else {
        return Ok(None);
    };
    if asset_ids.is_empty() || asset_ids.len() > MOST_ASSET_IDS {
        return Err(AssetIdsRefusal::Invalid(format!(
            "assetIds takes 1 to {MOST_ASSET_IDS} ids, leave it out for every asset you own"
        )));
    }
    for ion_id in &asset_ids {
        let found = state
            .db
            .get_asset_by_ion_id(*ion_id)
            .await
            .map_err(AssetIdsRefusal::Database)?;
        let is_viewable =
            found.is_some_and(|(asset, _)| may_view_asset(claims, asset.owner_id.as_deref()));
        if !is_viewable && !names_global_layer(state, &ion_id.to_string()) {
            return Err(AssetIdsRefusal::Invalid(format!("no asset {ion_id}")));
        }
    }
    Ok(Some(asset_ids))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct NewToken {
    name: Option<String>,
    scopes: Vec<String>,
    asset_ids: Option<Vec<i64>>,
    allowed_urls: Option<Vec<String>>,
    expiration: Option<Timestamp>,
    tier: Option<String>,
}

// ion's openapi file answers an invalid POST /v2/tokens with 409
fn invalid_token(message: impl Into<String>) -> IonError {
    ion_error(StatusCode::CONFLICT, message)
}

pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    caller: TokenCaller,
    body: Result<Json<NewToken>, JsonRejection>,
) -> Result<(Extension<AuditedResource>, Json<TokenMetadata>), IonError> {
    let Json(request) = body.map_err(|rejection| invalid_token(rejection.body_text()))?;
    let name = checked_name(request.name).map_err(invalid_token)?;
    let tier = checked_tier(request.tier.as_deref()).map_err(invalid_token)?;
    let grant = KeyGrant {
        scopes: checked_scopes(&request.scopes).map_err(invalid_token)?,
        asset_ids: checked_asset_ids(&state, &caller.claims, request.asset_ids)
            .await
            .map_err(|refusal| match refusal {
                AssetIdsRefusal::Invalid(reason) => invalid_token(reason),
                AssetIdsRefusal::Database(error) => database_failed(error),
            })?,
        allowed_urls: checked_urls(request.allowed_urls).map_err(invalid_token)?,
        expires_at: checked_expiration(request.expiration).map_err(invalid_token)?,
    };
    caller.check_grant(&grant)?;
    let held = state
        .db
        .api_keys_of(caller.account)
        .await
        .map_err(database_failed)?;
    if held.len() >= MOST_TOKENS_PER_ACCOUNT {
        return Err(invalid_token(format!(
            "an account has {MOST_TOKENS_PER_ACCOUNT} tokens at most"
        )));
    }

    let now = Timestamp::now();
    let (token, key_hash) = new_credentials();
    let key = ApiKey {
        id: Uuid::new_v4(),
        name,
        key_hash,
        grant,
        tier,
        is_default: false,
        created_by: caller.account,
        created_at: now,
        modified_at: now,
        last_used_at: None,
    };
    state
        .db
        .create_api_key(&key)
        .await
        .map_err(database_failed)?;
    Ok((
        Extension(AuditedResource(key.id.to_string())),
        Json(token_metadata(key, Some(token))),
    ))
}

pub(crate) async fn read_default(
    State(state): State<Arc<AppState>>,
    caller: TokenCaller,
) -> Result<Json<TokenMetadata>, IonError> {
    save_usage(&state).await?;
    let key = default_key(&state, caller.account).await?;
    Ok(Json(token_metadata(key, None)))
}

async fn key_of(
    state: &AppState,
    id: &str,
    may_open: impl Fn(&ApiKey) -> bool,
) -> Result<ApiKey, IonError> {
    let missing = || ion_error(StatusCode::NOT_FOUND, format!("no token {id}"));
    let key_id = Uuid::parse_str(id).map_err(|_| missing())?;
    state
        .db
        .api_key_by_id(key_id)
        .await
        .map_err(database_failed)?
        .filter(may_open)
        .ok_or_else(missing)
}

pub(crate) async fn read(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: TokenCaller,
) -> Result<Json<TokenMetadata>, IonError> {
    save_usage(&state).await?;
    let key = key_of(&state, &id, |key| {
        key.created_by == caller.account || caller.is_admin_session()
    })
    .await?;
    Ok(Json(token_metadata(key, None)))
}

fn null_or_value<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TokenChange {
    name: Option<String>,
    scopes: Option<Vec<String>>,
    #[serde(default, deserialize_with = "null_or_value")]
    asset_ids: Option<Option<Vec<i64>>>,
    #[serde(default, deserialize_with = "null_or_value")]
    allowed_urls: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "null_or_value")]
    expiration: Option<Option<Timestamp>>,
    #[serde(default)]
    regenerate: bool,
    tier: Option<String>,
}

impl TokenChange {
    fn only_regenerates(&self) -> bool {
        self.name.is_none()
            && self.scopes.is_none()
            && self.asset_ids.is_none()
            && self.allowed_urls.is_none()
            && self.expiration.is_none()
            && self.tier.is_none()
    }
}

pub(crate) async fn change(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: TokenCaller,
    body: Result<Json<TokenChange>, JsonRejection>,
) -> Result<Json<TokenMetadata>, IonError> {
    // an admin deletes another account's token but gets no working copy of it
    let read = key_of(&state, &id, |key| key.created_by == caller.account).await?;
    let change = parsed_body(body)?;
    if read.is_default && !change.only_regenerates() {
        return Err(bad_request(
            "the default token takes no change other than regenerate",
        ));
    }

    let mut changed = read.clone();
    if change.name.is_some() {
        changed.name = checked_name(change.name).map_err(bad_request)?;
    }
    if change.tier.is_some() {
        changed.tier = checked_tier(change.tier.as_deref()).map_err(bad_request)?;
    }
    if let Some(scopes) = &change.scopes {
        changed.grant.scopes = checked_scopes(scopes).map_err(bad_request)?;
    }
    if let Some(asset_ids) = change.asset_ids {
        changed.grant.asset_ids = checked_asset_ids(&state, &caller.claims, asset_ids)
            .await
            .map_err(|refusal| match refusal {
                AssetIdsRefusal::Invalid(reason) => bad_request(reason),
                AssetIdsRefusal::Database(error) => database_failed(error),
            })?;
    }
    if let Some(allowed_urls) = change.allowed_urls {
        changed.grant.allowed_urls = checked_urls(allowed_urls).map_err(bad_request)?;
    }
    if let Some(expiration) = change.expiration {
        changed.grant.expires_at = checked_expiration(expiration).map_err(bad_request)?;
    }
    caller.check_grant(&changed.grant)?;

    let regenerates = change.regenerate
        || changed.grant.asset_ids != read.grant.asset_ids
        || changed.grant.allowed_urls != read.grant.allowed_urls
        || changed.grant.expires_at != read.grant.expires_at;
    let token = regenerates.then(|| {
        let (token, key_hash) = new_credentials();
        changed.key_hash = key_hash;
        token
    });
    changed.modified_at = Timestamp::now();
    let replaced = state
        .db
        .replace_api_key(&read, &changed)
        .await
        .map_err(database_failed)?;
    if !replaced {
        return Err(ion_error(
            StatusCode::CONFLICT,
            "the token changed while this request ran, read it again",
        ));
    }
    Ok(Json(token_metadata(changed, token)))
}

pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: TokenCaller,
) -> Result<StatusCode, IonError> {
    let key = key_of(&state, &id, |key| {
        key.created_by == caller.account || caller.is_admin_session()
    })
    .await?;
    if key.is_default {
        return Err(bad_request(
            "the default token cannot be deleted, regenerate it to stop the old one",
        ));
    }
    state
        .db
        .delete_api_key(key.id)
        .await
        .map_err(database_failed)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn usage(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    caller: TokenCaller,
) -> Result<Json<serde_json::Value>, IonError> {
    let parameters = QueryParameters::from_uri(&uri)?;
    let days = parameters.count("days", DEFAULT_USAGE_DAYS)?;
    let days = i32::try_from(days)
        .ok()
        .filter(|days| *days <= DAYS_KEPT)
        .ok_or_else(|| bad_request(format!("days takes a whole number from 1 to {DAYS_KEPT}")))?;
    save_usage(&state).await?;
    let mut keys = requested_keys(&state, &caller, &parameters).await?;
    if let Some(id) = parameters.one("tokenId") {
        keys.retain(|key| key.id.to_string() == id);
        if keys.is_empty() {
            return Err(ion_error(StatusCode::NOT_FOUND, format!("no token {id}")));
        }
    }

    let first_day = first_day_of(days);
    let key_ids: Vec<Uuid> = keys.iter().map(|key| key.id).collect();
    let mut by_key: HashMap<Uuid, Vec<_>> = HashMap::new();
    for day in usage_since(&state.db, &key_ids, first_day)
        .await
        .map_err(database_failed)?
    {
        by_key.entry(day.key_id).or_default().push(day);
    }
    let tokens: Vec<serde_json::Value> = keys
        .iter()
        .map(|key| {
            let days = by_key.remove(&key.id).unwrap_or_default();
            json!({
                "id": key.id,
                "name": key.name,
                "creatorId": key.created_by,
                "requests": days.iter().map(|day| day.requests).sum::<i64>(),
                "bytes": days.iter().map(|day| day.bytes).sum::<i64>(),
                "days": days.iter().map(|day| json!({
                    "date": day.day, "requests": day.requests, "bytes": day.bytes,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(Json(json!({
        "from": first_day.to_string(),
        "to": today().to_string(),
        "tokens": tokens,
    })))
}
