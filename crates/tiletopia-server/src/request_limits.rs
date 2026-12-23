use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap, StatusCode};
use jiff::{SignedDuration, Timestamp};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

use crate::AppState;
use crate::db::Database;
use crate::link_tokens::stored_digest;
use crate::users::{AccountError, client_address};

const WINDOW: SignedDuration = SignedDuration::from_hours(1);

#[derive(Debug, Clone, Copy)]
pub(crate) enum LimitedRequest {
    PasswordLinkByAddress,
    PasswordLinkByEmail,
    PasswordReset,
    SingleSignOnStart,
}

impl LimitedRequest {
    fn name(self) -> &'static str {
        match self {
            Self::PasswordLinkByAddress => "password-link-address",
            Self::PasswordLinkByEmail => "password-link-email",
            Self::PasswordReset => "password-reset",
            Self::SingleSignOnStart => "sso-start",
        }
    }

    fn per_hour(self) -> i64 {
        match self {
            Self::PasswordLinkByAddress => 20,
            Self::PasswordLinkByEmail => 3,
            Self::PasswordReset => 30,
            Self::SingleSignOnStart => 120,
        }
    }
}

fn address_block(address: &str) -> String {
    match address.parse::<IpAddr>() {
        // providers hand one customer a whole /64
        Ok(IpAddr::V6(address)) => {
            Ipv6Addr::from_bits(address.to_bits() & !u128::from(u64::MAX)).to_string()
        }
        _ => address.to_string(),
    }
}

pub(crate) fn caller_address(
    state: &AppState,
    extensions: &Extensions,
    headers: &HeaderMap,
) -> String {
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| peer.ip());
    client_address(headers, peer, state.account_limits.trusted_proxy_hops)
}

pub(crate) async fn limit_by_address(
    state: &AppState,
    request: LimitedRequest,
    extensions: &Extensions,
    headers: &HeaderMap,
) -> Result<(), AccountError> {
    let address = address_block(&caller_address(state, extensions, headers));
    if state.db.claim_request(request, &address).await? {
        return Ok(());
    }
    Err(AccountError::Refused(
        StatusCode::TOO_MANY_REQUESTS,
        "too many requests from this address, try again later".to_string(),
    ))
}

impl Database {
    pub(crate) async fn create_request_limit_tables(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS request_counts (
                counted TEXT PRIMARY KEY,
                requests INTEGER NOT NULL,
                window_end INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn claim_request(
        &self,
        request: LimitedRequest,
        requester: &str,
    ) -> Result<bool, sqlx::Error> {
        let now = Timestamp::now();
        sqlx::query("DELETE FROM request_counts WHERE window_end <= ?")
            .bind(now.as_second())
            .execute(&self.pool)
            .await?;
        let claimed = sqlx::query(
            "INSERT INTO request_counts (counted, requests, window_end) VALUES (?, 1, ?)
             ON CONFLICT (counted) DO UPDATE SET requests = requests + 1 WHERE requests < ?",
        )
        .bind(stored_digest(&format!("{} {requester}", request.name())))
        .bind((now + WINDOW).as_second())
        .bind(request.per_hour())
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(claimed == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_ipv6_customer_is_one_address() {
        assert_eq!(address_block("2001:db8:1:2:aaaa::1"), "2001:db8:1:2::");
        assert_eq!(
            address_block("2001:db8:1:2:bbbb::9"),
            address_block("2001:db8:1:2:aaaa::1")
        );
        assert_ne!(address_block("2001:db8:1:3::1"), "2001:db8:1:2::");
        assert_eq!(address_block("203.0.113.9"), "203.0.113.9");
    }
}
