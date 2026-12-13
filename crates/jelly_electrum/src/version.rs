use std::fmt;

use crate::error::ElectrumError;
use crate::method::Method;
use crate::rpc_socket::RpcSocket;

/// `ElectrumX` and Fulcrum answer a broadcast with an upgrade warning instead of the txid when the
/// client name parses as Electrum below 3.3.4.
///
/// Fulcrum parses the text after the first slash, so the name has no slash and no leading digit.
const CLIENT_NAME: &str = "jelly";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProtocolVersion {
    major: u16,
    minor: u16,
    patch: u16,
}

impl ProtocolVersion {
    pub const V1_4: Self = Self::new(1, 4);
    pub const V1_6: Self = Self::new(1, 6);
    pub const MINIMUM: Self = Self::V1_4;
    pub const MAXIMUM: Self = Self::V1_6;

    const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor, patch: 0 }
    }

    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = match parts.next() {
            Some(part) => part.parse().ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self { major, minor, patch })
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.patch == 0 {
            write!(f, "{}.{}", self.major, self.minor)
        } else {
            write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
        }
    }
}

pub(crate) struct ServerVersion {
    pub(crate) software: String,
    pub(crate) protocol: ProtocolVersion,
}

impl ServerVersion {
    pub(crate) async fn negotiate(socket: &RpcSocket) -> Result<Self, ElectrumError> {
        let endpoint = socket.label();
        let offered = [ProtocolVersion::MINIMUM.to_string(), ProtocolVersion::MAXIMUM.to_string()];
        let (software, reported): (String, String) =
            socket.call(Method::ServerVersion, &(CLIENT_NAME, offered)).await?;
        let Some(protocol) = ProtocolVersion::parse(&reported) else {
            return Err(ElectrumError::UnreadableVersion {
                endpoint: endpoint.clone(),
                found: reported,
            });
        };
        if protocol < ProtocolVersion::MINIMUM {
            return Err(ElectrumError::VersionTooOld {
                endpoint: endpoint.clone(),
                found: protocol,
                minimum: ProtocolVersion::MINIMUM,
            });
        }
        if protocol > ProtocolVersion::MAXIMUM {
            return Err(ElectrumError::VersionTooNew {
                endpoint: endpoint.clone(),
                found: protocol,
                maximum: ProtocolVersion::MAXIMUM,
            });
        }
        Ok(Self { software, protocol })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_protocol_version_parses_orders_and_displays() {
        assert!(ProtocolVersion::V1_4 < ProtocolVersion::V1_6);
        assert_eq!(ProtocolVersion::parse("1.6"), Some(ProtocolVersion::V1_6));
        assert_eq!(ProtocolVersion::parse(" 1.4 "), Some(ProtocolVersion::V1_4));
        assert_eq!(ProtocolVersion::parse("1"), None);
        assert_eq!(ProtocolVersion::parse("one.six"), None);
        assert_eq!(ProtocolVersion::V1_6.to_string(), "1.6");
    }

    #[test]
    fn a_patch_part_orders_after_its_minor_and_survives_display() {
        let patched = ProtocolVersion::parse("1.4.2").expect("a three-part version");
        assert!(ProtocolVersion::V1_4 < patched && patched < ProtocolVersion::V1_6);
        assert_eq!(patched.to_string(), "1.4.2");
        assert_eq!(ProtocolVersion::parse("1.6.0"), Some(ProtocolVersion::V1_6));
        assert_eq!(ProtocolVersion::parse("1.4.2.1"), None);
        assert_eq!(ProtocolVersion::parse("1.4."), None);
    }
}
