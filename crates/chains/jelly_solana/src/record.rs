//! Amounts come from the metadata's balance deltas, which cover inner and
//! multi-instruction transfers.

use std::iter;

use jelly_core::{
    Amount, AssetId, TxDetection, TxDirection, TxId, TxOutcome, TxRecord, TxRecordBuilder,
};

use crate::config::NATIVE;
use crate::rpc::{
    ParsedAccountKey, ParsedBody, ParsedInfo, ParsedInstruction, TokenBalance, TransactionMeta,
    TransactionRow,
};
use crate::token::SolanaToken;

const TOKEN_TRANSFERS: [&str; 3] = ["transfer", "transferChecked", "transferCheckedWithFee"];

struct Seen<'a> {
    tx: &'a TransactionRow,
    metadata: &'a TransactionMeta,
    signature: &'a str,
    address: &'a str,
    address_id: i64,
    fee: Option<Amount>,
    tip_slot: u64,
}

pub(crate) fn of_transaction(
    tx: &TransactionRow,
    signature: &str,
    address: &str,
    address_id: i64,
    tokens: &[SolanaToken],
    tip_slot: u64,
) -> Vec<TxRecord> {
    let Some(metadata) = tx.meta.as_ref() else { return Vec::new() };
    let keys = &tx.transaction.message.account_keys;
    let is_fee_payer = keys.first().is_some_and(|key| key.pubkey == address);
    let seen = Seen {
        tx,
        metadata,
        signature,
        address,
        address_id,
        fee: is_fee_payer.then(|| Amount::from(metadata.fee)),
        tip_slot,
    };

    if metadata.err.is_some() {
        if !is_fee_payer {
            return Vec::new();
        }
        return vec![
            seen.record(Parts {
                asset: NATIVE,
                direction: TxDirection::Outgoing,
                amount: Amount::ZERO,
                counterparty: None,
                is_decoded: true,
                outcome: TxOutcome::Failed,
            })
            .build(),
        ];
    }

    let mut records = Vec::new();
    for token in tokens {
        if let Some(record) = seen.token_record(*token) {
            records.push(record);
        }
    }
    if let Some(record) = seen.native_record(&records) {
        records.push(record);
    }
    records
}

/// The token accounts of `address` a transaction names, with their mints. Its token balances leave the
/// owner out of a very old one, where the instruction that opened the account still names it.
pub(crate) fn owned_token_accounts<'a>(
    tx: &'a TransactionRow,
    address: &'a str,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    let keys = &tx.transaction.message.account_keys;
    let metadata = tx.meta.as_ref().filter(|metadata| metadata.err.is_none());
    let held = metadata
        .into_iter()
        .flat_map(|metadata| {
            metadata.pre_token_balances.iter().chain(&metadata.post_token_balances)
        })
        .filter(move |held| held.owner.as_deref() == Some(address))
        .filter_map(|held| {
            Some((keys.get(held.account_index)?.pubkey.as_str(), held.mint.as_str()))
        });
    let opened = metadata
        .into_iter()
        .flat_map(|_| token_bodies(tx))
        .filter(|body| body.kind.starts_with("initializeAccount"))
        .filter_map(|body| body.info.as_ref())
        .filter(move |info| info.owner.as_deref() == Some(address))
        .filter_map(|info| Some((info.account.as_deref()?, info.mint.as_deref()?)));
    held.chain(opened)
}

