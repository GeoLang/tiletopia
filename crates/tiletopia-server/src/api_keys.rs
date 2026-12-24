//! API keys, which are Ion's access tokens: scopes, what a key may open, and
//! per-key rate limiting. The routes that manage them are in `crate::tokens`.
//!
//! A key exists as plaintext once, in the create response. What is stored is the
//! SHA-256 hex digest of the whole presented string, so the database never holds
//! anything that can be replayed. The rate limiter is process-local: a token
//! bucket and a daily counter per key id, fed by the credential path in
//! [`crate::auth`].

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::allowed_urls::AllowedUrl;
use crate::auth::Claims;
use crate::may_view_asset;
use crate::users::to_hex;

/// Prefix every key carries. It makes a leaked key recognizable in a log or a
/// commit, and it is what tells a presented digest apart from a presented key:
/// the digest has no prefix, so it never reaches a lookup.
pub const KEY_PREFIX: &str = "ttk_";

/// Bytes of OS randomness behind a key.
const KEY_RANDOM_BYTES: usize = 32;

/// Hex characters those bytes print as, and the length of the stored digest.
const KEY_HEX_CHARS: usize = KEY_RANDOM_BYTES * 2;

#[derive(Debug, Clone)]
pub struct ApiKey {
    pub id: Uuid,
    pub name: String,
    pub key_hash: String,
    pub grant: KeyGrant,
    pub tier: RateLimitTier,
    pub is_default: bool,
    pub created_by: Uuid,
    pub created_at: Timestamp,
    pub modified_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyGrant {
    pub scopes: Vec<Scope>,
    pub asset_ids: Option<Vec<i64>>,
    pub allowed_urls: Option<Vec<AllowedUrl>>,
    pub expires_at: Option<Timestamp>,
}

impl KeyGrant {
    pub fn allows(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }

    pub fn expired_at(&self, now: Timestamp) -> bool {
        self.expires_at.is_some_and(|expiry| expiry <= now)
    }

    pub fn first_excess_over(&self, limit: &KeyGrant) -> Option<&'static str> {
        if !self.scopes.iter().all(|scope| limit.allows(*scope)) {
            return Some("scopes");
        }
        if !is_within(self.asset_ids.as_deref(), limit.asset_ids.as_deref()) {
            return Some("assetIds");
        }
        if !is_within(self.allowed_urls.as_deref(), limit.allowed_urls.as_deref()) {
            return Some("allowedUrls");
        }
        let outlives = match (self.expires_at, limit.expires_at) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(expiry), Some(latest)) => expiry > latest,
        };
        outlives.then_some("expiration")
    }
}

fn is_within<T: PartialEq>(values: Option<&[T]>, limit: Option<&[T]>) -> bool {
    match (values, limit) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(values), Some(limit)) => values.iter().all(|value| limit.contains(value)),
    }
}

#[derive(Clone)]
pub struct KeyCaller {
    pub key: ApiKey,
    pub claims: Claims,
    pub presented: String,
}

impl KeyCaller {
    pub fn may_open_asset(&self, owner_id: Option<&str>, ion_id: i64) -> bool {
        self.may_open_made_of(owner_id, &[ion_id])
    }

    pub fn may_open_made_of(&self, owner_id: Option<&str>, ion_ids: &[i64]) -> bool {
        match &self.key.grant.asset_ids {
            Some(asset_ids) => {
                ion_ids.iter().all(|ion_id| asset_ids.contains(ion_id))
                    && may_view_asset(&self.claims, owner_id)
            }
            None => owner_id == Some(self.claims.sub.as_str()),
        }
    }
}

macro_rules! scopes {
    ($($variant:ident => $name:literal,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub enum Scope {
            $(#[serde(rename = $name)] $variant,)*
        }

        impl Scope {
            pub const ALL: &[Scope] = &[$(Scope::$variant,)*];

            pub fn name(self) -> &'static str {
                match self {
                    $(Scope::$variant => $name,)*
                }
            }
        }
    };
}

scopes! {
    AssetsList => "assets:list",
    AssetsLimitedList => "assets:limited-list",
    AssetsRead => "assets:read",
    AssetsWrite => "assets:write",
    Geocode => "geocode",
    ProfileRead => "profile:read",
    LabelsRead => "labels:read",
    LabelsWrite => "labels:write",
    TokensRead => "tokens:read",
    TokensWrite => "tokens:write",
    ArchivesRead => "archives:read",
    ArchivesWrite => "archives:write",
    ExportsRead => "exports:read",
    ExportsWrite => "exports:write",
    CatalogRead => "catalog:read",
    ElevationRead => "elevation:read",
    AnalysisRun => "analysis:run",
    RendersRead => "renders:read",
}

impl Scope {
    pub fn from_name(name: &str) -> Option<Scope> {
        Scope::ALL
            .iter()
            .copied()
            .find(|scope| scope.name() == name)
    }
}

/// Rate limit tier a key is minted at. The row stores the tier, not the numbers,
/// so a stored key can never disagree with the tier it was sold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RateLimitTier {
    Free,
    Pro,
    Enterprise,
}

