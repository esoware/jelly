use jelly_core::AssetId;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_hash::Hash;
use solana_instruction::Instruction;
use solana_message::{Message, VersionedMessage};
use solana_pubkey::Pubkey;
use solana_system_interface::instruction as system_instruction;
use spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent;
use spl_token_2022_interface::extension::transfer_fee::instruction::transfer_checked_with_fee;
use spl_token_interface::instruction::transfer_checked;

use crate::config::NATIVE;
use crate::fee::ComputeUnits;
use crate::token::SolanaToken;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Leg {
    Native,
    Token { token: SolanaToken, source: Pubkey, destination: Pubkey },
}

impl Leg {
    pub(crate) const fn asset(self) -> AssetId {
        match self {
            Self::Native => NATIVE,
            Self::Token { token, .. } => token.asset(),
        }
    }
}

/// The memo program, version 3. Its instruction is the text itself.
pub(crate) const MEMO_PROGRAM: Pubkey =
    Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");

/// Without a limit, a transfer is charged for 64 MiB of loaded accounts, which costs it priority.
/// The largest token program takes less than a fifth of this one.
const LOADED_DATA_LIMIT_BYTES: u32 = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct Route {
    pub(crate) payer: Pubkey,
    pub(crate) recipient: Pubkey,
    pub(crate) leg: Leg,
    /// False until the build reads say otherwise, so a token transfer carries an unneeded
    /// creation rather than lacking a needed one.
    pub(crate) has_destination_account: bool,
    pub(crate) memo: Option<String>,
}

impl Route {
    pub(crate) const fn native(payer: Pubkey, recipient: Pubkey) -> Self {
        Self { payer, recipient, leg: Leg::Native, has_destination_account: false, memo: None }
    }

    pub(crate) fn token(payer: Pubkey, recipient: Pubkey, token: SolanaToken) -> Self {
        Self {
            payer,
            recipient,
            leg: Leg::Token {
                token,
                source: token.account_of(&payer),
                destination: token.account_of(&recipient),
            },
            has_destination_account: false,
            memo: None,
        }
    }

    pub(crate) const fn is_account_creation(&self) -> bool {
        matches!(self.leg, Leg::Token { .. }) && !self.has_destination_account
    }

    pub(crate) const fn shape(&self) -> Shape {
        let kind = match self.leg {
            Leg::Native => TransferKind::Native,
            Leg::Token { token, .. } if token.is_token_2022() => TransferKind::Token2022,
            Leg::Token { .. } => TransferKind::Token,
        };
        Shape { kind, is_account_creation: self.is_account_creation() }
    }

    /// A cluster-wide fee sample would let one unrelated hot account price a plain transfer.
    pub(crate) fn writable_accounts(&self) -> Vec<String> {
        match self.leg {
            Leg::Native => vec![self.payer.to_string(), self.recipient.to_string()],
            Leg::Token { source, destination, .. } => {
                vec![self.payer.to_string(), source.to_string(), destination.to_string()]
            }
        }
    }

    /// Idempotent creation makes a recipient account that appears before landing a no-op.
    /// Every compute-budget instruction is present at any price, so the simulation measures
    /// the transaction that gets sent.
    fn instructions(
        &self,
        amount: u64,
        units: ComputeUnits,
        micro_lamports_per_unit: u64,
    ) -> Vec<Instruction> {
        let mut instructions = Vec::with_capacity(6);
        instructions.push(ComputeBudgetInstruction::set_compute_unit_limit(units.limit()));
        instructions
            .push(ComputeBudgetInstruction::set_compute_unit_price(micro_lamports_per_unit));
        instructions.push(ComputeBudgetInstruction::set_loaded_accounts_data_size_limit(
            LOADED_DATA_LIMIT_BYTES,
        ));
        // An account that requires a memo looks for it right before the transfer.
        let memo = self.memo.as_ref().map(|memo| Instruction {
            program_id: MEMO_PROGRAM,
            accounts: Vec::new(),
            data: memo.as_bytes().to_vec(),
        });
        match self.leg {
            Leg::Native => {
                instructions.extend(memo);
                instructions.push(system_instruction::transfer(
                    &self.payer,
                    &self.recipient,
                    amount,
                ));
            }
            Leg::Token { token, source, destination } => {
                if self.is_account_creation() {
                    instructions.push(create_associated_token_account_idempotent(
                        &self.payer,
                        &self.recipient,
                        &token.mint(),
                        &token.program(),
                    ));
                }
                instructions.extend(memo);
                let transfer = if token.is_token_2022() {
                    // The signed zero fee prevents an issuer fee change from reducing the payment.
                    transfer_checked_with_fee(
                        &token.program(),
                        &source,
                        &token.mint(),
                        &destination,
                        &self.payer,
                        &[],
                        amount,
                        token.decimals(),
                        0,
                    )
                } else {
                    transfer_checked(
                        &token.program(),
                        &source,
                        &token.mint(),
                        &destination,
                        &self.payer,
                        &[],
                        amount,
                        token.decimals(),
                    )
                }
                .expect("a carried token names its own token program");
                instructions.push(transfer);
            }
        }
        instructions
    }

