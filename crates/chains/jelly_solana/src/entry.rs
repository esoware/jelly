use jelly_core::{
    Address, AddressError, Amount, ChainEntry, ChainSpec, CustomFee, FeeLevel, ImportedKey,
    KeyError, KeyKind, KeyMaterial, ScriptKind, SearchPath, SecretText, Transport,
};
use jelly_keypair::Ed25519Key;
use solana_pubkey::Pubkey;
use solana_system_interface::program::ID as SYSTEM_PROGRAM;
use spl_token_2022_interface::native_mint::ID as NATIVE_MINT_2022;
use spl_token_interface::native_mint::ID as NATIVE_MINT;
use zeroize::Zeroizing;

use crate::address::{self, Payment};
use crate::config::CHAIN;
use crate::keypair;

pub const SPEC: ChainSpec = ChainSpec {
    chain: CHAIN,
    slip44: 501,
    key_kind: KeyKind::Ed25519Seed,
    default_path: "m/44'/501'/{index}'/0'",
    search_paths: &[
        SearchPath::new("m/44'/501'/{index}'/0'", None),
        // Trust Wallet's, and two more that MyTonWallet restores from.
        SearchPath::new("m/44'/501'/{index}'", None),
        SearchPath::new("m/501'/{index}'/0'/0'", None),
        SearchPath::new("m/44'/501'", None),
    ],
    script_kinds: &[],
    default_script: None,
    settled_confirmations: 1,
    poll_secs: 8,
    review_secs: 12,
    fee_rate_unit: None,
    fee_levels: &FeeLevel::ALL,
    custom_fee: Some(CustomFee::PriorityFee),
    // About $2.
    high_fee: Amount::from_base_units(20_000_000),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "solana",
    explorer_tx_url: Some("https://solscan.io/tx/{txid}"),
    explorer_address_url: Some("https://solscan.io/account/{address}"),
    transports: &[Transport::HttpJsonrpc, Transport::WsJsonrpc],
    can_bump_fee: false,
    can_cancel: false,
    can_track_sends: true,
    can_sign_messages: false,
    can_reread_history: true,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: true,
    has_subaddresses: false,
    has_tokens: true,
    needs_account_key: false,
};

pub const ENTRY: &dyn ChainEntry = &SolanaEntry;

#[derive(Debug)]
struct SolanaEntry;

impl ChainEntry for SolanaEntry {
    fn spec(&self) -> &'static ChainSpec {
        &SPEC
    }

    fn default_endpoints(&self) -> &'static str {
        include_str!("../endpoints.json")
    }

    fn validate_address(&self, value: &str) -> Result<Address, AddressError> {
        let Payment { recipient, .. } = Payment::parse(value)?;
        Ok(Address::assume_canonical(CHAIN, recipient.to_string()))
    }

    fn payment_target(&self, value: &str) -> Result<String, AddressError> {
        let Payment { recipient, memo } = Payment::parse(value)?;
        Ok(memo.map_or_else(|| recipient.to_string(), |_| value.trim().to_owned()))
    }

    /// An exchange can credit a deposit by its memo.
    fn contact_address(&self, value: &str) -> Result<Address, AddressError> {
        if Payment::parse(value)?.memo.is_some() {
            return Err(AddressError::HasComment);
        }
        self.validate_address(value)
    }

    fn token_contract(&self, value: &str) -> Result<String, AddressError> {
        let mint = address::validate(value)?.into_value();
        // Relay lists SOL at the system program. A native mint's accounts hold their balance as
        // lamports, which would read as rent.
        if [SYSTEM_PROGRAM, NATIVE_MINT, NATIVE_MINT_2022]
            .iter()
            .any(|coin| coin.to_string() == mint)
        {
            return Err(AddressError::Invalid { chain: CHAIN });
        }
        Ok(mint)
    }

    fn address(&self, key: &KeyMaterial, _script: Option<ScriptKind>) -> Result<String, KeyError> {
        if key.kind() != KeyKind::Ed25519Seed {
            return Err(KeyError::WrongKeyKind { chain: CHAIN });
        }
        Ok(Pubkey::from(Ed25519Key::try_from(key)?.public_bytes()).to_string())
    }

    fn recognize_key(&self, input: &str) -> Option<&'static str> {
        keypair::recognize(input)
    }

    fn import_key(
        &self,
        input: &str,
        _password: Option<&SecretText>,
    ) -> Result<ImportedKey, KeyError> {
        Ok(ImportedKey { material: keypair::import(input)?, named_script: None })
    }

    fn export_key(&self, key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
        if key.kind() != KeyKind::Ed25519Seed {
            return Err(KeyError::WrongKeyKind { chain: CHAIN });
        }
        keypair::export(key)
    }
}
