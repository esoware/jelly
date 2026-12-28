//! Body layouts follow
//! <https://github.com/ton-blockchain/TEPs/blob/master/text/0074-jettons-standard.md>.

use jelly_core::{Token, TokenId};
use sha2::{Digest as _, Sha256};
use tonlib_core::cell::{Cell, CellBuilder, CellParser};
use tonlib_core::types::TonAddress;

use crate::error::TonError;

pub(crate) const TRANSFER: u32 = 0x0f8a_7ea5;
pub(crate) const INTERNAL_TRANSFER: u32 = 0x178d_4519;
const TRANSFER_NOTIFICATION: u32 = 0x7362_d09c;
const EXCESSES: u32 = 0xd532_76db;
pub(crate) const BURN: u32 = 0x595f_07bc;
pub(crate) const BURN_NOTIFICATION: u32 = 0x7bdd_97de;
const COMMENT: u32 = 0;
const ENCRYPTED_COMMENT: u32 = 0x2167_da4b;
/// Prefixes a bounced body, followed by the first 256 bits of the original.
const BOUNCED: u32 = 0xffff_ffff;
/// Prefixes one in the format contracts can ask for, which has the original in a reference.
///
/// <https://github.com/ton-blockchain/ton/blob/master/doc/GlobalVersions.md>, version 12.
const NEWER_BOUNCED: u32 = 0xffff_fffe;

/// USDT first, since most wallets hold it and the probe stops at the first deployed jetton
/// wallet.
pub(crate) const LISTED: [TokenId; 3] =
    [TokenId::UsdtJetton, TokenId::XautJetton, TokenId::EnaJetton];

/// The hash and depth of the wallet code each listed master names in `get_jetton_data`. USDT's is a
/// library cell. All three lay a wallet out as
/// <https://github.com/ton-blockchain/stablecoin-contract> does.
const LISTED_WALLET_CODES: [(TokenId, &str, u16); 3] = [
    (TokenId::UsdtJetton, "89468f02c78e570802e39979c8516fc38df07ea76a48357e0536f2ba7b3ee37b", 0),
    (TokenId::XautJetton, "fda348fb56e6fca2cf790dde7878d89739b59d073fc115b88ba829ebb5eab68e", 5),
    (TokenId::EnaJetton, "fda348fb56e6fca2cf790dde7878d89739b59d073fc115b88ba829ebb5eab68e", 5),
];

/// What a jetton transfer carries for the token wallets, which bounce one that carries too little.
///
/// USDT's fits the network prices of 2026, config params 18, 21, and 25, at which a transfer spends
/// under 1,800,000. At the prices before the cut of 2026-04-29 every USDT transfer would bounce.
/// The rest is `MyTonWallet`'s `TOKEN_TRANSFER_AMOUNT`.
pub(crate) const fn attached_nanogram(token: Token) -> u64 {
    match token {
        Token::Listed(TokenId::UsdtJetton) => 5_000_000,
        Token::Listed(_) | Token::Custom(_) => 50_000_000,
    }
}

/// The most a transfer spends of what it carries, as `MyTonWallet` measured it: its budget for
/// `StablecoinWallet`, and `TOKEN_TRANSFER_REAL_AMOUNT` otherwise.
pub(crate) const fn spent_nanogram(token: Token) -> u64 {
    match token {
        Token::Listed(TokenId::UsdtJetton) => 1_800_000,
        Token::Listed(_) | Token::Custom(_) => 32_100_000,
    }
}

pub(crate) fn master(token: Token) -> Result<TonAddress, TonError> {
    TonAddress::from_base64_url(token.contract())
        .map_err(|_| TonError::Internal("a jetton master address does not parse"))
}

/// The wallet `owner` has of a listed jetton, worked out so that no node can name another contract.
/// `None` for a jetton the user added.
pub(crate) fn listed_wallet(
    token: Token,
    owner: &TonAddress,
) -> Result<Option<TonAddress>, TonError> {
    let known = LISTED_WALLET_CODES.iter().find(|(listed, ..)| Token::Listed(*listed) == token);
    let Some((_, code_hash, code_depth)) = known else { return Ok(None) };
    let code_hash = hex::decode(code_hash)
        .map_err(|_| TonError::Internal("a jetton wallet's code hash does not parse"))?;
    // `status:uint4 balance:Coins owner:MsgAddress master:MsgAddress`, before any transfer.
    let mut data = CellBuilder::new();
    data.store_u8(4, 0)?.store_u8(4, 0)?.store_address(owner)?.store_address(&master(token)?)?;
    // The account's hash is its `StateInit`'s, whose five bits say it holds code and data. A cell
    // hashes its descriptor, its bits, and the depth and hash of each reference.
    let hash: [u8; 32] = Sha256::new()
        .chain_update([2, 1, 0b0011_0100])
        .chain_update(code_depth.to_be_bytes())
        .chain_update([0, 0])
        .chain_update(code_hash)
        .chain_update(data.build()?.cell_hash().as_slice())
        .finalize()
        .into();
    Ok(Some(TonAddress::new(0, hash.into())))
}

#[derive(Debug)]
pub(crate) enum Body {
    Transfer { query_id: u64, amount: u128, destination: TonAddress, comment: Option<String> },
    Burn { query_id: u64, amount: u128 },
    InternalTransfer { amount: u128, from: TonAddress, comment: Option<String> },
    Notification { query_id: u64, sender: TonAddress },
    Excesses { query_id: u64 },
    Bounced { op: u32, query_id: u64 },
    Other,
}

