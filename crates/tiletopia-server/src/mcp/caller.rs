use std::net::SocketAddr;

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{HeaderMap, Method, Request, StatusCode, header::CONTENT_TYPE, request::Parts},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use tower::ServiceExt;

use super::answer::ToolFailure;
use crate::auth::API_KEY_HEADER;

const MOST_ROUTE_ANSWER_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn encoded(text: &str) -> String {
    utf8_percent_encode(text, NON_ALPHANUMERIC).to_string()
}

pub(super) struct RouteBody {
    pub(super) content_type: String,
    pub(super) bytes: Vec<u8>,
}

impl RouteBody {
    pub(super) fn json(value: &Value) -> Self {
        Self {
            content_type: "application/json".to_string(),
            bytes: value.to_string().into_bytes(),
        }
    }
}

pub(super) struct Caller {
    rest_routes: Router,
    credentials: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
}

impl Caller {
    pub(super) fn of_request(rest_routes: &Router, parts: &Parts) -> Self {
        let mut credentials = HeaderMap::new();
        for name in ["authorization", API_KEY_HEADER] {
            if let Some(credential) = parts.headers.get(name) {
                credentials.insert(name, credential.clone());
            }
        }
        Self {
            rest_routes: rest_routes.clone(),
            credentials,
            peer: parts.extensions.get::<ConnectInfo<SocketAddr>>().copied(),
        }
    }

    pub(super) async fn get(
        &self,
        path: &str,
        query: &[(&str, Option<String>)],
    ) -> Result<Value, ToolFailure> {
        let query = query
            .iter()
            .filter_map(|(name, value)| Some(format!("{name}={}", encoded(value.as_deref()?))))
            .collect::<Vec<_>>()
            .join("&");
        self.send(Method::GET, &format!("{path}?{query}"), None)
            .await
    }

    pub(super) async fn send(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<RouteBody>,
    ) -> Result<Value, ToolFailure> {
        let mut request = Request::builder().method(method).uri(path_and_query);
        if let Some(headers) = request.headers_mut() {
            headers.extend(self.credentials.clone());
        }
        if let Some(peer) = self.peer {
            request = request.extension(peer);
        }
        let request = match body {
            Some(body) => request
                .header(CONTENT_TYPE, body.content_type)
                .body(Body::from(body.bytes)),
            None => request.body(Body::empty()),
        }
        .map_err(|error| ToolFailure::server("the request could not be built", error))?;

        let response = match self.rest_routes.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let status = response.status();
        let bytes = to_bytes(response.into_body(), MOST_ROUTE_ANSWER_BYTES)
            .await
            .map_err(|error| ToolFailure::server("the answer could not be read", error))?;
        if !status.is_success() {
            return Err(ToolFailure::new(status, refusal_message(status, &bytes)));
        }
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes)
            .map_err(|error| ToolFailure::server("the answer is not JSON", error))
    }
}

fn refusal_message(status: StatusCode, bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return match status {
            StatusCode::UNAUTHORIZED => {
                "this call needs a login token, and an access token is not one".to_string()
            }
            StatusCode::FORBIDDEN => "this credential may not do that".to_string(),
            StatusCode::NOT_FOUND => "not found, or not visible to this credential".to_string(),
            other => other.to_string(),
        };
    }
    let text = String::from_utf8_lossy(bytes).into_owned();
    let Ok(body) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    // ion routes answer {code, message}, api key refusals answer {error}
    match body["message"].as_str().or(body["error"].as_str()) {
        Some(message) => message.to_string(),
        None => text,
    }
}
