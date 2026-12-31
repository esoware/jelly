//! Scans and sends persist as separate blobs, so a scan write can't overwrite a concurrent send.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use jelly_core::{
    AssetId, BookedPayment, Clock, CursorBytes, CursorScope, CursorStore, CustomToken, Deadline,
    HeldSend, RawTx, ReservationSlot, ScanStream, SendBook, SignedTx, Token, TxId,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use solana_pubkey::Pubkey;

use crate::config::CHAIN;
use crate::cursor::SignatureCursor;
use crate::error::SolanaError;
use crate::pending::Tracked;
use crate::token::SolanaToken;

const TARGET: &str = "jelly::solana::state";
const SCAN_STREAM: ScanStream = ScanStream::SolanaSignatures;
const SCAN_VERSION: u8 = 3;
/// 0.5.0's, whose walk of the owner passed over the token accounts it came across.
const OLD_SCAN_VERSION: u8 = 2;
const SENDS_VERSION: u8 = 1;
const ARCHIVE_PAUSE: Duration = Duration::from_secs(60);

/// Agave answers `null` when one lookup in its long-term storage fails, so only an archive that
/// keeps answering it says that nobody has the transaction.
const GIVE_UP_AFTER: Duration = Duration::from_secs(180);

/// Anyone can open a token account in the owner's name, and each one costs a read per pass.
const MAX_OTHER_ACCOUNTS: usize = 32;

/// Stored in the scan blob, so the names are a disk format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TokenAccountSeen {
    Open,
    /// The slot it was first found closed at. What came in before may not be rooted yet.
    ClosedAt(u64),
}

/// The scan blob, so the field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddressState {
    version: u8,
    scan: SignatureCursor,
    #[serde(default, rename = "tokens", skip_serializing_if = "BTreeMap::is_empty")]
    token_scans: BTreeMap<String, SignatureCursor>,
    /// Tokens whose account may have received something no walk has read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    token_accounts: BTreeMap<String, TokenAccountSeen>,
    /// The token of each account of the owner's that isn't an associated one, by its address.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    other_accounts: BTreeMap<String, String>,
    #[serde(skip)]
    is_scan_dirty: bool,
}

impl Default for AddressState {
    fn default() -> Self {
        Self {
            version: SCAN_VERSION,
            scan: SignatureCursor::default(),
            token_scans: BTreeMap::new(),
            token_accounts: BTreeMap::new(),
            other_accounts: BTreeMap::new(),
            is_scan_dirty: false,
        }
    }
}

impl AddressState {
    fn encode(&self) -> CursorBytes {
        CursorBytes::new(serde_json::to_vec(self).expect("a scan cursor is plain json"))
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let stored: Self = serde_json::from_slice(bytes).ok()?;
        match stored.version {
            SCAN_VERSION => Some(stored),
            OLD_SCAN_VERSION => {
                let scan = SignatureCursor::default();
                Some(Self { version: SCAN_VERSION, scan, ..stored })
            }
            _ => None,
        }
    }

    /// Drops the walks of tokens the user removed, and reads the owner's history again without
    /// them. The SOL a transfer cost was recorded only as part of it.
    ///
    /// An added token gets its walk before any of its rows go out, so removing it after a pass cut
    /// short still brings that SOL back.
    fn cover(&mut self, custom: &[CustomToken]) {
        let walked = self.token_scans.len();
        self.token_scans.retain(|key, _| match AssetId::parse_key(key) {
            Some(AssetId::Token(Token::Custom(token))) => custom.contains(&token),
            Some(AssetId::Native(_) | AssetId::Token(Token::Listed(_))) | None => true,
        });
        if self.token_scans.len() < walked {
            self.token_accounts.retain(|key, _| self.token_scans.contains_key(key));
            self.scan = SignatureCursor::default();
            self.is_scan_dirty = true;
        }
        for token in custom {
            if let Entry::Vacant(free) =
                self.token_scans.entry(AssetId::Token((*token).into()).key())
            {
                free.insert(SignatureCursor::default());
                self.is_scan_dirty = true;
            }
        }
    }

