use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use jelly_core::{
    Amount, AssetId, ChainId, CoreError, CustomToken, Token, TxCall, TxDetection, TxDirection,
    TxOutcome,
};
use jelly_store::{StoreError, TxGroup};

use crate::WalletEngine;
use crate::error::blocking;
use crate::export::write_new;
use crate::history::entry_of_group;

/// People feed the file to other programs, so a column never moves.
const COLUMNS: [&str; 13] = [
    "Time (UTC)",
    "Chain",
    "Type",
    "Status",
    "Asset",
    "Token contract",
    "Amount",
    "Fee",
    "Fee asset",
    "Rent deposit",
    "Counterparty",
    "Note",
    "Transaction ID",
];

/// A spreadsheet runs a cell that starts with one of these, in quotes or not.
const FORMULA_STARTS: [char; 6] = ['=', '+', '-', '@', '\t', '\r'];

const DAY_SECS: i64 = 86_400;

impl WalletEngine {
    /// Writes every mined transaction of the open wallet as a new CSV file in `directory`, and
    /// returns its path.
    pub async fn save_history_file(&self, directory: PathBuf) -> Result<PathBuf, CoreError> {
        let wallet_id = self.require_session().await?.wallet_id();
        let tokens = self.inner.store.list_tokens(wallet_id).await?;
        let symbols = tokens.into_iter().map(|row| (row.token, row.label.symbol)).collect();
        let groups = self.inner.store.list_mined_groups(wallet_id).await?;
        blocking(move || {
            let csv = csv_of(groups, &symbols)?;
            write_new(&directory, "jelly-history", "csv", csv.as_bytes())
                .map_err(|error| CoreError::storage("the history export", error))
        })
        .await
    }
}

fn csv_of(
    groups: Vec<TxGroup>,
    symbols: &BTreeMap<CustomToken, String>,
) -> Result<String, StoreError> {
    let mut csv = line(&COLUMNS.map(str::to_owned));
    let mut charged = BTreeSet::new();
    for group in groups {
        csv.push_str(&line(&cells(group, symbols, &mut charged)?));
    }
    Ok(csv)
}

fn cells(
    group: TxGroup,
    symbols: &BTreeMap<CustomToken, String>,
    charged: &mut BTreeSet<(ChainId, String)>,
) -> Result<[String; 13], StoreError> {
    let note = group.members[0].row.note.clone();
    let entry = entry_of_group(group, &BTreeMap::new())?;
    let chain = entry.asset.chain();
    let native = AssetId::Native(chain);
    let (symbol, contract) = match entry.asset {
        AssetId::Token(Token::Custom(token)) => {
            (symbols.get(&token).cloned().unwrap_or_default(), token.contract().to_owned())
        }
        AssetId::Token(Token::Listed(token)) => {
            (entry.asset.symbol().to_owned(), token.contract().to_owned())
        }
        AssetId::Native(_) => (entry.asset.symbol().to_owned(), String::new()),
    };
    let is_speed_up = entry.pays_for.is_some();
    let kind = match entry.direction {
        _ if is_speed_up => "Speed-up",
        _ if entry.call == Some(TxCall::Approval) => "Token approval",
        _ if entry.call == Some(TxCall::Revocation) => "Approval revoked",
        TxDirection::Incoming => "Received",
        TxDirection::Outgoing => "Sent",
        TxDirection::SelfTransfer => "Self transfer",
    };
    let is_balance_change =
        entry.outcome == TxOutcome::Unknown && entry.detection == TxDetection::BalanceDelta;
    let (status, has_moved) = match entry.outcome {
        TxOutcome::Success => ("Confirmed", true),
        TxOutcome::Failed => ("Failed", false),
        TxOutcome::Replaced => ("Replaced", false),
        TxOutcome::Unknown if is_balance_change => ("Balance change", true),
        TxOutcome::Unknown => ("Unknown", true),
    };
    let amount = if has_moved && !is_speed_up { entry.amount } else { Amount::ZERO };
    // Rows of one transaction in several assets each carry its whole fee.
    let fee = entry.fee.filter(|_| charged.insert((chain, entry.txid.clone())));
    let paid =
        |amount: Option<Amount>| amount.map_or_default(|amount| amount.format(native.decimals()));
    let has_cost = fee.is_some() || entry.rent.is_some();
    Ok([
        entry.timestamp_unix_secs.map_or_default(utc_text),
        chain.display_name().to_owned(),
        kind.to_owned(),
        status.to_owned(),
        symbol,
        contract,
        amount.format(entry.asset.decimals()),
        paid(fee),
        if has_cost { native.symbol().to_owned() } else { String::new() },
        paid(entry.rent),
        entry.counterparty.unwrap_or_default(),
        note.unwrap_or_default(),
        if is_balance_change { String::new() } else { entry.txid },
    ])
}

fn line(cells: &[String; 13]) -> String {
    let mut line = cells.each_ref().map(|cell| quoted(cell)).join(",");
    line.push('\n');
    line
}

fn quoted(cell: &str) -> String {
    let text = if cell.starts_with(FORMULA_STARTS) { format!("'{cell}") } else { cell.to_owned() };
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

/// Howard Hinnant's `civil_from_days`.
fn utc_text(unix_secs: i64) -> String {
    let second = unix_secs.rem_euclid(DAY_SECS);
    let days = unix_secs.div_euclid(DAY_SECS) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let months_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * months_from_march + 2) / 5 + 1;
    let month = if months_from_march < 10 { months_from_march + 3 } else { months_from_march - 9 };
    let year = era * 400 + year_of_era + i64::from(month <= 2);
    let (hour, minute, second) = (second / 3_600, second / 60 % 60, second % 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_reads_as_its_utc_date() {
        for (unix_secs, expected) in [
            (-1, "1969-12-31 23:59:59"),
            (0, "1970-01-01 00:00:00"),
            (951_782_400, "2000-02-29 00:00:00"),
            (951_868_800, "2000-03-01 00:00:00"),
            (1_700_000_000, "2023-11-14 22:13:20"),
            (4_107_542_399, "2100-02-28 23:59:59"),
            (4_107_542_400, "2100-03-01 00:00:00"),
        ] {
            assert_eq!(utc_text(unix_secs), expected);
        }
    }

    #[test]
    fn text_a_spreadsheet_would_run_or_split_is_quoted() {
        for (cell, expected) in [
            ("rent", "rent"),
            ("a-b", "a-b"),
            ("", ""),
            ("=1+2", "'=1+2"),
            ("+1", "'+1"),
            ("-1", "'-1"),
            ("@SUM(A1)", "'@SUM(A1)"),
            ("\t=1", "'\t=1"),
            ("a,b", "\"a,b\""),
            ("say \"hi\"", "\"say \"\"hi\"\"\""),
            ("two\nlines", "\"two\nlines\""),
            ("=HYPERLINK(\"x\",\"y\")", "\"'=HYPERLINK(\"\"x\"\",\"\"y\"\")\""),
        ] {
            assert_eq!(quoted(cell), expected);
        }
    }
}
