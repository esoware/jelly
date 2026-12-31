use jelly_core::{KeyError, ScriptKind};
use tonlib_core::types::TonAddress;
use tonlib_core::wallet::{
    mnemonic::KeyPair,
    ton_wallet::TonWallet,
    versioned::{DEFAULT_WALLET_ID, DEFAULT_WALLET_ID_V5R1},
    wallet_version::WalletVersion,
};

use crate::address::non_bounceable;
use crate::config::CHAIN;

jelly_core::wire_enum! {
    /// The default first. Payments store these strings, so they are a disk format.
    pub(crate) enum Version {
        V5r1 => "v5r1",
        V4r2 => "v4r2",
        V3r2 => "v3r2",
    }
}

impl TryFrom<ScriptKind> for Version {
    type Error = KeyError;

    fn try_from(script: ScriptKind) -> Result<Self, KeyError> {
        match script {
            ScriptKind::TonV5r1 => Ok(Self::V5r1),
            ScriptKind::TonV4r2 => Ok(Self::V4r2),
            ScriptKind::TonV3r2 => Ok(Self::V3r2),
            ScriptKind::P2tr | ScriptKind::P2wpkh | ScriptKind::P2shP2wpkh | ScriptKind::P2pkh => {
                Err(KeyError::ScriptUnsupported { chain: CHAIN, script })
            }
        }
    }
}

impl Version {
    pub(crate) const fn wallet_version(self) -> WalletVersion {
        match self {
            Self::V5r1 => WalletVersion::V5R1,
            Self::V4r2 => WalletVersion::V4R2,
            Self::V3r2 => WalletVersion::V3R2,
        }
    }

    pub(crate) const fn wallet_id(self) -> i32 {
        match self {
            Self::V5r1 => DEFAULT_WALLET_ID_V5R1,
            Self::V4r2 | Self::V3r2 => DEFAULT_WALLET_ID,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::V5r1 => "V5R1",
            Self::V4r2 => "V4R2",
            Self::V3r2 => "V3R2",
        }
    }
}

/// Holds no secret key, so it must never sign. Signing goes through
/// [`jelly_keypair::Ed25519Key::sign`].
pub(crate) fn ton_wallet(pubkey: &[u8; 32], version: Version) -> TonWallet {
    TonWallet::new_with_params(
        version.wallet_version(),
        KeyPair { public_key: pubkey.to_vec(), secret_key: Vec::new() },
        0,
        version.wallet_id(),
    )
    .expect("a 32-byte key builds the state init of every version")
}

/// Non-bounceable, since the wallet isn't deployed until its first send and a bounceable
/// transfer to it would return.
pub(crate) fn wallet_address(pubkey: &[u8; 32], version: Version) -> String {
    non_bounceable(&ton_wallet(pubkey, version).address)
}

pub(crate) fn version_at(pubkey: &[u8; 32], address: &TonAddress) -> Option<Version> {
    Version::ALL.into_iter().find(|version| ton_wallet(pubkey, *version).address == *address)
}

#[cfg(test)]
mod tests {
    use tonlib_core::wallet::version_helper::VersionHelper;

    use super::*;

    #[test]
    fn each_version_is_found_at_its_own_address_and_no_other() {
        let pubkey = [7; 32];
        for version in Version::ALL {
            let address = ton_wallet(&pubkey, version).address;
            assert_eq!(version_at(&pubkey, &address), Some(version));
            assert_eq!(version_at(&[8; 32], &address), None);
        }
    }

    #[test]
    fn only_the_ton_script_kinds_name_a_version() {
        assert_eq!(
            [ScriptKind::TonV5r1, ScriptKind::TonV4r2, ScriptKind::TonV3r2]
                .map(|script| Version::try_from(script).unwrap()),
            Version::ALL
        );
        assert!(matches!(
            Version::try_from(ScriptKind::P2wpkh),
            Err(KeyError::ScriptUnsupported { script: ScriptKind::P2wpkh, .. })
        ));
    }

    #[test]
    fn each_version_deploys_the_code_ton_publishes_for_it() {
        // From docs.ton.org, `contracts/standard/wallets/history`.
        for (version, code_hash) in [
            (Version::V4r2, "feb5ff6820e2ff0d9483e7e0d62c817d846789fb4ae580c878866d959dabd5c0"),
            (Version::V3r2, "84dafa449f98a6987789ba232358072bc0f76dc4524002a5d0918b9a75d2d599"),
        ] {
            let code = VersionHelper::get_code(version.wallet_version()).unwrap();
            assert_eq!(hex::encode(code.as_ref().cell_hash().as_slice()), code_hash);
        }
    }
}
