//! Inspection and explicitly pinned signature verification. No key discovery.
use super::AppState;
use workbench_core::tools::jwt::{self, Key};
pub(super) use workbench_core::tools::jwt::{Algorithm, Times};

pub(super) struct Inspection {
    pub header: String,
    pub payload: String,
    pub times: Times,
    pub unsigned: bool,
}

impl AppState {
    pub(super) fn inspect_token(&self, source: &str) -> Result<Inspection, jwt::Error> {
        let token = jwt::parse(source.trim())?;
        Ok(Inspection {
            header: token.pretty_header()?,
            payload: token.pretty_payload()?,
            times: token.times(),
            unsigned: token.is_unsigned(),
        })
    }

    pub(super) fn verify_signature(
        &self,
        source: &str,
        algorithm: Algorithm,
        key: &str,
    ) -> Result<(), jwt::Error> {
        if key.is_empty() {
            return Err(jwt::Error::Key);
        }
        let key = match algorithm {
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => Key::Secret(key.as_bytes()),
            _ => Key::Pem(key),
        };
        jwt::parse(source.trim())?.verify(algorithm, key)
    }
}
