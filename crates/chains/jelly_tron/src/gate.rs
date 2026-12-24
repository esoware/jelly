use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use jelly_core::{Amount, AssetId, Backoff, Clock, Deadline, TokenNews, TxDirection, TxRecord};

use crate::config::TRX;
use crate::cursor::{Stream, StreamCursor};
use crate::history::NativeRow;
use crate::rpc::TransactionInfo;

/// The indexer usually lists a transfer within a few blocks of the balance showing it. A move
/// unexplained for longer may never be a transfer, such as staking, so the rereads take over.
const NEWS_WINDOW: Duration = Duration::from_secs(60);

/// The wait doubles from here up to the sweep.
///
/// A transfer listed after the news window shows up about as late as the indexer listed it.
/// `TronGrid` rate limits keyless reads, so a refused one is asked again this soon, and less
/// often while the refusals go on.
const FIRST_REREAD: Duration = Duration::from_secs(60);

/// Catches what no balance showed, such as a payment in and out between two passes.
const HISTORY_SWEEP: Duration = Duration::from_secs(600);

#[derive(Debug, Default)]
struct Reread {
    backoff: Backoff,
    has_failed: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Gate {
    balances: BTreeMap<AssetId, Amount>,
    unexplained: BTreeMap<AssetId, i128>,
    news_until: Option<Deadline>,
    token_news: TokenNews,
    rereads: HashMap<Stream, Reread>,
    pub(crate) reported: HashMap<Stream, Reported>,
    pub(crate) lookups: HashMap<Stream, Lookups>,
}

/// What was looked up for the rows of a page, kept until the walk past the page is saved, so a
/// pass that runs out of time on one page leaves less of it to the next.
#[derive(Debug, Default)]
pub(crate) struct Lookups {
    /// Only of settled transactions.
    pub(crate) receipts: HashMap<String, TransactionInfo>,
    /// `None` for one the sender's history doesn't list.
    pub(crate) parents: HashMap<String, Option<NativeRow>>,
}

impl Lookups {
    pub(crate) fn forget(&mut self, txid: &str) {
        self.receipts.remove(txid);
        self.parents.remove(txid);
    }
}

/// Forward rows a stream reported placed, which a walk skips when it reads them again.
///
/// They hold only while the stored cursor is the one written after them. The engine refuses or
/// forgets a cursor when it drops the rows before it, and those rows must be reported again.
#[derive(Debug, Default)]
pub(crate) struct Reported {
    written: Option<StreamCursor>,
    timestamps_by_txid: HashMap<String, i64>,
}

impl Reported {
    pub(crate) fn contains(&self, txid: &str) -> bool {
        self.timestamps_by_txid.contains_key(txid)
    }

    pub(crate) fn forget(&mut self, txid: &str) {
        self.timestamps_by_txid.remove(txid);
    }

    pub(crate) fn forget_unless_stored(&mut self, stored: &StreamCursor) {
        if self.written.as_ref() != Some(stored) {
            self.timestamps_by_txid.clear();
        }
    }

    /// A write the same as the last one can't tell which of the two the store kept.
    pub(crate) fn add(&mut self, written: StreamCursor, fresh: HashMap<String, i64>) {
        if self.written.as_ref() == Some(&written) {
            return;
        }
        self.timestamps_by_txid.extend(fresh);
        if let Some(frontier_millis) = written.newest_millis {
            self.timestamps_by_txid.retain(|_, millis| *millis >= frontier_millis);
        }
        self.written = Some(written);
    }
}

impl Gate {
    pub(crate) fn observe(&mut self, balances: &[(AssetId, Amount)], clock: &dyn Clock) {
        if self.news_until.is_some_and(|until| until.is_expired(clock)) {
            self.news_until = None;
            self.unexplained.clear();
        }
        for &(asset, balance) in balances {
            let Some(before) = self.balances.insert(asset, balance) else {
                continue;
            };
            if before == balance || !self.token_news.admit(asset, HISTORY_SWEEP, clock) {
                continue;
            }
            let unexplained = self.unexplained.entry(asset).or_default();
            *unexplained = unexplained
                .saturating_add(to_i128_saturating(balance) - to_i128_saturating(before));
            self.news_until = Some(clock.deadline_in(NEWS_WINDOW));
        }
    }

    fn has_news(&self, clock: &dyn Clock) -> bool {
        self.news_until.is_some_and(|until| !until.is_expired(clock))
    }

    pub(crate) fn is_due(
        &self,
        stream: Stream,
        cursor: &StreamCursor,
        walked: &Explained,
        has_own_send: bool,
        clock: &dyn Clock,
    ) -> bool {
        let has_news = self.has_news(clock);
        let is_news = match stream {
            Stream::Native | Stream::Token => has_news || has_own_send,
            Stream::Internal => {
                let unexplained_sun = self.unexplained.get(&TRX).copied().unwrap_or_default();
                has_news && unexplained_sun != walked.moved.get(&TRX).copied().unwrap_or_default()
            }
        };
        is_news
            || !cursor.is_complete
            || cursor.resume.is_some()
            || self.rereads.get(&stream).is_none_or(|reread| reread.backoff.is_due(clock))
    }

