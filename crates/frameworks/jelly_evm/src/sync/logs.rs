use std::collections::{BTreeMap, BTreeSet};

use alloy::primitives::{Address, B256};
use jelly_core::{TxRecord, WalletEvent};

use super::reorg::{drop_reorganized, positions_of};
use super::{PassInputs, READ_BATCH, TARGET, name_placeholder};
use crate::abi;
use crate::cursor::{Frontier, Frontiers, ScanCursor, Window, WindowSize};
use crate::error::EvmError;
use crate::params::EvmParams;
use crate::record;
use crate::rpc::LogFilter;
use crate::token::TokenTable;
use crate::watched::Watched;

/// Five halvings take a 1,000-block window to the default 32-block floor.
const MAX_SHRINKS: u8 = 5;

#[derive(Debug, Clone)]
struct Group {
    frontiers: Frontiers,
    members: Vec<Watched>,
}

fn groups(watched: &[Watched], cursors: &BTreeMap<i64, ScanCursor>) -> Vec<Group> {
    let mut by_frontier: BTreeMap<(Option<u64>, Option<u64>), Vec<Watched>> = BTreeMap::new();
    for entry in watched {
        let frontiers = cursors.get(&entry.address_id).map_or((None, None), |cursor| {
            (cursor.frontiers.forward_to, cursor.frontiers.backfill_from)
        });
        by_frontier.entry(frontiers).or_default().push(*entry);
    }
    by_frontier
        .into_iter()
        .map(|((forward_to, backfill_from), members)| Group {
            frontiers: Frontiers { forward_to, backfill_from },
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

pub(super) async fn log_history(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    cursors: &mut BTreeMap<i64, ScanCursor>,
    tip: u64,
    mut size: WindowSize,
) -> WindowSize {
    let params = inputs.params;
    let floor = params.backfill_floor;
    for group in groups(watched, cursors) {
        let mut frontiers = group.frontiers;
        let mut forward_left = inputs.config.max_forward_windows;
        let mut backfill_left = inputs.config.max_backfill_windows;
        let mut shrinks_left = MAX_SHRINKS;
        let mut is_clean = true;
        // Only the first forward window overlaps, because a reorg can only have
        // moved the blocks the previous pass ended on.
        let mut overlap = params.rescan_overlap_blocks();

        loop {
            if inputs.is_out_of_time() {
                is_clean = false;
                break;
            }
            let forward =
                frontiers.next_forward(tip, size.blocks(), overlap).filter(|_| forward_left > 0);
            let backfill =
                frontiers.next_backfill(floor, size.blocks()).filter(|_| backfill_left > 0);
            let Some(window) = forward.or(backfill) else {
                break;
            };

            match read_window(inputs, &group.members, window, tip).await {
                Ok(None) => {
                    is_clean = false;
                    break;
                }
                Ok(Some((records, reached))) => {
                    tracing::debug!(
                        target: TARGET,
                        from = window.from,
                        to = window.to,
                        blocks = window.blocks(),
                        found = records.len(),
                        addresses = group.members.len(),
                        "scanned a log window"
                    );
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
                            overlap = 0;
                            let to = frontiers.forward_to.map_or(reached, |done| done.max(reached));
                            frontiers.apply(Window { to, ..window });
                        }
                        Frontier::Backfill => {
                            backfill_left -= 1;
                            frontiers.apply(window);
                        }
                    }
                    for mut record in records {
                        name_placeholder(cursors, &group.members, &mut record);
                        inputs.events.emit(WalletEvent::TxDetected(record)).await;
                    }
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
            cursors.entry(entry.address_id).or_default().take_frontiers(&frontiers);
        }
        if is_clean {
            size = size.grow();
        }
    }
    size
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
    let mut logs = Vec::new();
    let mut reached = window.to;
    for filter in filters(inputs.params, inputs.tokens, owners, window) {
        let Some(answer) = inputs.in_time(inputs.client.logs(&filter, least)).await else {
            return Ok(None);
        };
        let (found, height) = answer?;
        logs.extend(found);
        reached = reached.min(height);
    }
    let native = inputs.params.has_native_transfer_logs.then(|| inputs.params.native());
    let mut records = record::of_logs(inputs.tokens, native, owners, &logs, tip);
    // Some nodes leave the time out of a log.
    let undated: BTreeSet<u64> = records
        .iter()
        .filter(|record| record.timestamp.is_none())
        .filter_map(|record| record.height)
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
            let time = record.height.and_then(|height| *times.get(&height)?);
            if let Some(unix_secs) = time {
                record.timestamp = i64::try_from(unix_secs).ok();
            }
        }
    }
    Ok(Some((records, reached)))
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
        let mut caught_up = ScanCursor::default();
        caught_up.frontiers = Frontiers { forward_to: Some(100), backfill_from: Some(50) };
        cursors.insert(1, caught_up.clone());
        cursors.insert(2, caught_up);
        let grouped = groups(&members, &cursors);
        assert_eq!(grouped.len(), 2, "the fresh address forms its own group");
        let shared = grouped
            .iter()
            .find(|group| group.frontiers.forward_to == Some(100))
            .expect("the caught-up group");
        assert_eq!(shared.members.len(), 2);
        let fresh = grouped
            .iter()
            .find(|group| group.frontiers.forward_to.is_none())
            .expect("the fresh group");
        assert_eq!(fresh.members.len(), 1);
        assert_eq!(fresh.members[0].address_id, 3);
    }
}
