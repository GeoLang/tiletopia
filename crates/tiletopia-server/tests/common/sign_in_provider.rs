use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const CLIENT_ID: &str = "tiletopia";
pub const CLIENT_SECRET: &str = "client-secret-of-the-test-provider";

pub struct SigningKey {
    id: String,
    pair: EcdsaKeyPair,
}

impl SigningKey {
    pub fn generate(id: &str) -> Self {
        Self {
            id: id.to_string(),
            pair: EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap(),
        }
    }

    pub fn sign(&self, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(self.id.clone());
        let der = self.pair.to_pkcs8v1().unwrap();
        encode(&header, claims, &EncodingKey::from_ec_der(der.as_ref())).unwrap()
    }

    fn public_jwk(&self) -> Value {
        let point = self.pair.public_key().as_ref();
        json!({
            "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256", "kid": self.id,
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
        })
    }
}

struct IssuedCode {
    id_token: String,
    code_challenge: String,
    redirect_uri: String,
}

pub struct SignInProvider {
    pub issuer: String,
    key: Mutex<SigningKey>,
    codes: Mutex<HashMap<String, IssuedCode>>,
}

impl SignInProvider {
    pub async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = Arc::new(Self {
            issuer: format!("http://{}", listener.local_addr().unwrap()),
            key: Mutex::new(SigningKey::generate("first")),
            codes: Mutex::default(),
        });
        let app = axum::Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/keys", get(keys))
            .route("/token", post(token))
            .with_state(Arc::clone(&provider));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        provider
    }

    pub fn rotate_key(&self, id: &str) {
        *self.key.lock().unwrap() = SigningKey::generate(id);
    }

    pub fn sign(&self, claims: &Value) -> String {
        self.key.lock().unwrap().sign(claims)
    }

    pub fn issue_code(&self, authorization: &HashMap<String, String>, id_token: String) -> String {
        let code = uuid::Uuid::new_v4().to_string();
        self.codes.lock().unwrap().insert(
            code.clone(),
            IssuedCode {
                id_token,
                code_challenge: authorization["code_challenge"].clone(),
                redirect_uri: authorization["redirect_uri"].clone(),
            },
        );
        code
    }
}

async fn discovery(State(provider): State<Arc<SignInProvider>>) -> Json<Value> {
    let issuer = &provider.issuer;
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/keys"),
        "authorization_response_iss_parameter_supported": true,
    }))
}

async fn keys(State(provider): State<Arc<SignInProvider>>) -> Json<Value> {
    Json(json!({"keys": [
        {"kty": "from-the-future", "kid": "unreadable"},
        provider.key.lock().unwrap().public_jwk(),
    ]}))
}

async fn token(
    State(provider): State<Arc<SignInProvider>>,
    headers: axum::http::HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let credentials = base64::engine::general_purpose::STANDARD
        .encode(format!("{CLIENT_ID}:{}", CLIENT_SECRET.replace('-', "%2D")));
    let issued = provider.codes.lock().unwrap().remove(&form["code"]);
    let accepted = issued.filter(|issued| {
        headers["authorization"] == format!("Basic {credentials}")
            && issued.redirect_uri == form["redirect_uri"]
            && issued.code_challenge
                == URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes()))
    });
    match accepted {
        Some(issued) => {
            Json(json!({"token_type": "Bearer", "id_token": issued.id_token})).into_response()
        }
        None => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response(),
    }
}
