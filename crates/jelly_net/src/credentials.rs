use std::fmt;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use hyper_util::client::proxy::matcher::Intercept;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use url::Url;

/// Percent-decoded as reqwest decodes userinfo, so every transport sends the same
/// credentials.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub(crate) username: String,
    pub(crate) password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials").finish_non_exhaustive()
    }
}

impl Credentials {
    pub(crate) fn of(url: &Url) -> Option<Self> {
        let has_userinfo = !url.username().is_empty() || url.password().is_some();
        has_userinfo.then(|| Self {
            username: decoded(url.username()),
            password: decoded(url.password().unwrap_or_default()),
        })
    }

    /// hyper-util hands SOCKS credentials back as they are, and HTTP ones only as the
    /// `Basic` header it built from them.
    pub(crate) fn intercepted(intercept: &Intercept) -> Option<Self> {
        if let Some((username, password)) = intercept.raw_auth() {
            return Some(Self { username: username.to_owned(), password: password.to_owned() });
        }
        let header = intercept.basic_auth()?.to_str().ok()?;
        let pair = BASE64_STANDARD.decode(header.strip_prefix("Basic ")?).ok()?;
        let (username, password) = str::from_utf8(&pair).ok()?.split_once(':')?;
        Some(Self { username: username.to_owned(), password: password.to_owned() })
    }

    pub(crate) fn write_to(&self, url: &mut Url) {
        // `Url` leaves a `%` as it is, so one in a password would read as an escape.
        let encoded = |part: &str| utf8_percent_encode(part, NON_ALPHANUMERIC).to_string();
        url.set_username(&encoded(&self.username))
            .and_then(|()| url.set_password(Some(&encoded(&self.password))))
            .expect("a proxy address has a host");
    }

    pub(crate) fn basic(&self) -> String {
        let pair = format!("{}:{}", self.username, self.password);
        format!("Basic {}", BASE64_STANDARD.encode(pair))
    }
}

fn decoded(component: &str) -> String {
    percent_decode_str(component).decode_utf8_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_decoded_sent_as_basic_and_never_printed() {
        let url = Url::parse("http://us%40er:p%3Ass@proxy.example").expect("a url");
        let credentials = Credentials::of(&url).expect("userinfo");
        assert_eq!(credentials.username, "us@er");
        assert_eq!(credentials.password, "p:ss");
        assert_eq!(credentials.basic(), "Basic dXNAZXI6cDpzcw==");

        let printed = format!("{credentials:?}");
        assert!(!printed.contains("us@er") && !printed.contains("p:ss"), "{printed}");
    }
}
