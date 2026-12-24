use jelly_core::{Amount, TxDirection, TxId, TxOutcome, TxRecord};
use serde_json::Value;

use crate::client::parse_drops;
use crate::config::{CHAIN, RIPPLE_EPOCH_UNIX_SECONDS, XRP};
use crate::error::XrpError;
use crate::watched::Watched;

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
    let is_fee_paid_by_owner = tx["Delegate"].as_str().unwrap_or(sender) == owner;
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
    // rippled refuses a payment to oneself that moves only XRP, so one that changes the balance
    // traded XRP for another currency.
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
    .outcome(outcome);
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

/// `account_tx` v1 nests the fields under `tx`, v2 of either method under `tx_json`, and
/// `tx` v1 returns them flat. Requests leave `api_version` to the server's default.
///
/// `hash` and `ledger_index` sit on the row, except in a v1 `account_tx` row.
fn tx_fields(row: &Value) -> &Value {
    row.get("tx").or_else(|| row.get("tx_json")).unwrap_or(row)
}

pub(crate) fn transaction_hash(row: &Value) -> Result<&str, XrpError> {
    row.get("hash")
        .or_else(|| tx_fields(row).get("hash"))
        .and_then(Value::as_str)
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or(XrpError::Protocol)
}

pub(crate) fn ledger_index(row: &Value) -> Result<u32, XrpError> {
    let tx = tx_fields(row);
    row.get("ledger_index")
        .or_else(|| tx.get("ledger_index"))
        .and_then(Value::as_u64)
        .and_then(|index| u32::try_from(index).ok())
        .ok_or(XrpError::Protocol)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const OWNER: &str = "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY";

    fn owner() -> Watched {
        Watched { address_id: 1, address: OWNER.to_owned() }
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
    }

    /// Mainnet `OfferCreate` 2831F2BF5A8441B1CE7167852F9FBFAEBE418CB265943725E175C8514C217F1B. The
    /// `Delegate` pays the `Fee`: xrpl.org/docs/references/protocol/transactions/common-fields.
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
        let watched = Watched { address_id: 1, address: account.to_owned() };
        let record = of_transaction(&row, &watched, 108_738_788).unwrap();
        assert!(
            record.as_ref().is_none_or(|record| record.amount.is_zero()),
            "expected a transaction that left the account's balance alone to move nothing, got \
             {record:?}"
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

    /// Mainnet `Payment` AF88CF86A4CA480BB74AE0BF3C848EE5135385DBA9BC7C458D36A2614261CF83, a swap
    /// of XRP for EVR. No payment to oneself moves only XRP, since rippled answers temREDUNDANT.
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
        let watched = Watched { address_id: 1, address: account.to_owned() };
        let record = of_transaction(&row, &watched, 109_210_563).unwrap().unwrap();
        assert_eq!(
            (record.direction, record.amount.base_units()),
            (TxDirection::Outgoing, 4_999_998),
            "expected the XRP the swap spent to have left the account, not to be a transfer \
             between its own addresses"
        );
    }

    /// Any account may finish an escrow, and `Owner` names the one that funded it:
    /// xrpl.org/docs/references/protocol/transactions/types/escrowfinish.
    #[test]
    fn bug_a_finished_escrow_is_credited_to_the_account_that_funded_it() {
        let funder = "rJQQbfdD5tKvitt9JAuvA16qWB8NZ8SrUF";
        let finisher = "rPw6JAdM9BGwH4y4LxJQBDybaGNhFLCspU";
        let row = json!({"validated":true,"hash":"3C".repeat(32),"ledger_index":50_000,
        "Account":finisher,"Owner":funder,"OfferSequence":7,"TransactionType":"EscrowFinish",
        "Fee":"12","meta":{"TransactionResult":"tesSUCCESS","AffectedNodes":[
            {"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                "PreviousFields":{"Balance":"1000000"},
                "FinalFields":{"Account":OWNER,"Balance":"26000000"}}},
            {"DeletedNode":{"LedgerEntryType":"Escrow",
                "FinalFields":{"Account":funder,"Destination":OWNER,"Amount":"25000000"}}},
        ]}});
        let record = of_transaction(&row, &owner(), 50_000).unwrap().unwrap();
        assert_eq!(
            record.counterparty.as_deref(),
            Some(funder),
            "expected the XRP to come from the account that put it in escrow, not from the \
             stranger that submitted the finish"
        );
    }
}
