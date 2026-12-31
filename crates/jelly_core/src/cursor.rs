use std::collections::BTreeMap;
use std::fmt;

use async_trait::async_trait;
use zeroize::Zeroizing;

use crate::error::CoreError;
use crate::wire_enum;

wire_enum! {
    /// Persisted as `<chain-or-family>.<stream>`, never built at runtime.
    pub enum ScanStream {
        BitcoinElectrumStatus => "bitcoin.electrum_status",
        LitecoinElectrumStatus => "litecoin.electrum_status",
        DogecoinElectrumStatus => "dogecoin.electrum_status",
        BitcoinCashElectrumStatus => "bitcoin_cash.electrum_status",
        ZcashTransactions => "zcash.transactions",
        EvmLogScan => "evm.log_scan",
        SolanaSignatures => "solana.signatures",
        TronTransfers => "tron.transfers",
        XrpTransactions => "xrp.transactions",
        TonTransactions => "ton.transactions",
        MoneroScan => "monero.scan",
    }
}

impl ScanStream {
    /// Forgetting a reconstructible stream costs only a rescan. The others hold
    /// reconciliation state the next pass needs.
    pub const fn is_reconstructible(self) -> bool {
        match self {
            Self::SolanaSignatures
            | Self::TronTransfers
            | Self::XrpTransactions
            | Self::TonTransactions => true,
            Self::BitcoinElectrumStatus
            | Self::LitecoinElectrumStatus
            | Self::DogecoinElectrumStatus
            | Self::BitcoinCashElectrumStatus
            | Self::EvmLogScan
            | Self::ZcashTransactions
            | Self::MoneroScan => false,
        }
    }
}

wire_enum! {
    /// Zcash holds expiring outpoints, account chains hold nonces or signatures, and Monero
    /// holds key images.
    pub enum ReservationSlot {
        ZcashSends => "zcash.sends",
        EvmNonces => "evm.nonces",
        SolanaSends => "solana.sends",
        TronSends => "tron.sends",
        XrpSends => "xrp.sends",
        TonSends => "ton.sends",
        MoneroSends => "monero.sends",
        UtxoSends => "utxo.sends",
    }
}

/// Monero payloads can hold output keys, key images, and signed transactions.
#[derive(Clone, PartialEq, Eq)]
pub struct CursorBytes(Zeroizing<Vec<u8>>);

impl CursorBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub fn copied(bytes: &[u8]) -> Self {
        Self::new(bytes.to_vec())
    }

    #[cfg(feature = "test-util")]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(feature = "test-util")]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Callers must zeroize any copy they keep.
    pub fn with_bytes<R>(&self, read: impl FnOnce(&[u8]) -> R) -> R {
        read(&self.0)
    }
}

impl fmt::Debug for CursorBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CursorBytes(<redacted {} bytes>)", self.0.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CursorScope {
    Wallet,
    Address(i64),
}

impl CursorScope {
    pub const fn address_id(self) -> Option<i64> {
        match self {
            Self::Wallet => None,
            Self::Address(address_id) => Some(address_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanAdvance {
    pub scope: CursorScope,
    pub stream: ScanStream,
    pub cursor: CursorBytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldReservation {
    pub scope: CursorScope,
    pub slot: ReservationSlot,
    pub payload: CursorBytes,
}

/// Scan payloads must carry enough context to detect reorgs and rewind.
#[async_trait]
pub trait CursorStore: Send + Sync + fmt::Debug {
    /// Sees every advance made before it, unless the store dropped that advance with the
    /// rows queued before it.
    async fn load_scans(
        &self,
        scopes: &[CursorScope],
        streams: &[ScanStream],
    ) -> Result<Vec<ScanAdvance>, CoreError>;

    async fn load_reservations(
        &self,
        scopes: &[CursorScope],
        slots: &[ReservationSlot],
    ) -> Result<Vec<HeldReservation>, CoreError>;

    /// Buffered until the database transaction holding the scanned rows commits, so a crash
    /// can cost a rescan.
    async fn advance(
        &self,
        scope: CursorScope,
        stream: ScanStream,
        cursor: CursorBytes,
    ) -> Result<(), CoreError>;

    /// Durable on success. A failed write can still land, so write the old payload again. Reserve
    /// before broadcast, and stop the send if this fails.
    async fn reserve(
        &self,
        scope: CursorScope,
        slot: ReservationSlot,
        payload: CursorBytes,
    ) -> Result<(), CoreError>;

    /// [`Self::reserve`] for several rows at once, where every row lands or none does.
    async fn reserve_all(&self, reservations: Vec<HeldReservation>) -> Result<(), CoreError>;

    async fn load_scan(
        &self,
        scope: CursorScope,
        stream: ScanStream,
    ) -> Result<Option<CursorBytes>, CoreError> {
        let rows = self.load_scans(&[scope], &[stream]).await?;
        Ok(rows.into_iter().next().map(|row| row.cursor))
    }

    /// By address id. An address with nothing stored is left out.
    async fn load_address_scans(
        &self,
        address_ids: &[i64],
        stream: ScanStream,
    ) -> Result<BTreeMap<i64, CursorBytes>, CoreError> {
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let rows = self.load_scans(&scopes, &[stream]).await?;
        Ok(rows.into_iter().filter_map(|row| Some((row.scope.address_id()?, row.cursor))).collect())
    }

    async fn load_reservation(
        &self,
        scope: CursorScope,
        slot: ReservationSlot,
    ) -> Result<Option<CursorBytes>, CoreError> {
        let rows = self.load_reservations(&[scope], &[slot]).await?;
        Ok(rows.into_iter().next().map(|row| row.payload))
    }
}
