use jiff::Timestamp;
use jsonwebtoken::jwk::{Jwk, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Url;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::link_tokens::pkce_challenge;
use crate::sign_in::{set_value, web_url};
use crate::users::UserRole;

pub const OIDC_ISSUER_ENV: &str = "TILETOPIA_OIDC_ISSUER";
pub const OIDC_CLIENT_ID_ENV: &str = "TILETOPIA_OIDC_CLIENT_ID";
pub const OIDC_CLIENT_SECRET_ENV: &str = "TILETOPIA_OIDC_CLIENT_SECRET";
pub const OIDC_REDIRECT_URL_ENV: &str = "TILETOPIA_OIDC_REDIRECT_URL";
pub const OIDC_NAME_ENV: &str = "TILETOPIA_OIDC_NAME";
pub const OIDC_SCOPES_ENV: &str = "TILETOPIA_OIDC_SCOPES";
pub const OIDC_EMAIL_DOMAINS_ENV: &str = "TILETOPIA_OIDC_EMAIL_DOMAINS";
pub const OIDC_ROLE_CLAIM_ENV: &str = "TILETOPIA_OIDC_ROLE_CLAIM";
pub const OIDC_ROLES_ENV: &str = "TILETOPIA_OIDC_ROLES";
pub const OIDC_ORG_CLAIM_ENV: &str = "TILETOPIA_OIDC_ORG_CLAIM";
pub const OIDC_ORGS_ENV: &str = "TILETOPIA_OIDC_ORGS";

const DEFAULT_SCOPES: &str = "openid email profile";
const DOCUMENT_LIFETIME: Duration = Duration::from_secs(3600);
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PROVIDER_ANSWER_BYTES: usize = 1024 * 1024;
const CLOCK_LEEWAY_SECONDS: i64 = 60;

// the shared-key algorithms are left out: anyone who knows the client secret could sign with them
const ID_TOKEN_ALGORITHMS: [Algorithm; 9] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

#[derive(Debug, Clone)]
struct ClaimMapping<T> {
    claim: String,
    values: BTreeMap<String, T>,
}

impl<T: DeserializeOwned> ClaimMapping<T> {
    fn resolve(
        lookup: impl Fn(&str) -> Option<String>,
        claim_variable: &str,
        values_variable: &str,
    ) -> Result<Option<Self>, String> {
        match (
            set_value(&lookup, claim_variable),
            set_value(&lookup, values_variable),
        ) {
            (None, None) => Ok(None),
            (Some(claim), Some(values)) => Ok(Some(Self {
                claim,
                values: serde_json::from_str(&values).map_err(|error| {
                    format!("{values_variable} is not a JSON object of claim values: {error}")
                })?,
            })),
            _ => Err(format!(
                "{claim_variable} and {values_variable} have to be set together"
            )),
        }
    }

    fn matches<'a>(&'a self, claims: &'a Map<String, Value>) -> impl Iterator<Item = &'a T> {
        let presented = match claim_at(claims, &self.claim) {
            Some(Value::Array(values)) => values.iter().filter_map(Value::as_str).collect(),
            Some(Value::String(value)) => vec![value.as_str()],
            _ => Vec::new(),
        };
        presented
            .into_iter()
            .filter_map(|value| self.values.get(value))
    }
}

fn claim_at<'a>(claims: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    // auth0 names custom claims with a URL, which has dots of its own
    if let Some(claim) = claims.get(name) {
        return Some(claim);
    }
    let (parent, rest) = name.split_once('.')?;
    claim_at(claims.get(parent)?.as_object()?, rest)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Identity {
    pub(crate) subject: String,
    pub(crate) email: Option<String>,
    pub(crate) email_verified: bool,
    pub(crate) name: Option<String>,
    pub(crate) role: Option<UserRole>,
    pub(crate) org_id: Option<Uuid>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProviderError {
    #[error("the provider could not be reached: {0}")]
    Unreachable(String),
    #[error("the provider's answer is not usable: {0}")]
    BadAnswer(String),
    #[error("the provider refused the authorization code: {0}")]
    CodeRefused(String),
    #[error("the ID token is not valid: {0}")]
    BadIdToken(String),
}

#[derive(Debug, Clone, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
}

struct Fetched<T> {
    at: Instant,
    value: T,
}

pub(crate) struct AuthorizationRequest<'a> {
    pub(crate) state: &'a str,
    pub(crate) nonce: &'a str,
    pub(crate) code_verifier: &'a str,
}

