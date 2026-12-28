use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{KeyError, ScriptKind};
use tonlib_core::cell::{ArcCell, Cell, CellBuilder, TonCellError};
use tonlib_core::tlb_types::block::coins::Grams;
use tonlib_core::tlb_types::block::message::{CommonMsgInfo, ExtInMsgInfo, Message};
use tonlib_core::tlb_types::block::msg_address::{MsgAddrNone, MsgAddressExt};
use tonlib_core::tlb_types::block::state_init::StateInit;
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;
use tonlib_core::wallet::mnemonic::KeyPair;
use tonlib_core::wallet::version_helper::VersionHelper;
use tonlib_core::wallet::versioned::{DEFAULT_WALLET_ID, DEFAULT_WALLET_ID_V5R1};
use tonlib_core::wallet::wallet_version::WalletVersion;

use crate::address::non_bounceable;
use crate::config::CHAIN;
use crate::error::TonError;

/// `WalletTrampoline.boc` of <https://github.com/ton-blockchain/tg-wallet-contract>.
///
/// It jumps to code in the network's config. Validators can replace that, but it has to keep
/// taking the messages it takes today.
const TELEGRAM_CODE: &str = "te6cckEBAQEAGgAAMP8AIJgh10mDCLnyQN+Ahfgz0O0eIO1T2WlCfjk=";
const TELEGRAM_WALLET_ID: i32 = 0x7fff_7f11;

jelly_core::wire_enum! {
    /// The default first. Payments store these strings, so they are a disk format.
    pub(crate) enum Version {
        V5r1 => "v5r1",
        V4r2 => "v4r2",
        Telegram => "telegram",
        V3r2 => "v3r2",
        V3r1 => "v3r1",
    }
}

impl TryFrom<ScriptKind> for Version {
    type Error = KeyError;

    fn try_from(script: ScriptKind) -> Result<Self, KeyError> {
        match script {
            ScriptKind::TonV5r1 => Ok(Self::V5r1),
            ScriptKind::TonV4r2 => Ok(Self::V4r2),
            ScriptKind::TonTelegram => Ok(Self::Telegram),
            ScriptKind::TonV3r2 => Ok(Self::V3r2),
            ScriptKind::TonV3r1 => Ok(Self::V3r1),
            ScriptKind::P2tr | ScriptKind::P2wpkh | ScriptKind::P2shP2wpkh | ScriptKind::P2pkh => {
                Err(KeyError::ScriptUnsupported { chain: CHAIN, script })
            }
        }
    }
}

impl Version {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::V5r1 => "V5R1",
            Self::V4r2 => "V4R2",
            Self::Telegram => "Telegram",
            Self::V3r2 => "V3R2",
            Self::V3r1 => "V3R1",
        }
    }
}

/// `code` and `data` are those a first send deploys, which the address is the hash of.
#[derive(Debug)]
pub(crate) struct Wallet {
    pub(crate) address: TonAddress,
    pub(crate) id: i32,
    pub(crate) code: ArcCell,
    pub(crate) data: ArcCell,
}

impl Wallet {
    fn new(pubkey: &[u8; 32], version: Version) -> Result<Self, TonCellError> {
        let known = |version, id| {
            let key_pair = KeyPair { public_key: pubkey.to_vec(), secret_key: Vec::new() };
            let data = VersionHelper::get_data(version, &key_pair, id)?;
            Ok::<_, TonCellError>((id, Arc::clone(VersionHelper::get_code(version)?), data))
        };
        let (id, code, data) = match version {
            Version::V5r1 => known(WalletVersion::V5R1, DEFAULT_WALLET_ID_V5R1)?,
            Version::V4r2 => known(WalletVersion::V4R2, DEFAULT_WALLET_ID)?,
            Version::Telegram => {
                let code = STANDARD.decode(TELEGRAM_CODE).expect("the code is base64");
                let code = Cell::from_boc(&code)?.to_arc();
                (TELEGRAM_WALLET_ID, code, telegram_data(pubkey)?)
            }
            Version::V3r2 => known(WalletVersion::V3R2, DEFAULT_WALLET_ID)?,
            Version::V3r1 => known(WalletVersion::V3R1, DEFAULT_WALLET_ID)?,
        };
        let data = data.to_arc();
        let address = TonAddress::derive(0, Arc::clone(&code), Arc::clone(&data))?;
        Ok(Self { address, id, code, data })
    }

    pub(crate) fn external(&self, signed: ArcCell, is_deploy: bool) -> Result<Cell, TonError> {
        let info = CommonMsgInfo::ExtIn(ExtInMsgInfo {
            src: MsgAddressExt::None(MsgAddrNone {}),
            dest: self.address.to_msg_address_int(),
            import_fee: Grams::new(0u32.into()),
        });
        let mut message = Message::new(info, signed);
        if is_deploy {
            let init = StateInit::new(Arc::clone(&self.code), Arc::clone(&self.data));
            message.with_state_init(init);
        }
        Ok(message.to_cell()?)
    }
}

/// `revision:uint8 seqno:uint32 subwallet_id:uint32 public_key:uint256`.
fn telegram_data(pubkey: &[u8; 32]) -> Result<Cell, TonCellError> {
    let mut data = CellBuilder::new();
    data.store_u8(8, 0)?
        .store_u32(32, 0)?
        .store_i32(32, TELEGRAM_WALLET_ID)?
        .store_slice(pubkey)?;
    data.build()
}

pub(crate) fn ton_wallet(pubkey: &[u8; 32], version: Version) -> Wallet {
    Wallet::new(pubkey, version).expect("a 32-byte key builds the state init of every version")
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
    fn each_version_deploys_the_code_ton_publishes_for_it() {
        // From docs.ton.org, `contracts/standard/wallets/history` and `telegram/contract`.
        for (version, code_hash) in [
            (Version::V4r2, "feb5ff6820e2ff0d9483e7e0d62c817d846789fb4ae580c878866d959dabd5c0"),
            (Version::Telegram, "9149ae51c1e4689710cebf7830297b16acfbadb363a920a537893e7ffeeca768"),
            (Version::V3r2, "84dafa449f98a6987789ba232358072bc0f76dc4524002a5d0918b9a75d2d599"),
            (Version::V3r1, "b61041a58a7980b946e8fb9e198e3c904d24799ffa36574ea4251c41a566f581"),
        ] {
            let wallet = ton_wallet(&[7; 32], version);
            assert_eq!(hex::encode(wallet.code.as_ref().cell_hash().as_slice()), code_hash);
        }
    }

    #[test]
    fn only_the_ton_script_kinds_name_a_version() {
        assert_eq!(
            [
                ScriptKind::TonV5r1,
                ScriptKind::TonV4r2,
                ScriptKind::TonTelegram,
                ScriptKind::TonV3r2,
                ScriptKind::TonV3r1,
            ]
            .map(|script| Version::try_from(script).unwrap()),
            Version::ALL
        );
        assert!(matches!(
            Version::try_from(ScriptKind::P2wpkh),
            Err(KeyError::ScriptUnsupported { script: ScriptKind::P2wpkh, .. })
        ));
    }
}