impl RateLimitTier {
    pub const ALL: [RateLimitTier; 3] = [
        RateLimitTier::Free,
        RateLimitTier::Pro,
        RateLimitTier::Enterprise,
    ];

    /// Exact match, so an unknown tier is refused instead of defaulting to one.
    pub fn from_name(name: &str) -> Option<RateLimitTier> {
        RateLimitTier::ALL
            .into_iter()
            .find(|tier| tier.name() == name)
    }

    pub fn name(&self) -> &'static str {
        match self {
            RateLimitTier::Free => "free",
            RateLimitTier::Pro => "pro",
            RateLimitTier::Enterprise => "enterprise",
        }
    }

    pub fn limits(&self) -> RateLimit {
        match self {
            RateLimitTier::Free => RateLimit {
                requests_per_second: 10,
                requests_per_day: 10_000,
            },
            RateLimitTier::Pro => RateLimit {
                requests_per_second: 100,
                requests_per_day: 500_000,
            },
            RateLimitTier::Enterprise => RateLimit {
                requests_per_second: 1000,
                requests_per_day: 0,
            },
        }
    }
}

/// What the limiter enforces, and nothing else.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct RateLimit {
    pub requests_per_second: u32,
    /// 0 means unlimited.
    pub requests_per_day: u64,
}

/// A fresh key: the prefix plus 32 bytes of OS randomness in hex.
///
/// Panics if the OS random source cannot be read, rather than minting a key with
/// less entropy than advertised.
pub fn generate_key() -> String {
    use rand::TryRngCore;

    let mut bytes = [0u8; KEY_RANDOM_BYTES];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .expect("the OS random source is readable");
    format!("{KEY_PREFIX}{}", to_hex(&bytes))
}

/// The stored digest for a presented key, or `None` when the string is not
/// shaped like a key this server mints.
///
/// The shape check runs first, so a caller presenting the stored digest, a
/// bearer token, or anything else never reaches a database lookup.
pub fn hash_presented_key(presented: &str) -> Option<String> {
    let hex = presented.strip_prefix(KEY_PREFIX)?;
    let well_formed = hex.len() == KEY_HEX_CHARS
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !well_formed {
        return None;
    }
    Some(to_hex(&Sha256::digest(presented.as_bytes())))
}

/// Token bucket for rate limiting.
#[derive(Debug)]
struct TokenBucket {
    tokens: f64,
    max_tokens: f64,
    refill_rate: f64, // tokens per second
    last_refill: std::time::Instant,
}

impl TokenBucket {
    fn new(max_tokens: f64, refill_rate: f64, now: std::time::Instant) -> Self {
        Self {
            tokens: max_tokens,
            max_tokens,
            refill_rate,
            last_refill: now,
        }
    }

    fn try_consume(&mut self, now: std::time::Instant) -> bool {
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_rate).min(self.max_tokens);
        self.last_refill = now;

        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Per-key rate limiting. Process-local: it is reset by a
/// restart and not shared between replicas.
pub struct RateLimiter {
    buckets: RwLock<HashMap<Uuid, TokenBucket>>,
    daily_counts: RwLock<HashMap<Uuid, DailyCounter>>,
    clock: std::sync::RwLock<Clock>,
}

/// What the per-second buckets read as the current time.
pub type Clock = Arc<dyn Fn() -> std::time::Instant + Send + Sync>;

#[derive(Debug)]
struct DailyCounter {
    requests: u64,
    reset_at: Timestamp,
}

impl DailyCounter {
    fn new() -> Self {
        Self {
            requests: 0,
            reset_at: Timestamp::now() + SignedDuration::from_hours(24),
        }
    }

    fn maybe_reset(&mut self) {
        if Timestamp::now() >= self.reset_at {
            self.requests = 0;
            self.reset_at = Timestamp::now() + SignedDuration::from_hours(24);
        }
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            buckets: RwLock::new(HashMap::new()),
            daily_counts: RwLock::new(HashMap::new()),
            clock: std::sync::RwLock::new(Arc::new(std::time::Instant::now)),
        }
    }

