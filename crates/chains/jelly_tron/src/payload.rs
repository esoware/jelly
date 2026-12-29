use jelly_core::{Amount, AssetId, UnsignedTx};

use crate::abi;
use crate::address;
use crate::config::TRX;
use crate::error::TronError;
use crate::raw::{self, DecodedBody, Header};
use crate::token::TokenTable;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TronPayload {
    raw_data: Vec<u8>,
}

impl TronPayload {
    pub(crate) const fn new(raw_data: Vec<u8>) -> Self {
        Self { raw_data }
    }

    pub(crate) fn raw_data(&self) -> &[u8] {
        &self.raw_data
    }

    pub(crate) fn txid(&self) -> [u8; 32] {
        raw::txid(&self.raw_data)
    }

    pub(crate) fn txid_hex(&self) -> String {
        hex::encode(self.txid())
    }

    pub(crate) fn of(tx: &UnsignedTx) -> Result<&Self, TronError> {
        tx.payload.read().ok_or(TronError::Payload)
    }

    pub(crate) fn facts(&self, tokens: &TokenTable) -> Result<Facts, TronError> {
        let decoded = raw::decode(&self.raw_data)?;
        match decoded.body {
            DecodedBody::Transfer { to, amount_sun } => Ok(Facts {
                asset: TRX,
                owner: decoded.owner,
                recipient: to,
                amount: Amount::from(amount_sun),
                calldata: Vec::new(),
                header: decoded.header,
            }),
            DecodedBody::Trigger { contract, calldata } => {
                let token = tokens.at(&contract.to_string()).ok_or(TronError::Foreign {
                    detail: "a call to a contract this build does not carry",
                })?;
                let (recipient, amount) = abi::decode_transfer(&calldata)?;
                Ok(Facts {
                    asset: AssetId::Token(token),
                    owner: decoded.owner,
                    recipient,
                    amount: Amount::from_base_units(amount),
                    calldata,
                    header: decoded.header,
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) asset: AssetId,
    pub(crate) owner: address::Body,
    pub(crate) recipient: address::Body,
    pub(crate) amount: Amount,
    pub(crate) calldata: Vec<u8>,
    pub(crate) header: Header,
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, TokenId};

    use super::*;
    use crate::fixtures::{body, header};
    use crate::test_util::{OWNER, RECIPIENT};

    fn native() -> TronPayload {
        TronPayload::new(
            raw::transfer(&header(), &body(OWNER), &body(RECIPIENT), 1_000_000)
                .expect("a transfer builds"),
        )
    }

    #[test]
    fn a_native_transfer_states_its_own_asset_and_amount() {
        let facts = native().facts(&TokenTable::new(&[])).expect("it reads back");
        assert_eq!(facts.asset, AssetId::Native(ChainId::Tron));
        assert_eq!(facts.recipient, body(RECIPIENT));
        assert_eq!(facts.amount, Amount::from_base_units(1_000_000));
        assert_eq!(facts.header, header());
    }

    #[test]
    fn a_token_transfer_names_the_token_by_its_contract_address() {
        let usdt = TokenId::UsdtTrc20;
        let calldata = abi::encode_transfer(&body(RECIPIENT), 5_000_000);
        let stamped = Header { fee_limit_sun: 15_000_000, ..header() };
        let payload = TronPayload::new(raw::trigger(
            &stamped,
            &body(OWNER),
            &body(usdt.contract()),
            calldata,
        ));
        let facts = payload.facts(&TokenTable::new(&[])).expect("it reads back");
        assert_eq!(facts.asset, AssetId::Token(usdt.into()));
        assert_eq!(facts.recipient, body(RECIPIENT));
        assert_eq!(facts.amount, Amount::from_base_units(5_000_000));
        assert_eq!(facts.header.fee_limit_sun, 15_000_000);
    }

    #[test]
    fn a_call_to_a_contract_this_build_does_not_carry_is_refused() {
        let calldata = abi::encode_transfer(&body(RECIPIENT), 1);
        let payload =
            TronPayload::new(raw::trigger(&header(), &body(OWNER), &body(RECIPIENT), calldata));
        let error = payload.facts(&TokenTable::new(&[])).expect_err("an unknown contract");
        assert!(matches!(error, TronError::Foreign { .. }), "{error:?}");
    }
}
