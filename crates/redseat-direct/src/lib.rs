//! Direct HTTPS primitives: candidate address discovery (LAN, IPv6, UPnP-IGD, public IPv4),
//! cloud API client (`/api/servers/<id>/...`), and SNI-gated TLS certificate resolver and CSR
//! generation.

use std::fmt;

pub mod addresses;
pub mod cloud;
pub mod tls;

pub type DirectResult<T> = Result<T, DirectError>;

#[derive(Debug)]
pub enum DirectError {
    Message(String),
}

impl fmt::Display for DirectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for DirectError {}

impl From<String> for DirectError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for DirectError {
    fn from(message: &str) -> Self {
        Self::Message(message.to_string())
    }
}

impl From<reqwest::Error> for DirectError {
    fn from(error: reqwest::Error) -> Self {
        Self::Message(error.to_string())
    }
}

impl From<std::io::Error> for DirectError {
    fn from(error: std::io::Error) -> Self {
        Self::Message(error.to_string())
    }
}

impl From<serde_json::Error> for DirectError {
    fn from(error: serde_json::Error) -> Self {
        Self::Message(error.to_string())
    }
}
