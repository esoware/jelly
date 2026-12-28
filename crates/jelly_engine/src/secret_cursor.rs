use std::collections::BTreeSet;
use std::sync::Arc;

use jelly_core::{CoreError, CursorBytes, CursorScope, ReservationSlot, ScanStream};
use jelly_vault::{BlobContent, BlobKind, EntryId, SecretBlob, UnlockedVault, VaultError};
use zeroize::Zeroizing;

use crate::engine::Inner;
use crate::session::Session;

/// Persisted in the vault, so later builds must still read this version.
const VERSION: u8 = 1;

const SCOPE_ID_BYTES: usize = 8;

/// Address row IDs start at 1, so 0 names no address.
const WALLET_SCOPE_ID: i64 = 0;

/// The Monero scan blob is derived from the view key and carries every owned output's key
/// offset, which is what spends it, so no byte of it may reach `SQLite`.
pub(crate) const fn is_secret_scan(stream: ScanStream) -> bool {
    match stream {
        ScanStream::MoneroScan => true,
        ScanStream::BitcoinElectrumStatus
        | ScanStream::LitecoinElectrumStatus
        | ScanStream::DogecoinElectrumStatus
        | ScanStream::BitcoinCashElectrumStatus
        | ScanStream::ZcashTransactions
        | ScanStream::EvmLogScan
        | ScanStream::SolanaSignatures
        | ScanStream::TronTransfers
        | ScanStream::XrpTransactions
        | ScanStream::TonTransactions => false,
    }
}

/// Monero's slot holds key images and the signed bytes of sends still in flight.
pub(crate) const fn is_secret_slot(slot: ReservationSlot) -> bool {
    match slot {
        ReservationSlot::MoneroSends => true,
        ReservationSlot::ZcashSends
        | ReservationSlot::EvmNonces
        | ReservationSlot::SolanaSends
        | ReservationSlot::TronSends
        | ReservationSlot::XrpSends
        | ReservationSlot::TonSends
        | ReservationSlot::UtxoSends => false,
    }
}

/// Doesn't mark activity, because background persistence mustn't hold a session open.
///
/// Any other wallet's session is refused, so a stale adapter can't write one wallet's
/// output keys into another wallet's vault.
fn secret_session(inner: &Inner, wallet_id: i64) -> Result<Arc<Session>, CoreError> {
    let session = inner.session.current().ok_or(CoreError::Locked)?;
    if session.wallet_id() == wallet_id { Ok(session) } else { Err(CoreError::Locked) }
}

pub(crate) fn read_secrets<T: Copy>(
    inner: &Inner,
    wallet_id: i64,
    scopes: &[CursorScope],
    wanted: &[T],
    label: fn(T) -> &'static str,
) -> Result<Vec<(CursorScope, T, CursorBytes)>, CoreError> {
    let session = secret_session(inner, wallet_id)?;
    session.vault_read(|vault| {
        check_frames(vault)?;
        let mut found = Vec::new();
        for (_, blob) in vault.entries_of_kind(BlobKind::MoneroScanState) {
            if let Some(entry) = blob.with_bytes(|bytes| {
                let frame = decode(bytes)?;
                if !scopes.contains(&frame.scope) {
                    return None;
                }
                let &value = wanted.iter().find(|&&value| label(value) == frame.label)?;
                Some((frame.scope, value, CursorBytes::copied(frame.payload)))
            }) {
                found.push(entry);
            }
        }
        Ok(found)
    })
}

pub(crate) async fn write_secret(
    inner: &Inner,
    wallet_id: i64,
    scope: CursorScope,
    label: &'static str,
    value: &CursorBytes,
) -> Result<(), CoreError> {
    let framed = value.with_bytes(|bytes| encode(scope, label, bytes));
    let session = secret_session(inner, wallet_id)?;
    session
        .vault_write(move |vault| {
            check_frames(vault)?;
            let existing = entry_for(vault, scope, label);
            let blob = SecretBlob::new(BlobContent::MoneroScanState, framed);
            match existing {
                Some(id) => vault.replace(id, blob),
                None => vault.insert(blob).map(|_| ()),
            }
        })
        .await
}

/// Keeps the reservations, which protect payments still in flight.
pub(crate) async fn forget_scans(session: &Session) -> Result<(), CoreError> {
    let scans = session.vault_read(|vault| {
        let is_scan = |blob: &SecretBlob| {
            blob.with_bytes(|bytes| {
                decode(bytes).is_some_and(|frame| ScanStream::parse(frame.label).is_some())
            })
        };
        let frames = vault.entries_of_kind(BlobKind::MoneroScanState);
        Ok(frames.filter(|(_, blob)| is_scan(blob)).map(|(id, _)| id).collect::<Vec<EntryId>>())
    })?;
    for id in scans {
        session.vault_write(move |vault| vault.remove(id)).await?;
    }
    Ok(())
}

