use jelly_core::{Amount, AssetId, TxPayload};

use crate::abi;
use crate::address;
use crate::config::TRX;
use crate::error::TronError;
use crate::raw::{self, DecodedBody, Header};
use crate::token::TokenTable;

const MAGIC: [u8; 7] = *b"tronraw";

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

    pub(crate) fn encode(&self) -> TxPayload {
        let mut encoded = Vec::with_capacity(MAGIC.len() + self.raw_data.len());
        encoded.extend_from_slice(&MAGIC);
        encoded.extend_from_slice(&self.raw_data);
        TxPayload::from_bytes(encoded)
    }

    pub(crate) fn decode(payload: &TxPayload) -> Result<Self, TronError> {
        let bytes = payload.as_bytes();
        let (magic, raw_data) = bytes
            .split_at_checked(MAGIC.len())
            .ok_or(TronError::Payload { detail: "fewer bytes than its own header" })?;
        if magic != MAGIC {
            return Err(TronError::Payload { detail: "a header this build does not write" });
        }
        if raw_data.is_empty() {
            return Err(TronError::Payload { detail: "no transaction at all" });
        }
        Ok(Self { raw_data: raw_data.to_vec() })
    }

    pub(crate) fn facts(&self, tokens: &TokenTable) -> Result<Facts, TronError> {
        let decoded = raw::decode(&self.raw_data)?;
        // Decoding passes over a memo, a second contract, and any other field it doesn't know, and
        // the signature would cover them.
        let rebuilt = match &decoded.body {
            DecodedBody::Transfer { to, amount_sun } => {
                raw::transfer(&decoded.header, &decoded.owner, to, *amount_sun)?
            }
            DecodedBody::Trigger { contract, calldata } => {
                raw::trigger(&decoded.header, &decoded.owner, contract, calldata.clone())
            }
        };
        if rebuilt != self.raw_data {
            return Err(TronError::Foreign { detail: "it has a field this build does not write" });
        }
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
    use jelly_core::{ChainId, CustomToken, TokenId};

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
    fn a_payload_round_trips_and_keeps_its_id() {
        let payload = native();
        let encoded = payload.encode();
        let back = TronPayload::decode(&encoded).expect("it decodes");
        assert_eq!(back, payload);
    }

    #[test]
    fn a_payload_this_build_did_not_write_is_refused_by_name() {
        let raw = native().raw_data().to_vec();
        let unframed = TxPayload::from_bytes(raw);
        assert!(matches!(TronPayload::decode(&unframed), Err(TronError::Payload { .. })));

        assert!(matches!(
            TronPayload::decode(&TxPayload::from_bytes(Vec::new())),
            Err(TronError::Payload { .. })
        ));

        let framed = MAGIC.to_vec();
        assert!(
            matches!(
                TronPayload::decode(&TxPayload::from_bytes(framed)),
                Err(TronError::Payload { .. })
            ),
            "a framed payload with no transaction is not a transaction"
        );
    }

    fn varint(field: u8, value: u64) -> Vec<u8> {
        let mut encoded = vec![field << 3];
        prost::encoding::encode_varint(value, &mut encoded);
        encoded
    }

    fn bytes(field: u8, value: &[u8]) -> Vec<u8> {
        let mut encoded = vec![(field << 3) | 2];
        prost::encoding::encode_varint(value.len() as u64, &mut encoded);
        [encoded, value.to_vec()].concat()
    }

    /// Each extra goes behind the fields of the message it belongs to, by protobuf field number.
    fn token_call(in_call: &[u8], in_contract: &[u8], in_raw_data: &[u8]) -> Vec<u8> {
        const TYPE_URL: &[u8] = b"type.googleapis.com/protocol.TriggerSmartContract";
        let header = header();
        let call = [
            bytes(1, body(OWNER).as_bytes()),
            bytes(2, body(TokenId::UsdtTrc20.contract()).as_bytes()),
            bytes(4, &abi::encode_transfer(&body(RECIPIENT), 5)),
            in_call.to_vec(),
        ];
        let any = [bytes(1, TYPE_URL), bytes(2, &call.concat())];
        let contract = [varint(1, 31), bytes(2, &any.concat()), in_contract.to_vec()];
        [
            bytes(1, &header.ref_block_bytes),
            bytes(4, &header.ref_block_hash),
            varint(8, header.expiration_millis.unsigned_abs()),
            bytes(11, &contract.concat()),
            varint(14, header.timestamp_millis.unsigned_abs()),
            in_raw_data.to_vec(),
        ]
        .concat()
    }

    #[test]
    fn bug_a_payload_that_carries_more_than_its_preview_shows_is_refused() {
        let tokens = TokenTable::new(&[]);
        let plain = token_call(&[], &[], &[]);
        let built = raw::trigger(
            &header(),
            &body(OWNER),
            &body(TokenId::UsdtTrc20.contract()),
            abi::encode_transfer(&body(RECIPIENT), 5),
        );
        assert_eq!(plain, built, "without an extra these are the bytes this build writes");
        TronPayload::new(plain).facts(&tokens).expect("it reads back");

        for (extra, raw_data) in [
            ("a memo", token_call(&[], &[], &bytes(10, b"hi"))),
            ("a second contract", token_call(&[], &[], &bytes(11, &varint(1, 13)))),
            ("a permission", token_call(&[], &varint(5, 2), &[])),
            ("TRX for the contract", token_call(&varint(3, 1_000_000), &[], &[])),
            ("a TRC-10 token for the contract", {
                token_call(&[varint(5, 7), varint(6, 1_000_001)].concat(), &[], &[])
            }),
            ("a field no one knows", token_call(&[], &[], &varint(15, 1))),
        ] {
            raw::decode(&raw_data).expect("a stored send is still read");
            let error = TronPayload::new(raw_data).facts(&tokens).expect_err(extra);
            assert!(matches!(error, TronError::Foreign { .. }), "{extra}: {error:?}");
        }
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

    /// From `trustwallet/wallet-core`'s `Tron/DeserializationTests.cpp`. The recipient's word is
    /// padded with TRON's prefix byte, and the second amount is past a u64.
    #[test]
    fn a_token_transfer_another_wallet_encoded_reads_back() {
        const BEFORE_AMOUNT: &str = concat!(
            "0a027b3b2208b21ace8d6ac20e7e40d8abb9bae62c5aae01081f12a9010a31747970652e676f6f676c65",
            "617069732e636f6d2f70726f746f636f6c2e54726967676572536d617274436f6e747261637412740a15",
            "415cd0fb0ab3ce40f3051414c604b27756e69e43db121541521ea197907927725ef36d70f25f850d1659",
            "c7c72244a9059cbb000000000000000000000041dbd7c53729b3310e1843083000fa84abad996961"
        );
        const AFTER_AMOUNT: &str = "70d889a4a9e62c";
        let base58 = |text: &str| {
            let bytes = hex::decode(text).expect("a hex address");
            address::Body::from_bytes("test", &bytes).expect("an address").to_string()
        };
        let contract = base58("41521ea197907927725ef36d70f25f850d1659c7c7");
        let token = CustomToken::new(ChainId::Tron, &contract, 6).expect("a token");
        for (amount, txid) in [
            (1_000, "0d644290e3cf554f6219c7747f5287589b6e7e30e1b02793b48ba362da6a5058"),
            (
                10_000_000_000_000_000_000_000,
                "774422d8d205760876496f22b7d4395cfceda03f139b8362a3693f1f405f0c36",
            ),
        ] {
            let raw_data = format!("{BEFORE_AMOUNT}{amount:064x}{AFTER_AMOUNT}");
            let payload = TronPayload::new(hex::decode(raw_data).expect("hex"));
            assert_eq!(payload.txid_hex(), txid);
            let facts = payload.facts(&TokenTable::new(&[token])).expect("it reads back");
            assert_eq!(facts.asset, AssetId::Token(token.into()));
            assert_eq!(
                facts.owner.to_string(),
                base58("415cd0fb0ab3ce40f3051414c604b27756e69e43db")
            );
            assert_eq!(
                facts.recipient.to_string(),
                base58("41dbd7c53729b3310e1843083000fa84abad996961")
            );
            assert_eq!(facts.amount, Amount::from_base_units(amount));
        }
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
