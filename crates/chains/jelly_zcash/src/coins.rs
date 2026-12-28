use std::collections::{BTreeMap, BTreeSet};

use jelly_core::Amount;

use crate::client::{Paid, ZcashClient};
use crate::entry::SPEC;
use crate::error::ZcashError;
use crate::payload::{HeldCoins, Source, Utxo};
use crate::state::States;

const SINGLE_READS: usize = 2;
const MAX_FUNDING_PAGES: usize = 10;

/// Declaration order is the order coins are spent in. An unconfirmed coin goes last, since the
/// payment dies with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Depth {
    Settled,
    Confirmed,
    Unconfirmed,
}

/// Kept beside the coin, whose fields are a disk format.
#[derive(Debug, Clone)]
pub(crate) struct Coin {
    pub(crate) utxo: Utxo,
    pub(crate) depth: Depth,
}

/// What an endpoint lists for the sources of a payment.
///
/// Only the coins a payment spends are checked against the transactions that paid them. ZIP 244 has
/// each signature cover their values and scripts, so a false one could not cost anything anyway.
#[derive(Debug)]
pub(crate) struct Coins<'a> {
    client: &'a ZcashClient,
    listed: Vec<Coin>,
    pages_read: BTreeMap<String, usize>,
    has_judged: bool,
    pub(crate) held: HeldCoins,
}

fn plus(total: Amount, value_zat: u64) -> Result<Amount, ZcashError> {
    total.checked_add(Amount::from(value_zat)).ok_or(ZcashError::Protocol)
}

impl<'a> Coins<'a> {
    pub(crate) async fn read(
        client: &'a ZcashClient,
        states: &States,
        sources: &[Source],
    ) -> Result<Self, ZcashError> {
        let mut coins = Self {
            client,
            listed: Vec::new(),
            pages_read: BTreeMap::new(),
            has_judged: false,
            held: HeldCoins::default(),
        };
        for Source { address_id, address } in sources {
            let mut points = BTreeSet::new();
            for row in client.unspent(address).await? {
                let value_zat = row.value_zat()?;
                let depth = match row.confirmations {
                    0 if states.is_own_send(&row.txid) => Depth::Unconfirmed,
                    0 => {
                        coins.held.unconfirmed = plus(coins.held.unconfirmed, value_zat)?;
                        continue;
                    }
                    depth if depth >= SPEC.settled_confirmations => Depth::Settled,
                    _ => Depth::Confirmed,
                };
                if !points.insert((row.txid.clone(), row.vout)) {
                    return Err(ZcashError::Protocol);
                }
                if value_zat == 0 {
                    continue;
                }
                if states.is_reward(*address_id, &row.txid) {
                    coins.held.rewards = plus(coins.held.rewards, value_zat)?;
                } else if !states.is_reserved(&row.txid, row.vout) {
                    let address = address.clone();
                    let utxo = Utxo { txid: row.txid, index: row.vout, value_zat, address };
                    coins.listed.push(Coin { utxo, depth });
                }
            }
        }
        Ok(coins)
    }

    /// Those not known to be unspendable, each at the value its transaction gives it if that was
    /// read.
    pub(crate) fn spendable(&mut self) -> Result<&[Coin], ZcashError> {
        let mut spendable = Vec::with_capacity(self.listed.len());
        for mut coin in self.listed.drain(..) {
            match self.client.paid(&coin.utxo)? {
                None => {}
                Some(Paid::Reward(value_zat)) => {
                    self.held.rewards = plus(self.held.rewards, value_zat)?;
                    self.has_judged = true;
                    continue;
                }
                Some(Paid::PubKey(value_zat)) => {
                    self.held.in_pubkey_outputs = plus(self.held.in_pubkey_outputs, value_zat)?;
                    self.has_judged = true;
                    continue;
                }
                Some(Paid::KeyHash(0)) => {
                    self.has_judged = true;
                    continue;
                }
                Some(Paid::KeyHash(value_zat)) => coin.utxo.value_zat = value_zat,
            }
            spendable.push(coin);
        }
        self.listed = spendable;
        Ok(&self.listed)
    }

    /// Returns whether every transaction that paid `inputs` had been read before.
    pub(crate) async fn prove(&mut self, inputs: &[Utxo]) -> Result<bool, ZcashError> {
        let client = self.client;
        let addresses: BTreeSet<&str> = inputs.iter().map(|coin| coin.address.as_str()).collect();
        let mut is_proven = true;
        for address in addresses {
            let unread = || -> BTreeSet<&str> {
                let spent = inputs.iter().filter(|coin| coin.address == address);
                spent
                    .map(|coin| coin.txid.as_str())
                    .filter(|txid| !client.has_decoded(txid))
                    .collect()
            };
            is_proven &= unread().is_empty();
            // A page holds fifty transactions and a read takes two seconds, so past a few coins the
            // history's pages are quicker than one read per coin. Once one proved unspendable, more
            // are likely, and a page finds them together. What the pages miss is read on its own.
            let single_reads = if self.has_judged { 0 } else { SINGLE_READS };
            let pages_read = self.pages_read.entry(address.to_owned()).or_default();
            while unread().len() > single_reads && *pages_read < MAX_FUNDING_PAGES {
                *pages_read += 1;
                let listed = client.history_txs(address, *pages_read).await;
                if !listed.is_ok_and(|listed| !listed.is_empty()) {
                    *pages_read = MAX_FUNDING_PAGES;
                }
            }
            for txid in unread() {
                client.read_tx(txid).await?;
            }
        }
        Ok(is_proven)
    }
}
