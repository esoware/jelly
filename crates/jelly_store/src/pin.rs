use jelly_core::{ChainId, SpkiPin};
use rusqlite::{Row, params};

use crate::codec::{self, Column};
use crate::error::StoreError;
use crate::sql::{self, statements};
use crate::store::{Reader, Writer};

const PIN: &str = "tls pin";

const NO_PORT: u16 = 0;

statements! {
    /// The verifier in `jelly_net` decides whether a changed key may be recorded. A second
    /// rule here would let the stored pin drift from the session's.
    UPSERT =
        "INSERT INTO tls_pins (chain, host, port, spki_sha256, first_seen) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (chain, host, port) DO UPDATE SET \
           spki_sha256 = excluded.spki_sha256, first_seen = excluded.first_seen";

    /// Takes the pin stored without a port along, since it would answer in the other's place.
    DELETE =
        "DELETE FROM tls_pins WHERE chain = ?1 AND host = ?2 AND port IN (?3, 0)";

    LIST =
        "SELECT chain, host, port, spki_sha256 FROM tls_pins \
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

fn map(row: &Row<'_>) -> Result<PinRow, StoreError> {
    let port: u16 = row.get("port")?;
    Ok(PinRow {
        chain: codec::wire(row, CHAIN, ChainId::parse)?,
        host: row.get("host")?,
        port: (port != NO_PORT).then_some(port),
        pin: SpkiPin { sha256: row.get("spki_sha256")? },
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
                self.now_unix_secs,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn delete_pin(
        &self,
        chain: ChainId,
        host: &str,
        port: u16,
    ) -> Result<(), StoreError> {
        let host = host.trim().to_ascii_lowercase();
        sql::run(self.connection, DELETE, params![chain.as_str(), host, port])?;
        Ok(())
    }
}
