use axum::http::{HeaderMap, header};
use reqwest::Url;

const MAX_URL_BYTES: usize = 2048;

#[derive(Debug, Clone, PartialEq)]
pub struct AllowedUrl {
    text: String,
    url: Url,
}

impl AllowedUrl {
    pub fn parse(text: &str) -> Result<Self, String> {
        let refused = |reason: &str| Err(format!("{text:?} {reason}"));
        if text.len() > MAX_URL_BYTES {
            return Err(format!("a URL is over {MAX_URL_BYTES} bytes"));
        }
        let Ok(url) = Url::parse(text) else {
            return refused("is not a URL with a protocol and a domain");
        };
        if !matches!(url.scheme(), "http" | "https") {
            return refused("does not start with http:// or https://");
        }
        if url.host_str().is_none_or(|host| host.contains('*')) {
            return refused("has a wildcard: a domain already covers its subdomains");
        }
        if !url.username().is_empty() || url.password().is_some() {
            return refused("has a user name or password");
        }
        if url.query().is_some() || url.fragment().is_some() {
            return refused("has a query or a fragment");
        }
        Ok(Self {
            text: text.to_string(),
            url,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    fn covers(&self, page: &Url) -> bool {
        let same_origin_kind = self.url.scheme() == page.scheme()
            && self.url.port_or_known_default() == page.port_or_known_default();
        if !same_origin_kind {
            return false;
        }
        let path = self.url.path().trim_end_matches('/');
        if path.is_empty() {
            return self.covers_host(page);
        }
        self.url.host() == page.host()
            && page
                .path()
                .strip_prefix(path)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    fn covers_host(&self, page: &Url) -> bool {
        if self.url.host() == page.host() {
            return true;
        }
        let (Some(allowed), Some(asked)) = (self.url.domain(), page.domain()) else {
            return false;
        };
        asked
            .strip_suffix(allowed)
            .is_some_and(|subdomain| subdomain.ends_with('.'))
    }
}

pub fn referer_is_allowed(allowed_urls: &[AllowedUrl], headers: &HeaderMap) -> bool {
    let mut referers = headers.get_all(header::REFERER).iter();
    let (Some(referer), None) = (referers.next(), referers.next()) else {
        return false;
    };
    let Some(page) = referer.to_str().ok().and_then(|text| Url::parse(text).ok()) else {
        return false;
    };
    allowed_urls.iter().any(|allowed| allowed.covers(&page))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allows(allowed: &str, referer: &str) -> bool {
        let mut headers = HeaderMap::new();
        headers.insert(header::REFERER, referer.parse().unwrap());
        referer_is_allowed(&[AllowedUrl::parse(allowed).unwrap()], &headers)
    }

    #[test]
    fn the_examples_of_cesiums_documentation_match_as_it_says() {
        for (allowed, referer, expected) in [
            ("https://cesium.com", "https://sandcastle.cesium.com", true),
            (
                "https://cesium.com",
                "https://cesium.com/cesiumjs/cesium-viewer/",
                true,
            ),
            (
                "https://cesium.com/cesiumjs/",
                "https://cesium.com/cesiumjs/cesium-viewer/",
                true,
            ),
            ("https://sandcastle.cesium.com", "https://cesium.com", false),
            ("https://cesium.com", "http://cesium.com", false),
            ("http://cesium.com", "https://cesium.com", false),
        ] {
            assert_eq!(allows(allowed, referer), expected, "{allowed} {referer}");
        }
    }

    #[test]
    fn lookalike_pages_are_refused() {
        for (allowed, referer) in [
            ("https://example.com", "https://notexample.com/"),
            ("https://example.com", "https://example.com.attacker.net/"),
            (
                "https://example.com",
                "https://attacker.net/https://example.com/",
            ),
            ("https://example.com", "https://attacker.net/?u=example.com"),
            ("https://example.com", "https://example.com@attacker.net/"),
            ("https://example.com", "https://example.com:8443/"),
            ("https://example.com:8443", "https://example.com/"),
            ("https://example.com/map", "https://example.com/"),
            ("https://example.com/map", "https://example.com/mapped"),
            (
                "https://example.com/map",
                "https://example.com/map/../admin",
            ),
            (
                "https://example.com/map",
                "https://example.com/map/%2e%2e/admin",
            ),
            ("https://example.com/map", "https://sub.example.com/map"),
            ("http://10.0.0.1", "http://1.10.0.0.1.example/"),
            ("https://example.com", "null"),
            ("https://example.com", ""),
        ] {
            assert!(!allows(allowed, referer), "{allowed} {referer}");
        }
    }

    #[test]
    fn the_default_port_and_host_case_do_not_matter() {
        assert!(allows("https://Example.com:443", "https://example.COM/a"));
        assert!(allows("https://example.com/map", "https://example.com/map"));
        assert!(allows(
            "https://example.com/map/",
            "https://example.com/map"
        ));
    }

    #[test]
    fn a_missing_or_repeated_referer_is_refused() {
        let allowed = [AllowedUrl::parse("https://example.com").unwrap()];
        let mut headers = HeaderMap::new();
        assert!(!referer_is_allowed(&allowed, &headers));
        headers.append(header::REFERER, "https://example.com/".parse().unwrap());
        assert!(referer_is_allowed(&allowed, &headers));
        headers.append(header::REFERER, "https://attacker.net/".parse().unwrap());
        assert!(!referer_is_allowed(&allowed, &headers));
    }

    #[test]
    fn urls_that_are_not_a_plain_page_address_are_refused() {
        for text in [
            "",
            "example.com",
            "ftp://example.com",
            "javascript:alert(1)",
            "https://*.example.com",
            "https://user@example.com",
            "https://example.com?a=1",
            "https://example.com#top",
            &format!("https://example.com/{}", "a".repeat(MAX_URL_BYTES)),
        ] {
            assert!(AllowedUrl::parse(text).is_err(), "{text}");
        }
    }
}
