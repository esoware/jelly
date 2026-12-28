//! Scans and sends persist as separate blobs, so a scan write can't overwrite a concurrent
//! send. Only send writes take the async mutex, since scan writes are already single-flight.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use jelly_core::{
    AssetId, Clock, CoreError, CursorBytes, CursorScope, CursorStore, CustomToken, Deadline,
    EndpointLabel, ReservationSlot, ScanStream, Token,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use crate::cursor::SignatureCursor;
use crate::error::SolanaError;
use crate::pending::{BLOCKHASH_BLOCKS, Tracked};
use crate::token::SolanaToken;

const TARGET: &str = "jelly::solana::state";
const SCAN_STREAM: ScanStream = ScanStream::SolanaSignatures;
const SENDS_SLOT: ReservationSlot = ReservationSlot::SolanaSends;
const SCAN_VERSION: u8 = 3;
/// 0.5.0's, which walked an owner without looking for token accounts besides the associated ones.
const OWNER_ONLY_SCAN_VERSION: u8 = 2;
const SENDS_VERSION: u8 = 1;
const ARCHIVE_PAUSE: Duration = Duration::from_secs(60);

/// Agave answers `null` for a transaction one lookup in its long-term storage failed to find, so only
/// this many, spread over some minutes, say that nobody keeps it.
const NULLS_TO_GIVE_UP: u8 = 3;
const NULL_RECHECK: Duration = Duration::from_secs(60);

/// Anyone can open a token account in the owner's name, and each one costs a read per pass.
const MAX_OTHER_ACCOUNTS: usize = 32;

/// Far more than an honest node trails by. A right expiry lowered under one would call a send dead
/// that can still land.
const TIP_LAG_BLOCKS: u64 = 1_500;

/// Stored in the scan blob, so the names are a disk format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TokenAccountSeen {
    Open,
    /// The slot it was first found closed at. What came in before may not be rooted yet.
    ClosedAt(u64),
}

/// Stored as the scan blob, so the names are a disk format. The keys are asset keys, except those of
/// `others`, which are addresses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Scans {
    #[serde(rename = "scan")]
    owner: SignatureCursor,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tokens: BTreeMap<String, SignatureCursor>,
    /// Tokens whose account may have received something no walk has read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    token_accounts: BTreeMap<String, TokenAccountSeen>,
    /// Tokens the wallet has carried since the owner's walk began. The instruction that opens an
    /// associated account names the owner, so one this walk doesn't come across never existed.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    covered: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    others: BTreeMap<String, OtherAccount>,
}

/// A token account of the owner's that isn't the associated one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtherAccount {
    token: String,
    scan: SignatureCursor,
}

/// One account whose signatures are walked for an address.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Walked<'a> {
    Owner,
    Associated(SolanaToken),
    Other(&'a str),
}

impl Scans {
    /// Drops the walks of tokens the user removed, and reads the owner's history again without
    /// them. The SOL a transfer cost was recorded only as part of it.
    ///
    /// An added token gets its walk before any of its rows go out, so removing it after a pass cut
    /// short still brings that SOL back.
    fn cover(&mut self, custom: &[CustomToken]) {
        let is_carried = |key: &str| match AssetId::parse_key(key) {
            Some(AssetId::Token(Token::Custom(token))) => custom.contains(&token),
            Some(AssetId::Native(_) | AssetId::Token(Token::Listed(_))) | None => true,
        };
        let walked = self.tokens.len();
        self.tokens.retain(|key, _| is_carried(key));
        self.others.retain(|_, other| is_carried(&other.token));
        if self.tokens.len() < walked {
            self.token_accounts.retain(|key, _| self.tokens.contains_key(key));
            self.owner = SignatureCursor::default();
        }
        for token in custom {
            self.tokens.entry(AssetId::Token((*token).into()).key()).or_default();
        }
    }

    fn of(&self, walked: Walked<'_>) -> SignatureCursor {
        match walked {
            Walked::Owner => self.owner.clone(),
            Walked::Associated(token) => {
                self.tokens.get(&token.asset().key()).cloned().unwrap_or_default()
            }
            Walked::Other(account) => self
                .others
                .get(account)
                .map_or_else(SignatureCursor::default, |other| other.scan.clone()),
        }
    }

