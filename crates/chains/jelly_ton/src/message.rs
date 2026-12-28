use tonlib_core::cell::{ArcCell, Cell, CellBuilder};
use tonlib_core::tlb_types::block::coins::{CurrencyCollection, Grams};
use tonlib_core::tlb_types::block::message::{CommonMsgInfo, IntMsgInfo, Message};
use tonlib_core::tlb_types::block::msg_address::MsgAddress;
use tonlib_core::tlb_types::primitives::either::{EitherRef, EitherRefLayout};
use tonlib_core::tlb_types::tep::jetton::JettonTransferMessage;
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;
use tonlib_core::wallet::versioned::v3::WalletExtMsgBodyV3;
use tonlib_core::wallet::versioned::v4::WalletExtMsgBodyV4;
use tonlib_core::wallet::versioned::v5::WalletExtMsgBodyV5;

use crate::address::TonDestination;
use crate::error::TonError;
use crate::payload::{Payment, Transfer};
use crate::wallet::{Version, ton_wallet};

const SEND_PAY_FEES_SEPARATELY: u8 = 1;
const SEND_IGNORE_ERRORS: u8 = 2;
const SEND_CARRY_ALL_BALANCE: u8 = 128;
/// `SendOneMessageRequestE` in tg-wallet-contract's `messages.tolk`.
const TELEGRAM_SEND_ONE: u32 = 0x6389_6e75;
/// TEP-74 notifies the recipient only when a transfer forwards a nonzero amount.
pub(crate) const FORWARD_NANOGRAM: u32 = 1;
const COMMENT_HEAD_BYTES: usize = 123;
const COMMENT_TAIL_BYTES: usize = 127;

/// `payment` must have passed `Payment::validate_stored`.
pub(crate) fn body(payment: &Payment) -> Result<Cell, TonError> {
    body_naming(payment, |address| MsgAddress::Int(address.to_msg_address_int()))
}

/// As Jelly 0.4.0 and older signed it. `to_msg_address` writes the zero account, which users burn
/// to, as no address at all.
pub(crate) fn older_body(payment: &Payment) -> Result<Cell, TonError> {
    body_naming(payment, TonAddress::to_msg_address)
}

fn body_naming(
    payment: &Payment,
    account: fn(&TonAddress) -> MsgAddress,
) -> Result<Cell, TonError> {
    let wallet = ton_wallet(&payment.pubkey, payment.version);
    let (message, mode) = internal_message(payment, account)?;
    let cell = match payment.version {
        Version::V5r1 => WalletExtMsgBodyV5 {
            wallet_id: wallet.id,
            valid_until: payment.valid_until,
            msg_seqno: payment.seqno,
            msgs_modes: vec![mode],
            msgs: vec![message],
        }
        .to_cell()?,
        Version::V4r2 => WalletExtMsgBodyV4 {
            subwallet_id: wallet.id,
            valid_until: payment.valid_until,
            msg_seqno: payment.seqno,
            opcode: 0,
            msgs_modes: vec![mode],
            msgs: vec![message],
        }
        .to_cell()?,
        Version::Telegram => {
            let mut body = CellBuilder::new();
            body.store_u32(32, TELEGRAM_SEND_ONE)?
                .store_i32(32, wallet.id)?
                .store_u32(32, payment.valid_until)?
                .store_u32(32, payment.seqno)?
                .store_u8(8, mode)?
                .store_reference(&message)?;
            body.build()?
        }
        Version::V3r2 | Version::V3r1 => WalletExtMsgBodyV3 {
            subwallet_id: wallet.id,
            valid_until: payment.valid_until,
            msg_seqno: payment.seqno,
            msgs_modes: vec![mode],
            msgs: vec![message],
        }
        .to_cell()?,
    };
    Ok(cell)
}

fn internal_message(
    payment: &Payment,
    account: fn(&TonAddress) -> MsgAddress,
) -> Result<(ArcCell, u8), TonError> {
    let to = TonDestination::parse(&payment.to).expect("a payment's recipient parses").address;
    let (target, is_bounceable, value, mode, body) = match payment.transfer {
        Transfer::Native { amount_nanogram, is_bounceable, ref comment } => {
            // Mode 128 sends the whole remaining balance and ignores the value.
            let (value, mode) = if payment.is_max {
                (0, SEND_CARRY_ALL_BALANCE | SEND_IGNORE_ERRORS)
            } else {
                (amount_nanogram, SEND_PAY_FEES_SEPARATELY | SEND_IGNORE_ERRORS)
            };
            (to, is_bounceable, value, mode, comment_body(comment.as_deref())?)
        }
        Transfer::Jetton {
            ref wallet, amount, query_id, attached_nanogram, ref comment, ..
        } => {
            let from =
                TonDestination::parse(&payment.from).expect("a payment's sender parses").address;
            // Inline when the comment fits and in a reference otherwise, as MyTonWallet writes it.
            let body = JettonTransferMessage {
                query_id,
                amount: amount.base_units().into(),
                destination: account(&to),
                response_destination: account(&from),
                custom_payload: None,
                forward_ton_amount: FORWARD_NANOGRAM.into(),
                forward_payload: EitherRef {
                    value: comment_body(comment.as_deref())?.to_arc(),
                    layout: EitherRefLayout::Native,
                },
            }
            .to_cell()?;
            let wallet =
                TonAddress::from_hex_str(wallet).expect("a payment's jetton wallet parses");
            let mode = SEND_PAY_FEES_SEPARATELY | SEND_IGNORE_ERRORS;
            (wallet, true, attached_nanogram, mode, body)
        }
    };
    let message = Message {
        info: CommonMsgInfo::Int(IntMsgInfo {
            ihr_disabled: true,
            bounce: is_bounceable,
            bounced: false,
            src: MsgAddress::NONE,
            dest: account(&target),
            value: CurrencyCollection::new(value.into()),
            ihr_fee: Grams::new(0u32.into()),
            fwd_fee: Grams::new(0u32.into()),
            created_lt: 0,
            created_at: 0,
        }),
        init: None,
        body: EitherRef { value: body.to_arc(), layout: EitherRefLayout::ToRef },
    }
    .to_cell()?;
    Ok((message.to_arc(), mode))
}

pub(crate) fn comment_body(comment: Option<&str>) -> Result<Cell, TonError> {
    let mut body = CellBuilder::new();
    if let Some(comment) = comment {
        let (head, rest) = comment.as_bytes().split_at(comment.len().min(COMMENT_HEAD_BYTES));
        let mut tail = None;
        for chunk in rest.chunks(COMMENT_TAIL_BYTES).rev() {
            let mut builder = CellBuilder::new();
            builder.store_slice(chunk)?;
            if let Some(next) = tail {
                builder.store_reference(&next)?;
            }
            tail = Some(builder.build()?.to_arc());
        }
        body.store_u32(32, 0)?;
        body.store_slice(head)?;
        if let Some(tail) = tail {
            body.store_reference(&tail)?;
        }
    }
    Ok(body.build()?)
}