    /// Call after every read, clean or not, so a transaction no endpoint can place isn't
    /// asked about every pass.
    pub(crate) fn schedule_reread(&mut self, stream: Stream, is_read: bool, clock: &dyn Clock) {
        let has_news = self.has_news(clock);
        let reread = self.rereads.entry(stream).or_default();
        if has_news || (!is_read && !reread.has_failed) {
            reread.backoff.restart();
        }
        reread.backoff.back_off(FIRST_REREAD, HISTORY_SWEEP, clock);
        reread.has_failed = !is_read;
    }

    /// A walk that reported nothing hasn't seen the news yet, even if the moves since cancel out.
    pub(crate) fn reconcile(&mut self, walked: &Explained) {
        for asset in walked.moved.keys() {
            self.token_news.explain(*asset);
        }
        if self.news_until.is_none() {
            return;
        }
        for (asset, moved) in &walked.moved {
            let unexplained = self.unexplained.entry(*asset).or_default();
            *unexplained = unexplained.saturating_sub(*moved);
        }
        if walked.has_records && self.unexplained.values().all(|unexplained| *unexplained == 0) {
            self.news_until = None;
            self.unexplained.clear();
        }
    }
}

/// Forward walks only. The backfill reads history older than the balances the last pass saw.
#[derive(Debug, Default)]
pub(crate) struct Explained {
    moved: BTreeMap<AssetId, i128>,
    has_records: bool,
}

impl Explained {
    /// A TRC-20 movement counts only from the TRC-20 stream, since the native stream reports
    /// the same transfer again to carry its fee.
    pub(crate) fn add(&mut self, stream: Stream, record: &TxRecord) {
        let amount = to_i128_saturating(record.amount);
        let moved = match record.direction {
            TxDirection::Incoming => amount,
            TxDirection::Outgoing => -amount,
            TxDirection::SelfTransfer => 0,
        };
        let is_counted = match record.asset {
            AssetId::Native(_) => true,
            AssetId::Token(_) => stream == Stream::Token,
        };
        if is_counted {
            let total = self.moved.entry(record.asset).or_default();
            *total = total.saturating_add(moved);
        }
        if let Some(fee) = record.fee {
            let total = self.moved.entry(TRX).or_default();
            *total = total.saturating_sub(to_i128_saturating(fee));
        }
        self.has_records = true;
    }
}

fn to_i128_saturating(amount: Amount) -> i128 {
    i128::try_from(amount.base_units()).unwrap_or(i128::MAX)
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, CustomToken, TokenId, TxId, test_util::FakeClock};

    use super::*;

    fn trx_balance(sun: u64) -> [(AssetId, Amount); 1] {
        [(TRX, Amount::from(sun))]
    }

    fn quiet(sun: u64, clock: &FakeClock) -> Gate {
        let mut gate = Gate::default();
        gate.observe(&trx_balance(sun), clock);
        for stream in Stream::ALL {
            gate.schedule_reread(stream, true, clock);
        }
        gate
    }

    fn complete_cursor() -> StreamCursor {
        StreamCursor { is_complete: true, ..StreamCursor::default() }
    }

    fn received(sun: u128) -> TxRecord {
        TxRecord::builder(
            TRX,
            1,
            TxId::new(TRX.chain(), "aa"),
            TxDirection::Incoming,
            Amount::from_base_units(sun),
        )
        .build()
    }

    #[test]
    fn a_first_balance_is_no_news_and_a_moved_one_is() {
        let clock = FakeClock::default();
        let mut gate = quiet(5, &clock);
        let nothing = Explained::default();
        assert!(!gate.is_due(Stream::Native, &complete_cursor(), &nothing, false, &clock));
        assert!(
            gate.is_due(Stream::Native, &complete_cursor(), &nothing, true, &clock),
            "an own send"
        );
        assert!(gate.is_due(Stream::Native, &StreamCursor::default(), &nothing, false, &clock));

        gate.observe(&trx_balance(7), &clock);
        for stream in Stream::ALL {
            assert!(gate.is_due(stream, &complete_cursor(), &nothing, false, &clock), "{stream:?}");
        }
        clock.advance(NEWS_WINDOW);
        gate.schedule_reread(Stream::Native, true, &clock);
        assert!(
            !gate.is_due(Stream::Native, &complete_cursor(), &nothing, false, &clock),
            "stale news"
        );
    }

