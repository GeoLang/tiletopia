mod common;
#[path = "common/mail_server.rs"]
mod mail_server;
#[path = "common/sign_in_provider.rs"]
mod sign_in_provider;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::StreamExt;
use mail_server::Mailbox;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sign_in_provider::{CLIENT_ID, CLIENT_SECRET, SignInProvider, SigningKey};
use std::collections::HashMap;
use std::sync::Arc;
use tiletopia_server::sign_in::SignIn;
use tiletopia_server::users::UserRole;
use tiletopia_server::{AppState, Asset, AssetStatus, AssetType, router};
use tower::ServiceExt;
use uuid::Uuid;

const PAGE: &str = "https://maps.example.com/";
const PASSWORD: &str = "pw123456";
const PAGE_VERIFIER: &str = "verifier-kept-by-the-page-that-started-it";

struct Answer {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Value,
}

async fn send(state: &Arc<AppState>, request: Request<Body>) -> Answer {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn call(
    state: &Arc<AppState>,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Value,
) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    send(state, request.body(Body::from(body.to_string())).unwrap()).await
}

async fn get(state: &Arc<AppState>, uri: &str, token: &str) -> Answer {
    call(state, Method::GET, uri, Some(token), Value::Null).await
}

async fn post(state: &Arc<AppState>, uri: &str, token: Option<&str>, body: Value) -> Answer {
    call(state, Method::POST, uri, token, body).await
}

async fn is_signed_in(state: &Arc<AppState>, token: &str) -> bool {
    get(state, "/api/v1/users/me", token).await.status == StatusCode::OK
}

async fn state_with(variables: &[(&str, &str)]) -> Arc<AppState> {
    let mut state = common::test_state().await;
    let variables: HashMap<&str, &str> = variables.iter().copied().collect();
    let sign_in =
        SignIn::resolve(|name| variables.get(name).map(|value| value.to_string())).unwrap();
    Arc::get_mut(&mut state).unwrap().sign_in = sign_in;
    state
}

async fn state_with_provider(provider: &SignInProvider, changes: &[(&str, &str)]) -> Arc<AppState> {
    let mut variables = vec![
        ("TILETOPIA_OIDC_ISSUER", provider.issuer.as_str()),
        ("TILETOPIA_OIDC_CLIENT_ID", CLIENT_ID),
        ("TILETOPIA_OIDC_CLIENT_SECRET", CLIENT_SECRET),
        (
            "TILETOPIA_OIDC_REDIRECT_URL",
            "https://maps.example.com/api/v1/auth/sso/callback",
        ),
        ("TILETOPIA_ACCOUNT_PAGES", PAGE),
    ];
    variables.extend(changes);
    state_with(&variables).await
}

struct Account {
    id: Uuid,
    email: String,
    token: String,
}

async fn login(state: &Arc<AppState>, email: &str, password: &str) -> Answer {
    let body = json!({"email": email, "password": password});
    post(state, "/api/v1/auth/login", None, body).await
}

fn token_of(answer: &Answer) -> String {
    answer.body["token"].as_str().unwrap().to_string()
}

async fn account(state: &Arc<AppState>, name: &str, role: UserRole) -> Account {
    let email = format!("{name}@example.com");
    let body = json!({"email": email, "password": PASSWORD, "name": name});
    let signup = post(state, "/api/v1/auth/signup", None, body).await;
    assert_eq!(signup.status, StatusCode::CREATED);
    let id = Uuid::parse_str(signup.body["user"]["id"].as_str().unwrap()).unwrap();
    state.db.set_user_role(id, &role).await.unwrap();
    let token = token_of(&login(state, &email, PASSWORD).await);
    Account { id, email, token }
}

fn page_challenge() -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(PAGE_VERIFIER.as_bytes()))
}

struct StartedSignOn {
    authorization: HashMap<String, String>,
    cookie: String,
}

async fn start_sign_on(state: &Arc<AppState>) -> StartedSignOn {
    let uri = format!(
        "/api/v1/auth/sso/start?return_to={PAGE}&code_challenge={}",
        page_challenge()
    );
    let answer = call(state, Method::GET, &uri, None, Value::Null).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    let set_cookie = answer.headers["set-cookie"].to_str().unwrap();
    for attribute in [
        "HttpOnly",
        "Secure",
        "SameSite=Lax",
        "Path=/api/v1/auth/sso/callback",
    ] {
        assert!(set_cookie.contains(attribute), "{set_cookie}");
    }
    let location = reqwest::Url::parse(answer.headers["location"].to_str().unwrap()).unwrap();
    StartedSignOn {
        authorization: location.query_pairs().into_owned().collect(),
        cookie: set_cookie.split(';').next().unwrap().to_string(),
    }
}

fn identity_claims(provider: &SignInProvider, started: &StartedSignOn, changes: Value) -> Value {
    let now = jiff::Timestamp::now().as_second();
    let mut claims = json!({
        "iss": provider.issuer,
        "aud": CLIENT_ID,
        "sub": "ada-at-the-provider",
        "email": "ada@example.com",
        "email_verified": true,
        "name": "Ada",
        "nonce": started.authorization["nonce"],
        "iat": now,
        "exp": now + 300,
    });
    for (name, value) in changes.as_object().unwrap() {
        claims[name] = value.clone();
    }
    claims
}

