use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::Json;
use axum::routing::{get, patch, put};
use axum::{Router, middleware};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::api_keys::Scope;
use crate::ion_compat::{AssetReader, IonError, ion_error};
use crate::{AppState, asset_listing, crs_search, ion_geocode, labels, tokens, users};

const MAX_BODY_BYTES: usize = 512 * 1024;
const MOST_ITEMS_PER_PAGE: usize = 1000;

pub fn ion_account_routes() -> Router<Arc<AppState>> {
    let asset_writes = Router::new()
        .route(
            "/v1/assets/{id}",
            patch(asset_listing::change_asset).delete(asset_listing::delete_asset),
        )
        .route(
            "/v1/assets/{id}/labels",
            put(labels::add_to_asset).delete(labels::remove_from_asset),
        )
        .layer(middleware::from_fn(users::require_editor));

    Router::new()
        .route("/v1/me", get(profile))
        .route("/v1/labels", get(labels::list).post(labels::create))
        .route(
            "/v1/labels/{label_id}",
            patch(labels::change).delete(labels::delete),
        )
        .route("/v1/coordinate-reference-system", get(crs_search::search))
        .route("/v1/geocode/search", get(ion_geocode::search))
        .route("/v1/geocode/autocomplete", get(ion_geocode::autocomplete))
        .route("/v2/tokens", get(tokens::list).post(tokens::create))
        .route("/v2/tokens/default", get(tokens::read_default))
        .route(
            "/v2/tokens/{token_id}",
            get(tokens::read)
                .patch(tokens::change)
                .delete(tokens::delete),
        )
        .route("/api/v1/token-usage", get(tokens::usage))
        .merge(asset_writes)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

pub(crate) fn bad_request(message: impl Into<String>) -> IonError {
    ion_error(StatusCode::BAD_REQUEST, message)
}

pub(crate) fn database_failed(error: sqlx::Error) -> IonError {
    tracing::error!("an ion account request failed on the database: {error}");
    ion_error(StatusCode::INTERNAL_SERVER_ERROR, "the database failed")
}

pub(crate) fn parsed_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, IonError> {
    body.map(|Json(value)| value)
        .map_err(|rejection| bad_request(rejection.body_text()))
}

pub(crate) struct QueryParameters(Vec<(String, String)>);

impl QueryParameters {
    pub(crate) fn from_uri(uri: &axum::http::Uri) -> Result<Self, IonError> {
        axum::extract::Query::<Vec<(String, String)>>::try_from_uri(uri)
            .map(|parameters| Self(parameters.0))
            .map_err(|rejection| bad_request(rejection.body_text()))
    }

    pub(crate) fn all(&self, name: &str) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .filter(move |(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn one(&self, name: &str) -> Option<&str> {
        self.all(name).next()
    }

    pub(crate) fn count(&self, name: &str, default: usize) -> Result<usize, IonError> {
        let Some(raw) = self.one(name) else {
            return Ok(default);
        };
        raw.parse::<usize>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| bad_request(format!("{name} takes a whole number from 1")))
    }

    pub(crate) fn keywords(&self) -> Vec<String> {
        self.one("search")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_lowercase)
            .collect()
    }

    pub(crate) fn descending(&self) -> Result<bool, IonError> {
        match self.one("sortOrder") {
            None | Some("ASC") => Ok(false),
            Some("DESC") => Ok(true),
            Some(other) => Err(bad_request(format!(
                "sortOrder {other}: accepted values are ASC and DESC"
            ))),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ItemList<T> {
    pub items: Vec<T>,
}

pub(crate) struct Page {
    number: usize,
    size: usize,
}

type LinkHeader = Option<[(axum::http::HeaderName, String); 1]>;

impl Page {
    pub(crate) fn requested(parameters: &QueryParameters) -> Result<Self, IonError> {
        let size = parameters.count("limit", MOST_ITEMS_PER_PAGE)?;
        if size > MOST_ITEMS_PER_PAGE {
            return Err(bad_request(format!(
                "limit takes a whole number from 1 to {MOST_ITEMS_PER_PAGE}"
            )));
        }
        Ok(Self {
            number: parameters.count("page", 1)?,
            size,
        })
    }

    pub(crate) fn of<T>(&self, items: Vec<T>) -> (Vec<T>, bool) {
        let first = (self.number - 1).saturating_mul(self.size);
        let has_next = first.saturating_add(self.size) < items.len();
        let page = items.into_iter().skip(first).take(self.size).collect();
        (page, has_next)
    }

    pub(crate) fn links(
        &self,
        state: &AppState,
        path: &str,
        parameters: &QueryParameters,
        has_next: bool,
    ) -> LinkHeader {
        let link = |number: usize, relation: &str| {
            // links end up in logs, so the token of this request stays out of them
            let kept = parameters
                .0
                .iter()
                .filter(|(name, _)| !matches!(name.as_str(), "page" | "access_token"));
            let mut url = reqwest::Url::parse(&state.ion_base_url).expect("a checked origin");
            url.set_path(path);
            url.query_pairs_mut()
                .extend_pairs(kept)
                .append_pair("page", &number.to_string());
            format!("<{url}>; rel=\"{relation}\"")
        };
        let next = has_next.then(|| link(self.number + 1, "next"));
        let previous = (self.number > 1).then(|| link(self.number - 1, "prev"));
        let links: Vec<String> = next.into_iter().chain(previous).collect();
        (!links.is_empty()).then(|| [(axum::http::header::LINK, links.join(", "))])
    }
}

// ion's account ids are numbers, and javascript reads whole numbers exactly up to 2^53
pub(crate) fn account_number(subject: &str) -> u64 {
    let digest = Sha256::digest(subject.as_bytes());
    let leading = digest[..8]
        .try_into()
        .expect("a SHA-256 digest has 32 bytes");
    u64::from_be_bytes(leading) >> 11
}

async fn profile(
    State(state): State<Arc<AppState>>,
    caller: AssetReader,
) -> Result<Json<serde_json::Value>, IonError> {
    let claims = caller.claims();
    let granted: &[Scope] = match &caller {
        // tool tokens have a scope of their own and no role
        AssetReader::User(claims) if claims.parsed_role().is_none() => &[],
        AssetReader::User(_) => Scope::ALL,
        AssetReader::Key(key_caller) => &key_caller.key.grant.scopes,
    };
    let scopes: Vec<Scope> = granted
        .iter()
        .copied()
        .filter(|scope| *scope != Scope::AssetsWrite || claims.can_write())
        .collect();
    let subject = &claims.sub;
    let mut answer = json!({ "id": account_number(subject), "scopes": scopes });
    if !scopes.contains(&Scope::ProfileRead) {
        return Ok(Json(answer));
    }
    let user = match Uuid::parse_str(subject) {
        Ok(id) => state.db.get_user(id).await.map_err(database_failed)?,
        Err(_) => None,
    };
    if let Some(user) = user {
        let used: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM assets WHERE owner_id = ?",
        )
        .bind(subject)
        .fetch_one(&state.db.pool)
        .await
        .map_err(database_failed)?;
        answer["username"] = json!(user.name);
        answer["email"] = json!(user.email);
        answer["storage"] = json!({ "used": used });
    }
    Ok(Json(answer))
}