impl Seen<'_> {
    /// Carries the rent even when zero, so it replaces the figure a send's preview estimated.
    fn token_record(&self, token: SolanaToken) -> Option<TxRecord> {
        let mint = token.mint().to_string();
        let delta = token_delta(self.metadata, self.address, &mint);
        let (direction, amount, counterparty) = if delta == 0 {
            let amount = self.token_self_transfer(&mint)?;
            (TxDirection::SelfTransfer, u128::from(amount), Some(self.address.to_owned()))
        } else {
            let party = token_counterparty(self.metadata, self.address, &mint, delta);
            (direction(delta), delta.unsigned_abs(), party)
        };
        let rent_lamports: u128 =
            self.opened_accounts(&mint).map(|(_, lamports)| u128::from(lamports)).sum();
        let record = self
            .record(Parts {
                asset: token.asset(),
                direction,
                amount: Amount::from_base_units(amount),
                counterparty,
                is_decoded: token_transfers(self.tx).next().is_some(),
                outcome: TxOutcome::Success,
            })
            .rent(Amount::from_base_units(rent_lamports))
            .build();
        Some(record)
    }

    /// Between two accounts the address owns, or one and itself, which leaves no delta.
    fn token_self_transfer(&self, mint: &str) -> Option<u64> {
        let keys = &self.tx.transaction.message.account_keys;
        let metadata = self.metadata;
        let is_own = |account: &str| {
            metadata.pre_token_balances.iter().chain(&metadata.post_token_balances).any(|held| {
                held.mint == mint
                    && held.owner.as_deref() == Some(self.address)
                    && keys.get(held.account_index).is_some_and(|key| key.pubkey == account)
            })
        };
        token_transfers(self.tx)
            .filter(|info| info.source.as_deref().is_some_and(is_own))
            .filter(|info| info.destination.as_deref().is_some_and(is_own))
            .filter_map(ParsedInfo::token_units)
            .find(|amount| *amount > 0)
    }

    /// Rent that `token_records` carry belongs to moving the tokens. It's added back to the
    /// SOL delta, and the accounts it opened are never the SOL counterparty.
    fn native_record(&self, token_records: &[TxRecord]) -> Option<TxRecord> {
        let keys = &self.tx.transaction.message.account_keys;
        let index = keys.iter().position(|key| key.pubkey == self.address)?;
        let is_fee_payer = index == 0;
        let mut opened = Vec::new();
        let mut rent_lamports = 0;
        for record in token_records {
            let AssetId::Token(token) = record.asset else { continue };
            for (account, lamports) in self.opened_accounts(token.contract()) {
                opened.push(account);
                rent_lamports += i128::from(lamports);
            }
        }
        let moved = native_delta(self.metadata, index, is_fee_payer) + rent_lamports;
        let self_transfer =
            if moved == 0 { native_self_transfer(self.tx, self.address) } else { None };
        let is_fee_only = token_records.is_empty();
        if moved == 0 && self_transfer.is_none() && !(is_fee_payer && is_fee_only) {
            return None;
        }
        let (direction, amount, counterparty, is_decoded) = if let Some(lamports) = self_transfer {
            (TxDirection::SelfTransfer, u128::from(lamports), Some(self.address.to_owned()), true)
        } else {
            let named = decoded_native_counterparty(self.tx, self.address, moved, &opened);
            let is_decoded = named.is_some();
            let party = named
                .or_else(|| native_counterparty(self.metadata, keys, self.address, moved, &opened));
            (direction(moved), moved.unsigned_abs(), party, is_decoded)
        };
        let record = self
            .record(Parts {
                asset: NATIVE,
                direction,
                amount: Amount::from_base_units(amount),
                counterparty,
                is_decoded,
                outcome: TxOutcome::Success,
            })
            .build();
        Some(record)
    }

    fn opened_accounts(&self, mint: &str) -> impl Iterator<Item = (&str, u64)> {
        let keys = &self.tx.transaction.message.account_keys;
        let metadata = self.metadata;
        metadata
            .post_token_balances
            .iter()
            .filter(move |after| after.mint == mint)
            .filter(move |after| {
                metadata
                    .pre_token_balances
                    .iter()
                    .all(|before| before.account_index != after.account_index)
            })
            .filter_map(move |opened| {
                let account = keys.get(opened.account_index)?.pubkey.as_str();
                let kept = u64::try_from(lamport_delta(metadata, opened.account_index));
                Some((account, self.paid_into(account, kept.unwrap_or(0))))
            })
    }

    /// How many of the lamports a new account kept came from the address. An account closed and
    /// opened again keeps only what was paid in last.
    fn paid_into(&self, account: &str, kept_lamports: u64) -> u64 {
        let fundings: Vec<(&str, u64)> = in_order(self.tx)
            .filter_map(system_info)
            .filter(|info| {
                info.new_account.as_deref().or(info.destination.as_deref()) == Some(account)
            })
            .filter_map(|info| Some((info.source.as_deref()?, info.lamports?)))
            .collect();
        let mut left = kept_lamports;
        let mut paid = 0;
        for &(source, lamports) in fundings.iter().rev() {
            let counted = lamports.min(left);
            left -= counted;
            if source == self.address {
                paid += counted;
            }
        }
        paid
    }

    fn record(&self, parts: Parts) -> TxRecordBuilder {
        let mut builder = TxRecord::builder(
            parts.asset,
            self.address_id,
            TxId::new(parts.asset.chain(), self.signature),
            parts.direction,
            parts.amount,
        )
        .outcome(parts.outcome)
        .detection(if parts.is_decoded { TxDetection::Full } else { TxDetection::BalanceDelta })
        .confirmed_at(self.tx.slot, self.tx.block_time, self.tip_slot)
        .reference(&memo(self.tx));
        if let Some(fee) = self.fee {
            builder = builder.fee(fee);
        }
        if let Some(party) = parts.counterparty {
            builder = builder.counterparty(party);
        }
        builder
    }
}