/// Every frame must decode and route to its own `(scope, label)` before any secret state
/// is read or replaced.
fn check_frames(vault: &UnlockedVault) -> Result<(), VaultError> {
    vault.check_state()?;
    let mut routes = BTreeSet::new();
    for (_, blob) in vault.entries_of_kind(BlobKind::MoneroScanState) {
        let route = blob.with_bytes(|bytes| {
            let frame = decode(bytes)
                .ok_or(VaultError::Corrupt { reason: "a secret state frame is unreadable" })?;
            let is_routed = ScanStream::parse(frame.label).is_some_and(is_secret_scan)
                || ReservationSlot::parse(frame.label).is_some_and(is_secret_slot);
            if !is_routed {
                return Err(VaultError::Corrupt {
                    reason: "a secret state frame has an unknown route",
                });
            }
            Ok((frame.scope, frame.label.to_owned()))
        })?;
        if !routes.insert(route) {
            return Err(VaultError::Corrupt { reason: "secret state frames share a route" });
        }
    }
    Ok(())
}

fn entry_for(vault: &UnlockedVault, scope: CursorScope, label: &str) -> Option<EntryId> {
    vault.entries_of_kind(BlobKind::MoneroScanState).find_map(|(id, blob)| {
        blob.with_bytes(|bytes| {
            matches!(decode(bytes), Some(frame) if frame.scope == scope && frame.label == label)
        })
        .then_some(id)
    })
}

/// Each `(scope, label)` is one `BlobKind::MoneroScanState` entry, framed as `version:u8 |
/// scope_id:i64 le | label_length:u8 | label | payload`.
///
/// Vault entry IDs are random, so the lookup key lives in the frame. Stream and reservation labels
/// never overlap.
struct Frame<'a> {
    scope: CursorScope,
    label: &'a str,
    payload: &'a [u8],
}

fn encode(scope: CursorScope, label: &str, value: &[u8]) -> Zeroizing<Vec<u8>> {
    let scope_id = match scope {
        CursorScope::Wallet => WALLET_SCOPE_ID,
        CursorScope::Address(address_id) => {
            assert_ne!(address_id, WALLET_SCOPE_ID, "address row IDs start at 1");
            address_id
        }
    };
    let label = label.as_bytes();
    let label_length = u8::try_from(label.len()).expect("route labels are short");
    let mut encoded =
        Zeroizing::new(Vec::with_capacity(1 + SCOPE_ID_BYTES + 1 + label.len() + value.len()));
    encoded.push(VERSION);
    encoded.extend_from_slice(&scope_id.to_le_bytes());
    encoded.push(label_length);
    encoded.extend_from_slice(label);
    encoded.extend_from_slice(value);
    encoded
}

fn decode(bytes: &[u8]) -> Option<Frame<'_>> {
    let (&version, rest) = bytes.split_first()?;
    if version != VERSION {
        return None;
    }
    let (id_bytes, rest) = rest.split_first_chunk::<SCOPE_ID_BYTES>()?;
    let scope = match i64::from_le_bytes(*id_bytes) {
        WALLET_SCOPE_ID => CursorScope::Wallet,
        address_id => CursorScope::Address(address_id),
    };
    let (&label_length, rest) = rest.split_first()?;
    let (label, payload) = rest.split_at_checked(usize::from(label_length))?;
    Some(Frame { scope, label: str::from_utf8(label).ok()?, payload })
}

#[cfg(test)]
mod tests {
    use jelly_chains::AdapterFactory;
    use jelly_core::{
        AdapterBuilder as _, BuildRequest, ChainId, ChainOutcome, SkipReason,
        test_util::build_request,
    };
    use jelly_net::test_util::direct_network;

    use super::*;
    use crate::fixtures::{harness, seed_wallet};

    const LABEL: &str = ScanStream::MoneroScan.as_str();

    #[test]
    fn only_monero_is_secret() {
        let secret: Vec<&str> = ScanStream::ALL
            .into_iter()
            .filter(|&stream| is_secret_scan(stream))
            .map(ScanStream::as_str)
            .chain(
                ReservationSlot::ALL
                    .into_iter()
                    .filter(|&slot| is_secret_slot(slot))
                    .map(ReservationSlot::as_str),
            )
            .collect();
        assert_eq!(secret, vec!["monero.scan", "monero.sends"]);
    }