    /// Replace the wall clock, so a test can hold time still and count tokens
    /// instead of racing the refill.
    pub fn set_clock(&self, clock: Clock) {
        *self.clock.write().expect("clock lock") = clock;
    }

    fn now(&self) -> std::time::Instant {
        (self.clock.read().expect("clock lock"))()
    }

    /// Spend one request against this key's limits.
    pub async fn check_rate_limit(&self, key_id: Uuid, rate_limit: &RateLimit) -> RateLimitResult {
        let now = self.now();
        let mut buckets = self.buckets.write().await;
        let bucket = buckets.entry(key_id).or_insert_with(|| {
            TokenBucket::new(
                rate_limit.requests_per_second as f64,
                rate_limit.requests_per_second as f64,
                now,
            )
        });

        if !bucket.try_consume(now) {
            return RateLimitResult::Denied {
                reason: "rate limit exceeded (per second)".into(),
                retry_after_ms: (1000.0 / rate_limit.requests_per_second as f64).ceil() as u64,
            };
        }
        drop(buckets);

        let mut counters = self.daily_counts.write().await;
        let counter = counters.entry(key_id).or_insert_with(DailyCounter::new);
        counter.maybe_reset();

        if rate_limit.requests_per_day > 0 && counter.requests >= rate_limit.requests_per_day {
            return RateLimitResult::Denied {
                reason: "daily request limit exceeded".into(),
                retry_after_ms: (counter.reset_at - Timestamp::now()).as_millis().max(0) as u64,
            };
        }
        counter.requests += 1;

        RateLimitResult::Allowed
    }
}

/// Result of a rate limit check.
#[derive(Debug, Clone, Serialize)]
pub enum RateLimitResult {
    Allowed,
    Denied { reason: String, retry_after_ms: u64 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_key_carries_the_prefix_and_32_bytes_of_hex() {
        let key = generate_key();
        assert!(key.starts_with(KEY_PREFIX));
        let hex = key.strip_prefix(KEY_PREFIX).unwrap();
        assert_eq!(hex.len(), 64);
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }

    #[test]
    fn two_generated_keys_differ() {
        assert_ne!(generate_key(), generate_key());
    }

    #[test]
    fn a_key_hashes_to_64_hex_characters_that_are_not_the_key() {
        let key = generate_key();
        let hash = hash_presented_key(&key).unwrap();
        assert_eq!(hash.len(), 64);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!hash.contains(KEY_PREFIX));
        assert!(!key.contains(&hash));
        // same key, same digest, so a lookup by hash finds the row
        assert_eq!(hash_presented_key(&key).unwrap(), hash);
    }

    #[test]
    fn presenting_the_stored_hash_is_not_a_key() {
        let hash = hash_presented_key(&generate_key()).unwrap();
        assert_eq!(hash_presented_key(&hash), None);
    }

    #[test]
    fn malformed_keys_never_produce_a_digest() {
        let key = generate_key();
        let hex = key.strip_prefix(KEY_PREFIX).unwrap();
        for presented in [
            "",
            "ttk_",
            hex,                                    // the random half with no prefix
            &format!("ttk{hex}"),                   // no separator
            &format!("ttk_{}", &hex[..63]),         // one character short
            &format!("ttk_{hex}0"),                 // one character long
            &format!("ttk_{}", hex.to_uppercase()), // a case we never mint
            &format!("ttk_{}z", &hex[..63]),        // not hex
            &format!("Bearer {key}"),
            &key.replace("ttk_", "TTK_"),
        ] {
            assert_eq!(hash_presented_key(presented), None, "{presented}");
        }
    }

    #[test]
    fn scope_names_parse_exactly() {
        for scope in Scope::ALL {
            assert_eq!(Scope::from_name(scope.name()), Some(*scope));
        }
        for name in ["", "admin", "assets", "Assets:read", " assets:read", "*"] {
            assert_eq!(Scope::from_name(name), None, "{name}");
        }
    }

    #[test]
    fn tier_names_parse_exactly() {
        for tier in RateLimitTier::ALL {
            assert_eq!(RateLimitTier::from_name(tier.name()), Some(tier));
        }
        for name in ["", "Free", "unlimited", "pro "] {
            assert_eq!(RateLimitTier::from_name(name), None, "{name}");
        }
    }

    #[test]
    fn tiers_climb_and_enterprise_has_no_daily_cap() {
        let free = RateLimitTier::Free.limits();
        let pro = RateLimitTier::Pro.limits();
        let enterprise = RateLimitTier::Enterprise.limits();

        assert!(pro.requests_per_second > free.requests_per_second);
        assert!(enterprise.requests_per_second > pro.requests_per_second);
        assert_eq!(enterprise.requests_per_day, 0);
    }