struct Parts {
    asset: AssetId,
    direction: TxDirection,
    amount: Amount,
    counterparty: Option<String>,
    is_decoded: bool,
    outcome: TxOutcome,
}

fn memo(tx: &TransactionRow) -> String {
    let instructions = tx.transaction.message.instructions.iter();
    instructions.filter_map(ParsedInstruction::memo).collect::<Vec<_>>().join(" ")
}

fn native_delta(metadata: &TransactionMeta, index: usize, is_fee_payer: bool) -> i128 {
    let fee = if is_fee_payer { i128::from(metadata.fee) } else { 0 };
    lamport_delta(metadata, index) + fee
}

fn lamport_delta(metadata: &TransactionMeta, index: usize) -> i128 {
    let pre = i128::from(metadata.pre_balances.get(index).copied().unwrap_or(0));
    let post = i128::from(metadata.post_balances.get(index).copied().unwrap_or(0));
    post - pre
}

const fn direction(delta: i128) -> TxDirection {
    if delta > 0 { TxDirection::Incoming } else { TxDirection::Outgoing }
}

fn sum_owned(balances: &[TokenBalance], owner: &str, mint: &str) -> i128 {
    balances
        .iter()
        .filter(|entry| entry.mint == mint && entry.owner.as_deref() == Some(owner))
        .map(|entry| i128::from(entry.ui_token_amount.amount))
        .sum()
}

fn token_delta(metadata: &TransactionMeta, owner: &str, mint: &str) -> i128 {
    sum_owned(&metadata.post_token_balances, owner, mint)
        - sum_owned(&metadata.pre_token_balances, owner, mint)
}

fn token_counterparty(
    metadata: &TransactionMeta,
    address: &str,
    mint: &str,
    our_delta: i128,
) -> Option<String> {
    let mut owners: Vec<&str> = Vec::new();
    for entry in metadata.pre_token_balances.iter().chain(metadata.post_token_balances.iter()) {
        if entry.mint != mint {
            continue;
        }
        if let Some(owner) = entry.owner.as_deref()
            && owner != address
            && !owners.contains(&owner)
        {
            owners.push(owner);
        }
    }
    owners
        .into_iter()
        .map(|owner| (owner, token_delta(metadata, owner, mint)))
        .filter(|(_, delta)| *delta != 0 && (*delta > 0) != (our_delta > 0))
        .max_by_key(|(_, delta)| delta.abs())
        .map(|(owner, _)| owner.to_owned())
}

fn native_counterparty(
    metadata: &TransactionMeta,
    keys: &[ParsedAccountKey],
    address: &str,
    our_delta: i128,
    skipped: &[&str],
) -> Option<String> {
    let mut best: Option<(&str, i128)> = None;
    for (index, key) in keys.iter().enumerate() {
        if key.pubkey == address || skipped.contains(&key.pubkey.as_str()) {
            continue;
        }
        let delta = lamport_delta(metadata, index);
        if delta == 0 || (delta > 0) == (our_delta > 0) {
            continue;
        }
        if best.is_none_or(|(_, seen)| delta.abs() > seen.abs()) {
            best = Some((key.pubkey.as_str(), delta));
        }
    }
    best.map(|(key, _)| key.to_owned())
}

fn all_instructions(tx: &TransactionRow) -> impl Iterator<Item = &ParsedInstruction> {
    let inner = tx.meta.iter().flat_map(|metadata| {
        metadata.inner_instructions.iter().flat_map(|group| group.instructions.iter())
    });
    tx.transaction.message.instructions.iter().chain(inner)
}

/// Each instruction before the calls it made, as they ran.
fn in_order(tx: &TransactionRow) -> impl Iterator<Item = &ParsedInstruction> {
    let groups =
        tx.meta.as_ref().map_or(&[][..], |metadata| metadata.inner_instructions.as_slice());
    tx.transaction.message.instructions.iter().enumerate().flat_map(move |(index, outer)| {
        let calls = groups.iter().filter(move |group| group.index == index);
        iter::once(outer).chain(calls.flat_map(|group| &group.instructions))
    })
}

