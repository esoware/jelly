use jelly_core::{Amount, Clock, CursorBytes, CustomToken, Token};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tonlib_core::types::TonAddress;

use crate::client::{Account, Position};
use crate::error::TonError;
use crate::history::{JettonWallet, Returns};

const SCAN_VERSION: u8 = 3;

pub(crate) fn serialize_address<S: Serializer>(
    address: &TonAddress,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&address.to_hex())
}

pub(crate) fn deserialize_address<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<TonAddress, D::Error> {
    let text = String::deserialize(deserializer)?;
    TonAddress::from_hex_str(&text).map_err(|_| D::Error::custom("an address does not parse"))
}

/// The next endpoint can answer from an earlier block.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Seen {
    tip: u64,
    lt: u64,
    utime: u32,
    /// False when a slow clock cut the time, maybe to before the transaction.
    #[serde(default)]
    is_utime_whole: bool,
}

impl Seen {
    /// An earlier block with the same last transaction is as good, and a deleted account has no
    /// last transaction in a later one. A lower block with a later time proves this one false.
    pub(crate) const fn is_newer_than(self, tip: u64, lt: u64, utime: u32) -> bool {
        tip < self.tip && lt < self.lt && utime <= self.utime
    }

    pub(crate) fn can_follow(self, tip: u64, account: &Account, clock: &dyn Clock) -> bool {
        let lt = account.last_transaction_id.lt;
        account.is_timely(clock) && !self.is_newer_than(tip, lt, account.sync_utime)
    }

    /// A block without `account`'s last transaction is older than the first one seen with it, so
    /// that one stays once its time is whole.
    fn followed_by(self, tip: u64, account: &Account, clock: &dyn Clock) -> Self {
        let lt = account.last_transaction_id.lt;
        if lt == self.lt && self.is_utime_whole {
            return self;
        }
        let utime = account.seen_utime(clock);
        Self { is_utime_whole: utime == account.sync_utime, ..self.advanced_to(tip, lt, utime) }
    }