/// Leaves trailing fields unread, so a body that extends the standard layout still reads.
pub(crate) fn read_body(body: &Cell) -> Body {
    let mut parser = body.parser();
    read(&mut parser).unwrap_or(Body::Other)
}

/// `None` when it can't be read.
pub(crate) fn read_comment(parser: &mut CellParser<'_>) -> Option<String> {
    if parser.remaining_bits() < 32 {
        return Some(String::new());
    }
    match parser.load_u32(32).ok()? {
        COMMENT => {
            let bytes = parser.load_snake_format_aligned(false).ok()?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
        ENCRYPTED_COMMENT => Some(String::from("Encrypted comment")),
        _ => Some(String::new()),
    }
}

/// What a transfer passes on to whoever it pays, after `response_address`, the `custom_payload` of
/// the sender's own request, and `forward_ton_amount`.
fn forwarded_comment(parser: &mut CellParser<'_>, has_custom_payload: bool) -> Option<String> {
    parser.load_address().ok()?;
    if has_custom_payload {
        parser.load_maybe_cell_ref().ok()?;
    }
    parser.load_coins().ok()?;
    read_comment(&mut parser.load_either_cell_or_cell_ref().ok()?.parser())
}

fn read(parser: &mut CellParser<'_>) -> Option<Body> {
    let op = parser.load_u32(32).ok()?;
    match op {
        TRANSFER => {
            let query_id = parser.load_u64(64).ok()?;
            let amount = u128::try_from(&parser.load_coins().ok()?).ok()?;
            let destination = parser.load_address().ok()?;
            let comment = forwarded_comment(parser, true);
            Some(Body::Transfer { query_id, amount, destination, comment })
        }
        BURN => {
            let query_id = parser.load_u64(64).ok()?;
            let amount = u128::try_from(&parser.load_coins().ok()?).ok()?;
            Some(Body::Burn { query_id, amount })
        }
        INTERNAL_TRANSFER => {
            parser.load_u64(64).ok()?;
            let amount = u128::try_from(&parser.load_coins().ok()?).ok()?;
            let from = parser.load_address().ok()?;
            let comment = forwarded_comment(parser, false);
            Some(Body::InternalTransfer { amount, from, comment })
        }
        TRANSFER_NOTIFICATION => {
            let query_id = parser.load_u64(64).ok()?;
            parser.load_coins().ok()?;
            let sender = parser.load_address().ok()?;
            Some(Body::Notification { query_id, sender })
        }
        EXCESSES => Some(Body::Excesses { query_id: parser.load_u64(64).ok()? }),
        BOUNCED => {
            let op = parser.load_u32(32).ok()?;
            let query_id = parser.load_u64(64).ok()?;
            Some(Body::Bounced { op, query_id })
        }
        NEWER_BOUNCED => {
            let original = parser.next_reference().ok()?;
            let mut original = original.parser();
            let op = original.load_u32(32).ok()?;
            let query_id = original.load_u64(64).ok()?;
            Some(Body::Bounced { op, query_id })
        }
        _ => Some(Body::Other),
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, CustomToken};

    use super::*;
    use crate::fixtures::address;

    #[test]
    fn the_listed_jettons_are_every_token_this_chain_serves() {
        let mut served: Vec<TokenId> =
            TokenId::ALL.into_iter().filter(|token| token.chain() == ChainId::Ton).collect();
        let mut listed = LISTED;
        served.sort_unstable();
        listed.sort_unstable();
        assert_eq!(served, listed);
        for token in LISTED {
            master(Token::Listed(token)).unwrap();
        }
    }

    #[test]
    fn a_listed_jettons_wallet_is_the_one_its_master_names() {
        // toncenter's answers of 2026-12-28 to `get_wallet_address`. The first is recorded in
        // `tests/fixtures/usdt_wallet_address.json` too.
        let owner = address("UQCh41gQP1A4I0lnAn6yAfitDAIYpXG6UFIXqeSz1TVxNOJ_");
        for (token, wallet) in [
            (TokenId::UsdtJetton, "EQDg4AjfaxQBVsUFueenkKlHLhhYWrcBvCEzbEgfrT0nxuGC"),
            (TokenId::XautJetton, "EQB-HDfH3V2yHuhfegArab_4EJqTUzjYegXlGT1g8sKMnaLn"),
            (TokenId::EnaJetton, "EQDatj_IPMv303fW2Cg-qaI2EQfhidCi1azoaKftB6Jxn3g8"),
        ] {
            assert_eq!(listed_wallet(token.into(), &owner).unwrap(), Some(address(wallet)));
        }
        let added = CustomToken::new(ChainId::Ton, TokenId::UsdtJetton.contract(), 6).unwrap();
        assert_eq!(listed_wallet(added.into(), &owner).unwrap(), None);
    }

    #[test]
    fn each_jetton_attaches_what_mytonwallet_attaches() {
        assert_eq!(attached_nanogram(TokenId::UsdtJetton.into()), 5_000_000);
        assert_eq!(attached_nanogram(TokenId::XautJetton.into()), 50_000_000);
        assert_eq!(attached_nanogram(TokenId::EnaJetton.into()), 50_000_000);
    }
}