async fn callback(
    state: &Arc<AppState>,
    provider: &SignInProvider,
    started: &StartedSignOn,
    cookie: &str,
    code: &str,
) -> Answer {
    let uri = format!(
        "/api/v1/auth/sso/callback?state={}&code={code}&iss={}",
        started.authorization["state"], provider.issuer
    );
    let request = Request::builder()
        .uri(uri)
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    send(state, request).await
}

fn page_result(answer: &Answer) -> (String, String) {
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    let location = answer.headers["location"].to_str().unwrap();
    let (page, fragment) = location.split_once('#').unwrap();
    assert_eq!(page, PAGE);
    let (name, value) = fragment.split_once('=').unwrap();
    (name.to_string(), value.to_string())
}

async fn result_of_id_token(
    state: &Arc<AppState>,
    provider: &SignInProvider,
    id_token: impl FnOnce(&StartedSignOn) -> String,
) -> (String, String) {
    let started = start_sign_on(state).await;
    let code = provider.issue_code(&started.authorization, id_token(&started));
    page_result(&callback(state, provider, &started, &started.cookie, &code).await)
}

async fn sign_on_code(state: &Arc<AppState>, provider: &SignInProvider, changes: Value) -> String {
    let (name, code) = result_of_id_token(state, provider, |started| {
        provider.sign(&identity_claims(provider, started, changes))
    })
    .await;
    assert_eq!(name, "sso_code");
    code
}

async fn exchange(state: &Arc<AppState>, code: &str) -> Answer {
    let body = json!({"code": code, "code_verifier": PAGE_VERIFIER});
    post(state, "/api/v1/auth/sso/exchange", None, body).await
}

async fn sign_on(state: &Arc<AppState>, provider: &SignInProvider, changes: Value) -> Answer {
    exchange(state, &sign_on_code(state, provider, changes).await).await
}

#[tokio::test]
async fn single_sign_on_creates_one_account_and_every_service_accepts_its_token() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;

    let first = sign_on(&state, &provider, json!({})).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let token = token_of(&first);
    let me = get(&state, "/api/v1/users/me", &token).await;
    assert_eq!(me.body["email"], "ada@example.com");
    assert_eq!(me.body["role"], "viewer");
    assert_eq!(me.body["has_password"], false);
    assert_eq!(me.body["has_single_sign_on"], true);

    let verified = platform_auth::verify_token(&token, common::signing_secret()).unwrap();
    assert_eq!(verified.sub, first.body["user"]["id"].as_str().unwrap());
    assert_eq!(
        verified.authority,
        platform_auth::TokenAuthority::Platform {
            role: Some("viewer".to_string())
        }
    );

    let changed_email = json!({"email": "ada.new@example.com"});
    let second = sign_on(&state, &provider, changed_email).await;
    assert_eq!(second.body["user"]["id"], first.body["user"]["id"]);
    assert_eq!(state.db.list_users().await.unwrap().len(), 1);

    assert_eq!(
        login(&state, "ada@example.com", "").await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_replayed_callback_and_a_replayed_result_are_refused() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;
    let started = start_sign_on(&state).await;
    let id_token = provider.sign(&identity_claims(&provider, &started, json!({})));
    let code = provider.issue_code(&started.authorization, id_token);
    let (_, result) =
        page_result(&callback(&state, &provider, &started, &started.cookie, &code).await);

    let replayed = callback(&state, &provider, &started, &started.cookie, &code).await;
    assert_eq!(replayed.status, StatusCode::BAD_REQUEST);
    assert_eq!(replayed.body["code"], "unknown_attempt");

    assert_eq!(exchange(&state, &result).await.status, StatusCode::OK);
    let again = exchange(&state, &result).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert_eq!(again.body["code"], "invalid_code");

    // a code the provider already redeemed, sent into a new attempt
    let fresh = start_sign_on(&state).await;
    let injected = callback(&state, &provider, &fresh, &fresh.cookie, &code).await;
    assert_eq!(page_result(&injected).0, "sso_error");
}

#[tokio::test]
async fn a_sign_on_ends_in_the_browser_and_page_that_started_it() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;
    for forged_name in [false, true] {
        let started = start_sign_on(&state).await;
        let id_token = provider.sign(&identity_claims(&provider, &started, json!({})));
        let code = provider.issue_code(&started.authorization, id_token);
        let other_browser = start_sign_on(&state).await.cookie;
        let cookie = if forged_name {
            let (_, other_secret) = other_browser.split_once('=').unwrap();
            let (name, _) = started.cookie.split_once('=').unwrap();
            format!("{name}={other_secret}")
        } else {
            other_browser
        };
        let refused = callback(&state, &provider, &started, &cookie, &code).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    }

    let result = sign_on_code(&state, &provider, json!({})).await;
    let other_page = json!({"code": result, "code_verifier": "another page's verifier"});
    let refused = post(&state, "/api/v1/auth/sso/exchange", None, other_page).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        exchange(&state, &result).await.status,
        StatusCode::BAD_REQUEST
    );

    let elsewhere = format!(
        "/api/v1/auth/sso/start?return_to=https://evil.example.net/&code_challenge={}",
        page_challenge()
    );
    let refused = call(&state, Method::GET, &elsewhere, None, Value::Null).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(state.db.list_users().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_answer_naming_another_issuer_is_refused() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;
    for issuer in ["&iss=https://evil.example.net", ""] {
        let started = start_sign_on(&state).await;
        let id_token = provider.sign(&identity_claims(&provider, &started, json!({})));
        let code = provider.issue_code(&started.authorization, id_token);
        let request = Request::builder()
            .uri(format!(
                "/api/v1/auth/sso/callback?state={}&code={code}{issuer}",
                started.authorization["state"]
            ))
            .header("cookie", &started.cookie)
            .body(Body::empty())
            .unwrap();
        assert_eq!(page_result(&send(&state, request).await).0, "sso_error");
    }
}

