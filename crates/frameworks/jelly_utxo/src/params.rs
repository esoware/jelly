use bitcoin::hashes::Hash as _;
use bitcoin::{
    BlockHash, CompactTarget, CompressedPublicKey, Script, ScriptBuf, Sequence, Transaction, Txid,
    WitnessVersion,
};
use jelly_core::{
    AddressError, Amount, ChainId, FeeLevel, FeeRate, KeyError, ScanStream, ScriptKind, TxId,
};
use jelly_electrum::{Checkpoint, ElectrumChain};

use crate::address::AddressCodec;
use crate::error::UtxoError;
use crate::script::{SpendableScript, UtxoScript};
use crate::token;

#[derive(Debug, Clone, Copy)]
pub struct UtxoParams {
    pub chain: ChainId,
    pub codec: &'static dyn AddressCodec,
    pub script_kinds: &'static [ScriptKind],
    pub fee_rate_unit: &'static str,
    /// Display byte order, as block explorers show it.
    pub genesis: [u8; 32],
    /// A block after the last split from a chain with the same genesis, whose Electrum
    /// servers are otherwise indistinguishable.
    pub checkpoint: Option<KnownBlock>,
    /// Headers carry the parent chain's proof of work after their 80 bytes.
    pub is_merge_mined: bool,
    /// What a block has to show before a payment in it counts as confirmed. `None` where checking a
    /// header's work takes more than its 80 bytes and SHA-256, as Litecoin's scrypt and Dogecoin's
    /// parent chain do. There, one server's word is enough to call a payment confirmed.
    pub block_proof: Option<BlockProof>,
    pub scan_stream: ScanStream,
    pub dust: DustRule,
    pub min_relay_fee: FeeRate,
    pub incremental_relay_fee: FeeRate,
    /// The most a server is believed when nothing vouches for the floors it states, as Electrum's
    /// `FEERATE_MAX_RELAY` bounds them.
    pub max_stated_floor: FeeRate,
    /// Core's `MAX_MONEY`.
    pub max_money: Amount,
    /// Core's `-mintxfee`. No fee level goes below it.
    pub min_tx_fee: FeeRate,
    pub fee_market: FeeMarket,
    /// True for Litecoin too, so a node configured to relay replacements can unstick the payment.
    /// False for Bitcoin Cash, where it buys nothing and a merchant accepting an unconfirmed
    /// payment can read it as a risk.
    pub should_signal_replacement: bool,
    pub bump_method: Option<BumpMethod>,
    /// Anti-fee-sniping. False for Bitcoin Cash, whose upgrade of 15 May 2027 counts a height
    /// locktime in ten-minute units, so no node would take the current height as final.
    pub has_height_locktime: bool,
    /// Bitcoin Cash replay protection. Every input signs with `SIGHASH_FORKID` over the
    /// BIP-143 digest.
    pub has_fork_id: bool,
    pub has_cash_tokens: bool,
    /// An SLP message in output 0 assigns tokens to later outputs.
    pub has_slp_tokens: bool,
    /// Core's `strMessageMagic`.
    pub message_magic: &'static str,
    /// Core's `nPowTargetSpacing`. Too high a figure takes a server that is behind for a current
    /// one, so a chain about to shorten it uses the shorter.
    pub block_interval_seconds: u32,
    /// Core's `COINBASE_MATURITY`.
    pub coinbase_maturity: u32,
    /// Litecoin Core's `PEGOUT_MATURITY`, for an output a `HogEx` pays out of MWEB.
    pub pegout_maturity: u32,
    pub address_notes: &'static [AddressNote],
    pub fee_ceiling: Amount,
    pub long_term_fee_rate: FeeRate,
}

