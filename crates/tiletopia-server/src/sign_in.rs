use axum::extract::{DefaultBodyLimit, State};
use axum::response::Json;
use axum::routing::{get, post};
use axum::{Router, middleware};
use reqwest::Url;
use std::sync::Arc;

use crate::mail::{Mailer, SMTP_HOST_ENV};
use crate::oidc::{OIDC_ISSUER_ENV, Provider};
use crate::users::require_admin;
use crate::{AppState, passwords, sessions, single_sign_on};

pub const ACCOUNT_PAGES_ENV: &str = "TILETOPIA_ACCOUNT_PAGES";
pub const SINGLE_SIGN_ON_ONLY_ENV: &str = "TILETOPIA_SSO_ONLY";

pub(crate) const MAX_ACCOUNT_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Default)]
pub struct SignIn {
    pub provider: Option<Provider>,
    pub single_sign_on_only: bool,
    pub mailer: Option<Mailer>,
    pub account_pages: Vec<Url>,
}

pub(crate) fn set_value(lookup: impl Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    lookup(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) fn web_url(name: &str, raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|error| format!("{name} is {raw:?}: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.fragment().is_some() {
        return Err(format!(
            "{name} is {raw:?}, expected an http or https URL with no fragment"
        ));
    }
    Ok(url)
}

impl SignIn {
    pub fn from_env() -> Result<Self, String> {
        Self::resolve(|name| std::env::var(name).ok())
    }

    pub fn resolve(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let provider = Provider::resolve(&lookup)?;
        let mailer = Mailer::resolve(&lookup)?;
        let single_sign_on_only = match set_value(&lookup, SINGLE_SIGN_ON_ONLY_ENV).as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            Some(other) => {
                return Err(format!(
                    "{SINGLE_SIGN_ON_ONLY_ENV} is {other:?}, expected true or false"
                ));
            }
        };
        if single_sign_on_only && provider.is_none() {
            return Err(format!(
                "{SINGLE_SIGN_ON_ONLY_ENV} is true and {OIDC_ISSUER_ENV} is not set, so nobody could sign in"
            ));
        }
        let account_pages = set_value(&lookup, ACCOUNT_PAGES_ENV)
            .map(|pages| {
                pages
                    .split(',')
                    .map(|page| web_url(ACCOUNT_PAGES_ENV, page.trim()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        for (configured, needs_page) in [
            (provider.is_some(), OIDC_ISSUER_ENV),
            (mailer.is_some(), SMTP_HOST_ENV),
        ] {
            if configured && account_pages.is_empty() {
                return Err(format!(
                    "{needs_page} is set and {ACCOUNT_PAGES_ENV} is not, set it to the page people sign in on, such as https://maps.example.com/"
                ));
            }
        }
        Ok(Self {
            provider,
            single_sign_on_only,
            mailer,
            account_pages,
        })
    }

    pub(crate) fn link(&self, parameter: &str, token: &str) -> Option<String> {
        self.account_pages
            .first()
            .map(|page| page_with_result(page, parameter, token))
    }
}

pub(crate) fn page_with_result(page: &Url, parameter: &str, value: &str) -> String {
    let mut page = page.clone();
    // browsers send no fragment to a server or in a Referer header
    page.set_fragment(Some(&format!("{parameter}={value}")));
    page.into()
}

async fn get_methods(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let sign_in = &state.sign_in;
    let password = !sign_in.single_sign_on_only;
    Json(serde_json::json!({
        "password": password,
        "signup": password,
        "password_reset_email": password && sign_in.mailer.is_some(),
        "single_sign_on": sign_in.provider.as_ref().map(|provider| serde_json::json!({
            "name": provider.display_name(),
            "start": single_sign_on::START_PATH,
        })),
    }))
}

pub(crate) fn public_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/auth/methods", get(get_methods))
        .route(single_sign_on::START_PATH, get(single_sign_on::start))
        .route("/api/v1/auth/sso/callback", get(single_sign_on::callback))
        .route("/api/v1/auth/sso/exchange", post(single_sign_on::exchange))
        .route("/api/v1/auth/password/forgot", post(passwords::forgot))
        .route("/api/v1/auth/password/reset", post(passwords::reset))
        .layer(DefaultBodyLimit::max(MAX_ACCOUNT_REQUEST_BYTES))
}

pub(crate) fn account_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/auth/logout", post(sessions::logout))
        .route("/api/v1/auth/logout-all", post(sessions::logout_all))
        .route("/api/v1/auth/password/change", post(passwords::change))
        .route("/api/v1/auth/sso/link", post(single_sign_on::link))
        .merge(
            Router::new()
                .route(
                    "/api/v1/admin/users/{id}/password-link",
                    post(passwords::create_link),
                )
                .layer(middleware::from_fn(require_admin)),
        )
        .layer(DefaultBodyLimit::max(MAX_ACCOUNT_REQUEST_BYTES))
}