    fn advanced_to(self, tip: u64, lt: u64, utime: u32) -> Self {
        if utime > self.utime {
            Self { tip, lt, utime, ..self }
        } else {
            Self { tip: tip.max(self.tip), lt, ..self }
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Walk {
    latest_lt: u64,
    head_lt: u64,
    stop_lt: u64,
    next: Option<Position>,
    /// The time of the row above `next`.
    next_utime: Option<u32>,
    /// When a node last named `head_lt` as the newest, or 0 if no send was waiting for that.
    #[serde(default)]
    head_utime: u32,
    /// Oldest first.
    #[serde(default)]
    gaps: Vec<Gap>,
}

/// Starts at a page no endpoint could serve. Newer history doesn't wait for it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Gap {
    next: Position,
    next_utime: Option<u32>,
    stop_lt: u64,
}

impl Walk {
    pub(crate) fn begin(&mut self, head: &Position, floor: Option<u64>) {
        if self.next.is_some() {
            return;
        }
        self.stop_lt = floor.map_or(self.latest_lt, |floor| self.latest_lt.min(floor));
        self.head_lt = head.lt;
        if self.head_lt > self.stop_lt {
            self.next = Some(head.clone());
            self.next_utime = None;
        }
    }

    pub(crate) fn unread(&self) -> Option<(Position, u64)> {
        let gap = self.gaps.last().map(|gap| (&gap.next, gap.stop_lt));
        self.next
            .as_ref()
            .map(|next| (next, self.stop_lt))
            .or(gap)
            .map(|(next, stop_lt)| (next.clone(), stop_lt))
    }

    pub(crate) fn mark_read(&mut self, previous: Position, utime: u32) {
        if self.next.is_some() {
            if previous.lt <= self.stop_lt {
                self.latest_lt = self.head_lt;
                self.next = None;
                self.gaps.retain(|gap| gap.stop_lt < self.stop_lt);
            } else {
                self.next = Some(previous);
                self.next_utime = Some(utime);
            }
        } else if let Some(gap) = self.gaps.last_mut() {
            if previous.lt <= gap.stop_lt {
                self.gaps.pop();
            } else {
                gap.next = previous;
                gap.next_utime = Some(utime);
            }
        }
    }

    pub(crate) fn pass_over(&mut self, head: &Position, floor: Option<u64>) -> bool {
        if head.lt == self.head_lt {
            return false;
        }
        // A head no row was read under can be one the account never had.
        let Some(next) =
            self.next.take_if(|next| head.lt > self.head_lt || next.lt == self.head_lt)
        else {
            return false;
        };
        if next.lt < self.head_lt {
            let next_utime = self.next_utime;
            self.gaps.push(Gap { next, next_utime, stop_lt: self.stop_lt });
            self.latest_lt = self.head_lt;
        }
        self.begin(head, floor);
        true
    }

    pub(crate) const fn mark_head(&mut self, head_lt: u64, utime: u32) {
        if self.head_lt == head_lt {
            self.head_utime = utime;
        }
    }

    fn has_read_past(&self, lt: u64, utime: u32) -> bool {
        self.head_utime > utime
            && self.next.as_ref().is_none_or(|next| next.lt <= lt)
            && self.gaps.iter().all(|gap| gap.next.lt <= lt)
    }

    pub(crate) fn unread_below(&self, head_lt: u64) -> Option<u64> {
        let is_read = self.next.is_none() && self.latest_lt >= head_lt;
        is_read.then(|| self.gaps.last().map_or(0, |gap| gap.next.lt))
    }

    pub(crate) fn gap_utime(&self) -> Option<u32> {
        self.gaps.last()?.next_utime
    }

    const fn has_begun(&self) -> bool {
        self.head_lt > 0
    }

    pub(crate) const fn is_at(&self, head_lt: u64) -> bool {
        self.next.is_none() && self.latest_lt >= head_lt && self.gaps.is_empty()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JettonCursor {
    pub(crate) token: Token,
    #[serde(serialize_with = "serialize_address", deserialize_with = "deserialize_address")]
    pub(crate) wallet: TonAddress,
    is_confirmed: bool,
    balance: Amount,
    balance_lt: u64,
    #[serde(default)]
    balance_tip: u64,
    #[serde(default)]
    balance_utime: u32,
    #[serde(default)]
    is_balance_utime_whole: bool,
    walk: Walk,
}

impl JettonCursor {
    fn at(token: Token, wallet: TonAddress, answered: Option<Amount>) -> Self {
        Self {
            token,
            wallet,
            is_confirmed: answered.is_some(),
            balance: answered.unwrap_or(Amount::ZERO),
            balance_lt: 0,
            balance_tip: 0,
            balance_utime: 0,
            is_balance_utime_whole: false,
            walk: Walk::default(),
        }
    }

    pub(crate) fn jetton_wallet(&self) -> JettonWallet {
        JettonWallet { token: self.token, address: self.wallet.clone() }
    }

    /// A master the user added can name any wallet as its own, even one of another jetton, so the
    /// wallet has to name it back.
    pub(crate) const fn is_recognized(&self) -> bool {
        match self.token {
            Token::Listed(_) => true,
            Token::Custom(_) => self.is_confirmed,
        }
    }

    pub(crate) const fn balance(&self) -> Amount {
        self.balance
    }

    pub(crate) const fn is_confirmed_at(&self, head_lt: u64) -> bool {
        self.is_confirmed && self.balance_lt == head_lt
    }

    pub(crate) const fn is_empty_at(&self, head_lt: u64) -> bool {
        self.balance.is_zero() && self.balance_lt == head_lt
    }

    pub(crate) const fn seen(&self) -> Seen {
        Seen {
            tip: self.balance_tip,
            lt: self.balance_lt,
            utime: self.balance_utime,
            is_utime_whole: self.is_balance_utime_whole,
        }
    }

    /// `before` is what [`Self::seen`] was before the balance was read, which moves `balance_lt`.
    pub(crate) fn mark_seen(
        &mut self,
        before: Seen,
        tip: u64,
        account: &Account,
        clock: &dyn Clock,
    ) {
        let Seen { tip, utime, is_utime_whole, .. } = before.followed_by(tip, account, clock);
        self.balance_tip = tip;
        self.balance_utime = utime;
        self.is_balance_utime_whole = is_utime_whole;
    }

    const fn confirm(&mut self, balance: Amount, head_lt: u64) {
        self.is_confirmed = true;
        self.balance = balance;
        self.balance_lt = head_lt;
    }

    pub(crate) const fn empty(&mut self, head_lt: u64) {
        self.balance = Amount::ZERO;
        self.balance_lt = head_lt;
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Stream {
    Wallet,
    Jetton(usize),
}

/// Stored per address, so the field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cursor {
    version: u8,
    #[serde(default)]
    seen: Seen,
    wallet: Walk,
    pub(crate) jettons: Vec<JettonCursor>,
    pub(crate) returns: Returns,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            version: SCAN_VERSION,
            seen: Seen::default(),
            wallet: Walk::default(),
            jettons: Vec::new(),
            returns: Returns::default(),
        }
    }
}

impl Cursor {
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, TonError> {
        let cursor: Self = serde_json::from_slice(bytes)
            .map_err(|_| TonError::Internal("stored ton history is unreadable"))?;
        if cursor.version != SCAN_VERSION {
            return Err(TonError::Internal("stored ton history has an unsupported format"));
        }
        Ok(cursor)
    }

    pub(crate) fn encode(&self) -> CursorBytes {
        CursorBytes::new(serde_json::to_vec(self).expect("a cursor serializes"))
    }

    /// Drops the tokens the user removed, and reads the whole history again without them. The
    /// Gram that carried a jetton was recorded only as part of its transfer.
    pub(crate) fn keep(&mut self, custom: &[CustomToken]) {
        let mut has_hidden_gram = false;
        self.jettons.retain(|jetton| {
            let is_kept = match jetton.token {
                Token::Listed(_) => true,
                Token::Custom(token) => custom.contains(&token),
            };
            has_hidden_gram |= !is_kept && jetton.is_recognized();
            is_kept
        });
        if has_hidden_gram {
            self.start_over();
        }
    }

    pub(crate) const fn seen(&self) -> Seen {
        self.seen
    }

    pub(crate) const fn is_ahead_of(&self, tip: u64, account: &Account) -> bool {
        self.seen.is_newer_than(tip, account.last_transaction_id.lt, account.sync_utime)
    }

    pub(crate) fn mark_seen(&mut self, tip: u64, account: &Account, clock: &dyn Clock) {
        self.seen = self.seen.followed_by(tip, account, clock);
    }

    /// Starts over when a walk began at a head that a node made up, since the logical time of an
    /// account only grows. A deleted account has none.
    pub(crate) fn drop_false_head(&mut self, stream: Stream, head_lt: u64) {
        if (1..self.walk_mut(stream).head_lt).contains(&head_lt) {
            self.start_over();
        }
    }

    pub(crate) fn has_wallet(&self, token: Token, wallet: &TonAddress) -> bool {
        self.jettons.iter().any(|jetton| jetton.token == token && jetton.wallet == *wallet)
    }

    /// Reads the whole history again when it was begun without this jetton. `answered` is the
    /// balance of a wallet that named the jetton back.
    pub(crate) fn learn(&mut self, token: Token, wallet: TonAddress, answered: Option<Amount>) {
        self.jettons.retain(|jetton| jetton.token != token);
        let jetton = JettonCursor::at(token, wallet, answered);
        if jetton.is_recognized() && self.wallet.has_begun() {
            self.start_over();
        }
        self.jettons.push(jetton);
    }

    /// Reads the whole history again when it was begun without this jetton.
    pub(crate) fn confirm(&mut self, index: usize, balance: Amount, head_lt: u64) {
        let was_recognized = self.jettons[index].is_recognized();
        self.jettons[index].confirm(balance, head_lt);
        if !was_recognized && self.wallet.has_begun() {
            self.start_over();
        }
    }

    /// The wallet walk recognizes a jetton transfer only by its jetton wallet, and a bounce
    /// rewrites the send another walk reported, so every walk starts over together.
    fn start_over(&mut self) {
        self.wallet = Walk::default();
        self.returns = Returns::default();
        for jetton in &mut self.jettons {
            jetton.walk = Walk::default();
        }
    }

    pub(crate) fn drop_final_sends(&mut self) {
        let Self { returns, jettons, .. } = self;
        returns.drop_jetton_sends(|token, lt, last_return_utime| {
            jettons
                .iter()
                .find(|jetton| jetton.token == token)
                .is_none_or(|jetton| jetton.walk.has_read_past(lt, last_return_utime))
        });
    }

    pub(crate) fn jetton_wallets(&self) -> Vec<JettonWallet> {
        self.jettons
            .iter()
            .filter(|jetton| jetton.is_recognized())
            .map(JettonCursor::jetton_wallet)
            .collect()
    }

    pub(crate) fn walk_mut(&mut self, stream: Stream) -> &mut Walk {
        match stream {
            Stream::Wallet => &mut self.wallet,
            Stream::Jetton(index) => &mut self.jettons[index].walk,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use jelly_core::{ChainId, TokenId};
    use proptest::prelude::*;
    use proptest::sample::Index;
    use proptest::test_runner::RngSeed;
    use serde_json::{Value, json};

    use super::*;

    const PROPERTY_SEED: u64 = 20_261_021;

    #[test]
    fn a_cursor_round_trips_and_one_of_another_or_no_version_is_refused() {
        let bytes = Cursor::default().encode().with_bytes(<[u8]>::to_vec);
        let mut wire: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(serde_json::to_vec(&Cursor::decode(&bytes).unwrap()).unwrap(), bytes);
        wire["version"] = json!(SCAN_VERSION + 1);
        Cursor::decode(&serde_json::to_vec(&wire).unwrap()).unwrap_err();
        wire.as_object_mut().unwrap().remove("version");
        Cursor::decode(&serde_json::to_vec(&wire).unwrap()).unwrap_err();
    }

    #[test]
    fn the_addresses_in_a_stored_cursor_keep_their_spelling() {
        let walk = r#"{"latest_lt":7,"head_lt":7,"stop_lt":0,"next":null,"next_utime":null,"head_utime":9,"gaps":[]}"#;
        let [wallet, payee] = ["0b", "c1"].map(|byte| format!("0:{}", byte.repeat(32)));
        let sender = format!("-1:{}", "d2".repeat(32));
        let stored = format!(
            r#"{{"version":3,"seen":{{"tip":100,"lt":7,"utime":9,"is_utime_whole":true}},"wallet":{walk},"jettons":[{{"token":"usdt_jetton","wallet":"{wallet}","is_confirmed":true,"balance":"5","balance_lt":7,"balance_tip":100,"balance_utime":9,"is_balance_utime_whole":true,"walk":{walk}}}],"returns":{{"sends":[{{"txid":"aa","lt":5,"utime":9,"height":100,"asset":{{"kind":"native","value":"ton"}},"direction":"outgoing","outcome":"success","amount":"5","fee_nanogram":1,"counterparty":null,"comment":null,"awaits":[{{"part":{{"kind":"bounce","to":"{payee}","value_nanogram":5}},"returned_by":null}}],"excesses":[]}}],"orphans":[{{"back":{{"kind":"bounce"}},"lt":6,"utime":9,"height":100,"txid":"bb","from":"{sender}","value_nanogram":5,"fee_nanogram":1}}]}}}}"#
        );
        let cursor = Cursor::decode(stored.as_bytes()).unwrap();
        assert_eq!(cursor.jettons[0].wallet.to_hex(), wallet);
        cursor.encode().with_bytes(|bytes| assert_eq!(str::from_utf8(bytes).unwrap(), stored));
        Cursor::decode(stored.replace(&sender, "-1:d2").as_bytes()).unwrap_err();
    }

    #[test]
    fn a_block_the_chain_never_had_refuses_the_real_ones_only_until_their_time_passes_it() {
        let seen = Seen::default().advanced_to(100, 1_000, 500);
        assert!(seen.is_newer_than(99, 900, 495), "a lagging node");
        assert!(!seen.is_newer_than(99, 1_000, 495), "nothing happened in between");

        let false_mark = seen.advanced_to(u64::MAX, u64::MAX, 505);
        assert!(false_mark.is_newer_than(101, 1_100, 505));
        assert!(!false_mark.is_newer_than(102, 1_100, 510));
        let recovered = false_mark.advanced_to(102, 1_100, 510);
        assert!(recovered.is_newer_than(101, 1_000, 505));
    }

    #[test]
    fn a_walk_gives_up_a_head_no_row_was_read_under_for_a_lower_one() {
        let at = |lt: u64| Position { lt, hash: [1; 32] };
        let mut walk = Walk::default();
        walk.begin(&at(9_000), None);
        assert!(walk.pass_over(&at(500), None));
        assert_eq!(walk.unread(), Some((at(500), 0)));

        walk.mark_read(at(400), 1);
        assert!(!walk.pass_over(&at(450), None), "the rows read so far belong to the head");
        assert_eq!(walk.unread(), Some((at(400), 0)));
    }

    #[test]
    fn a_jetton_learned_later_or_removed_starts_every_walk_over() {
        let token = |byte: u8| {
            let master = TonAddress::new(0, [byte; 32].into()).to_base64_url();
            CustomToken::new(ChainId::Ton, &master, 9).unwrap()
        };
        let [first, second] = [token(1), token(2)];
        let wallet = TonAddress::new(0, [9; 32].into());
        let mut cursor = Cursor::default();
        cursor.learn(TokenId::UsdtJetton.into(), wallet.clone(), None);
        cursor.learn(first.into(), wallet.clone(), Some(Amount::ZERO));
        cursor.confirm(0, Amount::from_base_units(5), 800);
        cursor.confirm(1, Amount::from_base_units(7), 900);
        cursor.wallet = Walk { latest_lt: 900, head_lt: 900, ..Walk::default() };

        cursor.keep(&[first, second]);
        assert!(cursor.wallet.is_at(900), "one no lookup has found yet costs nothing");
        assert!(cursor.jettons[1].is_confirmed_at(900));

        let rescaled = CustomToken::new(ChainId::Ton, first.contract(), 6).unwrap();
        cursor.keep(&[rescaled, second]);
        assert!(!cursor.wallet.is_at(900), "the Gram its transfers carried is unread");
        assert_eq!(cursor.jettons.len(), 1);

        cursor.wallet = Walk { latest_lt: 900, head_lt: 900, ..Walk::default() };
        cursor.learn(second.into(), wallet.clone(), Some(Amount::ZERO));
        assert!(!cursor.wallet.is_at(900));
        assert!(cursor.jettons[0].is_confirmed_at(800), "a balance needs no walk");
        assert_eq!(cursor.jettons[0].wallet, wallet, "the lookup is kept");
    }

    #[test]
    fn an_added_jetton_is_passed_over_until_its_wallet_names_it_back() {
        let master = TonAddress::new(0, [1; 32].into()).to_base64_url();
        let added = CustomToken::new(ChainId::Ton, &master, 9).unwrap();
        let wallet = TonAddress::new(0, [9; 32].into());
        let read = Walk { latest_lt: 900, head_lt: 900, ..Walk::default() };
        let mut cursor = Cursor { wallet: read, ..Cursor::default() };

        cursor.learn(added.into(), wallet.clone(), None);
        assert!(cursor.jetton_wallets().is_empty());
        assert!(cursor.wallet.is_at(900), "nothing is read differently yet");
        cursor.keep(&[]);
        assert!(cursor.wallet.is_at(900), "it hid no Gram");

        cursor.learn(added.into(), wallet, None);
        cursor.confirm(0, Amount::from_base_units(7), 950);
        assert_eq!(cursor.jetton_wallets().len(), 1);
        assert!(!cursor.wallet.is_at(900), "its transfers were read as Gram");

        cursor.wallet = Walk { latest_lt: 950, head_lt: 950, ..Walk::default() };
        cursor.confirm(0, Amount::from_base_units(8), 960);
        assert!(cursor.wallet.is_at(950), "only the first answer changes what is recognized");
    }

    #[test]
    fn bug_a_walk_that_is_given_up_leaves_the_gap_it_would_have_read() {
        let at = |lt| Position { lt, hash: [1; 32] };
        let mut walk = Walk::default();
        walk.begin(&at(100), None);
        walk.mark_read(at(50), 1);
        assert!(walk.pass_over(&at(200), Some(0)));
        assert!(walk.pass_over(&at(300), None));
        walk.mark_read(at(100), 1);
        assert_eq!(walk.unread(), Some((at(50), 0)));
    }

    #[test]
    fn a_walk_starts_once_and_reaches_back_to_a_pending_floor() {
        let head = Position { lt: 900, hash: [1; 32] };
        let mut walk = Walk { latest_lt: 500, ..Walk::default() };
        walk.begin(&head, Some(300));
        assert_eq!((walk.stop_lt, walk.head_lt, walk.next.clone()), (300, 900, Some(head.clone())));
        walk.begin(&Position { lt: 950, hash: [2; 32] }, None);
        assert_eq!(walk.head_lt, 900, "a walk in progress keeps its head");
        let mut idle = Walk { latest_lt: 900, ..Walk::default() };
        idle.begin(&head, None);
        assert!(idle.is_at(900));
    }

    /// One pass over an account that got new transactions.
    #[derive(Debug, Clone)]
    struct Pass {
        /// The gaps between their logical times.
        new_rows: Vec<u64>,
        /// A head the account never had, which no node can serve a page under.
        has_false_head: bool,
        /// The rows of each page, or a page no node serves.
        pages: Vec<Option<usize>>,
        /// Reads down to a payment again, as after it went out, by how many rows it is down.
        floor: Option<Index>,
    }

    fn passes() -> impl Strategy<Value = Vec<Pass>> {
        let pass = (
            prop::collection::vec(1..50u64, 0..8),
            prop::bool::weighted(0.15),
            prop::collection::vec(
                prop_oneof![3 => (1..5usize).prop_map(Some), 1 => Just(None)],
                0..4,
            ),
            prop::option::weighted(0.3, any::<Index>()),
        )
            .prop_map(|(new_rows, has_false_head, pages, floor)| Pass {
                new_rows,
                has_false_head,
                pages,
                floor,
            });
        prop::collection::vec(pass, 1..14)
    }

    fn position(lt: u64) -> Position {
        Position { lt, hash: [1; 32] }
    }

    /// The way `sync` walks a stream. `history` is oldest first.
    fn run(
        walk: &mut Walk,
        head_lt: u64,
        floor: Option<u64>,
        pages: &[Option<usize>],
        history: &[u64],
        recorded: &mut HashSet<u64>,
    ) {
        let head = position(head_lt);
        walk.begin(&head, floor);
        for page in pages {
            walk.mark_head(head.lt, 1);
            let Some((from, stop_lt)) = walk.unread() else { break };
            let served = page.filter(|_| history.contains(&from.lt));
            let Some(limit) = served else {
                if walk.pass_over(&head, floor) {
                    continue;
                }
                break;
            };
            let mut below = history.iter().rev().copied().skip_while(|lt| *lt > from.lt);
            recorded.extend(below.by_ref().take(limit).filter(|lt| *lt > stop_lt));
            let previous = below.next().unwrap_or(0);
            walk.mark_read(position(previous), 1);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 512,
            rng_seed: RngSeed::Fixed(PROPERTY_SEED),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn a_walk_over_any_history_records_every_row(passes in passes()) {
            let mut walk = Walk::default();
            let mut history: Vec<u64> = Vec::new();
            let mut recorded = HashSet::new();
            for pass in &passes {
                for gap in &pass.new_rows {
                    history.push(history.last().map_or(100, |last| last + gap));
                }
                let Some(&newest) = history.last() else { continue };
                let head_lt = if pass.has_false_head { newest + 1_000 } else { newest };
                let floor = pass.floor.map(|index| *index.get(&history));
                run(&mut walk, head_lt, floor, &pass.pages, &history, &mut recorded);
                if let Some(unread_lt) = walk.unread_below(newest) {
                    let is_claimed_and_lost =
                        |lt: &&u64| **lt > unread_lt && !recorded.contains(*lt);
                    prop_assert_eq!(history.iter().find(is_claimed_and_lost), None);
                }
                walk = serde_json::from_value(serde_json::to_value(&walk).expect("it encodes"))
                    .expect("what it stored reads back");
            }

            let newest = history.last().copied().unwrap_or_default();
            let most_passes = 2 + history.len();
            for _ in 0..most_passes {
                run(&mut walk, newest, None, &[Some(3); 3], &history, &mut recorded);
            }
            prop_assert!(walk.is_at(newest), "{:?}", walk);
            let lost: Vec<&u64> = history.iter().filter(|lt| !recorded.contains(lt)).collect();
            prop_assert!(lost.is_empty(), "{:?} of {:?}", lost, history);
        }
    }
}
