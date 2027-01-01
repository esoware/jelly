use std::collections::{BTreeMap, HashMap};

use alloy::primitives::{Address, B256};
use jelly_core::{TxRecord, WalletEvent};

use super::balances::{Sheet, Sheets};
use super::indexed::RECEIPT_BATCH;
use super::reorg::{drop_reorganized, positions_of};
use super::{PassInputs, TARGET, name_placeholder};
use crate::abi;
use crate::cursor::{Frontier, ScanCursor, Window, WindowSize};
use crate::error::EvmError;
use crate::params::EvmParams;
use crate::record;
use crate::rpc::{LogEntry, LogFilter};
use crate::token::TokenTable;
use crate::watched::Watched;

/// Five halvings take a 1,000-block window to the default 32-block floor.
const MAX_SHRINKS: u8 = 5;

/// Logs can come from a node that trails the one that gave the balances.
const NEWS_WINDOW_SECS: u64 = 120;

/// The addresses whose logs can hold something new. `news` has the last sheet of each, and the
/// height its logs have to be read to since that changed.
///
/// The others are read now and then, for transfers that cancel out and change no balance.
pub(super) fn due(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    sheets: &Sheets,
    cursors: &BTreeMap<i64, ScanCursor>,
    news: &mut HashMap<i64, (Sheet, u64)>,
    tip: u64,
) -> Vec<Watched> {
    let params = inputs.params;
    let sweep_blocks = params.blocks_in(inputs.config.history_sweep.as_secs());
    let most_unread = sweep_blocks.min(params.log_window_blocks / 2);
    let floor = inputs.tokens.first_block(params);
    let mut due = Vec::new();
    for (entry, sheet) in watched.iter().zip(&sheets.rows) {
        let (known, read_to) = news.entry(entry.address_id).or_default();
        if known != sheet {
            known.clone_from(sheet);
            *read_to = tip.max(sheets.height) + params.blocks_in(NEWS_WINDOW_SECS);
        }
        let cursor = &cursors[&entry.address_id];
        // Nothing is left to find below the newest blocks of an address nobody has used.
        let is_quiet = (sheet.is_unused() || cursor.is_backfill_complete(floor))
            && cursor
                .forward_to
                .is_some_and(|done| done >= *read_to && tip.saturating_sub(done) < most_unread);
        if !is_quiet {
            due.push(*entry);
        }
    }
    due
}

#[derive(Debug, Clone)]
struct Group {
    cursor: ScanCursor,
    members: Vec<Watched>,
}

