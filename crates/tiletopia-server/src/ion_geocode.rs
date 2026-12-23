use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::Json;
use jiff::{SignedDuration, Timestamp};
use reqwest::Url;
use serde::Deserialize;
use serde_json::json;

use crate::AppState;
use crate::auth::Claims;
use crate::ion_account::{QueryParameters, bad_request};
use crate::ion_compat::{AssetReader, IonError, ion_error};
use crate::osm_buildings::COPYRIGHT;
use crate::users::jwt_secret;

pub const GEOCODER_URL_VAR: &str = "TILETOPIA_GEOCODER_URL";
const MAX_TEXT_CHARS: usize = 256;
const MAX_ANSWER_BYTES: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN_LIFETIME: SignedDuration = SignedDuration::from_secs(60);
const TOKEN_SUBJECT: &str = "tiletopia-geocoder";

pub struct Geocoder {
    base_url: Url,
    client: reqwest::Client,
}

impl Geocoder {
    pub fn from_env() -> Result<Option<Self>, String> {
        let raw = std::env::var(GEOCODER_URL_VAR).unwrap_or_default();
        match raw.trim() {
            "" => Ok(None),
            url => Self::new(url).map(Some),
        }
    }

    pub fn new(url: &str) -> Result<Self, String> {
        let base_url = Url::parse(&format!("{}/", url.trim_end_matches('/')))
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .ok_or_else(|| {
                format!("{GEOCODER_URL_VAR} is {url:?}, expected the http or https URL of a geokode server")
            })?;
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("{GEOCODER_URL_VAR}: {error}"))?;
        Ok(Self { base_url, client })
    }

    async fn ask(&self, path: &str, text: &str) -> Result<Vec<Place>, String> {
        let url = self
            .base_url
            .join(path)
            .map_err(|error| error.to_string())?;
        let mut response = self
            .client
            .get(url)
            .query(&[("q", text)])
            .bearer_auth(service_token()?)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| error.without_url().to_string())?;
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| error.without_url().to_string())?
        {
            if body.len() + chunk.len() > MAX_ANSWER_BYTES {
                return Err(format!("the answer is over {MAX_ANSWER_BYTES} bytes"));
            }
            body.extend_from_slice(&chunk);
        }
        let answer: Places = serde_json::from_slice(&body).map_err(|error| error.to_string())?;
        Ok(answer.results)
    }
}

// geokode takes the platform's HS256 tokens and needs sub, exp and role
fn service_token() -> Result<String, String> {
    let claims = Claims {
        sub: TOKEN_SUBJECT.to_string(),
        exp: (Timestamp::now() + TOKEN_LIFETIME).as_second() as usize,
        role: "viewer".to_string(),
    };
    let key = jsonwebtoken::EncodingKey::from_secret(jwt_secret().as_bytes())
        .map_err(|error| error.to_string())?;
    jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &key)
        .map_err(|error| error.to_string())
}

#[derive(Deserialize)]
struct Places {
    results: Vec<Place>,
}

#[derive(Deserialize)]
struct Place {
    name: Option<String>,
    display_name: String,
    lat: f64,
    lon: f64,
    bbox: Option<[f64; 4]>,
}

impl Place {
    fn feature(&self) -> serde_json::Value {
        let mut feature = json!({
            "type": "Feature",
            "geometry": { "type": "Point", "coordinates": [self.lon, self.lat] },
            "properties": { "name": self.name, "label": self.display_name },
        });
        // cesiumjs flies to the point when bbox is absent, and fails on a null one
        if let Some(bbox) = self.bbox {
            feature["bbox"] = json!(bbox);
        }
        feature
    }
}

async fn geocode(
    state: &AppState,
    uri: &Uri,
    path: &str,
) -> Result<Json<serde_json::Value>, IonError> {
    let geocoder = state.geocoder.as_ref().ok_or_else(|| {
        ion_error(
            StatusCode::NOT_FOUND,
            format!("this server has no geocoder, {GEOCODER_URL_VAR} names one"),
        )
    })?;
    let parameters = QueryParameters::from_uri(uri)?;
    if let Some(provider) = parameters.one("geocoder") {
        return Err(bad_request(format!(
            "geocoder {provider}: this server has only its default geocoder"
        )));
    }
    let text = parameters.one("text").unwrap_or_default().trim();
    if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
        return Err(bad_request(format!(
            "text takes 1 to {MAX_TEXT_CHARS} characters"
        )));
    }
    let places = geocoder.ask(path, text).await.map_err(|reason| {
        tracing::warn!("the geocoder failed: {reason}");
        ion_error(StatusCode::BAD_GATEWAY, "the geocoder failed")
    })?;
    Ok(Json(json!({
        "type": "FeatureCollection",
        "features": places.iter().map(Place::feature).collect::<Vec<_>>(),
        "attributions": [{ "html": COPYRIGHT, "collapsible": true }],
    })))
}

pub(crate) async fn search(
    State(state): State<Arc<AppState>>,
    _caller: AssetReader,
    uri: Uri,
) -> Result<Json<serde_json::Value>, IonError> {
    geocode(&state, &uri, "forward").await
}

pub(crate) async fn autocomplete(
    State(state): State<Arc<AppState>>,
    _caller: AssetReader,
    uri: Uri,
) -> Result<Json<serde_json::Value>, IonError> {
    geocode(&state, &uri, "autocomplete").await
}
