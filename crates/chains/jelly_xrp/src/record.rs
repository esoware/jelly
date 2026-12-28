use jelly_core::{Amount, TxDirection, TxId, TxOutcome, TxRecord};
use serde_json::Value;

use crate::client::parse_drops;
use crate::config::{CHAIN, RIPPLE_EPOCH_UNIX_SECONDS, XRP};
use crate::error::XrpError;
use crate::watched::Watched;

/// XLS-68's `spfSponsorFee`.
const SPONSORED_FEE: u64 = 1;

enum Change {
    Created,
    Modified,
    Deleted,
}

fn balance_delta(metadata: &Value, owner: &str) -> Result<Option<i128>, XrpError> {
    let mut delta_drops = None;
    let nodes = metadata["AffectedNodes"].as_array().ok_or(XrpError::Protocol)?;
    for node in nodes {
        let (entry, change) = if let Some(entry) = node.get("ModifiedNode") {
            (entry, Change::Modified)
        } else if let Some(entry) = node.get("CreatedNode") {
            (entry, Change::Created)
        } else if let Some(entry) = node.get("DeletedNode") {
            (entry, Change::Deleted)
        } else {
            return Err(XrpError::Protocol);
        };
        if entry["LedgerEntryType"] != "AccountRoot" {
            continue;
        }
        let Some(fields) = entry.get(match change {
            Change::Created => "NewFields",
            Change::Modified | Change::Deleted => "FinalFields",
        }) else {
            // rippled writes no fields for an account the transaction only threads.
            if matches!(change, Change::Modified) && entry.get("PreviousFields").is_none() {
                continue;
            }
            return Err(XrpError::Protocol);
        };
        if fields["Account"] != owner {
            continue;
        }
        let final_drops = parse_drops(fields["Balance"].as_str().ok_or(XrpError::Protocol)?)?;
        let previous_drops = || {
            entry
                .pointer("/PreviousFields/Balance")
                .and_then(Value::as_str)
                .map(parse_drops)
                .transpose()
                .map(|previous| previous.unwrap_or(final_drops))
        };
        let (before_drops, after_drops) = match change {
            Change::Created => (0, final_drops),
            Change::Modified => (previous_drops()?, final_drops),
            Change::Deleted => (previous_drops()?, 0),
        };
        delta_drops = Some(i128::from(after_drops) - i128::from(before_drops));
    }
    Ok(delta_drops)
}

pub(crate) fn of_transaction(
    row: &Value,
    entry: &Watched,
    tip: u32,
) -> Result<Option<TxRecord>, XrpError> {
    let owner = entry.address.as_str();
    if row["validated"] != true {
        return Err(XrpError::Protocol);
    }
    let tx = tx_fields(row);
    let metadata = &row["meta"];
    let hash = transaction_hash(row)?;
    let sender = tx["Account"].as_str().ok_or(XrpError::Protocol)?;
    let is_sent_by_owner = sender == owner;
    let has_fee_sponsor = tx["Sponsor"].is_string()
        && tx["SponsorFlags"].as_u64().is_some_and(|flags| flags & SPONSORED_FEE != 0);
    let is_fee_paid_by_owner =
        !has_fee_sponsor && tx["Delegate"].as_str().unwrap_or(sender) == owner;
    let destination = tx["Destination"].as_str();
    let fee_drops = parse_drops(tx["Fee"].as_str().ok_or(XrpError::Protocol)?)?;
    let outcome =
        if metadata["TransactionResult"].as_str().ok_or(XrpError::Protocol)? == "tesSUCCESS" {
            TxOutcome::Success
        } else {
            TxOutcome::Failed
        };
    // A partial payment can deliver less than its `Amount`, so this reads the balance change.
    let Some(mut delta_drops) = balance_delta(metadata, owner)? else { return Ok(None) };
    if is_fee_paid_by_owner {
        delta_drops += i128::from(fee_drops);
    }
    if delta_drops == 0 && !is_sent_by_owner && !is_fee_paid_by_owner {
        return Ok(None);
    }
    // An XRP-only payment to oneself is temREDUNDANT, so a balance change means a swap.
    let direction = if delta_drops > 0 {
        TxDirection::Incoming
    } else if delta_drops == 0 && is_sent_by_owner && destination == Some(owner) {
        TxDirection::SelfTransfer
    } else {
        TxDirection::Outgoing
    };
    let is_escrow_release =
        matches!(tx["TransactionType"].as_str(), Some("EscrowFinish" | "EscrowCancel"));
    let counterparty = if is_escrow_release && delta_drops > 0 {
        // Any account may submit the release, and `Owner` is the one that funded the escrow.
        tx["Owner"].as_str()
    } else if is_sent_by_owner {
        destination
    } else {
        Some(sender)
    };
    let amount = if outcome == TxOutcome::Failed {
        Amount::ZERO
    } else {
        Amount::from_base_units(delta_drops.unsigned_abs())
    };
    let mut record = TxRecord::builder(
        XRP,
        entry.address_id,
        TxId::new(CHAIN, hash.to_ascii_uppercase()),
        direction,
        amount,
    )
    .outcome(outcome)
    .reference(&destination_tag(tx)?);
    if is_fee_paid_by_owner {
        record = record.fee(Amount::from(fee_drops));
    }
    if let Some(counterparty) = counterparty
        && (counterparty != owner || direction == TxDirection::SelfTransfer)
    {
        record = record.counterparty(counterparty);
    }
    let height = ledger_index(row)?;
    if height > tip {
        return Err(XrpError::Protocol);
    }
    let unix_secs =
        tx["date"].as_i64().and_then(|time| time.checked_add(RIPPLE_EPOCH_UNIX_SECONDS));
    Ok(Some(record.confirmed_at(u64::from(height), unix_secs, u64::from(tip)).build()))
}