fn groups(watched: &[Watched], cursors: &BTreeMap<i64, ScanCursor>) -> Vec<Group> {
    let mut by_frontier: BTreeMap<(Option<u64>, Option<u64>), Vec<Watched>> = BTreeMap::new();
    for entry in watched {
        let frontiers = cursors
            .get(&entry.address_id)
            .map_or((None, None), |cursor| (cursor.forward_to, cursor.backfill_from));
        by_frontier.entry(frontiers).or_default().push(*entry);
    }
    by_frontier
        .into_iter()
        .map(|((forward_to, backfill_from), members)| Group {
            cursor: ScanCursor { forward_to, backfill_from, ..ScanCursor::default() },
            members,
        })
        .collect()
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

pub(super) struct LogWalk {
    pub(super) window: WindowSize,
    /// It read a whole window that ends over another one short of the tip.
    pub(super) is_behind: bool,
}

pub(super) async fn log_history(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    cursors: &mut BTreeMap<i64, ScanCursor>,
    tip: u64,
    mut size: WindowSize,
) -> LogWalk {
    let params = inputs.params;
    let floor = inputs.tokens.first_block(params);
    let native = params.has_native_transfer_logs.then(|| params.native());
    let mut is_behind = false;
    for group in groups(watched, cursors) {
        let mut cursor = group.cursor;
        let mut forward_left = inputs.config.max_forward_windows;
        let mut backfill_left = inputs.config.max_backfill_windows;
        let mut shrinks_left = MAX_SHRINKS;
        let mut is_clean = true;
        // Only the first forward window overlaps, because a reorg can only have
        // moved the blocks the previous pass ended on.
        let mut overlap = params.rescan_overlap_blocks();

        // After time away the walk gets to the newest blocks last, so it shows them first.
        if cursor.forward_to.is_some_and(|done| tip.saturating_sub(done) > size.blocks())
            && let Some(newest) = ScanCursor::default().next_forward(tip, size.blocks(), 0)
            && let Ok(Some((logs, _))) = read_window(inputs, &group.members, newest).await
        {
            let records = record::of_logs(inputs.tokens, native, &group.members, &logs, tip);
            emit(inputs, cursors, &group.members, records).await;
        }

        loop {
            if inputs.is_out_of_time() {
                is_clean = false;
                break;
            }
            let forward =
                cursor.next_forward(tip, size.blocks(), overlap).filter(|_| forward_left > 0);
            let backfill = cursor.next_backfill(floor, size.blocks()).filter(|_| backfill_left > 0);
            let Some(window) = forward.or(backfill) else {
                break;
            };

            match read_window(inputs, &group.members, window).await {
                Ok(None) => {
                    is_clean = false;
                    break;
                }
                Ok(Some((logs, reached))) => {
                    tracing::debug!(
                        target: TARGET,
                        from = window.from,
                        to = window.to,
                        blocks = window.blocks(),
                        found = logs.len(),
                        addresses = group.members.len(),
                        "scanned a log window"
                    );
                    let records =
                        record::of_logs(inputs.tokens, native, &group.members, &logs, tip);
                    match window.frontier {
                        Frontier::Forward => {
                            for entry in &group.members {
                                let own = records
                                    .iter()
                                    .filter(|record| record.address_id == entry.address_id);
                                drop_reorganized(
                                    inputs,
                                    cursors.entry(entry.address_id).or_default(),
                                    window.from..=reached,
                                    positions_of(own),
                                    tip,
                                )
                                .await;
                            }
                            // A node short of the window's end leaves the rest to the next pass.
                            forward_left = if reached < window.to { 0 } else { forward_left - 1 };
                            is_behind |=
                                reached == window.to && tip - reached > params.log_window_blocks;
                            overlap = 0;
                            let to = cursor.forward_to.map_or(reached, |done| done.max(reached));
                            cursor.apply(Window { to, ..window });
                        }
                        Frontier::Backfill => {
                            backfill_left -= 1;
                            cursor.apply(window);
                        }
                    }
                    emit(inputs, cursors, &group.members, records).await;
                }
                Err(error) if error.is_window_too_wide() => {
                    is_clean = false;
                    if size.is_at_floor() || shrinks_left == 0 {
                        // Endpoint messages don't reliably name the width they refused.
                        tracing::warn!(
                            target: TARGET,
                            %error,
                            blocks = size.blocks(),
                            from = window.from,
                            to = window.to,
                            "no endpoint will serve a log window this narrow either"
                        );
                        break;
                    }
                    size = size.shrink();
                    shrinks_left -= 1;
                }
                Err(error) => {
                    tracing::warn!(
                        target: TARGET,
                        %error,
                        "a log window failed; the balances of this group still stand"
                    );
                    is_clean = false;
                    break;
                }
            }
        }

        for entry in &group.members {
            cursors.entry(entry.address_id).or_default().take_frontiers(&cursor);
        }
        if is_clean {
            size = size.grow();
        }
    }
    LogWalk { window: size, is_behind }
}

async fn emit(
    inputs: &PassInputs<'_>,
    cursors: &mut BTreeMap<i64, ScanCursor>,
    members: &[Watched],
    records: Vec<TxRecord>,
) {
    for mut record in records {
        name_placeholder(cursors, members, &mut record);
        inputs.events.emit(WalletEvent::TxDetected(record)).await;
    }
}

/// `None` once the pass is out of time, because a window read in part covers nothing.
async fn read_window(
    inputs: &PassInputs<'_>,
    owners: &[Watched],
    window: Window,
) -> Result<Option<(Vec<LogEntry>, u64)>, EvmError> {
    let least = match window.frontier {
        Frontier::Forward => window.from,
        Frontier::Backfill => window.to,
    };
    let filters = filters(inputs.params, inputs.tokens, owners, window);
    let Some(answer) = inputs.in_time(inputs.client.logs(&filters, least)).await else {
        return Ok(None);
    };
    let (mut logs, height) = answer?;
    let reached = window.to.min(height);
    // Some nodes leave the time out of a log.
    let mut undated: Vec<u64> = logs
        .iter()
        .filter(|log| log.block_timestamp.is_none())
        .filter_map(|log| log.block_number)
        .collect();
    undated.sort_unstable();
    undated.dedup();
    let mut times = HashMap::new();
    for heights in undated.chunks(RECEIPT_BATCH) {
        let found = inputs.in_time(inputs.client.block_times(heights)).await;
        let Some(Ok(found)) = found else { break };
        times.extend(heights.iter().copied().zip(found));
    }
    for log in logs.iter_mut().filter(|log| log.block_timestamp.is_none()) {
        log.block_timestamp = log.block_number.and_then(|height| *times.get(&height)?);
    }
    Ok(Some((logs, reached)))
}

#[cfg(test)]
mod tests {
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
            ETHEREUM.tokens.len(),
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

    #[test]
    fn addresses_that_share_a_frontier_share_a_window() {
        let members = vec![watched(1, 1), watched(2, 2), watched(3, 3)];
        let mut cursors = BTreeMap::new();
        let caught_up =
            ScanCursor { forward_to: Some(100), backfill_from: Some(50), ..ScanCursor::default() };
        cursors.insert(1, caught_up.clone());
        cursors.insert(2, caught_up);
        let grouped = groups(&members, &cursors);
        assert_eq!(grouped.len(), 2, "the fresh address forms its own group");
        let shared = grouped
            .iter()
            .find(|group| group.cursor.forward_to == Some(100))
            .expect("the caught-up group");
        assert_eq!(shared.members.len(), 2);
        let fresh = grouped
            .iter()
            .find(|group| group.cursor.forward_to.is_none())
            .expect("the fresh group");
        assert_eq!(fresh.members.len(), 1);
        assert_eq!(fresh.members[0].address_id, 3);
    }
}
