//! The password of the server, which both the API and the gateway ask for.

use base64::{Engine as _, prelude::BASE64_STANDARD};
use color_eyre::eyre::OptionExt as _;
use http::{HeaderMap, HeaderName, HeaderValue};
use subtle::ConstantTimeEq as _;

use crate::config::ServerConfig;

/// Makes browsers ask for the password.
pub const CHALLENGE: HeaderValue =
    HeaderValue::from_static("Basic realm=\"proxy-scraper-checker\", charset=\"UTF-8\"");

#[derive(Default)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl Credentials {
    /// Empty if the client sent none.
    pub fn from_headers(headers: &HeaderMap, name: &HeaderName) -> crate::Result<Self> {
        let Some(header) = headers.get(name) else {
            return Ok(Self::default());
        };
        let decoded = header
            .to_str()
            .ok()
            .and_then(|header| header.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
            .and_then(|(_, credentials)| BASE64_STANDARD.decode(credentials.trim()).ok())
            .and_then(|credentials| String::from_utf8(credentials).ok())
            .ok_or_eyre(format!("{name} is not valid Basic authentication"))?;
        let (username, password) = decoded.split_once(':').unwrap_or((&decoded, ""));
        Ok(Self { username: username.to_owned(), password: password.to_owned() })
    }

    /// The username is for wishes, so only the password counts.
    pub fn open(&self, server: &ServerConfig) -> bool {
        server.password.is_empty()
            || self.password.as_bytes().ct_eq(server.password.as_bytes()).into()
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, prelude::BASE64_STANDARD};
    use http::{HeaderMap, HeaderValue, header::AUTHORIZATION};

    use super::Credentials;
    use crate::config::ServerConfig;

    fn sent(header: &str) -> crate::Result<Credentials> {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_str(header)?);
        Credentials::from_headers(&headers, &AUTHORIZATION)
    }

    #[test]
    fn a_password_may_have_colons() {
        let credentials = sent(&format!("basic {}", BASE64_STANDARD.encode("any:a:b"))).unwrap();
        assert_eq!(credentials.username, "any");
        assert_eq!(credentials.password, "a:b");
    }

    #[test]
    fn a_header_that_is_not_basic_is_an_error() {
        for wrong in ["Bearer abc", "Basic", "Basic ???", "Basic /w=="] {
            assert!(sent(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn only_the_right_password_opens_the_server() {
        let locked = ServerConfig { password: "secret".into(), ..ServerConfig::default() };
        let with = |password: &str| Credentials {
            username: String::from("any"),
            password: password.to_owned(),
        };
        assert!(with("secret").open(&locked));
        for wrong in ["", "Secret", "secre", "secrets"] {
            assert!(!with(wrong).open(&locked), "{wrong}");
        }
        assert!(!Credentials::default().open(&locked));

        for anything in ["", "whatever"] {
            assert!(with(anything).open(&ServerConfig::default()));
        }
    }
}
