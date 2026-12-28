use std::collections::{BTreeMap, BTreeSet, HashMap};

use alloy::primitives::{Address, B256};
use jelly_core::{Deadline, TxRecord, WalletEvent};

use super::balances::{Sheet, Sheets};
use super::news::News;
use super::reorg::{drop_reorganized, positions_of};
use super::{PassInputs, READ_BATCH, TARGET, name_placeholder};
use crate::abi;
use crate::cursor::{Frontier, ScanCursor, Window, WindowSize};
use crate::error::EvmError;
use crate::params::EvmParams;
use crate::record;
use crate::rpc::LogFilter;
use crate::token::TokenTable;
use crate::watched::Watched;

/// Five halvings take a 1,000-block window to the default 32-block floor.
const MAX_SHRINKS: u8 = 5;

/// When an address's logs are worth reading again.
#[derive(Debug, Default)]
pub(super) struct LogWatch {
    news: News,
    /// The height the last change was noticed at, which the walk has to reach.
    changed_at: u64,
    /// For transfers that cancel out, which change no balance.
    sweep_at: Option<Deadline>,
    was_unused: bool,
}

impl LogWatch {
    pub(super) const fn hurry(&mut self) {
        self.sweep_at = None;
    }

    /// An address found empty with nothing sent in two passes in a row has no older history, short
    /// of tokens that a relayer moved out.
    fn note(
        &mut self,
        inputs: &PassInputs<'_>,
        cursor: &mut ScanCursor,
        sheet: &Sheet,
        height: u64,
    ) {
        let is_unused = sheet.is_unused();
        if is_unused && self.was_unused {
            cursor.frontiers.skip_backfill();
        }
        self.was_unused = is_unused;
        self.news.note(inputs, sheet, true, inputs.config.history_sweep);
        if self.news.is_fresh(inputs.clock) {
            self.changed_at = height;
        }
    }

    fn is_due(
        &self,
        inputs: &PassInputs<'_>,
        cursor: &ScanCursor,
        tip: u64,
        size: WindowSize,
    ) -> bool {
        let Some(done) = cursor.frontiers.forward_to else { return true };
        done < self.changed_at.min(tip)
            || tip.saturating_sub(done) >= size.blocks() / 2
            || !cursor.newest.is_empty()
            || self.sweep_at.is_none_or(|at| at.is_expired(inputs.clock))
            || self.news.is_fresh(inputs.clock)
    }
}

/// Addresses that have to read the same blocks next share the windows.
fn groups(
    watched: &[Watched],
    cursors: &BTreeMap<i64, ScanCursor>,
    frontier: impl Fn(&ScanCursor) -> Option<u64>,
) -> BTreeMap<Option<u64>, Vec<Watched>> {
    let mut groups: BTreeMap<Option<u64>, Vec<Watched>> = BTreeMap::new();
    for entry in watched {
        groups.entry(frontier(&cursors[&entry.address_id])).or_default().push(*entry);
    }
    groups
}

fn filters(
    params: &EvmParams,
    tokens: &TokenTable,
    owners: &[Watched],
    window: Window,
) -> Vec<LogFilter> {
    let owner_topics: Vec<B256> = owners.iter().map(|entry| entry.owner.into_word()).collect();
    let filter = |address: Vec<Address>, events: Vec<B256>, owner_slot: usize| {
        let mut topics = vec![Some(events)];
        topics.resize(owner_slot, None);
        topics.push(Some(owner_topics.clone()));
        LogFilter { from_block: window.from, to_block: window.to, address, topics }
    };
    let contracts = tokens.contracts();
    let mut first_party_events = vec![abi::TRANSFER_TOPIC];
    if tokens.weth9().is_some() {
        first_party_events.extend([abi::DEPOSIT_TOPIC, abi::WITHDRAWAL_TOPIC]);
    }
    let mut filters = vec![
        filter(contracts.clone(), first_party_events, 1),
        filter(contracts, vec![abi::TRANSFER_TOPIC], 2),
    ];
    if params.has_native_transfer_logs {
        filters.push(filter(vec![abi::BOR_NATIVE_TOKEN], vec![abi::NATIVE_TRANSFER_TOPIC], 2));
        filters.push(filter(vec![abi::BOR_NATIVE_TOKEN], vec![abi::NATIVE_TRANSFER_TOPIC], 3));
    }
    filters
}