    /// Whether a token's account has history left to read. The owner signs whatever leaves such an
    /// account, so one that neither has a walk nor came up in the owner's never held anything.
    fn is_token_unread(&self, token: SolanaToken) -> bool {
        let key = token.asset().key();
        match self.token_scans.get(&key) {
            Some(scan) => !scan.is_complete(),
            None => self.token_accounts.contains_key(&key),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendsWire<P> {
    version: u8,
    pending: Vec<P>,
}

impl BookedPayment for Tracked {
    const SLOT: ReservationSlot = ReservationSlot::SolanaSends;

    fn encode(sent: &[(&Self, &SignedTx)]) -> CursorBytes {
        let pending = sent.iter().map(|&(payment, _)| payment).collect();
        let wire = SendsWire { version: SENDS_VERSION, pending };
        CursorBytes::new(serde_json::to_vec(&wire).expect("sends in flight are plain json"))
    }

    fn decode(address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        let wire: SendsWire<Self> =
            serde_json::from_slice(payload).map_err(|error| error.to_string())?;
        if wire.version != SENDS_VERSION {
            return Err(format!("version {} is not supported", wire.version));
        }
        let signed = |payment: Self| {
            if payment.address_id != address_id {
                return Err(String::from("it was not sent from this address"));
            }
            let raw = payment.raw_bytes().ok_or("its bytes are not base64")?;
            let txid = TxId::new(CHAIN, &payment.signature);
            Ok((payment, SignedTx { raw: RawTx::from_bytes(raw), txid }))
        };
        wire.pending.into_iter().map(signed).collect()
    }
}

#[derive(Debug)]
pub(crate) struct States {
    pub(crate) sends: SendBook<Tracked>,
    cursors: Arc<dyn CursorStore>,
    custom: Vec<CustomToken>,
    addresses: Mutex<BTreeMap<i64, AddressState>>,
    archive_paused_until: Mutex<Option<Deadline>>,
    /// Where the next pass starts to read balances.
    pub(crate) balances_asked: AtomicUsize,
    /// Where the next pass starts to list.
    first_listed: Mutex<Option<String>>,
    read_through: Mutex<BTreeSet<String>>,
    /// When to give up a transaction an archive listed and then answered `null` for.
    missing: Mutex<BTreeMap<String, Deadline>>,
    /// The last tip's slot, and when it was first read.
    pub(crate) last_tip: Mutex<Option<(u64, u64)>>,
    /// The last read, not the highest ever, so one wrong answer blocks sends only until the next.
    block_height: AtomicU64,
    built: Mutex<BTreeMap<Vec<u8>, u64>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>, custom: Vec<CustomToken>) -> Self {
        Self {
            sends: SendBook::new(Arc::clone(&cursors)),
            cursors,
            custom,
            addresses: Mutex::new(BTreeMap::new()),
            archive_paused_until: Mutex::new(None),
            balances_asked: AtomicUsize::new(0),
            first_listed: Mutex::new(None),
            read_through: Mutex::default(),
            missing: Mutex::default(),
            last_tip: Mutex::default(),
            block_height: AtomicU64::new(0),
            built: Mutex::default(),
        }
    }

    pub(crate) fn block_height(&self) -> u64 {
        self.block_height.load(Ordering::Relaxed)
    }

    pub(crate) fn set_block_height(&self, block_height: u64) {
        self.block_height.store(block_height, Ordering::Relaxed);
    }

    /// The network runs one signature once, so a second payment in the same bytes is never made.
    pub(crate) fn claim_message(&self, message: &[u8], expiry_height: u64) -> bool {
        if self.sends.all().iter().any(|held| held.payment.is_signed_message(message)) {
            return false;
        }
        let block_height = self.block_height();
        let mut built = self.built.lock();
        built.retain(|_, expiry_height| *expiry_height >= block_height);
        match built.entry(message.to_vec()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(free) => {
                free.insert(expiry_height);
                true
            }
        }
    }

    /// A send past its last valid height is in the balance already or never will be.
    pub(crate) fn in_flight(&self, address_id: i64) -> Vec<Tracked> {
        let block_height = self.block_height();
        let sent = self.sends.at(address_id).into_iter().filter(HeldSend::is_sent);
        sent.map(|held| held.payment).filter(|sent| sent.expiry_height >= block_height).collect()
    }

    pub(crate) fn can_ask_archive(&self, clock: &dyn Clock) -> bool {
        self.archive_paused_until.lock().is_none_or(|until| until.is_expired(clock))
    }

    pub(crate) fn pause_archive(&self, clock: &dyn Clock) {
        *self.archive_paused_until.lock() = Some(clock.deadline_in(ARCHIVE_PAUSE));
    }

    /// For a transaction an archive just answered `null` for.
    pub(crate) fn is_gone(&self, signature: &str, clock: &dyn Clock) -> bool {
        let mut missing = self.missing.lock();
        let give_up_at =
            missing.entry(signature.to_owned()).or_insert_with(|| clock.deadline_in(GIVE_UP_AFTER));
        give_up_at.is_expired(clock)
    }

    pub(crate) fn first_listed(&self) -> Option<String> {
        self.first_listed.lock().clone()
    }

    pub(crate) fn set_first_listed(&self, account: Option<&str>) {
        *self.first_listed.lock() = account.map(str::to_owned);
    }

    pub(crate) fn take_read_through(&self) -> BTreeSet<String> {
        mem::take(&mut *self.read_through.lock())
    }

    pub(crate) fn set_read_through(&self, accounts: BTreeSet<String>) {
        *self.read_through.lock() = accounts;
    }

    /// Reloads every scan cursor, so history whose events were dropped is walked again.
    pub(crate) async fn load(&self, address_ids: &[i64]) -> Result<(), SolanaError> {
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let scans =
            self.cursors.load_scans(&scopes, &[SCAN_STREAM]).await.map_err(SolanaError::Cursor)?;
        let stored: BTreeMap<CursorScope, CursorBytes> =
            scans.into_iter().map(|row| (row.scope, row.cursor)).collect();
        let mut addresses = self.addresses.lock();
        for (&address_id, scope) in address_ids.iter().zip(&scopes) {
            let mut state = AddressState::default();
            if let Some(cursor) = stored.get(scope) {
                if let Some(read) = cursor.with_bytes(AddressState::decode) {
                    state = read;
                } else {
                    tracing::warn!(
                        target: TARGET,
                        address_id,
                        "the stored solana scan cursor is outdated or unreadable; this address is \
                         scanned again"
                    );
                }
            }
            state.cover(&self.custom);
            addresses.insert(address_id, state);
        }
        Ok(())
    }

    pub(crate) fn scan(&self, address_id: i64, token: Option<SolanaToken>) -> SignatureCursor {
        let addresses = self.addresses.lock();
        let Some(state) = addresses.get(&address_id) else { return SignatureCursor::default() };
        match token {
            None => state.scan.clone(),
            Some(token) => state.token_scans.get(&token.asset().key()).cloned().unwrap_or_default(),
        }
    }

    /// An unchanged one is left alone, so a quiet pass writes nothing.
    pub(crate) fn set_scan(
        &self,
        address_id: i64,
        token: Option<SolanaToken>,
        scan: SignatureCursor,
    ) {
        let mut addresses = self.addresses.lock();
        let state = addresses.entry(address_id).or_default();
        match token {
            None if state.scan == scan => return,
            None => state.scan = scan,
            Some(token) => {
                let key = token.asset().key();
                let held = state.token_scans.get(&key);
                // A walk that never began must not leave one that reads as unfinished.
                if held.map_or_else(|| scan == SignatureCursor::default(), |held| *held == scan) {
                    return;
                }
                state.token_scans.insert(key, scan);
            }
        }
        state.is_scan_dirty = true;
    }

    pub(crate) fn token_account(
        &self,
        address_id: i64,
        token: AssetId,
    ) -> Option<TokenAccountSeen> {
        self.addresses.lock().get(&address_id)?.token_accounts.get(&token.key()).copied()
    }

    pub(crate) fn set_token_account(
        &self,
        address_id: i64,
        token: AssetId,
        seen: Option<TokenAccountSeen>,
    ) {
        let mut addresses = self.addresses.lock();
        let state = addresses.entry(address_id).or_default();
        state.is_scan_dirty = true;
        match seen {
            Some(seen) => state.token_accounts.insert(token.key(), seen),
            None => state.token_accounts.remove(&token.key()),
        };
    }

    pub(crate) fn add_other_account(&self, address_id: i64, token: SolanaToken, account: &str) {
        let mut addresses = self.addresses.lock();
        let state = addresses.entry(address_id).or_default();
        if state.other_accounts.len() < MAX_OTHER_ACCOUNTS {
            state.is_scan_dirty = true;
            state.other_accounts.insert(account.to_owned(), token.asset().key());
        }
    }

    pub(crate) fn other_accounts(&self, address_id: i64, tokens: &[SolanaToken]) -> Vec<Pubkey> {
        let addresses = self.addresses.lock();
        let Some(state) = addresses.get(&address_id) else { return Vec::new() };
        let is_carried = |key: &str| {
            let asset = AssetId::parse_key(key);
            tokens.iter().any(|token| Some(token.asset()) == asset)
        };
        let others = state.other_accounts.iter().filter(|(_, key)| is_carried(key));
        others.filter_map(|(account, _)| account.parse().ok()).collect()
    }

    pub(crate) fn is_token_unread(&self, address_id: i64, token: SolanaToken) -> bool {
        let addresses = self.addresses.lock();
        addresses.get(&address_id).is_none_or(|state| state.is_token_unread(token))
    }

    pub(crate) fn is_complete(&self, address_id: i64, tokens: &[SolanaToken]) -> bool {
        let addresses = self.addresses.lock();
        addresses.get(&address_id).is_some_and(|state| {
            state.scan.is_complete() && !tokens.iter().any(|token| state.is_token_unread(*token))
        })
    }

    pub(crate) fn retain(&self, watched: &[i64]) {
        self.sends.retain(watched);
        self.addresses.lock().retain(|id, _| watched.contains(id));
    }

    pub(crate) async fn persist_dirty(&self) -> Result<(), SolanaError> {
        let dirty: Vec<_> = self
            .addresses
            .lock()
            .iter()
            .filter(|(_, state)| state.is_scan_dirty)
            .map(|(id, _)| *id)
            .collect();
        for address_id in dirty {
            self.persist_scan(address_id).await?;
        }
        Ok(())
    }

    /// Durable only when the transaction carrying this pass's rows commits, not on return.
    pub(crate) async fn persist_scan(&self, address_id: i64) -> Result<(), SolanaError> {
        let Some(cursor) = self.addresses.lock().get(&address_id).map(AddressState::encode) else {
            return Ok(());
        };
        self.cursors
            .advance(CursorScope::Address(address_id), SCAN_STREAM, cursor)
            .await
            .map_err(SolanaError::Cursor)?;
        // Only a pass changes a scan, and it waits for this write.
        if let Some(state) = self.addresses.lock().get_mut(&address_id) {
            state.is_scan_dirty = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;

    use async_trait::async_trait;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use jelly_core::{
        CoreError, HeldReservation, ScanAdvance, SendStage, test_util::MemoryCursorStore,
    };
    use tokio::sync::Mutex as AsyncMutex;

    use super::*;
    use crate::fixtures::{listed_tokens, tracked, usdc};

    #[derive(Debug, Default)]
    struct GatedStore {
        stored: MemoryCursorStore,
        writes: AsyncMutex<()>,
    }

    #[async_trait]
    impl CursorStore for GatedStore {
        async fn load_scans(
            &self,
            scopes: &[CursorScope],
            streams: &[ScanStream],
        ) -> Result<Vec<ScanAdvance>, CoreError> {
            self.stored.load_scans(scopes, streams).await
        }

        async fn load_reservations(
            &self,
            scopes: &[CursorScope],
            slots: &[ReservationSlot],
        ) -> Result<Vec<HeldReservation>, CoreError> {
            self.stored.load_reservations(scopes, slots).await
        }

        async fn advance(
            &self,
            scope: CursorScope,
            stream: ScanStream,
            cursor: CursorBytes,
        ) -> Result<(), CoreError> {
            let _writing = self.writes.lock().await;
            self.stored.advance(scope, stream, cursor).await
        }

        async fn reserve(
            &self,
            scope: CursorScope,
            slot: ReservationSlot,
            payload: CursorBytes,
        ) -> Result<(), CoreError> {
            let _writing = self.writes.lock().await;
            self.stored.reserve(scope, slot, payload).await
        }

        async fn reserve_all(&self, reservations: Vec<HeldReservation>) -> Result<(), CoreError> {
            let _writing = self.writes.lock().await;
            self.stored.reserve_all(reservations).await
        }
    }

    #[tokio::test]
    async fn a_canceled_scan_write_is_retried_without_another_cursor_change() {
        let store = Arc::new(GatedStore::default());
        let states = States::new(Arc::<GatedStore>::clone(&store), Vec::new());
        states.set_scan(
            7,
            None,
            SignatureCursor { newest: Some("latest".to_owned()), ..SignatureCursor::default() },
        );
        let blocked = store.writes.lock().await;
        tokio::select! {
            biased;
            result = states.persist_scan(7) => panic!("the store is blocked: {result:?}"),
            () = ready(()) => {}
        }
        assert_eq!(store.stored.advance_count(), 0);
        drop(blocked);
        states.persist_dirty().await.unwrap();
        assert_eq!(store.stored.advance_count(), 1);
        states.persist_dirty().await.unwrap();
        assert_eq!(store.stored.advance_count(), 1, "a quiet pass adds no write");
        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.unwrap();
        assert_eq!(fresh.scan(7, None).newest.as_deref(), Some("latest"));
    }

    fn states() -> (States, Arc<MemoryCursorStore>) {
        let store = Arc::new(MemoryCursorStore::new());
        (States::new(Arc::<MemoryCursorStore>::clone(&store), Vec::new()), store)
    }

    #[tokio::test]
    async fn a_scan_a_token_walk_and_a_send_round_trip_through_the_store() {
        let usdc = usdc();
        let (states, store) = states();
        states.load(&[7]).await.expect("a first load");
        states.set_scan(
            7,
            None,
            SignatureCursor {
                newest: Some(String::from("sig")),
                is_backfill_complete: true,
                ..SignatureCursor::default()
            },
        );
        states.set_scan(
            7,
            Some(usdc),
            SignatureCursor { newest: Some(String::from("token")), ..SignatureCursor::default() },
        );
        let send = tracked("one", 7);
        let raw = RawTx::from_bytes(send.raw_bytes().unwrap());
        let signed = SignedTx { raw, txid: TxId::new(CHAIN, "one") };
        states.sends.adopt(vec![7], send.clone(), signed.clone()).await.unwrap();
        states.persist_scan(7).await.expect("progress is recorded");
        assert_eq!(store.reserve_count(), 1);
        assert_eq!(store.advance_count(), 1);

        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.expect("a load");
        fresh.sends.load(&[7]).await.expect("the send is read");
        assert_eq!(fresh.scan(7, None).newest.as_deref(), Some("sig"));
        assert_eq!(fresh.scan(7, Some(usdc)).newest.as_deref(), Some("token"));
        assert!(
            !fresh.is_complete(7, &listed_tokens()),
            "a token account's history is still unread"
        );
        let stage = SendStage::Sent(signed);
        assert_eq!(fresh.sends.all(), [HeldSend { payment: send, stage }]);
    }

    #[test]
    fn a_scan_blob_with_no_token_walks_still_reads() {
        let state =
            AddressState::decode(br#"{"version":3,"scan":{"newest":"a","backfillComplete":true}}"#)
                .expect("a sparse current blob");
        assert_eq!(state.scan.newest.as_deref(), Some("a"));
        assert!(state.token_scans.is_empty());
    }

    #[tokio::test]
    async fn a_scan_0_5_0_stored_keeps_its_token_walks_and_reads_the_owners_again() {
        let key = usdc().asset().key();
        let stored = format!(
            r#"{{"version":2,"scan":{{"newest":"a","throughSlot":9,"backfillComplete":true}},
                "tokens":{{"{key}":{{"newest":"b","throughSlot":9,"backfillComplete":true}}}},
                "tokenAccounts":{{"{key}":{{"closedAt":5}}}}}}"#
        );
        let (states, store) = states();
        let stored = CursorBytes::new(stored.into_bytes());
        store.advance(CursorScope::Address(7), SCAN_STREAM, stored).await.unwrap();
        states.load(&[7]).await.unwrap();
        assert_eq!(states.scan(7, None), SignatureCursor::default());
        let scan = states.scan(7, Some(usdc()));
        assert_eq!((scan.newest.as_deref(), scan.is_complete()), (Some("b"), true));
        let seen = states.token_account(7, usdc().asset());
        assert_eq!(seen, Some(TokenAccountSeen::ClosedAt(5)));

        states.set_scan(7, None, scan.clone());
        states.persist_scan(7).await.unwrap();
        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.unwrap();
        assert_eq!(fresh.scan(7, None), scan, "what is written back is no longer 0.5.0's");
    }

    #[test]
    fn only_so_many_other_token_accounts_are_followed() {
        let (states, _) = states();
        for _ in 0..2 {
            for index in 0..=MAX_OTHER_ACCOUNTS {
                let account = Pubkey::new_from_array([u8::try_from(index).unwrap(); 32]);
                states.add_other_account(7, usdc(), &account.to_string());
            }
        }
        assert_eq!(states.other_accounts(7, &listed_tokens()).len(), MAX_OTHER_ACCOUNTS);
        assert!(states.other_accounts(7, &[]).is_empty(), "its token isn't carried");
    }

    #[test]
    fn a_token_the_owners_walk_never_came_across_is_complete_unread() {
        let (states, _) = states();
        let complete = SignatureCursor { is_backfill_complete: true, ..SignatureCursor::default() };
        states.set_scan(7, None, complete);
        assert!(states.is_complete(7, &[usdc()]));
        states.set_token_account(7, usdc().asset(), Some(TokenAccountSeen::ClosedAt(1)));
        assert!(!states.is_complete(7, &[usdc()]), "the walk came across it");
    }

    #[test]
    fn a_token_walk_that_never_began_is_not_kept_as_an_unfinished_one() {
        let (states, _) = states();
        states.set_scan(7, Some(usdc()), SignatureCursor::default());
        assert!(!states.is_token_unread(7, usdc()));
    }

    #[tokio::test]
    async fn a_removed_token_takes_its_walk_along_and_starts_the_owners_over() {
        let mint = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
        let added = CustomToken::new(CHAIN, mint, 5).unwrap();
        let key = AssetId::Token(added.into()).key();
        let complete = SignatureCursor {
            newest: Some(String::from("latest")),
            is_backfill_complete: true,
            ..SignatureCursor::default()
        };
        let (states, store) = states();
        states.set_scan(7, None, complete.clone());
        states.set_scan(7, Some(usdc()), complete.clone());
        let walk = (key.clone(), complete.clone());
        states.addresses.lock().get_mut(&7).unwrap().token_scans.extend([walk]);
        states.persist_scan(7).await.unwrap();

        let rescaled = CustomToken::new(CHAIN, mint, 6).unwrap();
        for (custom, is_kept) in [(vec![added], true), (Vec::new(), false), (vec![rescaled], false)]
        {
            let fresh = States::new(Arc::<MemoryCursorStore>::clone(&store), custom);
            fresh.load(&[7]).await.unwrap();
            assert_eq!(fresh.scan(7, None) == complete, is_kept);
            assert_eq!(fresh.addresses.lock()[&7].token_scans.contains_key(&key), is_kept);
            assert_eq!(fresh.scan(7, Some(usdc())), complete, "another token's walk stands");
        }
    }

    #[tokio::test]
    async fn persisting_an_address_that_is_not_held_writes_nothing() {
        let (states, store) = states();
        states.persist_scan(7).await.expect("nothing to write");
        assert!(store.is_empty());
    }

    /// As 0.5.0 stored it.
    const STORED_SEND: &str = r#"{"version":1,"pending":[{"signature":"aa","addressId":7,
        "payer":"payer","asset":{"kind":"native","value":"solana"},"amount":1000,
        "recipient":"peer","expiryHeight":330,"chargeLamports":5000,"raw":"AQID",
        "sent":true}]}"#;

