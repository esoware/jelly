use alloy::consensus::{SignableTransaction as _, TxEip1559};
use alloy::eips::eip2930::AccessList;
use alloy::primitives::{Address, B256, Bytes, TxKind, U256};
use jelly_core::{Amount, AssetId, TxPayload};
use serde::{Deserialize, Serialize};

use crate::abi;
use crate::error::EvmError;
use crate::fee::FeePair;
use crate::params::EvmParams;
use crate::token::TokenMeta;

/// Every consensus field lives in one [`TxEip1559`], so the preview, the signature
/// hash, and the broadcast bytes can't disagree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EvmPayload {
    tx: TxEip1559,
    intent: Intent,
}

/// A token transfer's `to` is the contract and its `value` is zero, so this
/// records who was paid and how much.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Intent {
    pub(crate) from: Address,
    pub(crate) asset: AssetId,
    pub(crate) to: Address,
    pub(crate) amount: Amount,
    /// The coin was sent whole, so a dearer replacement pays its fee out of the amount.
    pub(crate) is_send_max: bool,
}

impl EvmPayload {
    pub(crate) const fn new(tx: TxEip1559, intent: Intent) -> Self {
        Self { tx, intent }
    }

    pub(crate) fn encode(&self) -> TxPayload {
        TxPayload::from_bytes(serde_json::to_vec(self).expect("a payload is json"))
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, EvmError> {
        serde_json::from_slice(bytes).map_err(|source| EvmError::Payload { source })
    }

    pub(crate) const fn tx(&self) -> &TxEip1559 {
        &self.tx
    }

    pub(crate) const fn chain_id(&self) -> u64 {
        self.tx.chain_id
    }

    pub(crate) const fn nonce(&self) -> u64 {
        self.tx.nonce
    }

    pub(crate) const fn fee(&self) -> Result<FeePair, EvmError> {
        FeePair::new(self.tx.max_fee_per_gas, self.tx.max_priority_fee_per_gas)
    }

    pub(crate) const fn call_target(&self) -> Option<Address> {
        match self.tx.to {
            TxKind::Call(address) => Some(address),
            TxKind::Create => None,
        }
    }

    pub(crate) const fn value(&self) -> U256 {
        self.tx.value
    }

    pub(crate) fn input(&self) -> &[u8] {
        self.tx.input.as_ref()
    }

    pub(crate) fn calldata(&self) -> Option<Bytes> {
        let transfer = match self.intent.asset {
            AssetId::Native(_) => Bytes::new(),
            AssetId::Token(_) => transfer_input(self.intent.to, self.intent.amount.base_units()),
        };
        (self.tx.input != transfer).then(|| self.tx.input.clone())
    }

    pub(crate) const fn from(&self) -> Address {
        self.intent.from
    }

    pub(crate) const fn intent(&self) -> Intent {
        self.intent
    }

    pub(crate) fn signature_hash(&self) -> B256 {
        self.tx.signature_hash()
    }
}

/// One shape feeds both the gas estimate and the signed transaction, so they can't
/// differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shape {
    pub(crate) to: Address,
    pub(crate) value: u128,
    pub(crate) input: Bytes,
}

impl Shape {
    pub(crate) fn of(
        token: Option<TokenMeta>,
        to: Address,
        amount: u128,
        calldata: Option<&Bytes>,
    ) -> Self {
        match (token, calldata) {
            (Some(metadata), Some(data)) => {
                Self { to: metadata.address(), value: 0, input: data.clone() }
            }
            (Some(metadata), None) => {
                Self { to: metadata.address(), value: 0, input: transfer_input(to, amount) }
            }
            (None, Some(data)) => Self { to, value: 0, input: data.clone() },
            (None, None) => Self { to, value: amount, input: Bytes::new() },
        }
    }
}

fn transfer_input(to: Address, amount: u128) -> Bytes {
    Bytes::from(abi::transfer_calldata(to, U256::from(amount)))
}

