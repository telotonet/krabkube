use std::fmt;
use std::io;

pub mod b64;
pub mod csr;
pub mod der;
mod fsutil;
pub mod kubeconfig;
pub mod pki;
pub mod sa;
pub mod tls;
pub mod tokens;

pub use pki::Pki;
pub use tls::identity_from_peer;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub user: String,
    pub groups: Vec<String>,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Cert(String),
    Invalid(String),
    Token(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Cert(e) => write!(f, "cert: {e}"),
            Error::Invalid(e) => write!(f, "invalid: {e}"),
            Error::Token(e) => write!(f, "token: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<rcgen::Error> for Error {
    fn from(e: rcgen::Error) -> Self {
        Error::Cert(e.to_string())
    }
}

impl From<rustls::Error> for Error {
    fn from(e: rustls::Error) -> Self {
        Error::Cert(e.to_string())
    }
}

pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