fn system_info(instruction: &ParsedInstruction) -> Option<&ParsedInfo> {
    if instruction.program.as_deref() != Some("system") {
        return None;
    }
    instruction.body()?.info.as_ref()
}

/// What the token programs ran, the instructions inside a batch included.
fn token_bodies(tx: &TransactionRow) -> impl Iterator<Item = &ParsedBody> {
    all_instructions(tx)
        .filter(|instruction| {
            matches!(instruction.program.as_deref(), Some("spl-token" | "spl-token-2022"))
        })
        .filter_map(ParsedInstruction::body)
        .flat_map(|body| {
            let batched = body.info.iter().flat_map(|info| &info.instructions);
            iter::once(body).chain(batched)
        })
}

fn token_transfers(tx: &TransactionRow) -> impl Iterator<Item = &ParsedInfo> {
    token_bodies(tx)
        .filter(|body| TOKEN_TRANSFERS.contains(&body.kind.as_str()))
        .filter_map(|body| body.info.as_ref())
}

fn decoded_native_counterparty(
    tx: &TransactionRow,
    address: &str,
    our_delta: i128,
    skipped: &[&str],
) -> Option<String> {
    all_instructions(tx)
        .filter_map(system_info)
        .filter_map(|info| {
            let source = info.source.as_deref()?;
            let destination = info.destination.as_deref()?;
            Some(if our_delta > 0 { (destination, source) } else { (source, destination) })
        })
        .find(|&(ours, party)| ours == address && party != address && !skipped.contains(&party))
        .map(|(_, party)| party.to_owned())
}

