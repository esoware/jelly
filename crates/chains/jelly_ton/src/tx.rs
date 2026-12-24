use serde::Deserialize;
use tonlib_core::cell::{ArcCell, CellParser};
use tonlib_core::tlb_types::block::state_init::StateInit;
use tonlib_core::tlb_types::primitives::either::EitherRef;
use tonlib_core::types::TonAddress;

use crate::boc;
use crate::client::{Position, base64_bytes};
use crate::dict;
use crate::error::TonError;
use crate::sign::normalized_hash;

#[derive(Debug, Deserialize)]
pub(crate) struct AccountTx {
    utime: u32,
    data: String,
    pub(crate) transaction_id: Position,
}

#[derive(Debug)]
pub(crate) struct Tx {
    pub(crate) lt: u64,
    pub(crate) previous: Position,
    pub(crate) utime: u32,
    /// An external-in transaction uses its normalized message hash, the txid signing returned.
    pub(crate) txid: String,
    pub(crate) fee_nanogram: u64,
    pub(crate) inbound: Inbound,
    pub(crate) outbound: Vec<Outbound>,
    pub(crate) phases: Phases,
}

#[derive(Debug)]
pub(crate) enum Inbound {
    External,
    Internal { from: TonAddress, value_nanogram: u64, is_bounced: bool, body: ArcCell },
    None,
}

#[derive(Debug)]
pub(crate) struct Outbound {
    pub(crate) to: TonAddress,
    pub(crate) value_nanogram: u64,
    /// The forwarding fee, which the sender pays beyond `total_fees`.
    pub(crate) fee_nanogram: u64,
    pub(crate) is_bounceable: bool,
    pub(crate) body: ArcCell,
}

#[derive(Debug, Default)]
pub(crate) struct Phases {
    pub(crate) is_aborted: bool,
    pub(crate) is_skipped: bool,
    pub(crate) is_bounced: bool,
}

impl AccountTx {
    /// Reads `data` as block.tlb's `transaction$0111 account_addr lt prev_trans_hash
    /// prev_trans_lt now outmsg_cnt:uint15 orig_status end_status ^[in_msg out_msgs]
    /// total_fees state_update:^ description:^`, from
    /// <https://github.com/ton-blockchain/ton/blob/master/crypto/block/block.tlb>.
    pub(crate) fn read(&self, account: &TonAddress) -> Result<Tx, TonError> {
        let cell = boc::root(&base64_bytes(&self.data)?)?;
        let mut parser = cell.parser();
        if parser.load_u8(4)? != 7
            || parser.load_tonhash()? != account.hash_part
            || parser.load_u64(64)? != self.transaction_id.lt
            || cell.cell_hash() != self.transaction_id.hash.into()
        {
            return Err(TonError::Protocol);
        }
        let hash = parser.load_tonhash()?.into();
        let previous_lt = parser.load_u64(64)?;
        if previous_lt >= self.transaction_id.lt || parser.load_u32(32)? != self.utime {
            return Err(TonError::Protocol);
        }
        let outgoing_count = parser.load_u16(15)?;
        parser.load_u8(4)?;
        let messages = parser.next_reference()?;
        let fee_nanogram = nanogram(&mut parser)?;
        if parser.load_bit()? {
            parser.next_reference()?;
        }
        parser.next_reference()?;
        let description = parser.next_reference()?;
        parser.ensure_empty()?;
        let mut messages = messages.parser();
        let incoming =
            messages.load_maybe_cell_ref()?.map(|cell| Message::read(&cell)).transpose()?;
        let outgoing = messages.load_maybe_cell_ref()?;
        messages.ensure_empty()?;
        if outgoing.is_some() != (outgoing_count > 0) {
            return Err(TonError::Protocol);
        }
        let mut txid = hex::encode(self.transaction_id.hash);
        let inbound = match incoming {
            None => Inbound::None,
            Some(Message { info: Info::ExternalIn { to }, body }) if to == *account => {
                txid = normalized_hash(account, &body)?;
                Inbound::External
            }
            Some(Message { info: Info::Internal(info), body }) if info.to == *account => {
                Inbound::Internal {
                    from: info.from,
                    value_nanogram: info.value_nanogram,
                    is_bounced: info.is_bounced,
                    body,
                }
            }
            Some(_) => return Err(TonError::Protocol),
        };
        let mut outbound = Vec::new();
        for index in 0..outgoing_count {
            let messages = outgoing.as_ref().ok_or(TonError::Protocol)?;
            // The dictionary is keyed by fifteen bits.
            let key = dict::bits(&index.to_be_bytes());
            let entry = dict::find(messages, &key[1..])?.ok_or(TonError::Protocol)?;
            let Message { info, body } = Message::read(&entry.parser().next_reference()?)?;
            match info {
                Info::Internal(info) if info.from == *account => outbound.push(Outbound {
                    to: info.to,
                    value_nanogram: info.value_nanogram,
                    fee_nanogram: info.fee_nanogram,
                    is_bounceable: info.is_bounceable,
                    body,
                }),
                Info::ExternalOut => {}
                Info::Internal(_) | Info::ExternalIn { .. } => return Err(TonError::Protocol),
            }
        }
        Ok(Tx {
            lt: self.transaction_id.lt,
            previous: Position { lt: previous_lt, hash },
            utime: self.utime,
            txid,
            fee_nanogram,
            inbound,
            outbound,
            phases: phases(&mut description.parser())?,
        })
    }
}

