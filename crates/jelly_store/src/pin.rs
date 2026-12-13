use jelly_core::{ChainId, SpkiPin};
use rusqlite::{Row, params};

use crate::codec::{self, Column};
use crate::error::StoreError;
use crate::sql::{self, statements};
use crate::store::{Reader, Writer};

const PIN: &str = "tls pin";

/// Stored for a pin recorded before pins were keyed by port. No connection dials port 0.
const NO_PORT: u16 = 0;

statements! {
    /// The verifier in `jelly_net` decides whether a changed key may be recorded. A second
    /// rule here would let the stored pin drift from the session's.
    UPSERT =
        "INSERT INTO tls_pins (chain, host, port, spki_sha256, first_seen) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (chain, host, port) DO UPDATE SET \
           spki_sha256 = excluded.spki_sha256, first_seen = excluded.first_seen";

    LIST =
        "SELECT chain, host, port, spki_sha256, first_seen FROM tls_pins \
         ORDER BY chain ASC, host ASC, port ASC";
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinRow {
    pub chain: ChainId,
    pub host: String,
    /// `None` for a pin recorded before pins were keyed by port, which holds for every port
    /// of its host.
    pub port: Option<u16>,
    pub pin: SpkiPin,
}

const CHAIN: Column = Column::new(PIN, "chain");
const SPKI_SHA256: Column = Column::new(PIN, "spki_sha256");

fn map(row: &Row<'_>) -> Result<PinRow, StoreError> {
    let port: u16 = row.get("port")?;
    Ok(PinRow {
        chain: codec::wire(row, CHAIN, ChainId::parse)?,
        host: row.get("host")?,
        port: (port != NO_PORT).then_some(port),
        pin: SpkiPin {
            sha256: codec::sha256(row, SPKI_SHA256)?,
            first_seen_unix_secs: row.get("first_seen")?,
        },
    })
}

impl Reader<'_> {
    pub(crate) fn list_pins(&self) -> Result<Vec<PinRow>, StoreError> {
        sql::all(self.connection, LIST, [], map)
    }
}

impl Writer<'_> {
    pub(crate) fn put_pin(&self, row: &PinRow) -> Result<(), StoreError> {
        let PinRow { chain, host, port, pin } = row;
        sql::run(
            self.connection,
            UPSERT,
            params![
                chain.as_str(),
                host.trim().to_ascii_lowercase(),
                port.unwrap_or(NO_PORT),
                pin.sha256.as_slice(),
                pin.first_seen_unix_secs,
            ],
        )?;
        Ok(())
    }
}
