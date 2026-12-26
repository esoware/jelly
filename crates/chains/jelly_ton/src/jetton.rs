//! Body layouts follow
//! <https://github.com/ton-blockchain/TEPs/blob/master/text/0074-jettons-standard.md>.

use jelly_core::{Token, TokenId};
use tonlib_core::cell::{Cell, CellParser};
use tonlib_core::types::TonAddress;

use crate::error::TonError;

pub(crate) const TRANSFER: u32 = 0x0f8a_7ea5;
pub(crate) const INTERNAL_TRANSFER: u32 = 0x178d_4519;
const TRANSFER_NOTIFICATION: u32 = 0x7362_d09c;
const EXCESSES: u32 = 0xd532_76db;
pub(crate) const BURN: u32 = 0x595f_07bc;
pub(crate) const BURN_NOTIFICATION: u32 = 0x7bdd_97de;
/// Prefixes a bounced body, followed by the first 256 bits of the original.
const BOUNCED: u32 = 0xffff_ffff;

/// USDT first, since most wallets hold it and the probe stops at the first deployed jetton
/// wallet.
pub(crate) const LISTED: [TokenId; 3] =
    [TokenId::UsdtJetton, TokenId::XautJetton, TokenId::EnaJetton];

/// `MyTonWallet`'s `TINY_TOKEN_TRANSFER_AMOUNT` for USDT and `TOKEN_TRANSFER_AMOUNT` otherwise.
pub(crate) const fn attached_nanogram(token: Token) -> u64 {
    match token {
        Token::Listed(TokenId::UsdtJetton) => 18_000_000,
        Token::Listed(_) | Token::Custom(_) => 50_000_000,
    }
}

pub(crate) fn master(token: Token) -> Result<TonAddress, TonError> {
    TonAddress::from_base64_url(token.contract())
        .map_err(|_| TonError::Internal("a jetton master address does not parse"))
}

#[derive(Debug)]
pub(crate) enum Body {
    Transfer { query_id: u64, amount: u128, destination: TonAddress },
    Burn { query_id: u64, amount: u128 },
    InternalTransfer { amount: u128, from: TonAddress },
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

fn read(parser: &mut CellParser<'_>) -> Option<Body> {
    let op = parser.load_u32(32).ok()?;
    match op {
        TRANSFER => {
            let query_id = parser.load_u64(64).ok()?;
            let amount = u128::try_from(&parser.load_coins().ok()?).ok()?;
            let destination = parser.load_address().ok()?;
            Some(Body::Transfer { query_id, amount, destination })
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
            Some(Body::InternalTransfer { amount, from })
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
        _ => Some(Body::Other),
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::ChainId;

    use super::*;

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
    fn each_jetton_attaches_what_mytonwallet_attaches() {
        assert_eq!(attached_nanogram(TokenId::UsdtJetton.into()), 18_000_000);
        assert_eq!(attached_nanogram(TokenId::XautJetton.into()), 50_000_000);
        assert_eq!(attached_nanogram(TokenId::EnaJetton.into()), 50_000_000);
    }
}