/// block.tlb's `message$_ info:CommonMsgInfo init:(Maybe (Either StateInit ^StateInit))
/// body:(Either X ^X)`.
struct Message {
    info: Info,
    body: ArcCell,
}

enum Info {
    Internal(Internal),
    ExternalIn { to: TonAddress },
    ExternalOut,
}

struct Internal {
    is_bounceable: bool,
    is_bounced: bool,
    from: TonAddress,
    to: TonAddress,
    value_nanogram: u64,
    fee_nanogram: u64,
}

impl Message {
    fn read(cell: &ArcCell) -> Result<Self, TonError> {
        let mut parser = cell.parser();
        let is_external = parser.load_bit()?;
        let is_outgoing = is_external && parser.load_bit()?;
        if is_outgoing {
            return Ok(Self { info: Info::ExternalOut, body: ArcCell::default() });
        }
        let info = if is_external {
            parser.load_msg_address()?;
            let to = parser.load_address()?;
            parser.load_coins()?;
            Info::ExternalIn { to }
        } else {
            Info::Internal(Internal::read(&mut parser)?)
        };
        parser.load_tlb::<Option<EitherRef<StateInit>>>()?;
        Ok(Self { info, body: parser.load_tlb::<EitherRef<ArcCell>>()?.value })
    }
}

impl Internal {
    /// Reads the rest of `int_msg_info$0 ihr_disabled:Bool bounce:Bool bounced:Bool src dest
    /// value:CurrencyCollection extra_flags:(VarUInteger 16) fwd_fee:Grams created_lt:uint64
    /// created_at:uint32`. tonlib-core's own reader takes everything after the Gram for the extra
    /// currencies.
    fn read(parser: &mut CellParser<'_>) -> Result<Self, TonError> {
        let is_ihr_disabled = parser.load_bit()?;
        let is_bounceable = parser.load_bit()?;
        let is_bounced = parser.load_bit()?;
        let from = parser.load_address()?;
        let to = parser.load_address()?;
        let value_nanogram = nanogram(parser)?;
        parser.load_maybe_cell_ref()?;
        // `extra_flags` was `ihr_fee`, which only a message with IHR paid.
        let ihr_fee_nanogram = nanogram(parser)?;
        let mut fee_nanogram = nanogram(parser)?;
        if !is_ihr_disabled {
            fee_nanogram = fee_nanogram.checked_add(ihr_fee_nanogram).ok_or(TonError::Protocol)?;
        }
        parser.load_u64(64)?;
        parser.load_u32(32)?;
        Ok(Self { is_bounceable, is_bounced, from, to, value_nanogram, fee_nanogram })
    }
}

fn nanogram(parser: &mut CellParser<'_>) -> Result<u64, TonError> {
    u64::try_from(parser.load_coins()?).map_err(|_| TonError::Protocol)
}