    pub(crate) fn compile(
        &self,
        amount: u64,
        units: ComputeUnits,
        micro_lamports_per_unit: u64,
        blockhash: Hash,
    ) -> VersionedMessage {
        let instructions = self.instructions(amount, units, micro_lamports_per_unit);
        let message = Message::new_with_blockhash(&instructions, Some(&self.payer), &blockhash);
        VersionedMessage::Legacy(message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferKind {
    Native,
    Token,
    Token2022,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shape {
    pub(crate) kind: TransferKind,
    pub(crate) is_account_creation: bool,
}

#[cfg(test)]
mod tests {
    use jelly_core::TokenId;
    use solana_compute_budget_interface::ID as COMPUTE_BUDGET_PROGRAM;
    use solana_system_interface::program::ID as SYSTEM_PROGRAM;
    use spl_token_2022_interface::extension::transfer_fee::instruction::TransferFeeInstruction;
    use spl_token_2022_interface::instruction::TokenInstruction;

    use super::*;
    use crate::fee::UnitSource;
    use crate::fixtures::{OWNER, PEER, listed, usdc};
    use crate::program;

    fn units(limit: u32) -> ComputeUnits {
        ComputeUnits::new(limit, UnitSource::Simulated)
    }

    #[test]
    fn a_native_route_writes_to_the_two_accounts_it_names() {
        let route = Route::native(OWNER, PEER);
        assert!(!route.is_account_creation(), "a native transfer never creates a token account");
        assert_eq!(route.writable_accounts(), vec![OWNER.to_string(), PEER.to_string()]);
        assert_eq!(route.shape(), Shape { kind: TransferKind::Native, is_account_creation: false });
        assert_eq!(route.instructions(1, units(500), 0).len(), 4);
    }

    #[test]
    fn a_token_route_writes_to_both_token_accounts_and_never_to_the_recipient() {
        let mut route = Route::token(OWNER, PEER, usdc());
        let writable = route.writable_accounts();
        assert_eq!(writable.len(), 3);
        assert!(!writable.contains(&PEER.to_string()), "{writable:?}");
        assert_eq!(route.shape(), Shape { kind: TransferKind::Token, is_account_creation: true });
        let instructions = route.instructions(1, units(500), 0);
        assert_eq!(instructions.len(), 5, "creation is included");

        route.has_destination_account = true;
        assert_eq!(route.instructions(1, units(500), 0).len(), 4);
        assert_eq!(route.shape(), Shape { kind: TransferKind::Token, is_account_creation: false });
    }

    #[test]
    fn usdg_uses_its_own_program_and_a_signed_zero_transfer_fee() {
        let token = listed(TokenId::UsdgSpl);
        let mut route = Route::token(OWNER, PEER, token);
        assert_eq!(
            route.shape(),
            Shape { kind: TransferKind::Token2022, is_account_creation: true }
        );
        assert_ne!(route.shape(), Route::token(OWNER, PEER, usdc()).shape());
        for has_destination in [false, true] {
            route.has_destination_account = has_destination;
            let instructions = route.instructions(2_500_000, units(80_000), 0);
            let transfer = instructions.last().unwrap();
            assert_eq!(transfer.program_id, token.program());
            assert!(matches!(
                TokenInstruction::unpack(&transfer.data),
                Ok(TokenInstruction::TransferFeeExtension)
            ));
            assert_eq!(
                TransferFeeInstruction::unpack(&transfer.data[1..]).unwrap(),
                TransferFeeInstruction::TransferCheckedWithFee {
                    amount: 2_500_000,
                    decimals: 6,
                    fee: 0
                }
            );
            assert_eq!(transfer.accounts[0].pubkey, token.account_of(&OWNER));
            assert_eq!(transfer.accounts[2].pubkey, token.account_of(&PEER));
            assert_eq!(instructions.len(), if has_destination { 4 } else { 5 });
            let message = route.compile(2_500_000, units(80_000), 0, Hash::default());
            let decoded = program::decode_message(&message);
            let last = decoded.last().unwrap();
            assert_eq!(last.program, "Token-2022");
            assert!(last.summary.contains("checked transfer of 2.5"));
            assert!(last.summary.ends_with("token fee 0"));
        }
    }

    #[test]
    fn the_compute_budget_instructions_are_there_at_any_price() {
        let route = Route::native(OWNER, PEER);
        for price in [0, 1, u64::MAX] {
            let instructions = route.instructions(1, units(500), price);
            assert_eq!(instructions.len(), 4, "{price}");
            let programs: Vec<Pubkey> = instructions.iter().map(|entry| entry.program_id).collect();
            assert_eq!(
                programs,
                vec![
                    COMPUTE_BUDGET_PROGRAM,
                    COMPUTE_BUDGET_PROGRAM,
                    COMPUTE_BUDGET_PROGRAM,
                    SYSTEM_PROGRAM
                ]
            );
        }
    }
}