pub struct Provider {
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_url: Url,
    name: String,
    scopes: String,
    email_domains: Vec<String>,
    roles: Option<ClaimMapping<UserRole>>,
    orgs: Option<ClaimMapping<Uuid>>,
    allows_http: bool,
    http: reqwest::Client,
    discovery: Mutex<Option<Fetched<Discovery>>>,
    keys: Mutex<Option<Fetched<Vec<Jwk>>>>,
}

fn is_loopback_http(url: &Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

impl Provider {
    pub fn resolve(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let Some(issuer) = set_value(&lookup, OIDC_ISSUER_ENV) else {
            return Ok(None);
        };
        let required = |name: &str| {
            set_value(&lookup, name)
                .ok_or_else(|| format!("{OIDC_ISSUER_ENV} is set and {name} is not"))
        };
        let issuer_url = web_url(OIDC_ISSUER_ENV, &issuer)?;
        let allows_http = is_loopback_http(&issuer_url);
        if issuer_url.scheme() != "https" && !allows_http {
            return Err(format!(
                "{OIDC_ISSUER_ENV} is {issuer:?}, expected https, or http on localhost"
            ));
        }
        let redirect_url = web_url(OIDC_REDIRECT_URL_ENV, &required(OIDC_REDIRECT_URL_ENV)?)?;
        let scopes =
            set_value(&lookup, OIDC_SCOPES_ENV).unwrap_or_else(|| DEFAULT_SCOPES.to_string());
        if !scopes.split_whitespace().any(|scope| scope == "openid") {
            return Err(format!("{OIDC_SCOPES_ENV} has to include openid"));
        }
        let email_domains = set_value(&lookup, OIDC_EMAIL_DOMAINS_ENV)
            .map(|domains| {
                domains
                    .split(',')
                    .map(|domain| domain.trim().to_ascii_lowercase())
                    .filter(|domain| !domain.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let http = reqwest::Client::builder()
            .timeout(PROVIDER_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .https_only(!allows_http)
            .build()
            .map_err(|error| format!("building the OpenID Connect client failed: {error}"))?;
        Ok(Some(Self {
            client_id: required(OIDC_CLIENT_ID_ENV)?,
            client_secret: required(OIDC_CLIENT_SECRET_ENV)?,
            name: set_value(&lookup, OIDC_NAME_ENV).unwrap_or_else(|| "single sign-on".to_string()),
            roles: ClaimMapping::resolve(&lookup, OIDC_ROLE_CLAIM_ENV, OIDC_ROLES_ENV)?,
            orgs: ClaimMapping::resolve(&lookup, OIDC_ORG_CLAIM_ENV, OIDC_ORGS_ENV)?,
            issuer,
            redirect_url,
            scopes,
            email_domains,
            allows_http,
            http,
            discovery: Mutex::new(None),
            keys: Mutex::new(None),
        }))
    }

    pub(crate) fn display_name(&self) -> &str {
        &self.name
    }

    pub(crate) fn issuer(&self) -> &str {
        &self.issuer
    }

    pub(crate) fn redirect_url(&self) -> &Url {
        &self.redirect_url
    }

    pub(crate) fn has_email_domains(&self) -> bool {
        !self.email_domains.is_empty()
    }

    pub(crate) fn serves_email(&self, email: &str) -> bool {
        email.rsplit_once('@').is_some_and(|(_, domain)| {
            self.email_domains
                .iter()
                .any(|served| served.eq_ignore_ascii_case(domain.trim()))
        })
    }

    pub(crate) fn assigns_org(&self, org_id: Uuid) -> bool {
        self.orgs
            .as_ref()
            .is_some_and(|orgs| orgs.values.values().any(|assigned| *assigned == org_id))
    }

    fn endpoint(&self, url: &str) -> Result<Url, ProviderError> {
        let url = Url::parse(url).map_err(|error| ProviderError::BadAnswer(error.to_string()))?;
        if url.scheme() != "https" && !(self.allows_http && is_loopback_http(&url)) {
            return Err(ProviderError::BadAnswer(format!("{url} is not https")));
        }
        Ok(url)
    }

    async fn read_json<T: DeserializeOwned>(
        mut response: reqwest::Response,
    ) -> Result<T, ProviderError> {
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| ProviderError::Unreachable(error.to_string()))?
        {
            if body.len() + chunk.len() > MAX_PROVIDER_ANSWER_BYTES {
                return Err(ProviderError::BadAnswer("more than 1 MiB".to_string()));
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|error| ProviderError::BadAnswer(error.to_string()))
    }

    async fn fetch<T: DeserializeOwned>(&self, url: Url) -> Result<T, ProviderError> {
        let response = self
            .http
            .get(url.clone())
            .send()
            .await
            .map_err(|error| ProviderError::Unreachable(error.to_string()))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(ProviderError::Unreachable(format!(
                "{url} answered {}",
                response.status()
            )));
        }
        Self::read_json(response).await
    }

    async fn discovery(&self) -> Result<Discovery, ProviderError> {
        let mut cached = self.discovery.lock().await;
        if let Some(document) = &*cached
            && document.at.elapsed() < DOCUMENT_LIFETIME
        {
            return Ok(document.value.clone());
        }
        let url = self.endpoint(&format!(
            "{}/.well-known/openid-configuration",
            self.issuer.trim_end_matches('/')
        ))?;
        let document: Discovery = self.fetch(url).await?;
        if document.issuer != self.issuer {
            return Err(ProviderError::BadAnswer(format!(
                "the discovery document is for {:?}, not {:?}",
                document.issuer, self.issuer
            )));
        }
        *cached = Some(Fetched {
            at: Instant::now(),
            value: document.clone(),
        });
        Ok(document)
    }

    pub(crate) async fn authorization_url(
        &self,
        request: AuthorizationRequest<'_>,
    ) -> Result<Url, ProviderError> {
        let mut url = self.endpoint(&self.discovery().await?.authorization_endpoint)?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", self.redirect_url.as_str())
            .append_pair("scope", &self.scopes)
            .append_pair("state", request.state)
            .append_pair("nonce", request.nonce)
            .append_pair("code_challenge", &pkce_challenge(request.code_verifier))
            .append_pair("code_challenge_method", "S256");
        Ok(url)
    }

    pub(crate) async fn is_answer_from_issuer(
        &self,
        answered_issuer: Option<&str>,
    ) -> Result<bool, ProviderError> {
        // rfc 9207 section 2.4
        match answered_issuer {
            Some(answered_issuer) => Ok(answered_issuer == self.issuer),
            None => Ok(!self
                .discovery()
                .await?
                .authorization_response_iss_parameter_supported),
        }
    }

    pub(crate) async fn redeem(
        &self,
        code: &str,
        code_verifier: &str,
        nonce: &str,
    ) -> Result<Identity, ProviderError> {
        #[derive(Deserialize)]
        struct TokenAnswer {
            id_token: String,
        }
        #[derive(Deserialize)]
        struct TokenRefusal {
            error: String,
        }

        let discovery = self.discovery().await?;
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", self.redirect_url.as_str()),
            ("code_verifier", code_verifier),
        ];
        let mut request = self.http.post(self.endpoint(&discovery.token_endpoint)?);
        // openid connect discovery section 3 makes client_secret_basic the default
        let takes_basic = discovery
            .token_endpoint_auth_methods_supported
            .is_none_or(|methods| methods.iter().any(|method| method == "client_secret_basic"));
        if takes_basic {
            // rfc 6749 section 2.3.1 form-encodes both halves before base64
            let encoded = |text: &str| utf8_percent_encode(text, NON_ALPHANUMERIC).to_string();
            request =
                request.basic_auth(encoded(&self.client_id), Some(encoded(&self.client_secret)));
        } else {
            form.push(("client_id", &self.client_id));
            form.push(("client_secret", &self.client_secret));
        }
        let response = request
            .form(&form)
            .send()
            .await
            .map_err(|error| ProviderError::Unreachable(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let reason = Self::read_json::<TokenRefusal>(response)
                .await
                .map_or_else(|_| status.to_string(), |refusal| refusal.error);
            return Err(ProviderError::CodeRefused(reason));
        }
        let answer: TokenAnswer = Self::read_json(response).await?;
        self.verify_id_token(&answer.id_token, nonce, &discovery.jwks_uri)
            .await
    }

    async fn verify_id_token(
        &self,
        id_token: &str,
        nonce: &str,
        jwks_uri: &str,
    ) -> Result<Identity, ProviderError> {
        let refused = |reason: &str| ProviderError::BadIdToken(reason.to_string());
        let header = decode_header(id_token)
            .map_err(|error| ProviderError::BadIdToken(error.to_string()))?;
        if !ID_TOKEN_ALGORITHMS.contains(&header.alg) {
            return Err(refused("signed with an algorithm that is not accepted"));
        }
        if header.crit.is_some() {
            return Err(refused("it has a critical header"));
        }
        let key = self.signing_key(header.kid.as_deref(), jwks_uri).await?;
        let mut validation = Validation::new(header.alg);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.client_id]);
        validation.validate_nbf = true;
        let claims = decode::<Map<String, Value>>(id_token, &key, &validation)
            .map_err(|error| ProviderError::BadIdToken(error.to_string()))?
            .claims;
        let text = |name: &str| claims.get(name).and_then(Value::as_str);

        // jsonwebtoken also accepts a list of issuers
        if text("iss") != Some(self.issuer.as_str()) {
            return Err(refused("wrong issuer"));
        }
        let audiences = claims
            .get("aud")
            .and_then(Value::as_array)
            .map_or(1, Vec::len);
        let authorized_party = claims.get("azp").map(Value::as_str);
        if audiences > 1 && authorized_party.is_none()
            || authorized_party.is_some_and(|party| party != Some(self.client_id.as_str()))
        {
            return Err(refused("issued to another client"));
        }
        if text("nonce") != Some(nonce) {
            return Err(refused("wrong nonce"));
        }
        let issued_at = claims.get("iat").and_then(Value::as_f64);
        let latest = (Timestamp::now().as_second() + CLOCK_LEEWAY_SECONDS) as f64;
        if issued_at.is_none_or(|issued_at| issued_at > latest) {
            return Err(refused("no usable issue time"));
        }
        let subject = text("sub").filter(|subject| !subject.is_empty() && subject.len() <= 255);

        Ok(Identity {
            subject: subject
                .ok_or_else(|| refused("no usable subject"))?
                .to_string(),
            email: text("email").map(|email| email.trim().to_string()),
            email_verified: claims.get("email_verified") == Some(&Value::Bool(true)),
            name: text("name").map(str::to_string),
            role: self.roles.as_ref().map(|roles| {
                roles
                    .matches(&claims)
                    .fold(UserRole::Viewer, |highest, role| {
                        if role.covers(&highest) {
                            role.clone()
                        } else {
                            highest
                        }
                    })
            }),
            org_id: self
                .orgs
                .as_ref()
                .and_then(|orgs| orgs.matches(&claims).next().copied()),
        })
    }

    async fn signing_key(
        &self,
        key_id: Option<&str>,
        jwks_uri: &str,
    ) -> Result<DecodingKey, ProviderError> {
        #[derive(Deserialize)]
        struct KeySet {
            keys: Vec<Value>,
        }

        let find = |keys: &[Jwk]| {
            let found = match key_id {
                Some(_) => keys
                    .iter()
                    .find(|key| key.common.key_id.as_deref() == key_id),
                None => match keys {
                    [only] => Some(only),
                    _ => None,
                },
            };
            found
                .map(DecodingKey::from_jwk)
                .transpose()
                .map_err(|error| ProviderError::BadAnswer(error.to_string()))
        };

        let mut cached = self.keys.lock().await;
        if let Some(keys) = &*cached
            && keys.at.elapsed() < DOCUMENT_LIFETIME
            && let Some(key) = find(&keys.value)?
        {
            return Ok(key);
        }
        let fetched: KeySet = self.fetch(self.endpoint(jwks_uri)?).await?;
        let keys: Vec<Jwk> = fetched
            .keys
            .into_iter()
            // a provider may list key types this build does not know beside the ones it does
            .filter_map(|key| serde_json::from_value::<Jwk>(key).ok())
            .filter(|key| key.common.public_key_use != Some(PublicKeyUse::Encryption))
            .collect();
        let key = find(&keys)?;
        *cached = Some(Fetched {
            at: Instant::now(),
            value: keys,
        });
        key.ok_or_else(|| {
            ProviderError::BadIdToken("signed with a key the provider does not list".to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(changes: &[(&str, &str)]) -> Result<Option<Provider>, String> {
        let mut variables = BTreeMap::from([
            (OIDC_ISSUER_ENV, "https://login.example.com/realms/maps"),
            (OIDC_CLIENT_ID_ENV, "tiletopia"),
            (OIDC_CLIENT_SECRET_ENV, "s3cret"),
            (
                OIDC_REDIRECT_URL_ENV,
                "https://maps.example.com/api/v1/auth/sso/callback",
            ),
        ]);
        variables.extend(changes.iter().copied());
        Provider::resolve(|name| variables.get(name).map(|value| value.to_string()))
    }

    #[test]
    fn a_half_configured_provider_refuses_startup() {
        for name in [
            OIDC_CLIENT_ID_ENV,
            OIDC_CLIENT_SECRET_ENV,
            OIDC_REDIRECT_URL_ENV,
        ] {
            let error = provider(&[(name, "")]).err().unwrap();
            assert!(error.contains(name), "{error}");
        }
        for issuer in ["http://login.example.com", "ftp://x", "not a url"] {
            assert!(provider(&[(OIDC_ISSUER_ENV, issuer)]).is_err(), "{issuer}");
        }
        assert!(provider(&[(OIDC_ISSUER_ENV, "http://localhost:8080")]).is_ok());
        assert!(provider(&[(OIDC_ROLE_CLAIM_ENV, "groups")]).is_err());
        assert!(
            provider(&[
                (OIDC_ROLE_CLAIM_ENV, "groups"),
                (OIDC_ROLES_ENV, r#"{"staff": "root"}"#)
            ])
            .is_err()
        );
        assert!(provider(&[(OIDC_ISSUER_ENV, "")]).unwrap().is_none());
    }

    #[test]
    fn an_endpoint_off_https_is_refused() {
        let provider = provider(&[]).unwrap().unwrap();
        assert!(provider.endpoint("https://login.example.com/token").is_ok());
        for url in ["http://login.example.com/token", "http://localhost/token"] {
            assert!(provider.endpoint(url).is_err(), "{url}");
        }
    }

    #[test]
    fn an_email_domain_matches_whole() {
        let provider = provider(&[(OIDC_EMAIL_DOMAINS_ENV, "example.com, Example.org")])
            .unwrap()
            .unwrap();
        for email in ["ada@example.com", "ada@EXAMPLE.ORG"] {
            assert!(provider.serves_email(email), "{email}");
        }
        for email in [
            "ada@evil-example.com",
            "ada@example.com.evil.test",
            "ada@sub.example.com",
            "example.com",
        ] {
            assert!(!provider.serves_email(email), "{email}");
        }
    }

    #[test]
    fn a_claim_is_found_by_name_and_by_path() {
        let claims = serde_json::json!({
            "https://maps.example.com/groups": ["admins"],
            "realm_access": {"roles": ["editors"]},
        });
        let claims = claims.as_object().unwrap();
        assert!(claim_at(claims, "https://maps.example.com/groups").is_some());
        assert_eq!(
            claim_at(claims, "realm_access.roles"),
            Some(&serde_json::json!(["editors"]))
        );
        assert_eq!(claim_at(claims, "realm_access.missing"), None);
        assert_eq!(claim_at(claims, "missing"), None);
    }
}