pub(crate) fn transaction(
    params: &EvmParams,
    nonce: u64,
    gas_limit: u64,
    fee: FeePair,
    shape: &Shape,
) -> TxEip1559 {
    TxEip1559 {
        chain_id: params.chain_id,
        nonce,
        gas_limit,
        max_fee_per_gas: fee.max_fee_per_gas(),
        max_priority_fee_per_gas: fee.max_priority_fee_per_gas(),
        to: TxKind::Call(shape.to),
        value: U256::from(shape.value),
        access_list: AccessList::default(),
        input: shape.input.clone(),
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, TokenId};

    use super::*;
    use crate::fixtures::{ETHEREUM, address, token_table};

    const COIN: u128 = 1_000_000_000_000_000_000;

    fn pair(cap: u128, tip: u128) -> FeePair {
        FeePair::new(cap, tip).expect("a pair")
    }

    fn payload() -> EvmPayload {
        let shape = Shape::of(None, address(2), COIN, None);
        EvmPayload::new(
            transaction(&ETHEREUM, 7, 21_000, pair(30_000_000_000, 1_000_000_000), &shape),
            Intent {
                from: address(1),
                asset: AssetId::Native(ChainId::Ethereum),
                to: address(2),
                amount: Amount::from_base_units(COIN),
                is_send_max: false,
            },
        )
    }

    #[test]
    fn the_wire_form_is_the_transaction_and_the_intent_and_nothing_else_decodes() {
        let original = payload();
        let expected = format!(
            "{{\"tx\":{},\"intent\":{}}}",
            serde_json::to_string(&original.tx).unwrap(),
            serde_json::to_string(&original.intent).unwrap()
        );
        assert_eq!(original.encode().as_bytes(), expected.as_bytes());
        let trailing = format!("{expected} {{}}");
        EvmPayload::decode(trailing.as_bytes()).unwrap_err();
        EvmPayload::decode(br#"{"tx":null}"#).unwrap_err();
    }

    #[test]
    fn a_payload_round_trips_through_its_wire_form_exactly() {
        let original = payload();
        let decoded = EvmPayload::decode(original.encode().as_bytes()).expect("it decodes");
        assert_eq!(decoded, original);
        assert_eq!(decoded.signature_hash(), original.signature_hash());
    }

    #[test]
    fn a_token_payload_keeps_the_recipient_the_user_named_beside_the_contract() {
        let table = token_table();
        let token = table
            .of_asset(AssetId::Token(TokenId::UsdtErc20.into()))
            .ok()
            .flatten()
            .expect("a token");
        let recipient = address(2);
        let shape = Shape::of(Some(token), recipient, 2_500_000, None);
        let payload = EvmPayload::new(
            transaction(&ETHEREUM, 12, 65_000, pair(40_000_000_000, 2_000_000_000), &shape),
            Intent {
                from: address(1),
                asset: AssetId::Token(TokenId::UsdtErc20.into()),
                to: recipient,
                amount: Amount::from_base_units(2_500_000),
                is_send_max: false,
            },
        );
        assert_eq!(payload.call_target(), Some(token.address()), "the transaction calls the token");
        assert_eq!(payload.intent().to, recipient, "and the preview shows the person");
        assert_eq!(payload.value(), U256::ZERO, "a token transfer attaches no coin");
        assert_eq!(payload.input().len(), 4 + 32 + 32);

        let decoded = EvmPayload::decode(payload.encode().as_bytes()).expect("decodes");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn calldata_replaces_the_transfer_and_never_rides_beside_it() {
        let data = Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]);
        let raw = Shape::of(None, address(2), COIN, Some(&data));
        assert_eq!(raw.to, address(2));
        assert_eq!(raw.value, 0, "calldata replaces the transfer, so it carries no coin");
        assert_eq!(raw.input, data);

        let table = token_table();
        let token = table
            .of_asset(AssetId::Token(TokenId::UsdtErc20.into()))
            .ok()
            .flatten()
            .expect("a token");
        let over_token = Shape::of(Some(token), address(2), 5, Some(&data));
        assert_eq!(over_token.to, token.address(), "a token call still goes to the contract");
        assert_eq!(over_token.input, data);
    }

    #[test]
    fn only_calldata_the_user_supplied_reads_back_as_calldata() {
        let table = token_table();
        let token = table
            .of_asset(AssetId::Token(TokenId::UsdtErc20.into()))
            .ok()
            .flatten()
            .expect("a token");
        let native = AssetId::Native(ChainId::Ethereum);
        let usdt = AssetId::Token(TokenId::UsdtErc20.into());
        let data = Bytes::from_static(&[0xd0, 0xe3, 0x0d, 0xb0]);
        let built = |token: Option<TokenMeta>, asset: AssetId, calldata: Option<&Bytes>| {
            let shape = Shape::of(token, address(2), 5, calldata);
            let intent = Intent {
                from: address(1),
                asset,
                to: address(2),
                amount: Amount::from_base_units(5),
                is_send_max: false,
            };
            EvmPayload::new(transaction(&ETHEREUM, 7, 50_000, pair(30, 1), &shape), intent)
        };
        assert_eq!(built(None, native, None).calldata(), None, "a payment");
        assert_eq!(built(Some(token), usdt, None).calldata(), None, "a generated token transfer");
        assert_eq!(built(None, native, Some(&data)).calldata(), Some(data.clone()));
        assert_eq!(built(Some(token), usdt, Some(&data)).calldata(), Some(data));
    }

    #[test]
    fn a_payload_that_is_not_json_is_refused_rather_than_guessed_at() {
        assert!(matches!(EvmPayload::decode(b"not json"), Err(EvmError::Payload { .. })));
        assert!(matches!(EvmPayload::decode(b""), Err(EvmError::Payload { .. })));
    }

    #[test]
    fn a_payload_carries_the_chain_id_of_the_network_it_was_built_for() {
        let payload = payload();
        assert_eq!(payload.chain_id(), ETHEREUM.chain_id);
        assert_eq!(payload.fee().expect("a pair"), pair(30_000_000_000, 1_000_000_000));
        assert_eq!(payload.nonce(), 7);
    }
}