/// `hash` is in display byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownBlock {
    pub height: u32,
    pub hash: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockProof {
    /// The last block under `root`.
    pub height: u32,
    /// The merkle root over the hashes of all blocks up to `height`, in display byte order. The
    /// protocol's `cp_height` asks a server for a branch to it.
    pub root: [u8; 32],
    /// The easiest target of any block after `height`, in the compact form of a header. It has to
    /// leave room for all the work the chain could lose while a build is in use, since a block
    /// that is easier fails every server.
    pub max_target: u32,
    /// Whether a transaction can be 64 bytes long, as an inner node of a block's tree is.
    pub has_short_txs: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BumpMethod {
    Replace {
        /// The least a fee level adds to the rate of what it replaces.
        level_step: FeeRate,
    },
    ChildPaysForParent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DustRule {
    /// Bitcoin Core's rule at the chain's `DUST_RELAY_TX_FEE`.
    RelayFee(FeeRate),
    /// Dogecoin Core's rule.
    Fixed(Amount),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeeMarket {
    Auction(Auction),
    Flat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Auction {
    /// In [`FeeLevel::ALL`] order.
    pub target_blocks: [u16; 3],
    pub api_route: &'static str,
    pub api_fallback_route: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
pub struct AddressNote {
    pub prefix: &'static str,
    /// Copy the interface renders verbatim.
    pub message: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Locking<'a> {
    pub(crate) script: &'a Script,
    pub(crate) has_tokens: bool,
}

impl UtxoParams {
    pub const fn fee_levels(&self) -> &'static [FeeLevel] {
        match self.fee_market {
            FeeMarket::Auction(_) => &FeeLevel::ALL,
            FeeMarket::Flat => &[FeeLevel::Normal],
        }
    }

    pub(crate) const fn can_replace(&self) -> bool {
        matches!(self.bump_method, Some(BumpMethod::Replace { .. }))
    }

    /// Electron Cash signs with Schnorr, which `secp256k1` can't check, and a send that fails would
    /// vanish.
    pub(crate) const fn can_check_signatures(&self) -> bool {
        !self.has_fork_id
    }

    /// Whether `tx` is the block's MWEB integrating transaction, whose outputs after the first are
    /// peg-outs. Litecoin's consensus wants a witness version 8 program in the first.
    ///
    /// The MWEB serialization flag says so too, but the txid doesn't cover it.
    pub(crate) fn is_hogex(&self, tx: &Transaction) -> bool {
        self.pegout_maturity > 0
            && tx.output.first().is_some_and(|txout| {
                txout.script_pubkey.witness_version() == Some(WitnessVersion::V8)
            })
    }

    /// No sequence is final, so the anti-fee-sniping locktime always applies.
    pub const fn input_sequence(&self) -> Sequence {
        if self.should_signal_replacement {
            Sequence::ENABLE_RBF_NO_LOCKTIME
        } else {
            Sequence::ENABLE_LOCKTIME_NO_RBF
        }
    }

    pub fn electrum_chain(&self) -> ElectrumChain {
        ElectrumChain {
            genesis: display_hash(self.genesis),
            checkpoint: self
                .checkpoint
                .map(|block| Checkpoint { height: block.height, hash: display_hash(block.hash) }),
            is_merge_mined: self.is_merge_mined,
            block_proof: self.block_proof.map(|proof| jelly_electrum::BlockProof {
                height: proof.height,
                root: display_hash(proof.root).to_raw_hash(),
                max_target: CompactTarget::from_consensus(proof.max_target),
                has_short_txs: proof.has_short_txs,
            }),
        }
    }

    pub fn script_pubkey(&self, address: &str) -> Result<ScriptBuf, UtxoError> {
        let checked = self.codec.validate(address)?;
        let script = self
            .codec
            .script_pubkey(checked.value())
            .ok_or(AddressError::Invalid { chain: self.chain })?;
        Ok(ScriptBuf::from(script))
    }

    /// A P2SH output reads as wrapped segwit, which a chain without segwit never
    /// derives.
    pub(crate) fn spendable_script(&self, address: &str) -> Result<SpendableScript, UtxoError> {
        let script = SpendableScript::new(self.script_pubkey(address)?)?;
        if !self.script_kinds.contains(&ScriptKind::from(script.kind())) {
            return Err(UtxoError::UnspendableScript);
        }
        Ok(script)
    }

    /// Every external address, watch rows and recipients alike, passes through here.
    pub fn canonical(&self, address: &str) -> Result<String, UtxoError> {
        Ok(self.codec.validate(address)?.into_value())
    }

    pub(crate) fn locking<'a>(&self, script_pubkey: &'a Script) -> Locking<'a> {
        if self.has_cash_tokens
            && let Some(script) = token::locking_script(script_pubkey.as_bytes())
        {
            return Locking { script: Script::from_bytes(script), has_tokens: true };
        }
        Locking { script: script_pubkey, has_tokens: false }
    }

    pub fn key_address(&self, script: ScriptKind, pubkey: &[u8]) -> Result<String, KeyError> {
        let kind = UtxoScript::of(script)
            .filter(|_| self.script_kinds.contains(&script))
            .ok_or(KeyError::ScriptUnsupported { chain: self.chain, script })?;
        let key =
            CompressedPublicKey::from_slice(pubkey).map_err(|_| KeyError::InvalidPublicKey)?;
        self.codec
            .address_of(kind.script_pubkey(&key).as_bytes())
            .ok_or(KeyError::internal("a derived script has no address"))
    }

    pub fn address_of(&self, script_pubkey: &Script) -> Option<String> {
        self.codec.address_of(self.locking(script_pubkey).script.as_bytes())
    }

    /// Neither Bitcoin Core nor Dogecoin Core counts an unspendable output as dust.
    pub fn dust_threshold(&self, script_pubkey: &Script) -> Amount {
        if script_pubkey.is_op_return() {
            return Amount::ZERO;
        }
        match self.dust {
            DustRule::RelayFee(rate) => {
                let dust_relay_fee = bitcoin::FeeRate::from_sat_per_kwu(rate.sat_per_kwu());
                Amount::from(script_pubkey.minimal_non_dust_custom(dust_relay_fee).to_sat())
            }
            DustRule::Fixed(limit) => limit,
        }
    }

    pub(crate) fn relay_floor(&self, stated: Option<FeeRate>, limit: FeeRate) -> FeeRate {
        stated.map_or(self.min_relay_fee, |rate| rate.min(limit).max(self.min_relay_fee))
    }

    pub(crate) fn incremental_relay_floor(
        &self,
        stated: Option<FeeRate>,
        limit: FeeRate,
    ) -> FeeRate {
        let compiled = self.incremental_relay_fee;
        stated.map_or(compiled, |rate| rate.min(limit).max(compiled))
    }

    pub fn format_rate(&self, rate: FeeRate) -> String {
        format!("{} {}", rate.format_sat_per_vb(), self.fee_rate_unit)
    }

    pub(crate) fn txid(&self, txid: Txid) -> TxId {
        TxId::new(self.chain, txid.to_string())
    }

    pub(crate) fn check_chain(&self, found: ChainId) -> Result<(), UtxoError> {
        if found != self.chain {
            return Err(UtxoError::ForeignChain { expected: self.chain, found });
        }
        Ok(())
    }
}

/// A `BlockHash` stores the reverse of the display byte order the tables use.
fn display_hash(display: [u8; 32]) -> BlockHash {
    let mut bytes = display;
    bytes.reverse();
    BlockHash::from_byte_array(bytes)
}

#[cfg(test)]
mod tests {
    use crate::fixtures::{BITCOIN, BITCOIN_CASH, DOGECOIN, LITECOIN};
    use crate::test_util::kwu;

    #[test]
    fn the_relay_floor_never_drops_below_the_chains_own_minimum() {
        let limit = BITCOIN.max_stated_floor;
        assert_eq!(BITCOIN.relay_floor(None, limit), BITCOIN.min_relay_fee);
        assert_eq!(BITCOIN.relay_floor(Some(kwu(1)), limit), BITCOIN.min_relay_fee);
        assert_eq!(BITCOIN.relay_floor(Some(kwu(9_000)), limit), kwu(9_000));
        assert_eq!(BITCOIN.relay_floor(Some(kwu(9_000)), kwu(1)), BITCOIN.min_relay_fee);
    }

    #[test]
    fn a_stated_floor_counts_only_up_to_the_limit() {
        for table in [&BITCOIN, &LITECOIN, &BITCOIN_CASH, &DOGECOIN] {
            let limit = table.max_stated_floor;
            assert!(limit > table.min_tx_fee, "{}", table.chain);
            assert_eq!(table.relay_floor(Some(kwu(u64::MAX)), limit), limit);
            assert_eq!(table.incremental_relay_floor(Some(kwu(u64::MAX)), limit), limit);
        }
    }

    #[test]
    fn a_reported_incremental_fee_below_the_compiled_floor_never_lowers_it() {
        let floor = BITCOIN.incremental_relay_floor(Some(kwu(1)), BITCOIN.max_stated_floor);
        assert_eq!(floor, BITCOIN.incremental_relay_fee);
    }

    #[test]
    fn a_reported_incremental_fee_above_the_compiled_floor_raises_it() {
        for table in [&BITCOIN, &LITECOIN] {
            let limit = table.max_stated_floor;
            assert_eq!(
                table.incremental_relay_floor(None, limit),
                table.incremental_relay_fee,
                "no report leaves the compiled floor alone"
            );
            assert_eq!(table.incremental_relay_floor(Some(kwu(1_000)), limit), kwu(1_000));
        }
    }

    #[test]
    fn an_unspendable_output_is_never_dust() {
        let op_return = bitcoin::ScriptBuf::new_op_return([1u8, 2, 3]);
        assert!(DOGECOIN.dust_threshold(&op_return).is_zero());
        assert!(BITCOIN.dust_threshold(&op_return).is_zero());
    }
}