    /// Whether nothing suggests that the token's associated account ever existed.
    fn is_unopened(&self, token: SolanaToken) -> bool {
        let key = token.asset().key();
        self.covered.contains(&key)
            && !self.token_accounts.contains_key(&key)
            && self.tokens.get(&key).is_none_or(|scan| *scan == SignatureCursor::default())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AddressState {
    scans: Scans,
    pending: Vec<Tracked>,
    /// Signatures whose first attempt is out.
    first_attempts: BTreeSet<String>,
    is_scan_dirty: bool,
    is_sends_dirty: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct ScanWire {
    version: u8,
    #[serde(flatten)]
    scans: Scans,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendsWire {
    version: u8,
    pending: Vec<Tracked>,
}

impl ScanWire {
    fn decode(bytes: &[u8]) -> Option<Scans> {
        let Self { version, scans } = serde_json::from_slice(bytes).ok()?;
        match version {
            SCAN_VERSION => Some(scans),
            OWNER_ONLY_SCAN_VERSION => Some(Scans { owner: SignatureCursor::default(), ..scans }),
            _ => None,
        }
    }
}

impl SendsWire {
    /// Writes only sends handed to an endpoint, since an unbroadcast build means nothing after a
    /// restart. `sending` is written as sent before memory marks it.
    fn encode(pending: &[Tracked], sending: Option<&str>) -> Vec<u8> {
        let pending = pending
            .iter()
            .filter(|entry| entry.is_sent || Some(entry.signature.as_str()) == sending)
            .map(|entry| Tracked { is_sent: true, ..entry.clone() })
            .collect();
        let wire = Self { version: SENDS_VERSION, pending };
        serde_json::to_vec(&wire).expect("sends in flight are plain json")
    }

    fn decode(bytes: &[u8]) -> Option<Vec<Tracked>> {
        let wire: Self = serde_json::from_slice(bytes).ok()?;
        (wire.version == SENDS_VERSION).then_some(wire.pending)
    }
}

#[derive(Debug)]
pub(crate) struct States {
    cursors: Arc<dyn CursorStore>,
    custom: Vec<CustomToken>,
    addresses: Mutex<BTreeMap<i64, AddressState>>,
    /// Held from composing the send blob through writing it, so writes can't land out of order.
    write: AsyncMutex<()>,
    is_blocked: AtomicBool,
    archive_paused_until: Mutex<Option<Deadline>>,
    /// Transactions an archive listed and then answered `null` for, and those it didn't know as a
    /// page's anchor, how often, and when to ask again.
    nulls: Mutex<BTreeMap<String, (u8, Deadline)>>,
    /// Signatures an endpoint may have, kept once their sends are settled.
    handed_out: Mutex<BTreeSet<String>>,
    /// The last read, not the highest ever, so one wrong answer blocks sends only until the next.
    block_height: AtomicU64,
    built: Mutex<BTreeMap<Vec<u8>, u64>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>, custom: Vec<CustomToken>) -> Self {
        Self {
            cursors,
            custom,
            addresses: Mutex::new(BTreeMap::new()),
            write: AsyncMutex::new(()),
            is_blocked: AtomicBool::new(false),
            archive_paused_until: Mutex::new(None),
            nulls: Mutex::default(),
            handed_out: Mutex::default(),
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

    pub(crate) fn date_sends(&self, block_height: u64, now_secs: i64) {
        for state in self.addresses.lock().values_mut() {
            for held in &mut state.pending {
                let before = held.closes_secs;
                held.date(block_height, now_secs);
                state.is_sends_dirty |= held.is_sent && held.closes_secs != before;
            }
        }
    }

    /// No blockhash outlives the tip by more, so a later expiry was made up by the node that gave it.
    /// Only for a send whose window is long closed, since the tip can come from a node that stopped,
    /// and a send under a lowered expiry is called dead while it can still land.
    pub(crate) fn cap_expiries(&self, block_height: u64, now_secs: i64) {
        let latest = block_height.saturating_add(BLOCKHASH_BLOCKS + TIP_LAG_BLOCKS);
        for state in self.addresses.lock().values_mut() {
            for held in &mut state.pending {
                if held.expiry_height > latest && held.is_long_closed(now_secs) {
                    held.expiry_height = latest;
                    state.is_sends_dirty |= held.is_sent;
                }
            }
        }
    }

    /// The network runs one signature once, so a second payment in the same bytes is never made.
    pub(crate) fn claim_message(&self, message: &[u8], expiry_height: u64) -> bool {
        let is_tracked = self
            .addresses
            .lock()
            .values()
            .any(|state| state.pending.iter().any(|held| held.is_signed_message(message)));
        if is_tracked {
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
        self.addresses
            .lock()
            .get(&address_id)
            .into_iter()
            .flat_map(|state| &state.pending)
            .filter(|held| held.is_sent && held.expiry_height >= block_height)
            .cloned()
            .collect()
    }

    pub(crate) fn can_ask_archive(&self, clock: &dyn Clock) -> bool {
        self.archive_paused_until.lock().is_none_or(|until| until.is_expired(clock))
    }

    pub(crate) fn pause_archive(&self, clock: &dyn Clock) {
        *self.archive_paused_until.lock() = Some(clock.deadline_in(ARCHIVE_PAUSE));
    }

    pub(crate) fn can_ask_for(&self, signature: &str, clock: &dyn Clock) -> bool {
        self.nulls
            .lock()
            .get(signature)
            .is_none_or(|(_, ask_again_at)| ask_again_at.is_expired(clock))
    }

    /// Whether the last of these nulls says that nobody keeps the transaction.
    pub(crate) fn is_null_final(&self, signature: &str, clock: &dyn Clock) -> bool {
        let mut nulls = self.nulls.lock();
        let count = nulls.get(signature).map_or(1, |(count, _)| count + 1);
        if count >= NULLS_TO_GIVE_UP {
            nulls.remove(signature);
            return true;
        }
        nulls.insert(signature.to_owned(), (count, clock.deadline_in(NULL_RECHECK)));
        false
    }

    pub(crate) fn ensure_readable(&self) -> Result<(), SolanaError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(unreadable_sends());
        }
        Ok(())
    }

    /// Reloads every scan cursor, so history whose events were dropped is walked again. Sends
    /// load only for addresses not already held, keeping the ones in memory.
    pub(crate) async fn load(&self, address_ids: &[i64]) -> Result<(), SolanaError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let missing: Vec<CursorScope> = {
            let addresses = self.addresses.lock();
            address_ids
                .iter()
                .copied()
                .filter(|id| !addresses.contains_key(id))
                .map(CursorScope::Address)
                .collect()
        };
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let scans =
            self.cursors.load_scans(&scopes, &[SCAN_STREAM]).await.map_err(SolanaError::Cursor)?;
        let sends = self
            .cursors
            .load_reservations(&missing, &[SENDS_SLOT])
            .await
            .map_err(SolanaError::Cursor)?;
        let mut loaded = BTreeMap::new();
        for &address_id in address_ids {
            let scope = CursorScope::Address(address_id);
            let mut state = AddressState::default();
            if let Some(row) = scans.iter().find(|row| row.scope == scope) {
                if let Some(scans) = row.cursor.with_bytes(ScanWire::decode) {
                    state.scans = scans;
                } else {
                    tracing::warn!(
                        target: TARGET,
                        address_id,
                        "the stored solana scan cursor is outdated or unreadable; this address is \
                         scanned again"
                    );
                }
            }
            let stored = state.scans.clone();
            state.scans.cover(&self.custom);
            state.is_scan_dirty = state.scans != stored;
            if let Some(row) = sends.iter().find(|row| row.scope == scope) {
                if let Some(pending) = row.payload.with_bytes(SendsWire::decode).filter(|entries| {
                    entries.iter().all(|entry| entry.address_id == address_id && entry.is_sent)
                }) {
                    let signatures = pending.iter().map(|entry| entry.signature.clone());
                    self.handed_out.lock().extend(signatures);
                    state.pending = pending;
                } else {
                    self.is_blocked.store(true, Ordering::Release);
                    return Err(unreadable_sends());
                }
            }
            loaded.insert(address_id, state);
        }
        let mut addresses = self.addresses.lock();
        for (address_id, state) in loaded {
            match addresses.entry(address_id) {
                Entry::Occupied(mut held) => {
                    let current = held.get_mut();
                    current.scans = state.scans;
                    current.is_scan_dirty = state.is_scan_dirty;
                }
                Entry::Vacant(free) => {
                    free.insert(state);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn scan(&self, address_id: i64, walked: Walked<'_>) -> SignatureCursor {
        let addresses = self.addresses.lock();
        addresses
            .get(&address_id)
            .map_or_else(SignatureCursor::default, |state| state.scans.of(walked))
    }

    fn edit_scans(&self, address_id: i64, edit: impl FnOnce(&mut Scans)) {
        let mut addresses = self.addresses.lock();
        let state = addresses.entry(address_id).or_default();
        let before = state.scans.clone();
        edit(&mut state.scans);
        state.is_scan_dirty |= state.scans != before;
    }

    pub(crate) fn set_scan(&self, address_id: i64, walked: Walked<'_>, scan: SignatureCursor) {
        self.edit_scans(address_id, |scans| match walked {
            Walked::Owner => scans.owner = scan,
            Walked::Associated(token) => {
                scans.tokens.insert(token.asset().key(), scan);
            }
            Walked::Other(account) => {
                if let Some(other) = scans.others.get_mut(account) {
                    other.scan = scan;
                }
            }
        });
    }

    pub(crate) fn token_account(
        &self,
        address_id: i64,
        token: AssetId,
    ) -> Option<TokenAccountSeen> {
        self.addresses.lock().get(&address_id)?.scans.token_accounts.get(&token.key()).copied()
    }

    pub(crate) fn set_token_account(
        &self,
        address_id: i64,
        token: AssetId,
        seen: Option<TokenAccountSeen>,
    ) {
        self.edit_scans(address_id, |scans| {
            match seen {
                Some(seen) => scans.token_accounts.insert(token.key(), seen),
                None => scans.token_accounts.remove(&token.key()),
            };
        });
    }

    /// Before each walk, since a token whose mint couldn't be read misses the ones it isn't in.
    pub(crate) fn set_carried(&self, address_id: i64, tokens: &[SolanaToken]) {
        self.edit_scans(address_id, |scans| {
            let mut carried = tokens.iter().map(|token| token.asset().key()).collect();
            if scans.owner == SignatureCursor::default() {
                scans.covered = carried;
            } else {
                scans.covered.retain(|key| carried.remove(key));
            }
        });
    }

    /// For an owner's transaction nobody keeps, which may have opened any of the accounts.
    pub(crate) fn uncover(&self, address_id: i64) {
        self.edit_scans(address_id, |scans| scans.covered.clear());
    }

    pub(crate) fn has_unread(&self, address_id: i64, token: SolanaToken) -> bool {
        self.addresses.lock().get(&address_id).is_none_or(|state| {
            let scans = &state.scans;
            scans.token_accounts.contains_key(&token.asset().key())
                || !(scans.is_unopened(token) || scans.of(Walked::Associated(token)).is_complete())
        })
    }

    /// Answers whether the account is new.
    pub(crate) fn add_other_account(
        &self,
        address_id: i64,
        token: SolanaToken,
        account: String,
    ) -> bool {
        let mut is_new = false;
        self.edit_scans(address_id, |scans| {
            is_new =
                scans.others.len() < MAX_OTHER_ACCOUNTS && !scans.others.contains_key(&account);
            if is_new {
                let token = token.asset().key();
                scans
                    .others
                    .insert(account, OtherAccount { token, scan: SignatureCursor::default() });
            }
        });
        is_new
    }

    pub(crate) fn other_accounts(
        &self,
        address_id: i64,
        tokens: &[SolanaToken],
    ) -> Vec<(SolanaToken, String)> {
        let addresses = self.addresses.lock();
        let others = addresses.get(&address_id).into_iter().flat_map(|state| &state.scans.others);
        others
            .filter_map(|(account, other)| {
                let token = tokens.iter().find(|token| token.asset().key() == other.token)?;
                Some((*token, account.clone()))
            })
            .collect()
    }

    pub(crate) fn is_complete(&self, address_id: i64, tokens: &[SolanaToken]) -> bool {
        self.addresses.lock().get(&address_id).is_some_and(|state| {
            let scans = &state.scans;
            let mut others = scans.others.values();
            scans.owner.is_complete()
                && tokens.iter().all(|token| {
                    scans.is_unopened(*token) || scans.of(Walked::Associated(*token)).is_complete()
                })
                && others.all(|other| other.scan.is_complete())
        })
    }

    /// Skips a send whose first attempt is still out, since a resend would make that attempt's
    /// refusal meaningless.
    pub(crate) fn pending(&self) -> Vec<Tracked> {
        self.addresses
            .lock()
            .values()
            .flat_map(|state| {
                state
                    .pending
                    .iter()
                    .filter(|held| !state.first_attempts.contains(&held.signature))
                    .cloned()
            })
            .collect()
    }

    pub(crate) fn is_followed(&self, signature: &str) -> bool {
        let addresses = self.addresses.lock();
        let mut pending = addresses.values().flat_map(|state| &state.pending);
        pending.any(|held| held.signature == signature && held.is_sent)
    }

    pub(crate) fn pending_count(&self) -> usize {
        self.addresses.lock().values().map(|state| state.pending.len()).sum()
    }

    /// Keeps an earlier entry's sent mark, so re-signing never undoes a durable record.
    pub(crate) fn track(&self, mut entry: Tracked) {
        let mut addresses = self.addresses.lock();
        let state = addresses.entry(entry.address_id).or_default();
        entry.is_sent |=
            state.pending.iter().any(|held| held.signature == entry.signature && held.is_sent);
        state.is_sends_dirty |= entry.is_sent;
        state.pending.retain(|held| held.signature != entry.signature);
        state.pending.push(entry);
    }

    /// Marks memory only after the write succeeds, so a send whose record failed is never
    /// resent. The mark lands before the write lock drops, so no later blob leaves it out.
    pub(crate) async fn mark_sent(&self, signature: &str) -> Result<(), SolanaError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let composed = self
            .addresses
            .lock()
            .iter()
            .find(|(_, state)| state.pending.iter().any(|held| held.signature == signature))
            .map(|(id, state)| (*id, SendsWire::encode(&state.pending, Some(signature))));
        let (address_id, bytes) = composed.ok_or(SolanaError::Untracked)?;
        self.cursors
            .reserve(CursorScope::Address(address_id), SENDS_SLOT, CursorBytes::new(bytes))
            .await
            .map_err(SolanaError::Cursor)?;
        self.handed_out.lock().insert(signature.to_owned());
        if let Some(state) = self.addresses.lock().get_mut(&address_id) {
            for held in &mut state.pending {
                if held.signature == signature {
                    held.is_sent = true;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn first_attempt(&self, signature: &str) -> FirstAttempt<'_> {
        let mut addresses = self.addresses.lock();
        let followed = addresses.iter_mut().find_map(|(id, state)| {
            let is_already_sent =
                state.pending.iter().find(|held| held.signature == signature)?.is_sent;
            Some((*id, is_already_sent, state))
        });
        let (address_id, is_first) = match followed {
            None => (None, false),
            Some((address_id, is_already_sent, state)) => {
                state.first_attempts.insert(signature.to_owned());
                (Some(address_id), !is_already_sent)
            }
        };
        FirstAttempt { states: self, signature: signature.to_owned(), address_id, is_first }
    }

    /// A refusal speaks only for its own attempt, so a send that may have left another way
    /// stays followed.
    fn forget_refused(&self, attempt: &FirstAttempt<'_>) -> Option<Tracked> {
        let address_id = attempt.address_id.filter(|_| attempt.is_first)?;
        let mut addresses = self.addresses.lock();
        let state = addresses.get_mut(&address_id)?;
        let index = state.pending.iter().position(|held| held.signature == attempt.signature)?;
        state.is_sends_dirty = true;
        Some(state.pending.remove(index))
    }

    /// A send whose removal can't be written stays followed, because the stored one would be
    /// resent after a restart.
    pub(crate) async fn drop_refused(
        &self,
        attempt: &FirstAttempt<'_>,
    ) -> Result<bool, SolanaError> {
        let Some(refused) = self.forget_refused(attempt) else { return Ok(false) };
        if let Err(error) = self.persist_sends(refused.address_id).await {
            self.track(refused);
            return Err(error);
        }
        self.handed_out.lock().remove(&attempt.signature);
        Ok(true)
    }

    pub(crate) fn can_have_left(&self, attempt: &FirstAttempt<'_>) -> bool {
        if attempt.address_id.is_none() && self.is_blocked.load(Ordering::Acquire) {
            return true;
        }
        self.handed_out.lock().contains(&attempt.signature)
    }

    pub(crate) fn set_had_by(&self, signature: &str, endpoint: EndpointLabel) {
        let mut addresses = self.addresses.lock();
        let mut pending = addresses.values_mut().flat_map(|state| &mut state.pending);
        if let Some(held) = pending.find(|held| held.signature == signature)
            && !held.had_by.contains(&endpoint)
        {
            held.had_by.push(endpoint);
        }
    }

    /// Stores before forgetting, because a refused write can mean that the last row of the send was
    /// lost, and only a send still followed is reported again.
    pub(crate) async fn finish(&self, signature: &str) -> Result<(), SolanaError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let composed = self.addresses.lock().iter().find_map(|(id, state)| {
            let mut left = state.pending.clone();
            left.retain(|held| held.signature != signature);
            (left.len() < state.pending.len()).then(|| (*id, SendsWire::encode(&left, None)))
        });
        let Some((address_id, bytes)) = composed else { return Ok(()) };
        self.cursors
            .reserve(CursorScope::Address(address_id), SENDS_SLOT, CursorBytes::new(bytes))
            .await
            .map_err(SolanaError::Cursor)?;
        if let Some(state) = self.addresses.lock().get_mut(&address_id) {
            state.pending.retain(|held| held.signature != signature);
        }
        Ok(())
    }

    /// Marks nothing dirty, since an unsent build was never persisted.
    pub(crate) fn forget_unsent(&self, is_abandoned: impl Fn(&Tracked) -> bool) {
        for state in self.addresses.lock().values_mut() {
            state.pending.retain(|held| held.is_sent || !is_abandoned(held));
        }
    }

    pub(crate) fn retain(&self, watched: &[i64]) {
        self.addresses.lock().retain(|id, _| watched.contains(id));
    }

    pub(crate) async fn persist_dirty(&self) -> Result<(), SolanaError> {
        let dirty: Vec<_> = self
            .addresses
            .lock()
            .iter()
            .filter(|(_, state)| state.is_scan_dirty || state.is_sends_dirty)
            .map(|(id, state)| (*id, state.is_scan_dirty, state.is_sends_dirty))
            .collect();
        for (address_id, is_scan_dirty, is_sends_dirty) in dirty {
            if is_scan_dirty {
                self.persist_scan(address_id).await?;
            }
            if is_sends_dirty {
                self.persist_sends(address_id).await?;
            }
        }
        Ok(())
    }

    /// Durable only when the transaction carrying this pass's rows commits, not on return.
    pub(crate) async fn persist_scan(&self, address_id: i64) -> Result<(), SolanaError> {
        let Some(snapshot) = self
            .addresses
            .lock()
            .get(&address_id)
            .map(|state| ScanWire { version: SCAN_VERSION, scans: state.scans.clone() })
        else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(&snapshot).expect("a scan cursor is plain json");
        self.cursors
            .advance(CursorScope::Address(address_id), SCAN_STREAM, CursorBytes::new(bytes))
            .await
            .map_err(SolanaError::Cursor)?;
        if let Some(state) = self.addresses.lock().get_mut(&address_id)
            && state.scans == snapshot.scans
        {
            state.is_scan_dirty = false;
        }
        Ok(())
    }

    /// Durable on return, so a broadcast may follow.
    pub(crate) async fn persist_sends(&self, address_id: i64) -> Result<(), SolanaError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let Some(snapshot) =
            self.addresses.lock().get(&address_id).map(|state| state.pending.clone())
        else {
            return Ok(());
        };
        let bytes = SendsWire::encode(&snapshot, None);
        self.cursors
            .reserve(CursorScope::Address(address_id), SENDS_SLOT, CursorBytes::new(bytes))
            .await
            .map_err(SolanaError::Cursor)?;
        if let Some(state) = self.addresses.lock().get_mut(&address_id)
            && state.pending == snapshot
        {
            state.is_sends_dirty = false;
        }
        Ok(())
    }
}

const fn unreadable_sends() -> SolanaError {
    SolanaError::Cursor(CoreError::internal_without_source(
        "stored solana reservations are unreadable",
    ))
}

/// The engine never starts one while another is out for the same signature.
#[derive(Debug)]
pub(crate) struct FirstAttempt<'a> {
    states: &'a States,
    signature: String,
    address_id: Option<i64>,
    is_first: bool,
}

impl Drop for FirstAttempt<'_> {
    fn drop(&mut self) {
        let Some(address_id) = self.address_id else { return };
        if let Some(state) = self.states.addresses.lock().get_mut(&address_id) {
            state.first_attempts.remove(&self.signature);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;

    use async_trait::async_trait;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use jelly_core::{HeldReservation, ScanAdvance, TokenId, test_util::MemoryCursorStore};

    use super::*;
    use crate::config::CHAIN;
    use crate::fixtures::{listed, listed_tokens, marker, tracked, usdc};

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
            Walked::Owner,
            SignatureCursor { newest: Some(marker("latest")), ..SignatureCursor::default() },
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
        assert_eq!(fresh.scan(7, Walked::Owner).newest, Some(marker("latest")));
    }

    #[tokio::test]
    async fn a_canceled_settlement_write_keeps_the_send_followed_until_a_retry_lands() {
        let store = Arc::new(GatedStore::default());
        let states = States::new(Arc::<GatedStore>::clone(&store), Vec::new());
        states.track(Tracked { is_sent: true, ..tracked("settled", 7) });
        states.persist_sends(7).await.unwrap();
        let blocked = store.writes.lock().await;
        tokio::select! {
            biased;
            result = states.finish("settled") => panic!("the store is blocked: {result:?}"),
            () = ready(()) => {}
        }
        assert_eq!(store.stored.reserve_count(), 1);
        assert_eq!(states.pending_count(), 1);
        drop(blocked);
        states.finish("settled").await.unwrap();
        assert_eq!(store.stored.reserve_count(), 2);
        assert_eq!(states.pending_count(), 0);
        states.persist_dirty().await.unwrap();
        assert_eq!(store.stored.reserve_count(), 2);
        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.unwrap();
        assert_eq!(fresh.pending_count(), 0);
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
            Walked::Owner,
            SignatureCursor {
                newest: Some(marker("sig")),
                is_backfill_complete: true,
                ..SignatureCursor::default()
            },
        );
        states.set_scan(
            7,
            Walked::Associated(usdc),
            SignatureCursor { newest: Some(marker("token")), ..SignatureCursor::default() },
        );
        states.track(Tracked { is_sent: true, ..tracked("one", 7) });
        states.persist_scan(7).await.expect("progress is recorded");
        states.persist_sends(7).await.expect("the send is recorded");
        assert_eq!(store.reserve_count(), 1);
        assert_eq!(store.advance_count(), 1);

        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.expect("a load");
        assert_eq!(fresh.scan(7, Walked::Owner).newest, Some(marker("sig")));
        assert_eq!(fresh.scan(7, Walked::Associated(usdc)).newest, Some(marker("token")));
        assert!(
            !fresh.is_complete(7, &listed_tokens()),
            "a token account's history is still unread"
        );
        assert_eq!(fresh.pending().len(), 1);
        assert_eq!(fresh.pending_count(), 1);
    }

    #[test]
    fn a_scan_blob_with_no_token_walks_still_reads() {
        let scans =
            ScanWire::decode(br#"{"version":3,"scan":{"newest":"a","backfillComplete":true}}"#)
                .expect("a sparse current blob");
        assert_eq!(scans.owner.newest, Some(marker("a")));
        assert!(scans.tokens.is_empty());
    }

    #[tokio::test]
    async fn a_scan_0_5_0_stored_keeps_its_token_walks_and_starts_the_owners_over() {
        let key = AssetId::Token(TokenId::UsdcSpl.into()).key();
        let stored = format!(
            r#"{{"version":2,"scan":{{"newest":"a","throughSlot":9,"backfillComplete":true}},
                "tokens":{{"{key}":{{"newest":"b","throughSlot":9,"backfillComplete":true}}}},
                "tokenAccounts":{{"{key}":{{"closedAt":5}}}}}}"#
        );
        let (states, store) = states();
        let stored = CursorBytes::new(stored.into_bytes());
        store.advance(CursorScope::Address(7), SCAN_STREAM, stored).await.unwrap();
        states.load(&[7]).await.unwrap();
        assert_eq!(states.scan(7, Walked::Owner), SignatureCursor::default());
        assert_eq!(states.scan(7, Walked::Associated(usdc())).newest, Some(marker("b")));
        let seen = states.token_account(7, usdc().asset());
        assert_eq!(seen, Some(TokenAccountSeen::ClosedAt(5)));
    }

    #[test]
    fn a_token_is_complete_unread_only_if_the_owners_whole_walk_looked_out_for_it() {
        let (states, _) = states();
        let (usdc, paxg) = (usdc(), listed(TokenId::PaxgSpl));
        states.set_carried(7, &[usdc]);
        let complete = SignatureCursor {
            newest: Some(marker("latest")),
            is_backfill_complete: true,
            ..SignatureCursor::default()
        };
        assert!(!states.is_complete(7, &[usdc]), "the owner's walk may still find it");
        states.set_scan(7, Walked::Owner, complete);
        assert!(states.is_complete(7, &[usdc]));
        assert!(!states.has_unread(7, usdc));

        states.set_carried(7, &[usdc, paxg]);
        assert!(!states.is_complete(7, &[usdc, paxg]), "it was added after the walk");
        assert!(states.has_unread(7, paxg));

        states.set_token_account(7, usdc.asset(), Some(TokenAccountSeen::ClosedAt(1)));
        assert!(!states.is_complete(7, &[usdc]), "the walk came across it");
        states.set_token_account(7, usdc.asset(), None);
        states.set_carried(7, &[]);
        assert!(states.has_unread(7, usdc), "a pass went by without it");
    }

    #[test]
    fn only_so_many_other_token_accounts_are_followed() {
        let (states, _) = states();
        for index in 0..=MAX_OTHER_ACCOUNTS {
            let is_new = states.add_other_account(7, usdc(), format!("account{index:02}"));
            assert_eq!(is_new, index < MAX_OTHER_ACCOUNTS, "{index}");
        }
        assert!(!states.add_other_account(7, usdc(), String::from("account00")));
        assert_eq!(states.other_accounts(7, &listed_tokens()).len(), MAX_OTHER_ACCOUNTS);
        assert!(states.other_accounts(7, &[]).is_empty(), "its token isn't carried");
    }

    #[tokio::test]
    async fn a_token_walk_missing_from_the_stored_scan_starts_fresh_and_holds_back_completion() {
        let (states, store) = states();
        let complete = SignatureCursor {
            newest: Some(marker("latest")),
            is_backfill_complete: true,
            ..SignatureCursor::default()
        };
        states.set_scan(7, Walked::Owner, complete.clone());
        for token in
            listed_tokens().iter().copied().filter(|token| *token != listed(TokenId::PaxgSpl))
        {
            states.set_scan(7, Walked::Associated(token), complete.clone());
        }
        states.persist_scan(7).await.unwrap();
        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.unwrap();
        assert_eq!(fresh.scan(7, Walked::Owner), complete);
        assert!(!fresh.is_complete(7, &listed_tokens()));
        let paxg = listed(TokenId::PaxgSpl);
        assert_eq!(fresh.scan(7, Walked::Associated(paxg)), SignatureCursor::default());
        fresh.set_scan(7, Walked::Associated(paxg), complete);
        assert!(fresh.is_complete(7, &listed_tokens()));
    }

    #[tokio::test]
    async fn a_removed_token_takes_its_walk_along_and_starts_the_owners_over() {
        let mint = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
        let added = CustomToken::new(CHAIN, mint, 5).unwrap();
        let key = AssetId::Token(added.into()).key();
        let complete = SignatureCursor {
            newest: Some(marker("latest")),
            is_backfill_complete: true,
            ..SignatureCursor::default()
        };
        let (states, store) = states();
        states.set_scan(7, Walked::Owner, complete.clone());
        states.set_scan(7, Walked::Associated(usdc()), complete.clone());
        let walk = (key.clone(), complete.clone());
        states.addresses.lock().get_mut(&7).unwrap().scans.tokens.extend([walk]);
        states.persist_scan(7).await.unwrap();

        let rescaled = CustomToken::new(CHAIN, mint, 6).unwrap();
        for (custom, is_kept) in [(vec![added], true), (Vec::new(), false), (vec![rescaled], false)]
        {
            let fresh = States::new(Arc::<MemoryCursorStore>::clone(&store), custom);
            fresh.load(&[7]).await.unwrap();
            assert_eq!(fresh.scan(7, Walked::Owner) == complete, is_kept);
            assert_eq!(fresh.addresses.lock()[&7].scans.tokens.contains_key(&key), is_kept);
            assert_eq!(
                fresh.scan(7, Walked::Associated(usdc())),
                complete,
                "another token's walk stands"
            );
        }
    }

    #[tokio::test]
    async fn a_build_that_was_never_sent_is_not_written_out() {
        let (states, store) = states();
        states.load(&[7]).await.expect("a load");
        states.track(tracked("unsent", 7));
        states.persist_sends(7).await.expect("the send blob is written");

        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.expect("a load");
        assert_eq!(fresh.pending_count(), 0);
    }

    #[tokio::test]
    async fn an_abandoned_build_is_forgotten_by_its_message_without_a_write() {
        let mut raw = vec![1u8];
        raw.extend([0u8; 64]);
        raw.extend_from_slice(b"the message");
        let encoded = BASE64.encode(&raw);

        let (states, store) = states();
        states.track(Tracked { raw: encoded.clone(), ..tracked("unsent", 7) });
        states.forget_unsent(|held| held.is_signed_message(b"another message"));
        assert_eq!(states.pending_count(), 1);
        states.forget_unsent(|held| held.is_signed_message(b"the message"));
        assert_eq!(states.pending_count(), 0);
        states.persist_dirty().await.unwrap();
        assert_eq!(store.reserve_count(), 0, "an unsent build was never written");

        states.track(Tracked { raw: encoded, is_sent: true, ..tracked("sent", 7) });
        states.forget_unsent(|held| held.is_signed_message(b"the message"));
        assert_eq!(states.pending_count(), 1, "a sent transaction stays");
    }

    /// As 0.5.0 stored it.
    #[tokio::test]
    async fn a_send_stored_without_a_time_counts_from_when_it_was_first_seen_closed() {
        const NOW: i64 = 1_800_000_000;
        let stored =
            serde_json::to_string(&Tracked { is_sent: true, ..tracked("old", 7) }).unwrap();
        assert!(!stored.contains("closesSecs"), "{stored}");
        let read = || serde_json::from_str::<Tracked>(&stored).expect("it still reads");
        let expiry_height = read().expiry_height;
        for (block_height, closes_secs) in [(expiry_height, NOW + 300), (expiry_height + 1, NOW)] {
            let store = Arc::new(MemoryCursorStore::new());
            let open = async || {
                let cursors = Arc::<MemoryCursorStore>::clone(&store);
                let states = States::new(cursors, Vec::new());
                states.load(&[7]).await.unwrap();
                states
            };
            let states = open().await;
            states.track(read());
            states.date_sends(block_height, NOW);
            states.persist_dirty().await.unwrap();

            let states = open().await;
            states.date_sends(expiry_height + 9_000, NOW + 100);
            let [held] = states.pending().try_into().expect("one send");
            assert_eq!(held.closes_secs, Some(closes_secs), "a restart does not start it over");
            assert!(!held.is_long_closed(closes_secs + 3_599));
            assert!(held.is_long_closed(closes_secs + 3_600));

            states.date_sends(expiry_height + 9_000, NOW - 86_400);
            let [held] = states.pending().try_into().expect("one send");
            assert_eq!(held.closes_secs, Some(NOW - 86_400 + 300), "the clock was set back a day");
        }
    }

    #[tokio::test]
    async fn unreadable_reservations_block_repeated_loads_and_every_send_write() {
        for bytes in [
            b"not json".as_slice(),
            br#"{"version":99,"pending":[]}"#,
            br#"{"version":1,"pending":[{}]}"#,
        ] {
            let store = Arc::new(MemoryCursorStore::new());
            store
                .reserve(CursorScope::Address(7), SENDS_SLOT, CursorBytes::copied(bytes))
                .await
                .unwrap();
            let states = States::new(Arc::<MemoryCursorStore>::clone(&store), Vec::new());
            let (first, second) = tokio::join!(states.load(&[1, 7]), states.load(&[1, 7]));
            assert!(first.is_err());
            assert!(second.is_err());
            assert!(states.addresses.lock().is_empty());
            states.retain(&[]);
            states.track(tracked("new", 7));
            assert!(states.ensure_readable().is_err());
            states.mark_sent("new").await.unwrap_err();
            assert!(states.persist_sends(7).await.is_err());
            assert!(states.load(&[7]).await.is_err());
            assert!(
                store
                    .load_reservation(CursorScope::Address(7), SENDS_SLOT)
                    .await
                    .unwrap()
                    .unwrap()
                    .with_bytes(|stored| stored == bytes)
            );
            assert_eq!(store.reserve_count(), 1);
        }
    }

    #[tokio::test]
    async fn an_unreadable_scan_preserves_the_current_reservations() {
        let (states, store) = states();
        states.load(&[7]).await.unwrap();
        states.track(Tracked { is_sent: true, ..tracked("held", 7) });
        states.persist_sends(7).await.unwrap();
        store
            .advance(CursorScope::Address(7), SCAN_STREAM, CursorBytes::copied(b"not json"))
            .await
            .unwrap();
        states.load(&[7]).await.unwrap();
        assert_eq!(states.pending_count(), 1);
        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.unwrap();
        assert_eq!(fresh.scan(7, Walked::Owner), SignatureCursor::default());
        assert_eq!(fresh.pending_count(), 1);
        assert!(fresh.pending().iter().all(|entry| entry.is_sent));
    }

    #[tokio::test]
    async fn a_send_is_marked_sent_forgotten_and_found_by_signature() {
        let (states, store) = states();
        states.track(tracked("one", 7));
        states.track(tracked("two", 9));
        assert_eq!(states.pending_count(), 2);
        states.mark_sent("one").await.expect("the send is recorded");
        assert!(states.pending().iter().any(|entry| entry.signature == "one" && entry.is_sent));
        assert!(matches!(states.mark_sent("missing").await, Err(SolanaError::Untracked)));
        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.expect("a load");
        assert!(fresh.pending().iter().all(|entry| entry.signature == "one" && entry.is_sent));
        assert_eq!(fresh.pending_count(), 1);

        states.finish("one").await.unwrap();
        states.finish("one").await.expect("it is already gone");
        assert_eq!(states.pending_count(), 1);
    }

    #[tokio::test]
    async fn a_refusal_forgets_only_a_send_no_other_attempt_could_have_forwarded() {
        let (states, _) = states();
        let released = |attempt: &FirstAttempt<'_>| {
            states.forget_refused(attempt).map(|refused| refused.address_id)
        };
        states.track(tracked("first", 7));
        let first = states.first_attempt("first");
        states.mark_sent("first").await.unwrap();
        assert!(states.pending().is_empty(), "a pass leaves a send alone while it is out");
        assert_eq!(released(&first), Some(7));
        drop(first);

        states.track(Tracked { is_sent: true, ..tracked("retry", 7) });
        let retry = states.first_attempt("retry");
        assert_eq!(released(&retry), None, "the earlier attempt may have landed");
        drop(retry);

        assert_eq!(states.pending().len(), 1, "the kept send is a pass's to follow again");
    }

    #[tokio::test]
    async fn tracking_the_same_signature_twice_keeps_one_entry() {
        let (states, _) = states();
        states.track(tracked("one", 7));
        states.track(Tracked { is_sent: true, ..tracked("one", 7) });
        assert_eq!(states.pending_count(), 1);
        assert!(states.pending().iter().all(|entry| entry.is_sent));
    }

    #[tokio::test]
    async fn resigning_a_sent_signature_preserves_its_durable_tracking() {
        let (states, store) = states();
        states.track(tracked("one", 7));
        states.mark_sent("one").await.unwrap();
        let before = States::new(Arc::<MemoryCursorStore>::clone(&store), Vec::new());
        before.load(&[7]).await.unwrap();
        assert_eq!(before.pending(), vec![Tracked { is_sent: true, ..tracked("one", 7) }]);

        states.track(tracked("one", 7));
        states.persist_dirty().await.unwrap();

        let fresh = States::new(store, Vec::new());
        fresh.load(&[7]).await.unwrap();
        assert_eq!(
            fresh.pending(),
            vec![Tracked { is_sent: true, ..tracked("one", 7) }],
            "signing identical bytes again must not erase an already-sent reservation"
        );
    }

    #[tokio::test]
    async fn persisting_an_address_that_is_not_held_writes_nothing() {
        let (states, store) = states();
        states.persist_scan(7).await.expect("nothing to write");
        states.persist_sends(7).await.expect("nothing to write");
        assert!(store.is_empty());
    }
}