/// Reads block.tlb's `trans_ord$0000` description through its bounce phase.
fn phases(parser: &mut CellParser<'_>) -> Result<Phases, TonError> {
    if parser.load_u8(4)? != 0 {
        return Ok(Phases::default());
    }
    parser.load_bit()?;
    if parser.load_bit()? {
        parser.load_coins()?;
        if parser.load_bit()? {
            parser.load_coins()?;
        }
        if parser.load_bit()? {
            parser.load_bit()?;
        }
    }
    if parser.load_bit()? {
        if parser.load_bit()? {
            parser.load_coins()?;
        }
        parser.load_coins()?;
        if parser.load_bit()? {
            parser.next_reference()?;
        }
    }
    if parser.load_bit()? {
        parser.load_u8(3)?;
        parser.load_coins()?;
        parser.next_reference()?;
    } else if parser.load_u8(2)? == 3 {
        parser.load_bit()?;
    }
    let is_skipped = match parser.load_maybe_cell_ref()? {
        Some(action) => {
            let mut action = action.parser();
            action.load_u8(3)?;
            if action.load_bit()? {
                action.load_bit()?;
            }
            if action.load_bit()? {
                action.load_coins()?;
            }
            if action.load_bit()? {
                action.load_coins()?;
            }
            action.load_i32(32)?;
            if action.load_bit()? {
                action.load_i32(32)?;
            }
            action.load_u16(16)?;
            action.load_u16(16)?;
            // Mode 2 skips a failing message instead of aborting, so skipped actions and no
            // created message mean the send failed.
            action.load_u16(16)? > 0 && action.load_u16(16)? == 0
        }
        None => false,
    };
    let is_aborted = parser.load_bit()?;
    // Only `tr_phase_bounce_ok` starts with a set bit and returns the inbound value. A
    // bounce that can't pay for its message leaves the value credited.
    let is_bounced = parser.load_bit()? && parser.load_bit()?;
    Ok(Phases { is_aborted, is_skipped, is_bounced })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{address, rows};

    const OWNER: &str = "UQDv2YSmlrlLH3hLNOVxC8FcQf4F9eGNs4vb2zKma4txo6i3";

    fn history() -> Vec<AccountTx> {
        rows(include_str!("../tests/fixtures/history.json"))
    }

    #[test]
    fn a_row_whose_lt_disagrees_with_its_cell_is_refused() {
        let mut forged = history().into_iter().next().unwrap();
        forged.transaction_id.lt = 1;
        let error = forged.read(&address(OWNER)).unwrap_err();
        assert!(matches!(error, TonError::Protocol), "{error:?}");
    }

    #[test]
    fn a_row_of_another_account_is_refused() {
        let row = history().into_iter().next().unwrap();
        let error = row.read(&address("EQB61bsO2ekfVGrBkk8o8HWqoQkdbht3q2B9VywE4dnv-5Ko"));
        assert!(matches!(error, Err(TonError::Protocol)), "{error:?}");
    }

    #[test]
    fn a_bounced_return_reads_its_flag_and_its_sender() {
        // The mainnet return of a V4R2 wallet's USDT transfer that its jetton wallet refused.
        let rows = rows(include_str!("../tests/fixtures/usdt_bounce_owner.json"));
        let owner = address("0:6B0D3FA7A07B0C116C947436FB46CB269C1E9FC4BA113001BF72C060404041A5");
        let tx = rows[0].read(&owner).unwrap();
        let Inbound::Internal { from, value_nanogram, is_bounced, .. } = tx.inbound else {
            panic!("expected an internal message, got {:?}", tx.inbound);
        };
        assert!(is_bounced);
        assert_eq!(value_nanogram, 49_866_665);
        assert_eq!(from, address("EQAmBS_chf1_o3vUsWgn9S-xV1ACmRlDIX6qb9eLVJw8rZaB"));
        assert!(tx.outbound.is_empty());
        let send = rows[1].read(&owner).unwrap();
        assert!(matches!(send.inbound, Inbound::External));
        assert_eq!(send.outbound.len(), 1);
        assert!(send.outbound[0].is_bounceable);
        assert_eq!(send.outbound[0].value_nanogram, 50_000_000);
    }

    #[test]
    fn bug_a_payment_that_brings_an_extra_currency_is_read() {
        // A mainnet payment of 1.2 Gram that also brings currencies 239 and -17. block.tlb keeps
        // those in `dict:(HashmapE 32 (VarUInteger 32))`, one bit and a reference, and the rest of
        // the message follows.
        let row: AccountTx =
            serde_json::from_str(include_str!("../tests/fixtures/extra_currency.json")).unwrap();
        let tx = row.read(&address("EQCYv992KVNNCKZHSLLJgM2GGzsgL0UgWP24BCQBaAdqSE2I"));
        assert!(
            matches!(
                tx,
                Ok(Tx { inbound: Inbound::Internal { value_nanogram: 1_200_000_000, .. }, .. })
            ),
            "a payment of 1.2 Gram stops every pass at its row: {tx:?}"
        );
    }
}
