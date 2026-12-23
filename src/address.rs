use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use ureq::http::Uri;

const ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub fn percent_encode(text: &str) -> String {
    utf8_percent_encode(text, ENCODED).to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpsAddress {
    text: String,
    host: String,
    origin: String,
}

impl HttpsAddress {
    pub fn parse(text: &str) -> Option<Self> {
        let address: Uri = text.parse().ok()?;
        let authority = address.authority()?;
        (address.scheme_str() == Some("https")).then(|| Self {
            text: text.to_owned(),
            host: authority.host().to_owned(),
            origin: format!("https://{authority}"),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }
}
