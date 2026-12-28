use jelly_core::{KeyKind, KeyMaterial, RawTx, SignedTx, TxId};
use jelly_keypair::Ed25519Key;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

use crate::config::CHAIN;
use crate::error::SolanaError;
use crate::payload::SolanaPayload;

/// Set by the IPv6 MTU. Checked before the user approves anything, since every node refuses
/// a larger one.
const MAX_TRANSACTION_BYTES: usize = 1232;

/// A one-byte shortvec count and one 64-byte signature.
pub(crate) const SIGNATURE_OVERHEAD_BYTES: usize = 65;

/// Ed25519 is deterministic, so re-signing a payload yields the same transaction, not a
/// second one.
pub(crate) fn sign(payload: &SolanaPayload, key: &KeyMaterial) -> Result<SignedTx, SolanaError> {
    if key.kind() != KeyKind::Ed25519Seed {
        return Err(SolanaError::WrongKeyKind { got: key.kind() });
    }
    let required = payload.signatures_required();
    if required != 1 {
        return Err(SolanaError::SignerCount { required });
    }
    let signer = Ed25519Key::try_from(key).map_err(SolanaError::Signing)?;
    if Pubkey::from(signer.public_bytes()) != payload.payer() {
        return Err(SolanaError::KeyNotOwner);
    }
    let signature = Signature::from(signer.sign(payload.message_bytes()));

    let transaction =
        VersionedTransaction { signatures: vec![signature], message: payload.message().clone() };
    let raw = wincode::serialize(&transaction).expect("a transaction serializes into a vec");
    check_size(raw.len())?;
    Ok(SignedTx { raw: RawTx::from_bytes(raw), txid: TxId::new(CHAIN, signature.to_string()) })
}

pub(crate) const fn check_size(bytes: usize) -> Result<(), SolanaError> {
    if bytes > MAX_TRANSACTION_BYTES {
        return Err(SolanaError::TransactionTooLarge {
            bytes,
            maximum_bytes: MAX_TRANSACTION_BYTES,
        });
    }
    Ok(())
}

pub(crate) const fn signed_size(message_bytes: usize) -> usize {
    message_bytes + SIGNATURE_OVERHEAD_BYTES
}

#[cfg(test)]
mod tests {
    use jelly_core::KeyError;
    use serde::Deserialize;
    use solana_hash::Hash;
    use solana_message::{Message, VersionedMessage};
    use solana_system_interface::instruction::transfer;
    use zeroize::Zeroizing;

    use super::*;
    use crate::config::NATIVE;

    /// Produced by an implementation this crate doesn't link.
    const VECTORS: &str = include_str!("../tests/vectors/signing.json");

    #[derive(Debug, Deserialize)]
    struct Vectors {
        cases: Vec<Case>,
        transfer: Transfer,
    }

    #[derive(Debug, Deserialize)]
    struct Transfer {
        secret: String,
        recipient: String,
        lamports: u64,
        encoded: String,
    }

    #[derive(Debug, Deserialize)]
    struct Case {
        name: String,
        seed: String,
        message: String,
        pubkey: String,
        signature: String,
    }

    fn seed_key(seed: &[u8]) -> KeyMaterial {
        KeyMaterial::new(KeyKind::Ed25519Seed, Zeroizing::new(seed.to_vec()))
    }

    #[test]
    fn every_pinned_signature_matches_the_signer_this_crate_uses() {
        let vectors: Vectors = serde_json::from_str(VECTORS).expect("the vector file parses");
        assert!(!vectors.cases.is_empty());
        for case in vectors.cases {
            let seed_bytes = hex::decode(&case.seed).expect("the seed is hex");
            let message = hex::decode(&case.message).expect("the message is hex");

            let signer = Ed25519Key::try_from(&seed_key(&seed_bytes)).expect("a key");
            let pubkey = Pubkey::from(signer.public_bytes());
            let signature = Signature::from(signer.sign(&message));
            assert_eq!(pubkey.to_string(), case.pubkey, "{}", case.name);
            assert_eq!(signature.to_string(), case.signature, "{}", case.name);
        }
    }

    #[test]
    fn a_signed_transfer_matches_the_published_bytes() {
        let vectors: Vectors = serde_json::from_str(VECTORS).expect("the vector file parses");
        let Transfer { secret, recipient, lamports, encoded } = vectors.transfer;
        let seed_bytes = bs58::decode(secret).into_vec().expect("the secret is base58");
        let key = seed_key(&seed_bytes);
        let payer = Pubkey::from(Ed25519Key::try_from(&key).expect("a key").public_bytes());
        let to: Pubkey = recipient.parse().expect("the recipient is an address");
        let instruction = transfer(&payer, &to, lamports);
        let message = Message::new_with_blockhash(&[instruction], Some(&payer), &Hash::default());
        let message = VersionedMessage::Legacy(message);
        let payload = SolanaPayload::new(message, payer, 150, NATIVE, lamports, recipient);

        let signed = sign(&payload, &key).expect("the payer signs");
        assert_eq!(bs58::encode(signed.raw.as_bytes()).into_string(), encoded);
        assert_eq!(signed.raw.as_bytes().len(), signed_size(payload.message_bytes().len()));
    }

    #[test]
    fn a_seed_of_the_wrong_length_is_refused_by_its_length() {
        for length in [0, 31, 33, 64] {
            let key = seed_key(&vec![7; length]);
            let error = Ed25519Key::try_from(&key).expect_err("wrong length");
            assert!(
                matches!(error, KeyError::InvalidKeyLength { got } if got == length),
                "{length}"
            );
        }
    }

    #[test]
    fn the_packet_limit_is_the_protocol_one_and_is_checked_by_size() {
        assert_eq!(MAX_TRANSACTION_BYTES, 1232);
        check_size(MAX_TRANSACTION_BYTES).unwrap();
        let error = check_size(MAX_TRANSACTION_BYTES + 1).expect_err("too large");
        assert!(matches!(error, SolanaError::TransactionTooLarge { .. }), "{error:?}");
        assert_eq!(signed_size(100), 165);
    }

    #[test]
    fn a_message_that_wants_more_than_one_signature_is_refused() {
        let key = seed_key(&[7; 32]);
        let payer = Pubkey::from(Ed25519Key::try_from(&key).expect("a seed").public_bytes());
        let instruction = transfer(&payer, &Pubkey::new_from_array([9; 32]), 1_000);
        let mut message =
            Message::new_with_blockhash(&[instruction], Some(&payer), &Hash::default());
        message.header.num_required_signatures = 2;
        let message = VersionedMessage::Legacy(message);
        let payload =
            SolanaPayload::new(message, payer, 150, NATIVE, 1_000, String::from("a recipient"));
        let error = sign(&payload, &key).expect_err("two signers");
        assert!(matches!(error, SolanaError::SignerCount { required: 2 }), "{error:?}");
    }
}
