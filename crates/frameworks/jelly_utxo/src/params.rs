use bitcoin::hashes::Hash as _;
use bitcoin::{BlockHash, CompressedPublicKey, Script, ScriptBuf, Sequence, Txid, Weight};
use jelly_core::{
    AddressCodec, Amount, ChainId, FeeLevel, FeeRate, KeyError, ScanStream, ScriptKind, TxId,
    TxWarningKind,
};
use jelly_electrum::{Checkpoint, ElectrumChain};

use crate::address::key_script;
use crate::error::UtxoError;
use crate::script::{SpendableScript, UtxoScript};
use crate::token;

#[derive(Debug, Clone, Copy)]
pub struct UtxoParams {
    pub chain: ChainId,
    pub codec: &'static dyn AddressCodec,
    pub script_kinds: &'static [ScriptKind],
    pub fee_rate_unit: &'static str,
    /// Display byte order, as `server.features` and block explorers show it.
    pub genesis: [u8; 32],
    /// A block after the last split from a chain with the same genesis, whose Electrum
    /// servers are otherwise indistinguishable.
    pub checkpoint: Option<KnownBlock>,
    /// Headers carry the parent chain's proof of work after their 80 bytes.
    pub is_merge_mined: bool,
    pub has_segwit: bool,
    pub scan_stream: ScanStream,
    pub dust: DustRule,
    pub min_relay_fee: FeeRate,
    pub incremental_relay_fee: FeeRate,
    /// Core's `MAX_MONEY`.
    pub max_money: Amount,
    pub max_standard_weight: Weight,
    /// Core's `-mintxfee`. No fee level goes below it.
    pub min_tx_fee: FeeRate,
    pub fee_market: FeeMarket,
    pub replacement: Replacement,
    pub bump_method: Option<BumpMethod>,
    /// Bitcoin Cash replay protection. Every input signs with `SIGHASH_FORKID` over the
    /// BIP-143 digest, with this id in the upper bits of the sighash type.
    pub sighash_fork_id: Option<u32>,
    pub has_cash_tokens: bool,
    /// An SLP message in output 0 assigns tokens to later outputs.
    pub has_slp_tokens: bool,
    pub confirmation_watch_depth: u32,
    /// Core's `COINBASE_MATURITY`.
    pub coinbase_maturity: u32,
    /// Litecoin Core's `PEGOUT_MATURITY`, for an output a `HogEx` pays out of MWEB.
    pub pegout_maturity: u32,
    pub address_notes: &'static [AddressNote],
    pub address_refusals: &'static [AddressRefusal],
    pub fee_ceiling: Amount,
    pub long_term_fee_rate: FeeRate,
}

/// `hash` is in display byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownBlock {
    pub height: u32,
    pub hash: [u8; 32],
}

/// No sequence is final, so the anti-fee-sniping locktime always applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replacement {
    ByDefault,
    /// Inputs still signal, so a node configured to relay replacements can unstick the
    /// payment.
    WhenConfigured,
    /// Inputs don't signal, since it buys nothing and a merchant accepting an
    /// unconfirmed payment can read it as a risk.
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BumpMethod {
    Replace,
    ChildPaysForParent,
}

impl Replacement {
    pub const fn input_sequence(self) -> Sequence {
        match self {
            Self::ByDefault | Self::WhenConfigured => Sequence::ENABLE_RBF_NO_LOCKTIME,
            Self::Never => Sequence::ENABLE_LOCKTIME_NO_RBF,
        }
    }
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
    pub block_vsize: u64,
    pub api_route: &'static str,
    pub api_fallback_route: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
pub struct AddressNote {
    pub prefix: &'static str,
    pub kind: TxWarningKind,
    /// Copy the interface renders verbatim.
    pub message: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct AddressRefusal {
    /// Lowercase. Matching ignores case, since bech32 permits an all-uppercase spelling.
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
    #[must_use]
    pub(crate) const fn with_incremental_relay_fee(mut self, observed: Option<FeeRate>) -> Self {
        if let Some(rate) = observed
            && rate.sat_per_kwu() > self.incremental_relay_fee.sat_per_kwu()
        {
            self.incremental_relay_fee = rate;
        }
        self
    }

    pub const fn fee_levels(&self) -> &'static [FeeLevel] {
        match self.fee_market {
            FeeMarket::Auction(_) => &FeeLevel::ALL,
            FeeMarket::Flat => &[FeeLevel::Normal],
        }
    }

