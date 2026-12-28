use std::sync::Arc;

use jelly_core::{AssetId, ChainId, Token, TokenId};
use solana_pubkey::Pubkey;

use crate::cursor::Marker;
use crate::pending::Tracked;
use crate::rpc::RawAccount;
use crate::test_util::{TokenState, token_account_data};
use crate::token::{SolanaToken, TokenTable};

/// A recorded mainnet wallet address.
pub(crate) const OWNER: Pubkey =
    Pubkey::from_str_const("9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM");

pub(crate) const PEER: Pubkey =
    Pubkey::from_str_const("5tzFkiKscXHK5ZXCGbXZxdw7gTjjD1mBwuoFbhUvuAi9");

/// [`OWNER`]'s associated USDC address, which is off the curve.
pub(crate) const OFF_CURVE: Pubkey =
    Pubkey::from_str_const("FGETo8T8wMcN2wCjav8VK6eh3dLk63evNDPxzLSJra8B");

pub(crate) fn token_account(
    token: &SolanaToken,
    owner: &Pubkey,
    amount: u64,
    state: TokenState,
) -> RawAccount {
    let data = token_account_data(&token.program(), &token.mint(), owner, amount, state);
    RawAccount { lamports: 2_039_280, owner: token.program(), data: Some(data) }
}

pub(crate) fn usdc() -> SolanaToken {
    listed(TokenId::UsdcSpl)
}

pub(crate) fn listed_tokens() -> Arc<[SolanaToken]> {
    TokenTable::new(&[]).known()
}

pub(crate) fn listed(id: TokenId) -> SolanaToken {
    let asset = AssetId::Token(Token::Listed(id));
    let tokens = listed_tokens();
    tokens.iter().copied().find(|token| token.asset() == asset).expect("a carried token")
}

/// As 0.5.0 stored one.
pub(crate) fn marker(signature: &str) -> Marker {
    Marker { signature: signature.to_owned(), slot: None }
}

pub(crate) fn tracked(signature: &str, address_id: i64) -> Tracked {
    Tracked {
        signature: signature.to_owned(),
        address_id,
        payer: String::from("payer"),
        asset: AssetId::Native(ChainId::Solana),
        amount: 1_000,
        recipient: String::from("peer"),
        expiry_height: 330,
        closes_secs: None,
        charge_lamports: 5_000,
        raw: String::from("AQID"),
        is_sent: false,
        had_by: Vec::new(),
    }
}
