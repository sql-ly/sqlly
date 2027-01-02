//! Who may talk to the API: a program on this computer that holds the token.
//!
//! Loopback alone does not keep web pages out. A page can send requests to
//! 127.0.0.1, and a page whose name was pointed at 127.0.0.1 afterwards (DNS
//! rebinding) can even read the answers. Such a page still sends its own name
//! as the host, and browsers mark what they send, so both are checked before
//! the token.

use axum::http::{HeaderMap, StatusCode, Uri, header};
use sqlly_cli::mcp::http::verify_bearer_auth;

use super::error::ApiError;

pub struct Gate {
    token: String,
    port: u16,
}

impl Gate {
    pub fn new(token: String, port: u16) -> Self {
        Self { token, port }
    }

    pub fn admit(&self, uri: &Uri, headers: &HeaderMap) -> Result<(), ApiError> {
        let mut hosts = headers.get_all(header::HOST).iter();
        let host = hosts.next().and_then(|value| value.to_str().ok());
        let named = uri.authority().map(|authority| authority.as_str());
        let one_host = hosts.next().is_none() && (host.is_some() || named.is_some());
        if !one_host || ![host, named].into_iter().flatten().all(|h| self.is_own(h)) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "wrong_host",
                format!("Call the API as http://127.0.0.1:{}.", self.port),
            ));
        }
        if headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site") {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "browser_refused",
                "The API does not answer web pages.",
            ));
        }
        if !verify_bearer_auth(headers, &self.token) {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Send the token as `Authorization: Bearer <token>`.",
            ));
        }
        Ok(())
    }

    fn is_own(&self, host: &str) -> bool {
        let (name, port) = host.rsplit_once(':').unwrap_or((host, "80"));
        port == self.port.to_string()
            && (name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn admit(uri: &str, headers: &[(&'static str, &str)]) -> Result<(), &'static str> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(
                HeaderName::from_static(name),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        Gate::new(TOKEN.into(), 4000)
            .admit(&uri.parse().unwrap(), &map)
            .map_err(|error| error.code)
    }

    #[test]
    fn only_this_address_without_a_browser_and_with_the_token_gets_in() {
        let bearer = format!("Bearer {TOKEN}");
        let auth = ("authorization", bearer.as_str());
        let host = ("host", "127.0.0.1:4000");
        assert_eq!(admit("/v1/health", &[host, auth]), Ok(()));
        assert_eq!(
            admit("/v1/health", &[("host", "LocalHost:4000"), auth]),
            Ok(())
        );

        for wrong in [
            "evil.example:4000",
            "127.0.0.1",
            "127.0.0.1:4001",
            "127.0.0.1.evil.example:4000",
            "localhost@evil.example:4000",
            "",
        ] {
            assert_eq!(
                admit("/", &[("host", wrong), auth]),
                Err("wrong_host"),
                "{wrong}"
            );
        }
        assert_eq!(admit("/", &[auth]), Err("wrong_host"));
        assert_eq!(
            admit("/", &[host, ("host", "evil.example:4000"), auth]),
            Err("wrong_host")
        );
        assert_eq!(
            admit("http://evil.example:4000/", &[host, auth]),
            Err("wrong_host")
        );

        for mark in [
            ("origin", "null"),
            ("origin", "http://127.0.0.1:4000"),
            ("sec-fetch-site", "cross-site"),
        ] {
            assert_eq!(admit("/", &[host, mark, auth]), Err("browser_refused"));
        }

        assert_eq!(admit("/", &[host]), Err("unauthorized"));
        assert_eq!(
            admit("/", &[host, ("authorization", "Bearer wrong")]),
            Err("unauthorized")
        );
        assert_eq!(
            admit("/", &[host, ("authorization", "Bearer ")]),
            Err("unauthorized")
        );
    }
}