#[tokio::test]
async fn an_id_token_with_a_wrong_claim_signs_nobody_in() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;
    let now = jiff::Timestamp::now().as_second();
    for changes in [
        json!({"nonce": "another nonce"}),
        json!({"nonce": null}),
        json!({"iss": "https://evil.example.net"}),
        json!({"iss": [provider.issuer, "https://evil.example.net"]}),
        json!({"aud": "another-client"}),
        json!({"aud": [CLIENT_ID, "another-client"]}),
        json!({"azp": "another-client"}),
        json!({"exp": now - 3600}),
        json!({"iat": now + 3600}),
        json!({"iat": null}),
        json!({"nbf": now + 3600}),
        json!({"sub": ""}),
        json!({"sub": null}),
    ] {
        let (name, _) = result_of_id_token(&state, &provider, |started| {
            provider.sign(&identity_claims(&provider, started, changes.clone()))
        })
        .await;
        assert_eq!(name, "sso_error", "{changes}");
    }
    assert!(state.db.list_users().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_id_token_signed_by_somebody_else_signs_nobody_in() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;
    let stranger_with_the_same_key_id = SigningKey::generate("first");
    let stranger = SigningKey::generate("unlisted");
    let shared_key = |claims: &Value| {
        let key = jsonwebtoken::EncodingKey::from_secret(CLIENT_SECRET.as_bytes()).unwrap();
        jsonwebtoken::encode(&jsonwebtoken::Header::default(), claims, &key).unwrap()
    };
    let unsigned = |claims: &Value| {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        format!("{header}.{}.", URL_SAFE_NO_PAD.encode(claims.to_string()))
    };
    let signers: [&dyn Fn(&Value) -> String; 4] = [
        &|claims| stranger_with_the_same_key_id.sign(claims),
        &|claims| stranger.sign(claims),
        &shared_key,
        &unsigned,
    ];
    for (index, sign) in signers.iter().enumerate() {
        let (name, _) = result_of_id_token(&state, &provider, |started| {
            sign(&identity_claims(&provider, started, json!({})))
        })
        .await;
        assert_eq!(name, "sso_error", "signer {index}");
    }
}

#[tokio::test]
async fn a_rotated_signing_key_is_fetched() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;
    assert_eq!(
        sign_on(&state, &provider, json!({})).await.status,
        StatusCode::OK
    );
    provider.rotate_key("second");
    assert_eq!(
        sign_on(&state, &provider, json!({})).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn an_email_never_takes_over_an_account_that_has_a_password() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;
    let owner = account(&state, "ada", UserRole::Admin).await;

    for unverified in [json!(false), json!("true"), json!(null)] {
        for email in ["ada@example.com", "nobody@example.com"] {
            let claims = json!({"email": email, "email_verified": unverified});
            let refused = sign_on(&state, &provider, claims).await;
            assert_eq!(refused.status, StatusCode::FORBIDDEN);
            assert_eq!(refused.body["code"], "email_not_verified");
        }
    }
    let verified = sign_on(&state, &provider, json!({"email": "ADA@example.com"})).await;
    assert_eq!(verified.status, StatusCode::CONFLICT);
    assert_eq!(verified.body["code"], "account_exists");

    assert_eq!(state.db.list_users().await.unwrap().len(), 1);
    assert!(is_signed_in(&state, &owner.token).await);
}

#[tokio::test]
async fn an_account_is_connected_with_its_password() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;
    let owner = account(&state, "ada", UserRole::Editor).await;
    let other = account(&state, "eve", UserRole::Viewer).await;
    let connect = async |account: &Account, password: &str, subject: &str| {
        let code = sign_on_code(&state, &provider, json!({"sub": subject})).await;
        let body = json!({"code": code, "code_verifier": PAGE_VERIFIER, "password": password});
        post(&state, "/api/v1/auth/sso/link", Some(&account.token), body)
            .await
            .status
    };

    let wrong_password = connect(&owner, "not the password", "ada").await;
    assert_eq!(wrong_password, StatusCode::UNAUTHORIZED);
    assert_eq!(
        connect(&owner, PASSWORD, "ada").await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(connect(&other, PASSWORD, "ada").await, StatusCode::CONFLICT);
    assert_eq!(
        connect(&owner, PASSWORD, "ada-2").await,
        StatusCode::CONFLICT
    );

    let signed_on = sign_on(&state, &provider, json!({"sub": "ada"})).await;
    assert_eq!(signed_on.body["user"]["id"], owner.id.to_string());

    // a provider that gives the address to a new employee sends a new subject
    let successor = sign_on(&state, &provider, json!({"sub": "ada-2"})).await;
    assert_eq!(successor.status, StatusCode::CONFLICT);
    assert_eq!(successor.body["code"], "account_linked_elsewhere");
}