    fn round_trip(framed: &[u8]) -> Option<(CursorScope, String, Vec<u8>)> {
        decode(framed).map(|frame| (frame.scope, frame.label.to_owned(), frame.payload.to_vec()))
    }

    #[test]
    fn a_frame_round_trips() {
        let scope = CursorScope::Address(42);
        let framed = encode(scope, LABEL, b"scan state");
        assert_eq!(round_trip(&framed), Some((scope, LABEL.to_owned(), b"scan state".to_vec())));
    }

    #[test]
    fn an_empty_payload_round_trips() {
        let scope = CursorScope::Address(-1);
        let framed = encode(scope, LABEL, &[]);
        assert_eq!(round_trip(&framed), Some((scope, LABEL.to_owned(), Vec::new())));
    }

    #[test]
    fn the_frame_bytes_are_frozen() {
        let framed = encode(CursorScope::Address(0x0102), LABEL, b"x");
        assert_eq!(*framed, b"\x01\x02\x01\0\0\0\0\0\0\x0bmonero.scanx");
    }

    #[test]
    fn the_wallet_is_scope_zero() {
        let framed = encode(CursorScope::Wallet, LABEL, b"x");
        assert_eq!(framed[1..=SCOPE_ID_BYTES], [0u8; 8]);
    }

    #[test]
    #[should_panic(expected = "address row IDs start at 1")]
    fn no_address_can_claim_the_wallets_scope() {
        encode(CursorScope::Address(WALLET_SCOPE_ID), LABEL, b"x");
    }

    #[test]
    fn unreadable_frames_are_refused() {
        assert!(decode(&[]).is_none());
        assert!(decode(&[VERSION]).is_none());
    }

    #[test]
    fn a_whole_frame_of_another_version_is_refused() {
        let mut framed = encode(CursorScope::Address(1), LABEL, b"x").to_vec();
        framed[0] = VERSION + 1;
        assert!(decode(&framed).is_none());
    }

    #[test]
    fn a_truncated_label_is_refused() {
        let mut framed = encode(CursorScope::Address(1), LABEL, b"x").to_vec();
        framed.truncate(1 + SCOPE_ID_BYTES + 1 + 1);
        assert!(decode(&framed).is_none());
    }

    /// One frame the vault can't route leaves no secret cursor trustworthy.
    #[tokio::test]
    async fn a_bad_secret_frame_refuses_every_secret_read_and_write_and_the_monero_build() {
        for bytes in [
            vec![99],
            encode(CursorScope::Wallet, "unknown.route", b"reservation").to_vec(),
            vec![VERSION],
        ] {
            let harness = harness().await;
            let wallet = seed_wallet(&harness.engine, "frames").await;
            let session = harness.engine.inner.session.current().unwrap();
            let cursors = harness.engine.cursors(wallet.id);
            let factory = AdapterFactory::new();
            factory.attach(direct_network(jelly_chains::chains().entries()));
            let request = BuildRequest {
                cursors: Arc::clone(&cursors),
                account_keys: session.account_keys(),
                ..build_request(&[ChainId::Monero, ChainId::Bitcoin])
            };
            assert!(factory.build(&request).await.adapter(ChainId::Monero).is_some());
            let framed = Zeroizing::new(bytes.clone());
            let id = session
                .vault_write(move |vault| {
                    vault.insert(SecretBlob::new(BlobContent::MoneroScanState, framed))
                })
                .await
                .unwrap();
            for _ in 0..2 {
                cursors
                    .load_reservation(CursorScope::Wallet, ReservationSlot::MoneroSends)
                    .await
                    .unwrap_err();
                cursors.load_scan(CursorScope::Wallet, ScanStream::MoneroScan).await.unwrap_err();
                assert!(
                    cursors
                        .reserve(
                            CursorScope::Wallet,
                            ReservationSlot::MoneroSends,
                            CursorBytes::copied(b"replacement")
                        )
                        .await
                        .is_err()
                );
                assert!(
                    write_secret(
                        &harness.engine.inner,
                        wallet.id,
                        CursorScope::Wallet,
                        ScanStream::MoneroScan.as_str(),
                        &CursorBytes::copied(b"replacement")
                    )
                    .await
                    .is_err()
                );
                let built = factory.build(&request).await;
                assert!(matches!(
                    built.outcome(ChainId::Monero),
                    Some(ChainOutcome::Skipped(SkipReason::BuildFailed))
                ));
                assert!(built.adapter(ChainId::Bitcoin).is_some());
            }
            session
                .vault_read(|vault| {
                    assert!(vault.read(id)?.with_bytes(|stored| stored == bytes));
                    assert!(vault.read_first(BlobKind::SeedEntropy).is_some());
                    Ok(())
                })
                .unwrap();
        }
    }
}