    #[test]
    fn rereads_back_off_to_the_sweep_and_start_over_on_news_or_a_first_failure() {
        let clock = FakeClock::default();
        let mut gate = quiet(5, &clock);
        let is_due = |gate: &Gate| {
            let nothing = Explained::default();
            gate.is_due(Stream::Token, &complete_cursor(), &nothing, false, &clock)
        };
        let wait_out = |gate: &Gate, secs: u64| {
            clock.advance(Duration::from_secs(secs - 1));
            assert!(!is_due(gate), "not before {secs} seconds");
            clock.advance(Duration::from_secs(1));
            assert!(is_due(gate), "after {secs} seconds");
        };
        for secs in [60, 120, 240, 480, 600, 600] {
            wait_out(&gate, secs);
            gate.schedule_reread(Stream::Token, true, &clock);
        }

        wait_out(&gate, 600);
        for (secs, is_read) in [(60, false), (120, false), (240, false), (480, true), (600, true)] {
            gate.schedule_reread(Stream::Token, is_read, &clock);
            wait_out(&gate, secs);
        }
        gate.schedule_reread(Stream::Token, false, &clock);
        wait_out(&gate, 60);
        gate.schedule_reread(Stream::Token, true, &clock);
        wait_out(&gate, 120);

        gate.observe(&trx_balance(7), &clock);
        gate.schedule_reread(Stream::Token, true, &clock);
        clock.advance(NEWS_WINDOW);
        gate.observe(&trx_balance(7), &clock);
        assert!(is_due(&gate), "the first reread comes as the news window closes");
    }

    #[test]
    fn an_added_token_that_moves_every_pass_is_news_once_a_sweep_until_a_transfer_explains_it() {
        let clock = FakeClock::default();
        let contract = "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz";
        let token = AssetId::Token(CustomToken::new(ChainId::Tron, contract, 18).unwrap().into());
        let mut gate = Gate::default();
        let mut units = 1_000u64;
        let mut has_news_after = |gate: &mut Gate, secs: u64| {
            clock.advance(Duration::from_secs(secs));
            units += 1;
            gate.observe(&[(token, Amount::from(units))], &clock);
            gate.has_news(&clock)
        };
        assert!(!has_news_after(&mut gate, 0), "a first balance");
        assert!(has_news_after(&mut gate, 10));
        assert!(has_news_after(&mut gate, 50));
        assert!(!has_news_after(&mut gate, 10), "the window is not pushed forward");
        assert!(!has_news_after(&mut gate, 530));
        assert!(has_news_after(&mut gate, 10), "a sweep after the last news");

        let mut transfer = Explained::default();
        transfer.moved.insert(token, 5);
        gate.reconcile(&transfer);
        assert!(has_news_after(&mut gate, 60), "a transfer was behind the last change");
    }

    #[test]
    fn the_internal_stream_is_read_only_while_trx_moved_unexplained() {
        let clock = FakeClock::default();
        let mut gate = quiet(5, &clock);
        gate.observe(&trx_balance(7), &clock);

        let mut explained = Explained::default();
        explained.add(Stream::Native, &received(2));
        assert!(!gate.is_due(Stream::Internal, &complete_cursor(), &explained, false, &clock));
        assert!(gate.is_due(Stream::Native, &complete_cursor(), &explained, false, &clock));

        gate.reconcile(&explained);
        assert!(!gate.is_due(
            Stream::Native,
            &complete_cursor(),
            &Explained::default(),
            false,
            &clock
        ));
    }

    #[test]
    fn a_walk_that_reported_nothing_leaves_the_news_open() {
        let clock = FakeClock::default();
        let mut gate = quiet(5, &clock);
        gate.observe(&trx_balance(7), &clock);
        gate.observe(&trx_balance(5), &clock);
        gate.reconcile(&Explained::default());
        assert!(gate.is_due(
            Stream::Native,
            &complete_cursor(),
            &Explained::default(),
            false,
            &clock
        ));
    }

    #[test]
    fn reported_rows_hold_only_while_the_store_keeps_the_cursor_written_after_them() {
        let cursor_at = |frontier_millis: i64| StreamCursor {
            newest_millis: Some(frontier_millis),
            ..StreamCursor::default()
        };
        let mut reported = Reported::default();
        reported
            .add(cursor_at(10), HashMap::from([(String::from("aa"), 10), (String::from("bb"), 9)]));
        assert!(reported.contains("aa"));
        assert!(!reported.contains("bb"), "a row below the frontier is never read again");

        reported.forget_unless_stored(&cursor_at(10));
        assert!(reported.contains("aa"));
        reported.forget_unless_stored(&cursor_at(5));
        assert!(!reported.contains("aa"), "the store lost the cursor and maybe the row");

        reported.add(cursor_at(10), HashMap::from([(String::from("cc"), 12)]));
        assert!(!reported.contains("cc"), "the store may hold the earlier, identical write");
        reported.add(cursor_at(11), HashMap::from([(String::from("cc"), 12)]));
        assert!(reported.contains("cc"));
    }

    #[test]
    fn a_token_transfer_counts_only_from_the_token_stream() {
        let usdt = AssetId::Token(TokenId::UsdtTrc20.into());
        let record = TxRecord::builder(
            usdt,
            1,
            TxId::new(usdt.chain(), "aa"),
            TxDirection::Outgoing,
            Amount::from_base_units(3),
        )
        .fee(Amount::from_base_units(9))
        .build();
        let mut native = Explained::default();
        native.add(Stream::Native, &record);
        assert_eq!(native.moved.get(&usdt), None);
        assert_eq!(native.moved.get(&TRX), Some(&-9), "the fee still burns TRX");

        let mut token = Explained::default();
        token.add(Stream::Token, &record);
        assert_eq!(token.moved.get(&usdt), Some(&-3));
    }
}