#[tokio::test]
async fn only_the_allowed_email_domains_sign_on() {
    let provider = SignInProvider::start().await;
    let domains = [("TILETOPIA_OIDC_EMAIL_DOMAINS", "example.com")];
    let state = state_with_provider(&provider, &domains).await;

    assert_eq!(
        sign_on(&state, &provider, json!({})).await.status,
        StatusCode::OK
    );
    for claims in [
        json!({"email": "ada@evil-example.com"}),
        json!({"email_verified": false}),
        json!({"email": null}),
    ] {
        let refused = sign_on(&state, &provider, claims.clone()).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{claims}");
        assert_eq!(refused.body["code"], "email_not_allowed");
    }

    let squatter = json!({"email": "bob@example.com", "password": PASSWORD, "name": "Bob"});
    let signup = post(&state, "/api/v1/auth/signup", None, squatter).await;
    assert_eq!(signup.status, StatusCode::FORBIDDEN);
    assert_eq!(signup.body["code"], "use_sso");
}

#[tokio::test]
async fn single_sign_on_can_be_the_only_way_in() {
    let provider = SignInProvider::start().await;
    let mut state = state_with_provider(&provider, &[]).await;
    let squatter = account(&state, "ada", UserRole::Viewer).await;
    let (status, access_token) = common::create_token(
        &state,
        &squatter.token,
        json!({ "scopes": ["assets:list"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{access_token}");
    let access_token = access_token["token"].as_str().unwrap();
    assert_eq!(
        get(&state, "/v1/me", access_token).await.status,
        StatusCode::OK
    );
    Arc::get_mut(&mut state)
        .unwrap()
        .sign_in
        .single_sign_on_only = true;

    assert!(!is_signed_in(&state, &squatter.token).await);
    let from_another_service = common::token("somebody", "admin");
    let admin_route = get(&state, "/api/v1/admin/users", &from_another_service).await;
    assert_eq!(admin_route.status, StatusCode::UNAUTHORIZED);
    for (uri, body) in [
        (
            "/api/v1/auth/login",
            json!({"email": squatter.email, "password": PASSWORD}),
        ),
        (
            "/api/v1/auth/signup",
            json!({"email": "x@example.com", "password": PASSWORD, "name": "x"}),
        ),
        ("/api/v1/auth/password/forgot", json!({"email": "x"})),
        (
            "/api/v1/auth/password/reset",
            json!({"token": "x", "password": PASSWORD}),
        ),
    ] {
        let refused = post(&state, uri, None, body).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(refused.body["code"], "sso_only", "{uri}");
    }

    let signed_on = sign_on(&state, &provider, json!({})).await;
    assert_eq!(signed_on.body["user"]["id"], squatter.id.to_string());
    assert!(is_signed_in(&state, &token_of(&signed_on)).await);
    assert_eq!(
        get(&state, "/v1/me", access_token).await.status,
        StatusCode::UNAUTHORIZED
    );

    Arc::get_mut(&mut state)
        .unwrap()
        .sign_in
        .single_sign_on_only = false;
    assert!(!is_signed_in(&state, &squatter.token).await);
    assert_eq!(
        login(&state, &squatter.email, PASSWORD).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_claim_sets_the_role_and_organization_at_every_sign_on() {
    let provider = SignInProvider::start().await;
    let mut state = common::test_state().await;
    let admin = account(&state, "root", UserRole::Admin).await;
    let org = create_org(&state, &admin).await;
    let orgs = format!(r#"{{"surveyors": "{org}"}}"#);
    let variables = HashMap::from([
        ("TILETOPIA_OIDC_ISSUER", provider.issuer.as_str()),
        ("TILETOPIA_OIDC_CLIENT_ID", CLIENT_ID),
        ("TILETOPIA_OIDC_CLIENT_SECRET", CLIENT_SECRET),
        (
            "TILETOPIA_OIDC_REDIRECT_URL",
            "https://maps.example.com/api/v1/auth/sso/callback",
        ),
        ("TILETOPIA_ACCOUNT_PAGES", PAGE),
        ("TILETOPIA_OIDC_ROLE_CLAIM", "realm_access.roles"),
        (
            "TILETOPIA_OIDC_ROLES",
            r#"{"gis-admins": "admin", "gis": "editor"}"#,
        ),
        ("TILETOPIA_OIDC_ORG_CLAIM", "groups"),
        ("TILETOPIA_OIDC_ORGS", orgs.as_str()),
    ]);
    Arc::get_mut(&mut state).unwrap().sign_in =
        SignIn::resolve(|name| variables.get(name).map(|value| value.to_string())).unwrap();
    place_in_org(&state, &admin, admin.id, Some(org), "owner").await;

    let hired = json!({
        "realm_access": {"roles": ["gis", "gis-admins", "unrelated"]}, "groups": "surveyors"
    });
    let hired = sign_on(&state, &provider, hired).await;
    assert_eq!(hired.body["user"]["role"], "admin");
    assert_eq!(hired.body["user"]["org_id"], org.to_string());

    let moved = sign_on(&state, &provider, json!({"groups": ["unrelated"]})).await;
    assert_eq!(moved.body["user"]["id"], hired.body["user"]["id"]);
    assert_eq!(moved.body["user"]["role"], "viewer");
    assert!(moved.body["user"]["org_id"].is_null());
    assert!(!is_signed_in(&state, &token_of(&hired)).await);
    assert!(is_signed_in(&state, &token_of(&moved)).await);
}

#[tokio::test]
async fn signing_out_ends_one_session_or_all_of_them() {
    let state = common::test_state().await;
    let ann = account(&state, "ann", UserRole::Viewer).await;
    let phone = token_of(&login(&state, &ann.email, PASSWORD).await);
    let laptop = token_of(&login(&state, &ann.email, PASSWORD).await);

    let logout = post(&state, "/api/v1/auth/logout", Some(&phone), Value::Null).await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    assert!(!is_signed_in(&state, &phone).await);
    assert!(is_signed_in(&state, &laptop).await);
    let mcp = post(&state, "/mcp", Some(&phone), json!({})).await;
    assert_eq!(mcp.status, StatusCode::UNAUTHORIZED);
    let mcp = post(&state, "/mcp", Some(&laptop), json!({})).await;
    assert_ne!(mcp.status, StatusCode::UNAUTHORIZED);

    let everywhere = post(
        &state,
        "/api/v1/auth/logout-all",
        Some(&laptop),
        Value::Null,
    )
    .await;
    assert_eq!(everywhere.status, StatusCode::NO_CONTENT);
    for token in [&ann.token, &laptop] {
        assert!(!is_signed_in(&state, token).await);
    }
    // other services read no session list, so the token itself still verifies there
    assert!(platform_auth::verify_token(&laptop, common::signing_secret()).is_ok());
    assert_eq!(
        login(&state, &ann.email, PASSWORD).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_demotion_and_a_removal_take_effect_on_the_next_request() {
    let state = common::test_state().await;
    let root = account(&state, "root", UserRole::Admin).await;
    let editor = account(&state, "ed", UserRole::Editor).await;
    let role = async |role: &str| {
        let uri = format!("/api/v1/admin/users/{}/role", editor.id);
        let body = json!({"role": role});
        let set = call(&state, Method::PUT, &uri, Some(&root.token), body).await;
        assert_eq!(set.status, StatusCode::OK);
    };

    role("admin").await;
    assert!(is_signed_in(&state, &editor.token).await);
    role("viewer").await;
    assert!(!is_signed_in(&state, &editor.token).await);

    let viewer = token_of(&login(&state, &editor.email, PASSWORD).await);
    // geolang exchanges a user's token for one with no session id
    let tool_token = |scopes: Value| {
        let claims = json!({
            "sub": editor.id, "exp": jiff::Timestamp::now().as_second() + 300,
            "token_use": "tool", "scope": scopes,
        });
        let secret = common::signing_secret().as_bytes();
        let key = jsonwebtoken::EncodingKey::from_secret(secret).unwrap();
        jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &key).unwrap()
    };
    let reader = tool_token(json!(["tiletopia:read"]));
    assert_eq!(
        get(&state, "/api/v1/assets", &reader).await.status,
        StatusCode::OK
    );
    for scope in ["tiletopia:write", "tiletopia:raster-ops"] {
        let writer = tool_token(json!(["tiletopia:read", scope]));
        let assets = get(&state, "/api/v1/assets", &writer).await;
        assert_eq!(assets.status, StatusCode::UNAUTHORIZED, "{scope}");
    }

    let uri = format!("/api/v1/admin/users/{}", editor.id);
    let removed = call(&state, Method::DELETE, &uri, Some(&root.token), Value::Null).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert!(!is_signed_in(&state, &viewer).await);
    for token in [&reader, &common::token(&editor.id.to_string(), "admin")] {
        let assets = get(&state, "/api/v1/assets", token).await;
        assert_eq!(assets.status, StatusCode::UNAUTHORIZED);
    }

    let own = format!("/api/v1/admin/users/{}", root.id);
    let refused = call(&state, Method::DELETE, &own, Some(&root.token), Value::Null).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn signing_out_closes_an_open_websocket() {
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let state = common::test_state().await;
    let ann = account(&state, "ann", UserRole::Viewer).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(Arc::clone(&state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let room = || {
        let mut request = format!("ws://{address}/api/v1/realtime/room")
            .into_client_request()
            .unwrap();
        let offer = format!("bearer, {}", ann.token);
        request
            .headers_mut()
            .insert("sec-websocket-protocol", offer.parse().unwrap());
        request
    };
    let (mut socket, _) = tokio_tungstenite::connect_async(room()).await.unwrap();

    let logout = post(&state, "/api/v1/auth/logout", Some(&ann.token), Value::Null).await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    let closed = tokio::time::timeout(std::time::Duration::from_secs(60), socket.next())
        .await
        .expect("the socket stayed open");
    let Some(Ok(Message::Close(Some(frame)))) = closed else {
        panic!("expected a close frame, got {closed:?}");
    };
    assert_eq!(
        u16::from(frame.code),
        tiletopia_server::realtime::SESSION_ENDED_CLOSE_CODE
    );
    assert!(tokio_tungstenite::connect_async(room()).await.is_err());
}

async fn state_with_mail() -> (Arc<AppState>, Mailbox) {
    let (port, mailbox) = Mailbox::start().await;
    let state = state_with(&[
        ("TILETOPIA_SMTP_HOST", "127.0.0.1"),
        ("TILETOPIA_SMTP_PORT", &port.to_string()),
        ("TILETOPIA_SMTP_ENCRYPTION", "none"),
        ("TILETOPIA_SMTP_FROM", "TileTopia <maps@example.com>"),
        ("TILETOPIA_ACCOUNT_PAGES", PAGE),
    ])
    .await;
    (state, mailbox)
}

async fn forgot(state: &Arc<AppState>, email: &str) -> Answer {
    let body = json!({"email": email});
    post(state, "/api/v1/auth/password/forgot", None, body).await
}

async fn reset(state: &Arc<AppState>, token: &str, password: &str) -> Answer {
    let body = json!({"token": token, "password": password});
    post(state, "/api/v1/auth/password/reset", None, body).await
}

fn mailed_token(message: &str) -> String {
    let (_, rest) = message
        .split_once(&format!("{PAGE}#password_reset="))
        .unwrap_or_else(|| panic!("no link in {message}"));
    rest.split_whitespace().next().unwrap().to_string()
}

#[tokio::test]
async fn an_emailed_link_resets_the_password_once_and_ends_every_session() {
    let (state, mailbox) = state_with_mail().await;
    let ann = account(&state, "ann", UserRole::Viewer).await;

    let known = forgot(&state, "ANN@example.com").await;
    let unknown = forgot(&state, "nobody@example.com").await;
    for answer in [&known, &unknown] {
        assert_eq!(answer.status, StatusCode::ACCEPTED);
        assert!(answer.body.is_null());
    }
    assert_eq!(known.headers, unknown.headers);

    let first = mailed_token(&mailbox.wait_for(1).await[0]);
    forgot(&state, &ann.email).await;
    let second = mailed_token(&mailbox.wait_for(2).await[1]);

    let short = reset(&state, &first, "short").await;
    assert_eq!(short.body["code"], "bad_password");
    let done = reset(&state, &first, "a new password").await;
    assert_eq!(done.status, StatusCode::NO_CONTENT);
    for used in [&first, &second] {
        let again = reset(&state, used, "another password").await;
        assert_eq!(again.status, StatusCode::BAD_REQUEST);
        assert_eq!(again.body["code"], "invalid_link");
    }
    assert!(!is_signed_in(&state, &ann.token).await);
    assert_eq!(
        login(&state, &ann.email, PASSWORD).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        login(&state, &ann.email, "a new password").await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn password_links_are_limited_by_email_and_by_address() {
    let (state, mailbox) = state_with_mail().await;
    let ann = account(&state, "ann", UserRole::Viewer).await;
    let ben = account(&state, "ben", UserRole::Viewer).await;
    for _ in 0..5 {
        assert_eq!(
            forgot(&state, &ann.email).await.status,
            StatusCode::ACCEPTED
        );
    }
    mailbox.wait_for(3).await;
    forgot(&state, &ben.email).await;
    let messages = mailbox.wait_for(4).await;
    let to_ann = messages.iter().filter(|m| m.contains(&ann.email)).count();
    assert_eq!(to_ann, 3);

    for _ in 6..20 {
        assert_eq!(forgot(&state, "x").await.status, StatusCode::ACCEPTED);
    }
    assert_eq!(
        forgot(&state, "x").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn an_admin_makes_a_link_and_an_expired_one_is_refused() {
    let state = common::test_state().await;
    let root = account(&state, "root", UserRole::Admin).await;
    let ann = account(&state, "ann", UserRole::Viewer).await;
    let no_mail = forgot(&state, &ann.email).await;
    assert_eq!(no_mail.status, StatusCode::CONFLICT);
    assert_eq!(no_mail.body["code"], "email_not_configured");

    let uri = format!("/api/v1/admin/users/{}/password-link", ann.id);
    let by_viewer = post(&state, &uri, Some(&ann.token), Value::Null).await;
    assert_eq!(by_viewer.status, StatusCode::FORBIDDEN);

    let expired = state
        .db
        .create_password_link(ann.id, jiff::Timestamp::now())
        .await
        .unwrap();
    let refused = reset(&state, &expired, "a new password").await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.body["code"], "invalid_link");

    let link = post(&state, &uri, Some(&root.token), Value::Null).await;
    assert_eq!(link.status, StatusCode::CREATED);
    let token = link.body["token"].as_str().unwrap();
    let done = reset(&state, token, "a new password").await;
    assert_eq!(done.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_password_change_needs_the_old_one_and_keeps_only_the_new_session() {
    let state = common::test_state().await;
    let ann = account(&state, "ann", UserRole::Viewer).await;
    let change = async |current: &str| {
        let body = json!({"current_password": current, "new_password": "a new password"});
        post(
            &state,
            "/api/v1/auth/password/change",
            Some(&ann.token),
            body,
        )
        .await
    };
    assert_eq!(change("wrong").await.status, StatusCode::UNAUTHORIZED);
    let changed = change(PASSWORD).await;
    assert_eq!(changed.status, StatusCode::OK);
    assert!(!is_signed_in(&state, &ann.token).await);
    assert!(is_signed_in(&state, &token_of(&changed)).await);
}

async fn create_org(state: &Arc<AppState>, admin: &Account) -> Uuid {
    let body = json!({"name": "surveyors"});
    let org = post(state, "/api/v1/orgs", Some(&admin.token), body).await;
    assert_eq!(org.status, StatusCode::CREATED);
    Uuid::parse_str(org.body["id"].as_str().unwrap()).unwrap()
}

async fn place_in_org(
    state: &Arc<AppState>,
    admin: &Account,
    user: Uuid,
    org: Option<Uuid>,
    role: &str,
) {
    let uri = format!("/api/v1/admin/users/{user}/org");
    let body = json!({"org_id": org, "org_role": role});
    let placed = call(state, Method::PUT, &uri, Some(&admin.token), body).await;
    assert_eq!(placed.status, StatusCode::OK, "{}", placed.body);
}

async fn invite(state: &Arc<AppState>, org: Uuid, by: &Account, role: &str) -> String {
    let uri = format!("/api/v1/orgs/{org}/invitations");
    let invitation = post(state, &uri, Some(&by.token), json!({"role": role})).await;
    assert_eq!(invitation.status, StatusCode::CREATED);
    invitation.body["token"].as_str().unwrap().to_string()
}

async fn accept(state: &Arc<AppState>, who: &Account, token: &str) -> Answer {
    let uri = "/api/v1/orgs/invitations/accept";
    post(state, uri, Some(&who.token), json!({"token": token})).await
}

async fn upload(state: &Arc<AppState>, owner: &Account) -> Uuid {
    let asset = Asset {
        id: Uuid::new_v4(),
        name: "scan".into(),
        asset_type: AssetType::PointCloud,
        status: AssetStatus::Ready,
        created_at: jiff::Timestamp::now(),
        tile_count: 0,
        size_bytes: 0,
        description: String::new(),
        tags: vec![],
        owner_id: Some(owner.id.to_string()),
        tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
        converted_from_revit: false,
    };
    state.db.create_asset(&asset).await.unwrap();
    asset.id
}

async fn sees_asset(state: &Arc<AppState>, who: &Account, asset: Uuid) -> bool {
    let uri = format!("/api/v1/assets/{asset}");
    get(state, &uri, &who.token).await.status == StatusCode::OK
}

#[tokio::test]
async fn an_organization_invites_removes_and_keeps_its_assets() {
    let state = common::test_state().await;
    let root = account(&state, "root", UserRole::Admin).await;
    let olga = account(&state, "olga", UserRole::Editor).await;
    let mia = account(&state, "mia", UserRole::Editor).await;
    let stranger = account(&state, "sam", UserRole::Editor).await;
    let org = create_org(&state, &root).await;
    place_in_org(&state, &root, olga.id, Some(org), "owner").await;
    let members = format!("/api/v1/orgs/{org}/members");

    let before_joining = upload(&state, &mia).await;
    let invitation = invite(&state, org, &olga, "member").await;
    let joined = accept(&state, &mia, &invitation).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
    assert_eq!(joined.body["role"], "member");
    let replayed = accept(&state, &stranger, &invitation).await;
    assert_eq!(replayed.body["code"], "invalid_link");
    let as_member = upload(&state, &mia).await;

    let list = get(&state, &members, &mia.token).await;
    assert_eq!(list.body.as_array().unwrap().len(), 2);
    assert_eq!(
        get(&state, &members, &stranger.token).await.status,
        StatusCode::NOT_FOUND
    );
    let invitations = format!("/api/v1/orgs/{org}/invitations");
    let by_member = post(
        &state,
        &invitations,
        Some(&mia.token),
        json!({"role": "owner"}),
    )
    .await;
    assert_eq!(by_member.status, StatusCode::FORBIDDEN);
    let expel_owner = format!("{members}/{}", olga.id);
    let by_member = call(
        &state,
        Method::DELETE,
        &expel_owner,
        Some(&mia.token),
        Value::Null,
    )
    .await;
    assert_eq!(by_member.status, StatusCode::FORBIDDEN);

    let mut archived = Vec::new();
    for asset in [before_joining, as_member] {
        let ion_id = state
            .db
            .get_asset_with_ion_id(asset)
            .await
            .unwrap()
            .unwrap()
            .1;
        let row: i64 = sqlx::query_scalar(
            "INSERT INTO ion_archives (owner_id, name, asset_ids, format, status, date_added)
             VALUES (?, 'copy', ?, 'ZIP', 'COMPLETE', '2026-01-01T00:00:00Z') RETURNING id",
        )
        .bind(mia.id.to_string())
        .bind(format!("[{ion_id}]"))
        .fetch_one(&state.db.pool)
        .await
        .unwrap();
        archived.push(row);
    }
    let expel = format!("{members}/{}", mia.id);
    let removed = call(
        &state,
        Method::DELETE,
        &expel,
        Some(&olga.token),
        Value::Null,
    )
    .await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    assert_eq!(removed.body["transferred_assets"], 1);
    let copies = get(&state, "/v1/archives", &mia.token).await;
    assert_eq!(copies.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(copies.body["items"][0]["id"], archived[0]);
    assert!(sees_asset(&state, &olga, as_member).await);
    assert!(!sees_asset(&state, &mia, as_member).await);
    assert!(sees_asset(&state, &mia, before_joining).await);
    assert!(!sees_asset(&state, &olga, before_joining).await);
    assert_eq!(
        get(&state, &members, &mia.token).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_organization_keeps_an_owner_and_a_former_owners_invitation_dies() {
    let state = common::test_state().await;
    let root = account(&state, "root", UserRole::Admin).await;
    let olga = account(&state, "olga", UserRole::Editor).await;
    let mia = account(&state, "mia", UserRole::Editor).await;
    let sam = account(&state, "sam", UserRole::Editor).await;
    let org = create_org(&state, &root).await;
    place_in_org(&state, &root, olga.id, Some(org), "owner").await;
    let member = |who: &Account| format!("/api/v1/orgs/{org}/members/{}", who.id);
    let set_role = async |who: &Account, role: &str, by: &Account| {
        let uri = format!("{}/role", member(who));
        let body = json!({"role": role});
        call(&state, Method::PUT, &uri, Some(&by.token), body)
            .await
            .status
    };
    let leave = async |who: &Account| {
        let uri = member(who);
        call(&state, Method::DELETE, &uri, Some(&who.token), Value::Null).await
    };

    assert_eq!(leave(&olga).await.body["code"], "last_owner");
    assert_eq!(set_role(&olga, "member", &olga).await, StatusCode::CONFLICT);
    let for_mia = invite(&state, org, &olga, "member").await;
    assert_eq!(accept(&state, &mia, &for_mia).await.status, StatusCode::OK);
    assert_eq!(set_role(&mia, "owner", &mia).await, StatusCode::FORBIDDEN);
    let for_sam = invite(&state, org, &olga, "owner").await;
    assert_eq!(set_role(&mia, "owner", &olga).await, StatusCode::NO_CONTENT);
    assert_eq!(
        set_role(&olga, "member", &mia).await,
        StatusCode::NO_CONTENT
    );
    let dead = accept(&state, &sam, &for_sam).await;
    assert_eq!(dead.body["code"], "invalid_link");

    let as_member = upload(&state, &olga).await;
    assert_eq!(leave(&olga).await.body["transferred_assets"], 1);
    assert!(sees_asset(&state, &mia, as_member).await);
    assert!(!sees_asset(&state, &olga, as_member).await);
}

#[tokio::test]
async fn an_organization_can_require_single_sign_on() {
    let provider = SignInProvider::start().await;
    let state = state_with_provider(&provider, &[]).await;
    let root = account(&state, "root", UserRole::Admin).await;
    let mia = account(&state, "mia", UserRole::Editor).await;
    let sam = account(&state, "sam", UserRole::Editor).await;
    let org = create_org(&state, &root).await;
    let olga = sign_on(&state, &provider, json!({"email": "olga@example.com"})).await;
    let olga_id = Uuid::parse_str(olga.body["user"]["id"].as_str().unwrap()).unwrap();
    place_in_org(&state, &root, olga_id, Some(org), "owner").await;
    place_in_org(&state, &root, mia.id, Some(org), "owner").await;

    let uri = format!("/api/v1/orgs/{org}");
    let require = async |token: &str| {
        let body = json!({"sso_required": true});
        call(&state, Method::PATCH, &uri, Some(token), body).await
    };
    let with_password = require(&mia.token).await;
    assert_eq!(with_password.body["code"], "sign_in_with_sso_first");
    assert_eq!(require(&token_of(&olga)).await.status, StatusCode::OK);

    assert!(is_signed_in(&state, &token_of(&olga)).await);
    assert!(!is_signed_in(&state, &mia.token).await);
    let refused = login(&state, &mia.email, PASSWORD).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.body["code"], "sso_required");

    let olga = Account {
        id: olga_id,
        email: String::new(),
        token: token_of(&olga),
    };
    let invitation = invite(&state, org, &olga, "member").await;
    let refused = accept(&state, &sam, &invitation).await;
    assert_eq!(refused.body["code"], "sso_required");

    let claims = json!({"sub": "mia-at-the-provider", "email": mia.email});
    let signed_on = sign_on(&state, &provider, claims).await;
    assert_eq!(signed_on.body["user"]["id"], mia.id.to_string());
}