    #[tokio::test]
    async fn a_stored_send_is_read_and_a_damaged_one_blocks_every_send() {
        for (bytes, is_read) in [
            (STORED_SEND.to_owned(), true),
            (STORED_SEND.replace("AQID", "AQ*D"), false),
            (STORED_SEND.replace(r#""addressId":7"#, r#""addressId":8"#), false),
            (STORED_SEND.replace(r#""version":1"#, r#""version":99"#), false),
            (r#"{"version":1,"pending":[{}]}"#.to_owned(), false),
            ("not json".to_owned(), false),
        ] {
            let (states, store) = states();
            let stored = CursorBytes::copied(bytes.as_bytes());
            let scope = CursorScope::Address(7);
            store.reserve(scope, ReservationSlot::SolanaSends, stored).await.unwrap();
            assert_eq!(states.sends.load(&[7]).await.is_ok(), is_read, "{bytes}");
            assert_eq!(states.sends.ensure_readable().is_ok(), is_read, "{bytes}");
            let held = states.sends.all();
            assert_eq!(held.len(), usize::from(is_read), "{bytes}");
            assert!(held.iter().all(|send| send.payment == tracked("aa", 7)), "{held:?}");
        }
    }

    #[test]
    fn a_send_knows_the_message_it_signed() {
        let raw = [&[1u8][..], &[0; 64], b"the message"].concat();
        let send = Tracked { raw: BASE64.encode(&raw), ..tracked("one", 7) };
        assert!(send.is_signed_message(b"the message"));
        assert!(!send.is_signed_message(b"another message"));
    }
}