fn native_self_transfer(tx: &TransactionRow, address: &str) -> Option<u64> {
    all_instructions(tx)
        .filter_map(system_info)
        .find(|info| {
            info.source.as_deref() == Some(address) && info.destination.as_deref() == Some(address)
        })
        .map(|info| info.lamports.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use jelly_core::TokenId;
    use serde_json::{Value, json};

    use super::*;
    use crate::fixtures::{listed_tokens, tracked};
    use crate::pending::Tracked;
    use crate::rpc::Parsed;
    use crate::rpc::{
        InnerInstructions, ParsedMessage, ParsedTransaction, TransactionFailure, UiTokenAmount,
    };

    fn keys(list: &[&str]) -> Vec<ParsedAccountKey> {
        list.iter().map(|key| ParsedAccountKey { pubkey: (*key).to_owned() }).collect()
    }

    fn balance(account_index: usize, owner: &str, mint: &str, amount: u64) -> TokenBalance {
        TokenBalance {
            account_index,
            mint: mint.to_owned(),
            owner: Some(owner.to_owned()),
            ui_token_amount: UiTokenAmount { amount },
        }
    }

    fn transaction(
        accounts: &[&str],
        instructions: Vec<ParsedInstruction>,
        metadata: TransactionMeta,
    ) -> TransactionRow {
        TransactionRow {
            slot: 100,
            block_time: Some(1_700_000_000),
            transaction: ParsedTransaction {
                message: ParsedMessage { account_keys: keys(accounts), instructions },
            },
            meta: Some(metadata),
        }
    }

    fn sample_metadata() -> TransactionMeta {
        TransactionMeta {
            err: None,
            fee: 5_000,
            pre_balances: Vec::new(),
            post_balances: Vec::new(),
            pre_token_balances: Vec::new(),
            post_token_balances: Vec::new(),
            inner_instructions: Vec::new(),
        }
    }

    #[test]
    fn the_fee_payers_delta_has_its_fee_stripped_out() {
        let metadata = TransactionMeta {
            pre_balances: vec![10_000, 0],
            post_balances: vec![4_000, 1_000],
            ..sample_metadata()
        };
        assert_eq!(
            native_delta(&metadata, 0, true),
            -1_000,
            "six thousand out, five of it the fee"
        );
        assert_eq!(native_delta(&metadata, 1, false), 1_000);
        assert_eq!(native_delta(&metadata, 9, false), 0, "an index the metadata does not cover");
    }

    #[test]
    fn a_token_delta_sums_every_account_the_owner_holds_for_the_mint() {
        let mint = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
        let metadata = TransactionMeta {
            pre_token_balances: vec![balance(1, "me", mint, 100), balance(2, "me", mint, 50)],
            post_token_balances: vec![balance(1, "me", mint, 20), balance(2, "me", mint, 50)],
            ..sample_metadata()
        };
        assert_eq!(token_delta(&metadata, "me", mint), -80);
        assert_eq!(token_delta(&metadata, "you", mint), 0);
        assert_eq!(token_delta(&metadata, "me", "another mint"), 0);
    }

    #[test]
    fn a_counterparty_is_the_largest_opposite_movement() {
        let mint = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
        let metadata = TransactionMeta {
            pre_token_balances: vec![
                balance(1, "me", mint, 100),
                balance(2, "small", mint, 0),
                balance(3, "big", mint, 0),
            ],
            post_token_balances: vec![
                balance(1, "me", mint, 0),
                balance(2, "small", mint, 10),
                balance(3, "big", mint, 90),
            ],
            ..sample_metadata()
        };
        assert_eq!(token_counterparty(&metadata, "me", mint, -100).as_deref(), Some("big"));

        let accounts = keys(&["me", "peer", "unchanged"]);
        let lamports = TransactionMeta {
            pre_balances: vec![10_000, 0, 7],
            post_balances: vec![4_000, 1_000, 7],
            ..metadata
        };
        assert_eq!(
            native_counterparty(&lamports, &accounts, "me", -1_000, &[]).as_deref(),
            Some("peer")
        );
        assert_eq!(native_counterparty(&lamports, &accounts, "me", 1_000, &[]), None);
        assert_eq!(native_counterparty(&lamports, &accounts, "me", -1_000, &["peer"]), None);
    }

    #[test]
    fn a_token_movement_of_nothing_is_never_recorded() {
        let mint = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
        let poisoned = transaction(
            &["lookalike", "me"],
            Vec::new(),
            TransactionMeta {
                pre_balances: vec![10_000, 7],
                post_balances: vec![5_000, 7],
                pre_token_balances: vec![
                    balance(2, "lookalike", mint, 0),
                    balance(3, "me", mint, 9),
                ],
                post_token_balances: vec![
                    balance(2, "lookalike", mint, 0),
                    balance(3, "me", mint, 9),
                ],
                ..sample_metadata()
            },
        );
        assert!(of_transaction(&poisoned, "sig", "me", 4, &listed_tokens(), 100).is_empty());
    }

    fn system(kind: &str, info: ParsedInfo) -> ParsedInstruction {
        ParsedInstruction {
            program: Some(String::from("system")),
            parsed: Some(Parsed::Body(Box::new(ParsedBody {
                kind: kind.to_owned(),
                info: Some(info),
            }))),
        }
    }

    fn info(fields: Value) -> ParsedInfo {
        serde_json::from_value(fields).expect("parsed fields as a node answers them")
    }

    fn create_account(created: &str, lamports: u64) -> ParsedInstruction {
        create_account_from("me", created, lamports)
    }

    fn create_account_from(payer: &str, created: &str, lamports: u64) -> ParsedInstruction {
        let fields = json!({ "source": payer, "newAccount": created, "lamports": lamports });
        system("createAccount", info(fields))
    }

    fn transfer(destination: &str, lamports: u64) -> ParsedInstruction {
        let fields = json!({ "source": "me", "destination": destination, "lamports": lamports });
        system("transfer", info(fields))
    }

    /// "me" pays the fee and sends 10 USDC from "mine" to "peer"'s new account "opened".
    /// "other" holds no tokens.
    fn usdc_send(
        instructions: Vec<ParsedInstruction>,
        pre_balances: Vec<u64>,
        post_balances: Vec<u64>,
    ) -> TransactionRow {
        let mint = TokenId::UsdcSpl.contract();
        transaction(
            &["me", "mine", "opened", "other"],
            instructions,
            TransactionMeta {
                pre_balances,
                post_balances,
                pre_token_balances: vec![balance(1, "me", mint, 50)],
                post_token_balances: vec![balance(1, "me", mint, 40), balance(2, "peer", mint, 10)],
                ..sample_metadata()
            },
        )
    }

    /// As `agave/transaction-status/src/parse_system.rs` parses it.
    fn create_account_allow_prefund(payer: Option<(&str, u64)>) -> ParsedInstruction {
        let mut fields = json!({
            "newAccount": "opened",
            "owner": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
            "space": 165,
        });
        if let Some((source, lamports)) = payer {
            fields["source"] = json!(source);
            fields["lamports"] = json!(lamports);
        }
        system("createAccountAllowPrefund", info(fields))
    }

    #[test]
    fn the_rent_of_the_account_a_token_send_opened_is_its_own_and_no_sol_movement() {
        for (funding, lamports_before, rent_lamports) in [
            (create_account("opened", 2_000), 0, 2_000),
            (transfer("opened", 1_999), 1, 1_999),
            (create_account_allow_prefund(Some(("me", 2_000))), 0, 2_000),
            (create_account_allow_prefund(Some(("me", 1_999))), 1, 1_999),
        ] {
            let tx = usdc_send(
                vec![funding],
                vec![100_000, 2_000, lamports_before, 0],
                vec![93_000 + lamports_before, 2_000, 2_000, 0],
            );
            let records = of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 100);
            assert_eq!(records.len(), 1, "{records:?}");
            let record = &records[0];
            assert_eq!(record.asset, AssetId::Token(TokenId::UsdcSpl.into()));
            assert_eq!(record.fee, Some(Amount::from_base_units(5_000)), "the network fee alone");
            assert_eq!(record.rent, Some(Amount::from_base_units(rent_lamports)));
        }
    }

    #[test]
    fn an_account_opened_without_a_payer_costs_the_sender_no_rent() {
        let tx = usdc_send(
            vec![create_account_allow_prefund(None)],
            vec![100_000, 2_000, 2_000, 0],
            vec![95_000, 2_000, 2_000, 0],
        );
        let records = of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 100);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].asset, AssetId::Token(TokenId::UsdcSpl.into()));
        assert_eq!(records[0].rent, Some(Amount::ZERO));
    }

    /// The rent "me" paid came back when "me" closed the account. "other" opened it again, and "me"
    /// sent "other" as much.
    #[test]
    fn bug_sol_sent_to_whoever_reopened_an_account_is_a_payment() {
        let associated = || ParsedInstruction { program: None, parsed: None };
        let mut tx = usdc_send(
            vec![associated(), associated(), associated(), transfer("other", 2_000)],
            vec![100_000, 2_000, 0, 50_000],
            vec![93_000, 2_000, 2_000, 50_000],
        );
        let opening = |index, payer| InnerInstructions {
            index,
            instructions: vec![create_account_from(payer, "opened", 2_000)],
        };
        tx.meta.as_mut().expect("metadata").inner_instructions =
            vec![opening(0, "me"), opening(2, "other")];
        let records = of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 100);
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(
            records[0].rent,
            Some(Amount::ZERO),
            "the account keeps the lamports of another"
        );
        let sol = records.iter().find(|record| record.asset == NATIVE).expect("a SOL record");
        assert_eq!((sol.direction, sol.amount.base_units()), (TxDirection::Outgoing, 2_000));
        assert_eq!(sol.counterparty.as_deref(), Some("other"));
    }

    /// "opened" was prefunded with a lamport, and "other" gets 1,000 lamports that only the
    /// balances show.
    #[test]
    fn an_account_the_rent_opened_is_no_party_to_the_sol_the_address_moved_besides() {
        let tx = usdc_send(
            vec![transfer("opened", 1_999)],
            vec![100_000, 2_000, 1, 0],
            vec![92_001, 2_000, 2_000, 1_000],
        );
        let records = of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 100);
        assert_eq!(records.len(), 2, "{records:?}");
        let sol = records.iter().find(|record| record.asset == NATIVE).expect("a SOL record");
        assert_eq!(sol.direction, TxDirection::Outgoing);
        assert_eq!(sol.amount, Amount::from_base_units(1_000));
        assert_eq!(sol.counterparty.as_deref(), Some("other"));
        assert_eq!(sol.detection, TxDetection::BalanceDelta, "no instruction named the payment");
    }

    /// A swap that pays USDT for USDC and opens the address's own USDC account.
    #[test]
    fn the_rent_is_on_the_record_of_the_token_whose_account_it_opened() {
        let usdt = TokenId::UsdtSpl.contract();
        let usdc = TokenId::UsdcSpl.contract();
        let tx = transaction(
            &["me", "my_usdt", "my_usdc", "pool_usdt", "pool_usdc"],
            vec![create_account("my_usdc", 2_000)],
            TransactionMeta {
                pre_balances: vec![100_000, 2_000, 0, 2_000, 2_000],
                post_balances: vec![93_000, 2_000, 2_000, 2_000, 2_000],
                pre_token_balances: vec![
                    balance(1, "me", usdt, 50),
                    balance(3, "pool", usdt, 0),
                    balance(4, "pool", usdc, 50),
                ],
                post_token_balances: vec![
                    balance(1, "me", usdt, 40),
                    balance(2, "me", usdc, 10),
                    balance(3, "pool", usdt, 10),
                    balance(4, "pool", usdc, 40),
                ],
                ..sample_metadata()
            },
        );
        let records = of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 100);
        assert_eq!(records.len(), 2, "a record of each token and none of SOL: {records:?}");
        let rent_of = |token: TokenId| {
            records.iter().find(|record| record.asset == AssetId::Token(token.into()))?.rent
        };
        assert_eq!(rent_of(TokenId::UsdcSpl), Some(Amount::from_base_units(2_000)));
        assert_eq!(rent_of(TokenId::UsdtSpl), Some(Amount::ZERO));
    }

    #[test]
    fn sol_paid_into_anything_but_a_new_account_of_a_moved_token_is_a_sol_movement() {
        for untracked in [None, Some("an untracked mint")] {
            let mut tx = usdc_send(
                vec![create_account("opened", 2_000), create_account("other", 50_000)],
                vec![100_000, 2_000, 0, 0],
                vec![43_000, 2_000, 2_000, 50_000],
            );
            if let Some(mint) = untracked
                && let Some(metadata) = tx.meta.as_mut()
            {
                metadata.post_token_balances.push(balance(3, "me", mint, 1));
            }
            let records = of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 100);
            assert_eq!(records.len(), 2, "{untracked:?}: {records:?}");
            let sol = records.iter().find(|record| record.asset == NATIVE).expect("a SOL record");
            assert_eq!(sol.direction, TxDirection::Outgoing);
            assert_eq!(sol.amount, Amount::from_base_units(50_000), "{untracked:?}");
            assert_eq!(sol.counterparty.as_deref(), Some("other"));
        }
    }

    fn sol_movement(
        accounts: &[&str],
        instructions: Vec<ParsedInstruction>,
        pre_balances: Vec<u64>,
        post_balances: Vec<u64>,
    ) -> TxRecord {
        let tx = transaction(
            accounts,
            instructions,
            TransactionMeta { pre_balances, post_balances, ..sample_metadata() },
        );
        let records = of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 100);
        assert_eq!(records.len(), 1, "{records:?}");
        records.into_iter().next().expect("one record")
    }

    #[test]
    fn bug_a_payment_beside_a_self_transfer_is_recorded_with_what_left_the_address() {
        let record = sol_movement(
            &["me", "peer"],
            vec![transfer("me", 1), transfer("peer", 50_000)],
            vec![100_000, 0],
            vec![45_000, 50_000],
        );
        assert_eq!(
            (record.direction, record.amount, record.counterparty.as_deref()),
            (TxDirection::Outgoing, Amount::from_base_units(50_000), Some("peer")),
            "the lamport sent back to the address hides none of the 50,000 it paid the peer"
        );
    }

    /// A program pays SOL out of an account it owns without a transfer instruction.
    #[test]
    fn bug_income_is_never_credited_to_an_account_the_address_paid() {
        let record = sol_movement(
            &["me", "tip", "pool"],
            vec![transfer("tip", 1_000)],
            vec![100_000, 0, 90_000],
            vec![154_000, 1_000, 30_000],
        );
        assert_eq!(record.direction, TxDirection::Incoming);
        assert_eq!(record.amount, Amount::from_base_units(59_000));
        assert_eq!(
            record.counterparty.as_deref(),
            Some("pool"),
            "the pool paid the address, and the tip account was paid by it"
        );
    }

    fn failed_transfer() -> TransactionRow {
        transaction(
            &["me", "peer"],
            Vec::new(),
            TransactionMeta {
                err: Some(TransactionFailure::new("InstructionError")),
                ..sample_metadata()
            },
        )
    }

    #[test]
    fn a_failed_transaction_gives_the_fee_payer_a_fee_and_everyone_else_nothing() {
        let tx = failed_transfer();
        let mine = of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 100);
        assert_eq!(mine.len(), 1);
        let record = &mine[0];
        assert_eq!(record.outcome, TxOutcome::Failed);
        assert_eq!(record.amount, Amount::ZERO);
        assert_eq!(record.fee, Some(Amount::from_base_units(5_000)));
        assert!(of_transaction(&tx, "sig", "peer", 8, &listed_tokens(), 100).is_empty());
    }

    #[test]
    fn a_failed_send_reads_the_same_from_its_follow_up_and_from_the_walk() {
        let walked = of_transaction(&failed_transfer(), "sig", "me", 7, &listed_tokens(), 100);
        let walked = walked.first().expect("the fee payer has a record");
        for asset in [NATIVE, AssetId::Token(TokenId::UsdcSpl.into())] {
            let sent = Tracked { payer: String::from("me"), asset, ..tracked("sig", 7) };
            let followed = sent.landed_record(100, 100, true);
            assert_eq!(
                (followed.asset, followed.amount),
                (walked.asset, walked.amount),
                "{asset:?}: two records for one transaction leave two rows or a flipping amount"
            );
        }
    }

    /// As `agave/transaction-status/src/parse_token.rs` parses a transfer and a burn in one batch.
    fn batch(destination: &str) -> ParsedInstruction {
        let transfer = json!({ "type": "transferChecked", "info": {
            "authority": "me",
            "source": "mine",
            "destination": destination,
            "mint": TokenId::UsdcSpl.contract(),
            "tokenAmount": { "amount": "10", "decimals": 6 },
        } });
        let burn = json!({ "type": "burn", "info": {
            "account": "mine",
            "authority": "me",
            "amount": "5",
            "mint": "an untracked mint",
        } });
        let instruction = json!({
            "program": "spl-token",
            "parsed": { "type": "batch", "info": { "instructions": [transfer, burn] } },
        });
        serde_json::from_value(instruction).expect("an instruction as a node answers it")
    }

    #[test]
    fn bug_a_transfer_inside_a_token_batch_reads_like_any_other() {
        let balances = vec![100_000, 2_000, 2_000, 0];
        let left = vec![95_000, 2_000, 2_000, 0];
        let paid = usdc_send(vec![batch("opened")], balances.clone(), left.clone());
        let records = of_transaction(&paid, "sig", "me", 7, &listed_tokens(), 100);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].detection, TxDetection::Full);

        let mut kept = usdc_send(vec![batch("mine")], balances, left);
        let metadata = kept.meta.as_mut().expect("metadata");
        metadata.post_token_balances = metadata.pre_token_balances.clone();
        let records = of_transaction(&kept, "sig", "me", 7, &listed_tokens(), 100);
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.asset, AssetId::Token(TokenId::UsdcSpl.into()));
        assert_eq!(record.direction, TxDirection::SelfTransfer);
        assert_eq!(record.amount, Amount::from_base_units(10));
    }

    #[test]
    fn bug_a_token_send_to_oneself_reads_the_same_from_its_follow_up_and_from_the_walk() {
        let mint = TokenId::UsdcSpl.contract();
        let balances = json!([{
            "accountIndex": 1,
            "mint": mint,
            "owner": "me",
            "uiTokenAmount": { "amount": "50", "decimals": 6 },
        }]);
        let tx: TransactionRow = serde_json::from_value(json!({
            "slot": 100,
            "blockTime": 1_700_000_000,
            "transaction": { "message": {
                "accountKeys": [{ "pubkey": "me" }, { "pubkey": "mine" }],
                "instructions": [{
                    "program": "spl-token",
                    "parsed": { "type": "transferChecked", "info": {
                        "authority": "me",
                        "source": "mine",
                        "destination": "mine",
                        "mint": mint,
                        "tokenAmount": { "amount": "10", "decimals": 6 },
                    } },
                }],
            } },
            "meta": {
                "fee": 5_000,
                "preBalances": [100_000, 2_000],
                "postBalances": [95_000, 2_000],
                "preTokenBalances": balances,
                "postTokenBalances": balances,
            },
        }))
        .expect("a transaction as a node answers it");
        let sent = Tracked {
            payer: String::from("me"),
            asset: AssetId::Token(TokenId::UsdcSpl.into()),
            amount: 10,
            recipient: String::from("me"),
            ..tracked("sig", 7)
        };
        let followed = sent.landed_record(100, 100, false);
        let walked = of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 100);
        let read: Vec<(AssetId, TxDirection, Amount)> =
            walked.iter().map(|record| (record.asset, record.direction, record.amount)).collect();
        assert_eq!(
            read,
            [(followed.asset, followed.direction, followed.amount)],
            "one send leaves one row, not its USDC beside a SOL payment of nothing"
        );
    }

    #[test]
    fn a_transaction_with_no_metadata_gives_no_records() {
        let tx = TransactionRow {
            slot: 1,
            block_time: None,
            transaction: ParsedTransaction {
                message: ParsedMessage { account_keys: keys(&["me"]), instructions: Vec::new() },
            },
            meta: None,
        };
        assert!(of_transaction(&tx, "sig", "me", 7, &listed_tokens(), 1).is_empty());
    }
}