#[derive(Debug)]
pub(super) struct Walked {
    pub(super) size: WindowSize,
    /// Blocks from before the wallet was last closed are still unread, and the endpoints serve them.
    pub(super) is_behind: bool,
}

/// Reads the newest blocks of every address that is due, and then what is left below them.
pub(super) async fn log_history(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    sheets: &Sheets,
    cursors: &mut BTreeMap<i64, ScanCursor>,
    watches: &mut HashMap<i64, LogWatch>,
    tip: u64,
    size: WindowSize,
) -> Walked {
    watches.retain(|id, _| watched.iter().any(|entry| entry.address_id == *id));
    for (entry, sheet) in watched.iter().zip(&sheets.rows) {
        let cursor = cursors.entry(entry.address_id).or_default();
        let watch = watches.entry(entry.address_id).or_default();
        watch.note(inputs, cursor, sheet, tip.max(sheets.height));
    }
    let mut walk =
        Walk { inputs, cursors, watches, tip, size, has_shrunk: false, has_failed: false };
    for (forward_to, members) in groups(watched, walk.cursors, |cursor| cursor.frontiers.forward_to)
    {
        walk.read_newest(forward_to, &members).await;
    }
    let has_older = |entry: &&Watched| {
        let frontiers = &walk.cursors[&entry.address_id].frontiers;
        frontiers.next_backfill(inputs.tokens.first_block(), 1).is_some()
            && (frontiers.has_gap() || !walk.watches[&entry.address_id].was_unused)
    };
    let older: Vec<Watched> = watched.iter().filter(has_older).copied().collect();
    let older = groups(&older, walk.cursors, |cursor| cursor.frontiers.backfill_from);
    for members in older.into_values().rev() {
        if walk.has_failed {
            break;
        }
        walk.read_older(members).await;
    }
    let has_gap = walk.cursors.values().any(|cursor| cursor.frontiers.has_gap());
    Walked {
        size: if walk.has_shrunk || walk.has_failed { walk.size } else { walk.size.grow() },
        is_behind: has_gap && !walk.has_failed,
    }
}

struct Walk<'a> {
    inputs: &'a PassInputs<'a>,
    cursors: &'a mut BTreeMap<i64, ScanCursor>,
    watches: &'a mut HashMap<i64, LogWatch>,
    tip: u64,
    size: WindowSize,
    has_shrunk: bool,
    /// No endpoint served a window, or the pass ran out of time.
    has_failed: bool,
}

