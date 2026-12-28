use serde::Serialize;

use crate::amount::Amount;
use crate::chain::ChainId;
use crate::error::KeyError;
use crate::fee::{CustomFee, FeeLevel};
use crate::script::ScriptKind;
use crate::secret::KeyKind;
use crate::transport::Transport;

/// Templates use `{index}`, `{txid}`, and `{address}` placeholders.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainSpec {
    pub chain: ChainId,
    #[serde(skip)]
    pub slip44: u32,
    #[serde(skip)]
    pub key_kind: KeyKind,
    pub default_path: &'static str,
    pub script_kinds: &'static [ScriptKind],
    pub default_script: Option<ScriptKind>,
    /// Where a reversal stops being a practical concern, short of exchange finality. The
    /// interface shows progress up to it.
    pub settled_confirmations: u32,
    /// A safety net on a chain with push notifications, and the update latency on one
    /// without.
    #[serde(skip)]
    pub poll_secs: u32,
    /// How long a review can be sent as it is. After that it's built again, so set it well short of
    /// when the network stops taking the transaction.
    #[serde(skip)]
    pub review_secs: u32,
    /// `None` when the chain doesn't price fees by size.
    pub fee_rate_unit: Option<&'static str>,
    /// Slowest first. Empty when the protocol fixes the fee.
    pub fee_levels: &'static [FeeLevel],
    pub custom_fee: Option<CustomFee>,
    /// About $2 when set, or an ordinary send's cost where that's more. Fixed because a fiat
    /// price can be off or stale.
    #[serde(skip)]
    pub high_fee: Amount,
    pub can_pin_nonce: bool,
    pub can_carry_data: bool,
    #[serde(skip)]
    pub uri_scheme: &'static str,
    pub explorer_tx_url: Option<&'static str>,
    pub explorer_address_url: Option<&'static str>,
    /// [`ChainSpec::primary_transport`] first. The endpoint registry refuses an endpoint on
    /// any other.
    #[serde(skip)]
    pub transports: &'static [Transport],
    pub can_bump_fee: bool,
    pub can_cancel: bool,
    /// Sync passes follow each send until they report how it ends, even one no node kept.
    #[serde(skip)]
    pub can_track_sends: bool,
    /// A signed message proves control of an address. Never of a taproot one.
    pub can_sign_messages: bool,
    /// The user can have the history read again, which adds what was missed and deletes nothing.
    /// False when passes check the whole history anyway or the scan has a restore height.
    pub can_reread_history: bool,
    pub can_delete_account: bool,
    pub has_destination_tags: bool,
    pub has_comments: bool,
    pub has_subaddresses: bool,
    /// Anyone can deploy a token on the chain, and an address needs no setup to receive one.
    pub has_tokens: bool,
    #[serde(skip)]
    pub needs_account_key: bool,
}

impl ChainSpec {
    pub const fn primary_transport(&self) -> Transport {
        self.transports[0]
    }

    /// A scanner that watches only the wallet's own account never sees a standalone key's
    /// funds.
    pub const fn can_hold_standalone_keys(&self) -> bool {
        !self.needs_account_key
    }

    /// An unsupported flavor is an error, never a silent downgrade, so `m/84'` on Dogecoin
    /// fails instead of yielding a P2PKH address other wallets wouldn't show.
    pub fn resolve_script(
        &self,
        purpose: Option<u32>,
        requested: Option<ScriptKind>,
    ) -> Result<Option<ScriptKind>, KeyError> {
        if self.script_kinds.is_empty() {
            return match requested {
                None => Ok(None),
                Some(_) => Err(KeyError::ScriptNotApplicable { chain: self.chain }),
            };
        }
        let is_keyed_by_purpose = self.script_kinds.iter().any(|kind| kind.purpose().is_some());
        let named_by_purpose = purpose.filter(|_| is_keyed_by_purpose).and_then(|purpose| {
            ScriptKind::ALL.into_iter().find(|kind| kind.purpose() == Some(purpose))
        });
        let script = requested
            .or(named_by_purpose)
            .or(self.default_script)
            .expect("a chain spec with script kinds names a default");
        if !self.script_kinds.contains(&script) {
            return Err(KeyError::ScriptUnsupported { chain: self.chain, script });
        }
        Ok(Some(script))
    }

    pub fn transport_for(&self, input: &str) -> Transport {
        let is_websocket = input.trim().split_once("://").is_some_and(|(scheme, _)| {
            let scheme = scheme.trim();
            scheme.eq_ignore_ascii_case("wss") || scheme.eq_ignore_ascii_case("ws")
        });
        if is_websocket { Transport::WsJsonrpc } else { self.primary_transport() }
    }
}