fn destination_tag(tx: &Value) -> Result<String, XrpError> {
    let Some(tag) = tx.get("DestinationTag") else { return Ok(String::new()) };
    let tag = tag.as_u64().and_then(|tag| u32::try_from(tag).ok()).ok_or(XrpError::Protocol)?;
    Ok(tag.to_string())
}

/// `account_tx` nests the fields under `tx`, and `tx` returns them flat.
fn tx_fields(row: &Value) -> &Value {
    row.get("tx").unwrap_or(row)
}

pub(crate) fn transaction_hash(row: &Value) -> Result<&str, XrpError> {
    tx_fields(row)["hash"]
        .as_str()
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or(XrpError::Protocol)
}

pub(crate) fn ledger_index(row: &Value) -> Result<u32, XrpError> {
    tx_fields(row)["ledger_index"]
        .as_u64()
        .and_then(|index| u32::try_from(index).ok())
        .ok_or(XrpError::Protocol)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::json;

    use super::*;

    const OWNER: &str = "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY";

    fn watched(address: &str) -> Watched {
        Watched { address_id: 1, address: address.to_owned() }
    }

    fn owner() -> Watched {
        watched(OWNER)
    }

    #[test]
    fn partial_payments_credit_the_ledger_change_not_the_requested_amount() {
        let metadata = json!({"TransactionResult":"tesSUCCESS","delivered_amount":"1","AffectedNodes":[{
            "ModifiedNode":{"LedgerEntryType":"AccountRoot","PreviousFields":{"Balance":"1000000"},
            "FinalFields":{"Account":OWNER,"Balance":"1000001"}}
        }]});
        assert_eq!(balance_delta(&metadata, OWNER).unwrap(), Some(1));
        let row = json!({"validated":true,"hash":"AB".repeat(32),"ledger_index":50000,
            "Account":"rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh","Destination":OWNER,"Fee":"10",
            "Flags":131_072,"Amount":"99999999999999999","meta":metadata});
        let record = of_transaction(&row, &owner(), 50000).unwrap().unwrap();
        assert_eq!(record.amount.base_units(), 1);
        assert_eq!(record.direction, TxDirection::Incoming);
        assert_eq!(record.fee, None);
    }

    #[test]
    fn account_creation_and_deletion_use_zero_on_the_missing_side() {
        let created = json!({"AffectedNodes":[{"CreatedNode":{"LedgerEntryType":"AccountRoot",
            "NewFields":{"Account":OWNER,"Balance":"1000000"}}}]});
        let deleted = json!({"AffectedNodes":[{"DeletedNode":{"LedgerEntryType":"AccountRoot",
            "FinalFields":{"Account":OWNER,"Balance":"1000000"}}}]});
        assert_eq!(balance_delta(&created, OWNER).unwrap(), Some(1_000_000));
        assert_eq!(balance_delta(&deleted, OWNER).unwrap(), Some(-1_000_000));
    }

    #[test]
    fn a_threaded_only_account_root_is_skipped_but_other_missing_fields_are_not() {
        let threaded = json!({"ModifiedNode":{"LedgerEntryType":"AccountRoot",
            "LedgerIndex":"BF".repeat(32),"PreviousTxnID":"AB".repeat(32),"PreviousTxnLgrSeq":1}});
        let owner_node = json!({"ModifiedNode":{"LedgerEntryType":"AccountRoot",
            "PreviousFields":{"Balance":"1000000"},"FinalFields":{"Account":OWNER,"Balance":"999990"}}});
        let metadata = json!({"AffectedNodes":[owner_node, threaded]});
        assert_eq!(balance_delta(&metadata, OWNER).unwrap(), Some(-10));
        let only_threaded = json!({"AffectedNodes":[threaded]});
        assert_eq!(balance_delta(&only_threaded, OWNER).unwrap(), None);

        let without_final = json!({"AffectedNodes":[{"ModifiedNode":{"LedgerEntryType":"AccountRoot",
            "PreviousFields":{"Balance":"1000000"}}}]});
        let created_bare =
            json!({"AffectedNodes":[{"CreatedNode":{"LedgerEntryType":"AccountRoot"}}]});
        let deleted_bare =
            json!({"AffectedNodes":[{"DeletedNode":{"LedgerEntryType":"AccountRoot"}}]});
        for metadata in [without_final, created_bare, deleted_bare] {
            assert!(matches!(balance_delta(&metadata, OWNER), Err(XrpError::Protocol)));
        }
    }

    #[test]
    fn a_trust_set_that_threads_its_issuer_records_the_owners_fee() {
        let row = json!({"validated":true,"hash":"63".repeat(32),"ledger_index":40_010_838,
        "Account":OWNER,"TransactionType":"TrustSet","Fee":"12","meta":{
        "TransactionResult":"tesSUCCESS","AffectedNodes":[
            {"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                "PreviousFields":{"Balance":"20000000","OwnerCount":0},
                "FinalFields":{"Account":OWNER,"Balance":"19999988","OwnerCount":1}}},
            {"ModifiedNode":{"LedgerEntryType":"AccountRoot","LedgerIndex":"BF".repeat(32),
                "PreviousTxnID":"AB".repeat(32),"PreviousTxnLgrSeq":40_000_000}},
        ]}});
        let record = of_transaction(&row, &owner(), 40_010_838).unwrap().unwrap();
        assert_eq!(record.amount, Amount::ZERO);
        assert_eq!(record.fee, Some(Amount::from(12u64)));
        assert_eq!(record.reference.as_deref(), Some(""), "it was read and names no tag");
    }

    /// Mainnet row. Fee rule: xrpl.org/docs/references/protocol/transactions/common-fields.
    #[test]
    fn bug_a_transaction_its_delegate_paid_for_moves_no_xrp_of_the_account() {
        let account = "rEkWpCeherNQv9CDkYw6ZicYHuJuAgLRbt";
        let delegate = "rf3Xo1DxCCMCwtLcqd887qBvRagQoacgUe";
        let row = json!({"validated":true,"ledger_index":108_738_788,
        "hash":"2831F2BF5A8441B1CE7167852F9FBFAEBE418CB265943725E175C8514C217F1B",
        "Account":account,"Delegate":delegate,"TransactionType":"OfferCreate","Fee":"12",
        "meta":{"TransactionResult":"tesSUCCESS","AffectedNodes":[
            {"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                "PreviousFields":{"Balance":"40389492"},
                "FinalFields":{"Account":delegate,"Balance":"40389480"}}},
            {"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                "PreviousFields":{"Sequence":108_475_166},
                "FinalFields":{"Account":account,"Balance":"1578506696"}}},
        ]}});
        let record = of_transaction(&row, &watched(account), 108_738_788).unwrap().unwrap();
        assert_eq!(
            (record.direction, record.amount, record.fee),
            (TxDirection::Outgoing, Amount::ZERO, None)
        );
    }

    #[test]
    fn a_delegate_is_recorded_as_paying_only_the_fee_of_what_it_submits() {
        let account = "rEkWpCeherNQv9CDkYw6ZicYHuJuAgLRbt";
        let row = json!({"validated":true,"hash":"3C".repeat(32),"ledger_index":50_000,
        "Account":account,"Delegate":OWNER,"TransactionType":"OfferCreate","Fee":"12",
        "meta":{"TransactionResult":"tesSUCCESS","AffectedNodes":[
            {"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                "PreviousFields":{"Balance":"40389492"},
                "FinalFields":{"Account":OWNER,"Balance":"40389480"}}},
        ]}});
        let record = of_transaction(&row, &owner(), 50_000).unwrap().unwrap();
        assert_eq!((record.direction, record.amount), (TxDirection::Outgoing, Amount::ZERO));
        assert_eq!(record.fee, Some(Amount::from(12u64)));
    }

    #[test]
    fn a_fee_a_sponsor_paid_is_no_income_of_the_sender() {
        // XLS-68's fields on a payment of 2 XRP. No ledger has such a row before the amendment.
        let sponsor = "rpovzf6QeFY2WWHZqQJJcTNGC7Wtv3ev95";
        let row = |flags: u32, before_drops: &str| {
            json!({"validated":true,"hash":"4D".repeat(32),"ledger_index":50_000,"Account":OWNER,
            "Destination":"rf3Xo1DxCCMCwtLcqd887qBvRagQoacgUe","TransactionType":"Payment",
            "Amount":"2000000","Fee":"12","Sponsor":sponsor,"SponsorFlags":flags,
            "meta":{"TransactionResult":"tesSUCCESS","AffectedNodes":[
                {"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                    "PreviousFields":{"Balance":"40000012"},
                    "FinalFields":{"Account":sponsor,"Balance":"40000000"}}},
                {"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                    "PreviousFields":{"Balance":before_drops},
                    "FinalFields":{"Account":OWNER,"Balance":"8000000"}}},
            ]}})
        };
        let read = |row: &Value| {
            let record = of_transaction(row, &owner(), 50_000).unwrap().unwrap();
            (record.direction, record.amount.base_units(), record.fee.map(Amount::base_units))
        };
        // Flag 1 sponsors the fee, and flag 2 only the reserve.
        assert_eq!(read(&row(1, "10000000")), (TxDirection::Outgoing, 2_000_000, None));
        assert_eq!(read(&row(3, "10000000")), (TxDirection::Outgoing, 2_000_000, None));
        assert_eq!(read(&row(2, "10000012")), (TxDirection::Outgoing, 2_000_000, Some(12)));
        let paid = of_transaction(&row(1, "10000000"), &watched(sponsor), 50_000).unwrap().unwrap();
        assert_eq!((paid.direction, paid.amount), (TxDirection::Outgoing, Amount::from(12u64)));
    }

    /// Mainnet row.
    #[test]
    fn bug_xrp_spent_on_another_currency_is_recorded_as_having_left_the_account() {
        let account = "rHzDQZ4eCaBubGMJye8W2HBKLvJgNrAYSG";
        let row = json!({"validated":true,"ledger_index":109_210_563,
        "hash":"AF88CF86A4CA480BB74AE0BF3C848EE5135385DBA9BC7C458D36A2614261CF83",
        "Account":account,"Destination":account,"TransactionType":"Payment","Fee":"12",
        "SendMax":"5000010","Amount":{"currency":"EVR",
            "issuer":"ra9g3LAJm9xJu8Awe7oWzR6VXFB1mpFtSe","value":"354.94303425"},
        "meta":{"TransactionResult":"tesSUCCESS","AffectedNodes":[
            {"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                "PreviousFields":{"Balance":"41400010"},
                "FinalFields":{"Account":account,"Balance":"36400000"}}},
        ]}});
        let record = of_transaction(&row, &watched(account), 109_210_563).unwrap().unwrap();
        assert_eq!(
            (record.direction, record.amount.base_units()),
            (TxDirection::Outgoing, 4_999_998),
            "expected the XRP the swap spent to have left the account, not to be a transfer \
             between its own addresses"
        );
    }

    /// Mainnet transaction 1A76D4BA47A53A66B539D4BD4C30826A5E51C78D0B7344758EACAC77A6753C3C.
    #[test]
    fn bug_a_finished_escrow_is_credited_to_the_account_that_funded_it() {
        let funder = "rMYPppnVNQ7crMizv8D6wF45kYuSupygyr";
        let recipient = "rMhV8zfKJRqEspcayRfqa4FuzQg8kW5LdB";
        let mut row: Value =
            serde_json::from_str(include_str!("../tests/fixtures/escrow_finish.json")).unwrap();
        row["validated"] = true.into();
        row["ledger_index"] = 34_308_432.into();
        let released = of_transaction(&row, &watched(recipient), 34_308_432).unwrap().unwrap();
        assert_eq!(
            (released.direction, released.amount.base_units(), released.fee),
            (TxDirection::Incoming, 48_500_000, None)
        );
        assert_eq!(released.counterparty.as_deref(), Some(funder));
        let finished = of_transaction(&row, &watched(funder), 34_308_432).unwrap().unwrap();
        assert_eq!(
            (finished.amount.base_units(), finished.fee.map(Amount::base_units)),
            (0, Some(10))
        );

        // Any account may finish an escrow, and the XRP still comes from its funder.
        row["Account"] = "rPw6JAdM9BGwH4y4LxJQBDybaGNhFLCspU".into();
        let released = of_transaction(&row, &watched(recipient), 34_308_432).unwrap().unwrap();
        assert_eq!(released.counterparty.as_deref(), Some(funder));
    }

    /// Mainnet transaction 43CAAC76C95358CA2F84EA8BF5BFC327B90B21039A3C69EC4EAC7FEDC54CDB9F.
    #[test]
    fn a_payment_that_creates_an_account_is_read_from_both_sides() {
        let sender = "rKmBGxocj9Abgy25J51Mk1iqFzW9aVF9Tc";
        let recipient = "rLDYrujdKUfVx28T9vRDAbyJ7G2WVXKo4K";
        let mut row: Value =
            serde_json::from_str(include_str!("../tests/fixtures/payment_creating_account.json"))
                .unwrap();
        let sent = of_transaction(&row, &watched(sender), 10_424_084).unwrap().unwrap();
        assert_eq!(
            (sent.direction, sent.amount.base_units(), sent.fee.map(Amount::base_units)),
            (TxDirection::Outgoing, 100_000_000, Some(12_000))
        );
        let received = of_transaction(&row, &watched(recipient), 10_424_084).unwrap().unwrap();
        assert_eq!(
            (received.direction, received.amount.base_units(), received.fee),
            (TxDirection::Incoming, 100_000_000, None)
        );
        row["meta"]["AffectedNodes"][0]["CreatedNode"]["NewFields"]["Balance"] =
            "9999999999999999".into();
        let received = of_transaction(&row, &watched(recipient), 10_424_084).unwrap().unwrap();
        assert_eq!(received.amount.base_units(), 9_999_999_999_999_999);
    }

    fn accounts(metadata: &Value) -> BTreeSet<String> {
        let nodes = metadata["AffectedNodes"].as_array().unwrap();
        nodes
            .iter()
            .flat_map(|node| node.as_object().unwrap().values())
            .flat_map(|entry| [&entry["FinalFields"], &entry["NewFields"]])
            .filter_map(|fields| fields["Account"].as_str())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_changes_of_every_balance_in_a_ledger_add_up_to_its_fees() {
        let ledger: Value =
            serde_json::from_str(include_str!("../tests/fixtures/ledger_7501326.json")).unwrap();
        let rows = ledger["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 17);
        for row in rows {
            let accounts = accounts(&row["meta"]);
            assert!(!accounts.is_empty());
            let total_drops: i128 = accounts
                .iter()
                .map(|account| balance_delta(&row["meta"], account).unwrap().unwrap())
                .sum();
            let fee_drops: i128 = row["tx"]["Fee"].as_str().unwrap().parse().unwrap();
            assert_eq!(total_drops, -fee_drops, "{}", row["tx"]["hash"]);
        }
    }

    #[test]
    fn token_payments_and_trust_lines_move_only_the_xrp_xrpl_js_reads_in_them() {
        let suite: Value =
            serde_json::from_str(include_str!("../tests/fixtures/balance_changes.json")).unwrap();
        let cases = suite["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 12);
        for case in cases {
            let changed: BTreeMap<String, i128> = accounts(&case["meta"])
                .into_iter()
                .filter_map(|account| {
                    let drops = balance_delta(&case["meta"], &account).unwrap()?;
                    (drops != 0).then_some((account, drops))
                })
                .collect();
            let expected: BTreeMap<String, i128> =
                serde_json::from_value(case["changed_drops"].clone()).unwrap();
            assert_eq!(changed, expected, "{}", case["name"]);
        }
    }
}