    fn grant(scopes: &[Scope]) -> KeyGrant {
        KeyGrant {
            scopes: scopes.to_vec(),
            asset_ids: None,
            allowed_urls: None,
            expires_at: None,
        }
    }

    #[test]
    fn a_key_is_expired_from_the_instant_of_its_expiry() {
        let now = Timestamp::now();
        let expired = |expires_at| {
            KeyGrant {
                expires_at,
                ..grant(&[Scope::AssetsRead])
            }
            .expired_at(now)
        };
        assert!(!expired(None));
        assert!(!expired(Some(now + SignedDuration::from_secs(1))));
        assert!(expired(Some(now)));
        assert!(expired(Some(now - SignedDuration::from_secs(1))));
    }

    #[test]
    fn a_grant_exceeds_a_narrower_one_in_each_dimension() {
        let now = Timestamp::now();
        let url = |text: &str| AllowedUrl::parse(text).unwrap();
        let limit = KeyGrant {
            scopes: vec![Scope::AssetsRead, Scope::TokensWrite],
            asset_ids: Some(vec![5, 6]),
            allowed_urls: Some(vec![url("https://example.com")]),
            expires_at: Some(now),
        };
        assert_eq!(limit.first_excess_over(&limit), None);
        assert_eq!(limit.first_excess_over(&grant(Scope::ALL)), None);
        for (excess, wider) in [
            (
                "scopes",
                KeyGrant {
                    scopes: vec![Scope::AssetsRead, Scope::AssetsWrite],
                    ..limit.clone()
                },
            ),
            (
                "assetIds",
                KeyGrant {
                    asset_ids: Some(vec![5, 7]),
                    ..limit.clone()
                },
            ),
            (
                "assetIds",
                KeyGrant {
                    asset_ids: None,
                    ..limit.clone()
                },
            ),
            (
                "allowedUrls",
                KeyGrant {
                    allowed_urls: None,
                    ..limit.clone()
                },
            ),
            (
                "allowedUrls",
                KeyGrant {
                    allowed_urls: Some(vec![url("https://other.example")]),
                    ..limit.clone()
                },
            ),
            (
                "expiration",
                KeyGrant {
                    expires_at: None,
                    ..limit.clone()
                },
            ),
            (
                "expiration",
                KeyGrant {
                    expires_at: Some(now + SignedDuration::from_secs(1)),
                    ..limit.clone()
                },
            ),
        ] {
            assert_eq!(wider.first_excess_over(&limit), Some(excess), "{wider:?}");
        }
    }

    #[tokio::test]
    async fn the_limiter_allows_a_first_request() {
        let limiter = RateLimiter::new();
        let result = limiter
            .check_rate_limit(Uuid::new_v4(), &RateLimitTier::Free.limits())
            .await;
        assert!(matches!(result, RateLimitResult::Allowed));
    }

    #[tokio::test]
    async fn the_limiter_denies_a_burst_past_the_bucket_with_retry_timing() {
        let limiter = RateLimiter::new();
        let key_id = Uuid::new_v4();
        let limit = RateLimit {
            requests_per_second: 2,
            requests_per_day: 1000,
        };

        // the bucket starts full
        for _ in 0..2 {
            assert!(matches!(
                limiter.check_rate_limit(key_id, &limit).await,
                RateLimitResult::Allowed
            ));
        }
        match limiter.check_rate_limit(key_id, &limit).await {
            RateLimitResult::Denied {
                reason,
                retry_after_ms,
            } => {
                assert!(reason.contains("per second"), "{reason}");
                assert_eq!(retry_after_ms, 500);
            }
            RateLimitResult::Allowed => panic!("a third request inside one second was allowed"),
        }
    }

    #[tokio::test]
    async fn the_daily_limit_denies_with_the_time_until_it_resets() {
        let limiter = RateLimiter::new();
        let key_id = Uuid::new_v4();
        let limit = RateLimit {
            requests_per_second: 100,
            requests_per_day: 2,
        };

        for _ in 0..2 {
            assert!(matches!(
                limiter.check_rate_limit(key_id, &limit).await,
                RateLimitResult::Allowed
            ));
        }
        match limiter.check_rate_limit(key_id, &limit).await {
            RateLimitResult::Denied {
                reason,
                retry_after_ms,
            } => {
                assert!(reason.contains("daily"), "{reason}");
                assert!(retry_after_ms > 0, "{retry_after_ms}");
            }
            RateLimitResult::Allowed => panic!("a third request past a cap of two was allowed"),
        }
    }
}
