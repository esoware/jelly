use rusqlite::{Connection, Params, Row};
use serde_json::Value;

use crate::error::StoreError;

macro_rules! statements {
    ($(
        $(#[$meta:meta])*
        $name:ident = $sql:expr ;
    )*) => {
        $(
            $(#[$meta])*
            const $name: &str = $sql;
        )*

        #[cfg(test)]
        pub(crate) const STATEMENTS: &[(&str, &str)] =
            &[ $( (concat!(module_path!(), "::", stringify!($name)), $name) ),* ];
    };
}

pub(crate) use statements;

pub(crate) fn optional<T, P, F>(
    connection: &Connection,
    sql: &str,
    params: P,
    map: F,
) -> Result<Option<T>, StoreError>
where
    P: Params,
    F: FnMut(&Row<'_>) -> Result<T, StoreError>,
{
    let mut statement = connection.prepare_cached(sql)?;
    let mut rows = statement.query_and_then(params, map)?;
    rows.next().transpose()
}

pub(crate) fn required<T, P, F>(
    connection: &Connection,
    sql: &str,
    params: P,
    map: F,
    missing: &'static str,
) -> Result<T, StoreError>
where
    P: Params,
    F: FnMut(&Row<'_>) -> Result<T, StoreError>,
{
    optional(connection, sql, params, map)?.ok_or(StoreError::Internal { context: missing })
}

pub(crate) fn all<T, P, F>(
    connection: &Connection,
    sql: &str,
    params: P,
    map: F,
) -> Result<Vec<T>, StoreError>
where
    P: Params,
    F: FnMut(&Row<'_>) -> Result<T, StoreError>,
{
    let mut statement = connection.prepare_cached(sql)?;
    let rows = statement.query_and_then(params, map)?;
    rows.collect()
}

pub(crate) fn run<P: Params>(
    connection: &Connection,
    sql: &str,
    params: P,
) -> Result<usize, StoreError> {
    Ok(connection.prepare_cached(sql)?.execute(params)?)
}

pub(crate) fn json_array<T: Into<Value>>(values: impl IntoIterator<Item = T>) -> String {
    values.into_iter().collect::<Value>().to_string()
}

#[cfg(test)]
pub(crate) fn shipped_statements() -> Vec<(&'static str, &'static str)> {
    use crate::{address, balance, contact, cursor, endpoint, history, pin, token, tx, wallet};

    [
        wallet::STATEMENTS,
        address::STATEMENTS,
        contact::STATEMENTS,
        token::STATEMENTS,
        balance::STATEMENTS,
        tx::STATEMENTS,
        history::STATEMENTS,
        cursor::STATEMENTS,
        endpoint::STATEMENTS,
        pin::STATEMENTS,
    ]
    .concat()
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::FakeClock;
    use rusqlite::{Connection, params_from_iter, types::Value};
    use tempfile::TempDir;

    use super::shipped_statements;
    use crate::db;

    /// Every other table stays small enough to scan.
    const UNBOUNDED_TABLES: [&str; 2] = ["txs", "balances"];
    const TEMP_SORT: &str = "USE TEMP B-TREE FOR ORDER BY";

    fn shipped_file() -> (TempDir, Connection) {
        let scratch = tempfile::tempdir().unwrap();
        {
            let (writer, readers, _) = db::open(scratch.path(), &FakeClock::default()).unwrap();
            db::close(&writer, &readers).unwrap();
        }
        let connection = Connection::open(scratch.path().join(db::DB_FILE)).unwrap();
        (scratch, connection)
    }

    /// A plan names a table by its alias, so `FROM txs t` scans as `SCAN t`.
    fn unbounded_scan(sql: &str, step: &str) -> Option<&'static str> {
        let target = step.strip_prefix("SCAN ")?.split_whitespace().next()?;
        let words: Vec<&str> =
            sql.split_whitespace().filter(|word| !word.eq_ignore_ascii_case("as")).collect();
        UNBOUNDED_TABLES
            .into_iter()
            .find(|table| target == *table || words.windows(2).any(|pair| pair == [*table, target]))
    }

    /// The plan is fixed at prepare time, so null parameters are enough.
    fn plan(connection: &Connection, sql: &str) -> Vec<String> {
        let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let nulls = vec![Value::Null; statement.parameter_count()];
        let rows = statement.query_map(params_from_iter(nulls), |row| row.get(3)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    /// Leaves out the indexes `SQLite` creates for UNIQUE and PRIMARY KEY constraints.
    fn declared_indexes(connection: &Connection) -> Vec<String> {
        let mut statement = connection
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' \
                 ORDER BY name ASC",
            )
            .unwrap();
        let rows = statement.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn no_shipped_statement_scans_a_table_that_grows_without_bound() {
        let (_scratch, connection) = shipped_file();
        let probe = "SELECT t.id FROM txs t NOT INDEXED";
        let caught: Vec<&str> = plan(&connection, probe)
            .iter()
            .filter_map(|step| unbounded_scan(probe, step))
            .collect();
        assert_eq!(caught, ["txs"], "the check cannot see a deliberate scan");

        for (name, sql) in shipped_statements() {
            for step in plan(&connection, sql) {
                assert_eq!(unbounded_scan(sql, &step), None, "{name} scans: {step}");
            }
        }
    }

    #[test]
    fn no_shipped_statement_sorts_in_a_temporary_tree() {
        let (_scratch, connection) = shipped_file();
        for (name, sql) in shipped_statements() {
            for step in plan(&connection, sql) {
                assert!(!step.contains(TEMP_SORT), "{name} sorts in a temporary tree: {step}");
            }
        }
    }

    #[test]
    fn a_page_of_one_chains_history_seeks_the_index_of_its_order() {
        let (_scratch, connection) = shipped_file();
        let seek = "SEARCH t USING INDEX idx_txs_chain_time (wallet_id=? AND chain=?";
        let mut pages = shipped_statements();
        pages.retain(|(name, _)| name.ends_with("LIST_CHAIN"));
        assert_eq!(pages.len(), 2);
        for (name, sql) in pages {
            let steps = plan(&connection, sql);
            assert!(steps.iter().any(|step| step.starts_with(seek)), "{name}: {steps:?}");
        }
    }

    #[test]
    fn no_index_ships_that_no_statement_can_be_planned_onto() {
        let (_scratch, connection) = shipped_file();
        let mut used = String::new();
        for (_, sql) in shipped_statements() {
            for step in plan(&connection, sql) {
                used.push_str(&step);
                used.push('\n');
            }
        }
        for index in declared_indexes(&connection) {
            assert!(used.contains(&index), "{index} is declared and never planned onto:\n{used}");
        }
    }
}