    pub fn electrum_chain(&self) -> ElectrumChain {
        ElectrumChain {
            genesis: display_hash(self.genesis),
            checkpoint: self
                .checkpoint
                .map(|block| Checkpoint { height: block.height, hash: display_hash(block.hash) }),
            is_merge_mined: self.is_merge_mined,
        }
    }

    pub fn script_pubkey(&self, address: &str) -> Result<ScriptBuf, UtxoError> {
        let checked = self.codec.validate(address)?;
        Ok(ScriptBuf::from(self.codec.script_pubkey(checked.value())?))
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
        if !self.address_refusals.is_empty() {
            let lowered = address.trim().to_ascii_lowercase();
            if let Some(refusal) =
                self.address_refusals.iter().find(|refusal| lowered.starts_with(refusal.prefix))
            {
                return Err(UtxoError::RefusedAddress { message: refusal.message });
            }
        }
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
        let output = UtxoScript::of(script)
            .filter(|_| self.script_kinds.contains(&script))
            .ok_or(KeyError::ScriptUnsupported { chain: self.chain, script })?;
        let key =
            CompressedPublicKey::from_slice(pubkey).map_err(|_| KeyError::InvalidPublicKey)?;
        self.codec
            .address_of(key_script(output, &key).as_bytes())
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

    pub(crate) fn relay_floor(&self, observed: Option<FeeRate>) -> FeeRate {
        observed.map_or(self.min_relay_fee, |rate| rate.max(self.min_relay_fee))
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
    use crate::fixtures::kwu;
    use crate::test_util::{BITCOIN, DOGECOIN, LITECOIN};

    #[test]
    fn the_relay_floor_never_drops_below_the_chains_own_minimum() {
        assert_eq!(BITCOIN.relay_floor(None), BITCOIN.min_relay_fee);
        assert_eq!(BITCOIN.relay_floor(Some(kwu(1))), BITCOIN.min_relay_fee);
        assert_eq!(BITCOIN.relay_floor(Some(kwu(9_000))), kwu(9_000));
    }

    #[test]
    fn a_reported_incremental_fee_below_the_compiled_floor_never_lowers_it() {
        let lowered = BITCOIN.with_incremental_relay_fee(Some(kwu(1)));
        assert_eq!(lowered.incremental_relay_fee, BITCOIN.incremental_relay_fee);
    }

    #[test]
    fn a_reported_incremental_fee_is_the_only_figure_a_reading_folds_in() {
        for table in [BITCOIN, LITECOIN] {
            let unreported = table.with_incremental_relay_fee(None);
            assert_eq!(
                unreported.incremental_relay_fee, table.incremental_relay_fee,
                "no report leaves the compiled floor alone"
            );
            assert_eq!(unreported.dust, table.dust, "a reading never touches the dust figure");

            let busy = table.with_incremental_relay_fee(Some(kwu(1_000)));
            assert_eq!(busy.incremental_relay_fee, kwu(1_000));
            assert_eq!(busy.dust, table.dust, "a reading never touches the dust figure");
        }
    }

    #[test]
    fn an_unspendable_output_is_never_dust() {
        let op_return = bitcoin::ScriptBuf::new_op_return([1u8, 2, 3]);
        assert!(DOGECOIN.dust_threshold(&op_return).is_zero());
        assert!(BITCOIN.dust_threshold(&op_return).is_zero());
    }
}