impl Walk<'_> {
    async fn read_newest(&mut self, forward_to: Option<u64>, members: &[Watched]) {
        let is_due = members.iter().any(|entry| {
            let id = entry.address_id;
            self.watches[&id].is_due(self.inputs, &self.cursors[&id], self.tip, self.size)
        });
        if !is_due {
            return;
        }
        let overlap = self.inputs.params.rescan_overlap_blocks();
        let tip = self.tip;
        let first = self.cursors[&members[0].address_id].frontiers.clone();
        let next = |blocks| first.next_forward(tip, blocks, overlap);
        let Some(Read { window, reached, records }) = self.read(members, next).await else {
            return;
        };
        // A node short of the window's end leaves the rest to the next pass.
        let to = forward_to.map_or(reached, |done| done.max(reached));
        for entry in members {
            let cursor = self.cursors.entry(entry.address_id).or_default();
            cursor.is_indexed = false;
            cursor.frontiers.leave_gap(window, overlap);
            cursor.frontiers.apply(Window { to, ..window });
            if let Some(watch) = self.watches.get_mut(&entry.address_id) {
                watch.sweep_at =
                    Some(self.inputs.clock.deadline_in(self.inputs.config.history_sweep));
            }
        }
        self.record(members, Window { to: reached, ..window }, records).await;
    }

    async fn read_older(&mut self, mut members: Vec<Watched>) {
        let floor = self.inputs.tokens.first_block();
        let has_gap =
            members.iter().any(|entry| self.cursors[&entry.address_id].frontiers.has_gap());
        let config = self.inputs.config;
        let most = if has_gap { config.max_forward_windows } else { config.max_backfill_windows };
        for _ in 0..most {
            let frontiers: Vec<_> = members
                .iter()
                .map(|entry| self.cursors[&entry.address_id].frontiers.clone())
                .collect();
            // They share the block it ends at. One that has read further down reads that part again.
            let next = |blocks| {
                frontiers
                    .iter()
                    .filter_map(|frontiers| frontiers.next_backfill(floor, blocks))
                    .min_by_key(|window| window.from)
            };
            let Some(Read { window, records, .. }) = self.read(&members, next).await else {
                return;
            };
            for entry in &members {
                let cursor = self.cursors.entry(entry.address_id).or_default();
                cursor.is_indexed = false;
                cursor.frontiers.apply(window);
            }
            self.record(&members, window, records).await;
            members.retain(|entry| {
                let frontiers = &self.cursors[&entry.address_id].frontiers;
                frontiers.backfill_from == Some(window.from)
            });
        }
    }

    /// Asks for the window `next` gives at the current width, and for narrower ones while the
    /// endpoints find it too wide.
    async fn read(
        &mut self,
        members: &[Watched],
        next: impl Fn(u64) -> Option<Window>,
    ) -> Option<Read> {
        for shrinks_left in (0..=MAX_SHRINKS).rev() {
            let window = next(self.size.blocks())?;
            if self.inputs.is_out_of_time() {
                break;
            }
            let error = match read_window(self.inputs, members, window, self.tip).await {
                Ok(Some((records, reached))) => {
                    tracing::debug!(
                        target: TARGET,
                        from = window.from,
                        to = window.to,
                        blocks = window.blocks(),
                        found = records.len(),
                        addresses = members.len(),
                        "scanned a log window"
                    );
                    return Some(Read { window, reached, records });
                }
                Ok(None) => break,
                Err(error) => error,
            };
            if !error.is_window_too_wide() {
                tracing::warn!(
                    target: TARGET,
                    %error,
                    "a log window failed; the balances of this group still stand"
                );
                break;
            }
            if self.size.is_at_floor() || shrinks_left == 0 {
                // Endpoint messages don't reliably name the width they refused.
                tracing::warn!(
                    target: TARGET,
                    %error,
                    blocks = self.size.blocks(),
                    from = window.from,
                    to = window.to,
                    "no endpoint will serve a log window this narrow either"
                );
                break;
            }
            self.size = self.size.shrink();
            self.has_shrunk = true;
        }
        self.has_failed = true;
        None
    }

    async fn record(&mut self, members: &[Watched], read: Window, records: Vec<TxRecord>) {
        for entry in members {
            let own = records.iter().filter(|record| record.address_id == entry.address_id);
            let cursor = self.cursors.entry(entry.address_id).or_default();
            let listed = positions_of(own);
            drop_reorganized(self.inputs, cursor, read.from..=read.to, listed, self.tip).await;
        }
        for mut record in records {
            if let Some(watch) = self.watches.get_mut(&record.address_id) {
                watch.news.explain(record.asset);
            }
            name_placeholder(self.cursors, members, &mut record);
            self.inputs.events.emit(WalletEvent::TxDetected(record)).await;
        }
    }
}

struct Read {
    window: Window,
    /// How far the answering node had got.
    reached: u64,
    records: Vec<TxRecord>,
}

