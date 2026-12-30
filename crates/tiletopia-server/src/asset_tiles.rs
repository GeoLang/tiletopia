use std::fmt;
use std::sync::Arc;

use axum::extract::{Query, RawPathParams, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::auth::{self, RouteAccess};
use crate::http_cache::CachePolicy;
use crate::ion_compat::AssetReader;
use crate::ion_upload::random_hex;
use crate::story_sharing::story_key_for;
use crate::terrain_bundle::cache_headers;
use crate::{AppState, key_usage, users};

pub const TILE_KEY_PARAMETER: &str = "tile_key";
const TILE_KEY_BYTES: usize = 16;
const BUNDLE_PATH_PARAMETER: &str = "bundle";

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TileKey(String);

impl fmt::Debug for TileKey {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("TileKey(redacted)")
    }
}

impl TileKey {
    pub fn generate() -> Self {
        Self(random_hex(TILE_KEY_BYTES))
    }

    pub(crate) fn stored(value: String) -> Self {
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn is_in_query(&self, uri: &Uri) -> bool {
        self.is_one_of(&presented_tile_keys(uri))
    }

    pub(crate) fn is_one_of(&self, presented_keys: &[String]) -> bool {
        presented_keys
            .iter()
            .any(|presented| self.0.as_bytes().ct_eq(presented.as_bytes()).into())
    }

    pub(crate) fn append_to(&self, url: &str) -> String {
        let separator = if url.contains('?') { '&' } else { '?' };
        format!("{url}{separator}{TILE_KEY_PARAMETER}={}", self.0)
    }
}

// loaders.gl adds the tileset url's query to a tile url that already has it, so the key can be there twice
pub(crate) fn presented_tile_keys(uri: &Uri) -> Vec<String> {
    let Ok(Query(parameters)) = Query::<Vec<(String, String)>>::try_from_uri(uri) else {
        return Vec::new();
    };
    parameters
        .into_iter()
        .filter(|(name, _)| name == TILE_KEY_PARAMETER)
        .map(|(_, value)| value)
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TileAccess {
    pub public: bool,
    pub tile_key: TileKey,
}

impl TileAccess {
    pub fn private() -> Self {
        Self {
            public: false,
            tile_key: TileKey::generate(),
        }
    }

    pub(crate) fn is_opened_by(&self, uri: &Uri) -> bool {
        self.public || self.tile_key.is_in_query(uri)
    }

    pub(crate) fn link_key(&self) -> LinkKey {
        LinkKey((!self.public).then(|| self.tile_key.clone()))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LinkKey(Option<TileKey>);

impl LinkKey {
    pub(crate) fn none() -> Self {
        LinkKey(None)
    }

    pub(crate) fn append_to(&self, url: &str) -> String {
        match &self.0 {
            Some(key) => key.append_to(url),
            None => url.to_string(),
        }
    }

    pub(crate) fn tms_tile_set_url(&self, tms_url: &str, z: u8) -> String {
        match &self.0 {
            // gdal and other TMS clients append /{x}/{y}.png to the href, so the zoom ends the query
            Some(key) => format!("{}&amp;tile=/{z}", key.append_to(tms_url)),
            None => format!("{tms_url}/{z}"),
        }
    }

    pub(crate) fn add_to_tileset(&self, tileset: Vec<u8>) -> Result<Vec<u8>, serde_json::Error> {
        let Some(key) = &self.0 else {
            return Ok(tileset);
        };
        let mut document: Value = serde_json::from_slice(&tileset)?;
        if let Some(root) = document.get_mut("root") {
            add_key_to_tile(root, key);
        }
        serde_json::to_vec(&document)
    }
}

fn add_key_to_tile(tile: &mut Value, key: &TileKey) {
    if let Some(content) = tile.get_mut("content") {
        add_key_to_link(content, key);
    }
    for content in array_mut(tile, "contents") {
        add_key_to_link(content, key);
    }
    for subtrees in [
        "/implicitTiling/subtrees",
        "/extensions/3DTILES_implicit_tiling/subtrees",
    ] {
        if let Some(subtrees) = tile.pointer_mut(subtrees) {
            add_key_to_link(subtrees, key);
        }
    }
    for child in array_mut(tile, "children") {
        add_key_to_tile(child, key);
    }
}

fn array_mut<'a>(tile: &'a mut Value, name: &str) -> impl Iterator<Item = &'a mut Value> {
    tile.get_mut(name)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
}

fn add_key_to_link(link: &mut Value, key: &TileKey) {
    // 3d tiles 0.0 wrote url where 1.0 and 1.1 write uri
    for name in ["uri", "url"] {
        if let Some(Value::String(url)) = link.get_mut(name)
            && !names_another_host(url)
        {
            *url = key.append_to(url);
        }
    }
}

fn names_another_host(url: &str) -> bool {
    url.contains(':') || url.starts_with("//")
}

fn refused() -> Response {
    (
        StatusCode::NOT_FOUND,
        cache_headers(CachePolicy::no_cache()),
    )
        .into_response()
}

async fn reader(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<Option<AssetReader>, Box<Response>> {
    let access = RouteAccess::AssetTiles;
    if let Some(presented) = auth::presented_api_key(headers, uri, access) {
        return auth::authorize_api_key(state, headers, presented, access)
            .await
            .map(|key| Some(AssetReader::Key(key)));
    }
    Ok(users::tile_reader_claims(headers, uri).map(AssetReader::User))
}

pub(crate) async fn require_tile_access(
    State(state): State<Arc<AppState>>,
    parameters: RawPathParams,
    mut request: Request,
    next: Next,
) -> Response {
    let Some((parameter, name)) = parameters
        .iter()
        .find(|(parameter, _)| matches!(*parameter, "id" | BUNDLE_PATH_PARAMETER))
    else {
        return refused();
    };
    let asset_id = match Uuid::parse_str(name) {
        Ok(asset_id) => asset_id,
        // only a DEM upload names its bundle after an asset id
        Err(_) if parameter == BUNDLE_PATH_PARAMETER => return next.run(request).await,
        Err(_) => return refused(),
    };
    let found = match state.db.get_asset_with_ion_id(asset_id).await {
        Ok(found) => found,
        Err(error) => {
            tracing::error!("reading asset {asset_id} for a tile request failed: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let uri = request.uri().clone();
    let opened_by_link = found
        .as_ref()
        .is_some_and(|(asset, _)| asset.tile_access.is_opened_by(&uri));
    let story_key = match &found {
        Some((asset, _)) if !opened_by_link => {
            match story_key_for(&state, asset, &presented_tile_keys(&uri)).await {
                Ok(story_key) => story_key,
                Err(error) => {
                    tracing::error!("reading a story for a tile request failed: {error}");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
        _ => None,
    };
    let opened_by_link = opened_by_link || story_key.is_some();
    let headers = request.headers().clone();
    let reader = match reader(&state, &headers, &uri).await {
        Ok(reader) => reader,
        Err(_) if opened_by_link => None,
        Err(refusal) => return *refusal,
    };
    let Some((asset, ion_id)) = found else {
        return refused();
    };
    let reader = reader.filter(|reader| reader.may_view(&asset, ion_id));
    let link_key = match &reader {
        _ if story_key.is_some() => LinkKey(story_key),
        _ if opened_by_link => asset.tile_access.link_key(),
        Some(AssetReader::User(_)) => asset.tile_access.link_key(),
        Some(AssetReader::Key(_)) => LinkKey::none(),
        None => return refused(),
    };
    request.extensions_mut().insert(link_key);
    let mut response = next.run(request).await;
    if let Some(AssetReader::Key(caller)) = &reader {
        response = key_usage::counted(&state.key_usage, caller.key.id, response);
    }
    if !response.headers().contains_key(header::CACHE_CONTROL) {
        response
            .headers_mut()
            .extend(cache_headers(CachePolicy::no_cache()));
    }
    response.headers_mut().append(
        header::VARY,
        HeaderValue::from_static("authorization, x-api-key"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyed(tileset: Value) -> Value {
        let link_key = LinkKey(Some(TileKey("abc".to_string())));
        let bytes = link_key
            .add_to_tileset(tileset.to_string().into_bytes())
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn every_relative_link_of_a_tileset_gets_the_key() {
        let tileset = keyed(serde_json::json!({
            "asset": {"version": "1.1"},
            "root": {
                "content": {"uri": "tiles/root.glb"},
                "children": [
                    {"content": {"url": "data/a.glb?v=1"}},
                    {"contents": [{"uri": "x.glb"}, {"uri": "https://elsewhere.example/y.glb"}]},
                    {"implicitTiling": {"subtrees": {"uri": "subtrees/{level}/{x}/{y}.subtree"}}},
                ],
            },
        }));
        let root = &tileset["root"];
        assert_eq!(root["content"]["uri"], "tiles/root.glb?tile_key=abc");
        let children = &root["children"];
        assert_eq!(children[0]["content"]["url"], "data/a.glb?v=1&tile_key=abc");
        assert_eq!(children[1]["contents"][0]["uri"], "x.glb?tile_key=abc");
        assert_eq!(
            children[1]["contents"][1]["uri"],
            "https://elsewhere.example/y.glb"
        );
        assert_eq!(
            children[2]["implicitTiling"]["subtrees"]["uri"],
            "subtrees/{level}/{x}/{y}.subtree?tile_key=abc"
        );
    }

    #[test]
    fn a_key_matches_only_its_whole_value_under_its_exact_name() {
        let key = TileKey::generate();
        let matches = |query: String| key.is_in_query(&format!("/t?{query}").parse().unwrap());
        assert_eq!(key.as_str().len(), 32);
        assert!(matches(format!("tile_key={}", key.as_str())));
        assert!(matches(format!("tile_key=old&tile_key={}", key.as_str())));
        for query in [
            String::new(),
            "tile_key=".to_string(),
            format!("tile_key={}", &key.as_str()[1..]),
            format!("tile_key={}0", key.as_str()),
            format!("access_token={}", key.as_str()),
            format!("tile_key={}", TileKey::generate().as_str()),
        ] {
            assert!(!matches(query.clone()), "{query}");
        }
    }

    #[test]
    fn the_links_of_a_public_asset_stay_as_they_are() {
        let access = TileAccess {
            public: true,
            ..TileAccess::private()
        };
        let link_key = access.link_key();
        assert_eq!(link_key.append_to("/t.json"), "/t.json");
        assert_eq!(link_key.tms_tile_set_url("/tms", 3), "/tms/3");
        let tileset = br#"{"root": {"content": {"uri": "a.glb"}}}"#.to_vec();
        assert_eq!(link_key.add_to_tileset(tileset.clone()).unwrap(), tileset);
    }

    #[test]
    fn debug_output_leaves_the_key_out() {
        let access = TileAccess::private();
        assert!(!format!("{access:?}").contains(access.tile_key.as_str()));
    }
}