/// `None` once the pass is out of time, because a window read in part covers nothing.
async fn read_window(
    inputs: &PassInputs<'_>,
    owners: &[Watched],
    window: Window,
    tip: u64,
) -> Result<Option<(Vec<TxRecord>, u64)>, EvmError> {
    let least = match window.frontier {
        Frontier::Forward => window.from,
        Frontier::Backfill => window.to,
    };
    let filters = filters(inputs.params, inputs.tokens, owners, window);
    let Some(answer) = inputs.in_time(inputs.client.logs(&filters, least)).await else {
        return Ok(None);
    };
    let (logs, height) = answer?;
    let reached = window.to.min(height);
    let native = inputs.params.has_native_transfer_logs.then(|| inputs.params.native());
    let mut records = record::of_logs(inputs.tokens, native, owners, &logs, tip);
    // Some nodes leave the time out of a log.
    let undated: BTreeSet<u64> = records
        .iter()
        .filter(|record| record.timestamp.is_none())
        .filter_map(|record| record.height.value())
        .collect();
    let undated: Vec<u64> = undated.into_iter().collect();
    for heights in undated.chunks(READ_BATCH) {
        let Some(read) = inputs.in_time(inputs.client.block_times(heights)).await else {
            return Ok(None);
        };
        let times = match read {
            Ok(times) => times,
            Err(error) => {
                tracing::warn!(target: TARGET, %error, "some transfers have no date");
                break;
            }
        };
        let times: BTreeMap<u64, Option<u64>> = heights.iter().copied().zip(times).collect();
        for record in &mut records {
            let time = record.height.value().and_then(|height| *times.get(&height)?);
            if let Some(unix_secs) = time {
                record.timestamp = i64::try_from(unix_secs).ok();
            }
        }
    }
    Ok(Some((records, reached)))
}

#[cfg(test)]
mod tests {
    use jelly_core::TokenId;

    use super::*;
    use crate::fixtures::{ETHEREUM, POLYGON, token_table, watched};

    #[test]
    fn one_window_asks_both_sides_over_every_contract_and_every_address() {
        let members = vec![watched(1, 1), watched(2, 2)];
        let window = Window { from: 10, to: 20, frontier: Frontier::Forward };
        let built = filters(&ETHEREUM, &token_table(), &members, window);
        let [sending, receiving] = built.as_slice() else {
            panic!("a network without native logs asks two filters: {built:?}")
        };
        assert_eq!(
            sending.address.len(),
            TokenId::on(ETHEREUM.chain).count(),
            "every token contract in one filter"
        );
        assert_eq!(sending.topics.len(), 2, "the sender side needs no hole");
        assert_eq!(receiving.topics.len(), 3, "the recipient side skips the sender slot");
        assert_eq!(receiving.topics[1], None);
        assert_eq!(
            sending.topics[1].as_ref().map(Vec::len),
            Some(2),
            "every watched address rides in one topic array"
        );
        assert_eq!((sending.from_block, sending.to_block), (10, 20));
    }

    /// Bor's log names the token contract first, so each party sits one topic later
    /// than in an ERC-20 transfer.
    #[test]
    fn a_network_that_logs_native_transfers_asks_both_sides_of_those_too() {
        let members = vec![watched(1, 1), watched(2, 2)];
        let window = Window { from: 10, to: 20, frontier: Frontier::Forward };
        let tokens = TokenTable::new(&POLYGON, &[]);
        let built = filters(&POLYGON, &tokens, &members, window);
        let [tokens_sent, tokens_received, coin_sent, coin_received] = built.as_slice() else {
            panic!("four filters: {built:?}")
        };
        assert_eq!(tokens_sent.address, tokens.contracts());
        assert_eq!(tokens_received.address, tokens.contracts());
        let owners: Vec<B256> = members.iter().map(|entry| entry.owner.into_word()).collect();
        let event = Some(vec![abi::NATIVE_TRANSFER_TOPIC]);
        for (filter, expected) in [
            (coin_sent, vec![event.clone(), None, Some(owners.clone())]),
            (coin_received, vec![event, None, None, Some(owners)]),
        ] {
            assert_eq!(filter.address, vec![abi::BOR_NATIVE_TOKEN]);
            assert_eq!(filter.topics, expected);
            assert_eq!((filter.from_block, filter.to_block), (10, 20));
        }
    }
}
