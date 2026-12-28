use std::sync::Arc;

use borsh::BorshDeserialize;
use jelly_core::{AssetId, CustomToken, Token, TokenFacts, TokenId};
use parking_lot::RwLock;
use solana_pubkey::Pubkey;
use solana_system_interface::program::ID as SYSTEM_PROGRAM;
use spl_associated_token_account_interface::address::get_associated_token_address_with_program_id;
use spl_token_2022_interface::{
    ID as TOKEN_2022_PROGRAM,
    extension::{
        BaseStateWithExtensions as _, ExtensionType, StateWithExtensions,
        account_len::try_calculate_account_len_from_mint_data,
        default_account_state::DefaultAccountState, memo_transfer::memo_required,
        pausable::PausableConfig, permanent_delegate::get_permanent_delegate,
        transfer_fee::TransferFeeConfig, transfer_hook::TransferHook,
    },
    state::{Account, AccountState, Mint},
};
use spl_token_interface::ID as TOKEN_PROGRAM;
use spl_token_metadata_interface::state::TokenMetadata;

use crate::client::SolanaClient;
use crate::config::{CHAIN, NATIVE};
use crate::error::SolanaError;
use crate::rpc::RawAccount;

const TOKEN_ACCOUNT_BYTES: u64 = 165;
const FEE_AND_HOOK_ACCOUNT_BYTES: u64 = 187;
const HOOK_ACCOUNT_BYTES: u64 = 175;

const METAPLEX_PROGRAM: Pubkey =
    Pubkey::from_str_const("metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s");

/// In `TokenId::ALL` order. A const, so a mint that doesn't parse fails the build.
const TOKENS: [SolanaToken; 12] = [
    SolanaToken::listed(TokenId::LinkSpl),
    SolanaToken::listed(TokenId::WbtcSpl),
    SolanaToken::listed(TokenId::EnaSpl),
    SolanaToken::listed(TokenId::PumpSpl),
    SolanaToken::listed(TokenId::JupSpl),
    SolanaToken::listed(TokenId::UsdtSpl),
    SolanaToken::listed(TokenId::UsdcSpl),
    SolanaToken::listed(TokenId::UsdsSpl),
    SolanaToken::listed(TokenId::UsdgSpl),
    SolanaToken::listed(TokenId::PyusdSpl),
    SolanaToken::listed(TokenId::XautSpl),
    SolanaToken::listed(TokenId::PaxgSpl),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenProgram {
    Classic,
    Token2022,
}

impl TokenProgram {
    fn of(program: Pubkey) -> Option<Self> {
        if program == TOKEN_PROGRAM {
            Some(Self::Classic)
        } else if program == TOKEN_2022_PROGRAM {
            Some(Self::Token2022)
        } else {
            None
        }
    }

    const fn id(self) -> Pubkey {
        match self {
            Self::Classic => TOKEN_PROGRAM,
            Self::Token2022 => TOKEN_2022_PROGRAM,
        }
    }
}

/// What a mint fixes for good when it is created. The program decides every associated address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MintLayout {
    program: TokenProgram,
    decimals: u8,
    account_bytes: u64,
}

impl MintLayout {
    /// `None` for an account that is no mint.
    fn read(account: &RawAccount) -> Result<Option<Self>, SolanaError> {
        let Some((program, data)) = TokenProgram::of(account.owner).zip(account.data.as_deref())
        else {
            return Ok(None);
        };
        let Ok(mint) = StateWithExtensions::<Mint>::unpack(data) else { return Ok(None) };
        let account_bytes = match program {
            TokenProgram::Classic => TOKEN_ACCOUNT_BYTES,
            TokenProgram::Token2022 => {
                try_calculate_account_len_from_mint_data(data, &[ExtensionType::ImmutableOwner])
                    .map_err(|_| SolanaError::TokenConfiguration)? as u64
            }
        };
        Ok(Some(Self { program, decimals: mint.base.decimals, account_bytes }))
    }
}

/// Refuses what would change the amount that arrives or need more than a plain transfer.
fn check_transferable(account: &RawAccount) -> Result<(), SolanaError> {
    let invalid = || SolanaError::TokenConfiguration;
    if TokenProgram::of(account.owner) == Some(TokenProgram::Classic) {
        return Ok(());
    }
    let data = account.data.as_deref().ok_or_else(invalid)?;
    let mint = StateWithExtensions::<Mint>::unpack(data).map_err(|_| invalid())?;
    let extensions = mint.get_extension_types().map_err(|_| invalid())?;
    if extensions.iter().any(|extension| {
        !matches!(
            extension,
            ExtensionType::MintCloseAuthority
                | ExtensionType::PermanentDelegate
                | ExtensionType::TransferFeeConfig
                | ExtensionType::ConfidentialTransferMint
                | ExtensionType::ConfidentialTransferFeeConfig
                | ExtensionType::TransferHook
                | ExtensionType::MetadataPointer
                | ExtensionType::TokenMetadata
                | ExtensionType::GroupPointer
                | ExtensionType::TokenGroup
                | ExtensionType::GroupMemberPointer
                | ExtensionType::TokenGroupMember
                | ExtensionType::PermissionedBurn
                | ExtensionType::DefaultAccountState
                | ExtensionType::Pausable
        )
    }) {
        return Err(invalid());
    }
    if extensions.contains(&ExtensionType::TransferFeeConfig) {
        let fees = mint.get_extension::<TransferFeeConfig>().map_err(|_| invalid())?;
        for fee in [fees.older_transfer_fee, fees.newer_transfer_fee] {
            if u16::from(fee.transfer_fee_basis_points) != 0 && u64::from(fee.maximum_fee) != 0 {
                return Err(invalid());
            }
        }
    }
    if extensions.contains(&ExtensionType::TransferHook) {
        let hook = mint.get_extension::<TransferHook>().map_err(|_| invalid())?;
        if Option::<Pubkey>::from(hook.program_id).is_some() {
            return Err(invalid());
        }
    }
    if extensions.contains(&ExtensionType::DefaultAccountState) {
        let default = mint.get_extension::<DefaultAccountState>().map_err(|_| invalid())?;
        if default.state != AccountState::Initialized as u8 {
            return Err(invalid());
        }
    }
    if extensions.contains(&ExtensionType::Pausable) {
        let pausable = mint.get_extension::<PausableConfig>().map_err(|_| invalid())?;
        if pausable.paused.into() {
            return Err(SolanaError::TokenPaused);
        }
    }
    Ok(())
}

/// One whose authority was given up can take nothing.
pub(crate) fn has_permanent_delegate(mint: &RawAccount) -> bool {
    mint.data
        .as_deref()
        .and_then(|data| StateWithExtensions::<Mint>::unpack(data).ok())
        .is_some_and(|mint| get_permanent_delegate(&mint).is_some())
}

pub(crate) fn metaplex_address(mint: &Pubkey) -> Pubkey {
    let seeds = [b"metadata".as_slice(), METAPLEX_PROGRAM.as_ref(), mint.as_ref()];
    Pubkey::find_program_address(&seeds, &METAPLEX_PROGRAM).0
}

/// A Token-2022 mint usually carries its own labels, and every other names them in the account
/// at [`metaplex_address`]. `None` for an account that is no mint.
pub(crate) fn facts(
    mint: &RawAccount,
    metaplex: Option<&RawAccount>,
) -> Result<Option<TokenFacts>, SolanaError> {
    let Some(layout) = MintLayout::read(mint)? else { return Ok(None) };
    check_transferable(mint)?;
    let labels = own_labels(mint).or_else(|| metaplex_labels(metaplex?));
    let (name, symbol) = labels.unzip();
    Ok(Some(TokenFacts {
        has_permanent_delegate: has_permanent_delegate(mint),
        ..TokenFacts::new(layout.decimals, name.as_deref(), symbol.as_deref())
    }))
}

fn own_labels(mint: &RawAccount) -> Option<(String, String)> {
    let mint = StateWithExtensions::<Mint>::unpack(mint.data.as_deref()?).ok()?;
    let metadata = mint.get_variable_len_extension::<TokenMetadata>().ok()?;
    Some((metadata.name, metadata.symbol))
}

/// The leading fields of a Metaplex metadata account. Its strings are padded with zeros.
#[derive(BorshDeserialize)]
struct MetaplexHead {
    _key: u8,
    _update_authority: [u8; 32],
    _mint: [u8; 32],
    name: String,
    symbol: String,
}

fn metaplex_labels(account: &RawAccount) -> Option<(String, String)> {
    if account.owner != METAPLEX_PROGRAM {
        return None;
    }
    let head = MetaplexHead::deserialize(&mut account.data.as_deref()?).ok()?;
    Some((head.name, head.symbol))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SolanaToken {
    token: Token,
    mint: Pubkey,
    layout: MintLayout,
}

impl SolanaToken {
    const fn listed(id: TokenId) -> Self {
        let (program, account_bytes) =
            if matches!(id, TokenId::UsdgSpl | TokenId::PyusdSpl | TokenId::PaxgSpl) {
                (TokenProgram::Token2022, FEE_AND_HOOK_ACCOUNT_BYTES)
            } else if matches!(id, TokenId::PumpSpl) {
                (TokenProgram::Token2022, HOOK_ACCOUNT_BYTES)
            } else {
                (TokenProgram::Classic, TOKEN_ACCOUNT_BYTES)
            };
        Self {
            token: Token::Listed(id),
            mint: Pubkey::from_str_const(id.contract()),
            layout: MintLayout { program, decimals: id.decimals(), account_bytes },
        }
    }

    /// `None` for a mint that is gone or came back at another scale, where a balance would read
    /// as a different amount.
    fn custom(token: CustomToken, mint: Pubkey, account: &RawAccount) -> Option<Self> {
        let layout = MintLayout::read(account).ok()??;
        (layout.decimals == token.decimals()).then_some(Self { token: token.into(), mint, layout })
    }

    pub(crate) const fn mint(self) -> Pubkey {
        self.mint
    }

    pub(crate) const fn program(self) -> Pubkey {
        self.layout.program.id()
    }

    pub(crate) const fn is_token_2022(self) -> bool {
        matches!(self.layout.program, TokenProgram::Token2022)
    }

    pub(crate) const fn account_bytes(self) -> u64 {
        self.layout.account_bytes
    }

    pub(crate) fn validate_mint(self, account: &RawAccount) -> Result<(), SolanaError> {
        if MintLayout::read(account)? != Some(self.layout) {
            return Err(SolanaError::TokenConfiguration);
        }
        check_transferable(account)
    }

    pub(crate) const fn decimals(self) -> u8 {
        self.layout.decimals
    }

    pub(crate) const fn asset(self) -> AssetId {
        AssetId::Token(self.token)
    }

    pub(crate) fn account_of(self, owner: &Pubkey) -> Pubkey {
        get_associated_token_address_with_program_id(owner, &self.mint, &self.program())
    }

    pub(crate) fn balance_of(
        self,
        owner: &Pubkey,
        account: Option<&RawAccount>,
    ) -> Result<Option<u64>, SolanaError> {
        Ok(self.held_by(owner, account)?.map(|held| held.amount))
    }

    /// `None` for an account that was closed or changed hands, which one that isn't associated can.
    pub(crate) fn balance_in_other(
        self,
        owner: &Pubkey,
        account: Option<&RawAccount>,
    ) -> Option<u64> {
        let held = TokenAccount::read(account?)?;
        (held.is_of(self) && held.owner == *owner).then_some(held.amount)
    }

    pub(crate) fn spendable_by(
        self,
        owner: &Pubkey,
        account: Option<&RawAccount>,
    ) -> Result<u64, SolanaError> {
        match self.held_by(owner, account)? {
            None => Ok(0),
            Some(held) if held.is_frozen => Err(SolanaError::FrozenSource { token: self.token }),
            Some(held) => Ok(held.amount),
        }
    }

    pub(crate) fn destination(
        self,
        recipient: Pubkey,
        recipient_account: Option<&RawAccount>,
        associated: Pubkey,
        associated_account: Option<&RawAccount>,
        has_memo: bool,
    ) -> Result<Destination, SolanaError> {
        if let Some(account) =
            recipient_account.filter(|account| TokenProgram::of(account.owner).is_some())
        {
            let held = TokenAccount::read(account).ok_or(SolanaError::Invalid(
                "This address is a token record such as a mint, not a wallet or a token account.",
            ))?;
            if !held.is_of(self) {
                return Err(SolanaError::Invalid(
                    "This address is a token account for a different token.",
                ));
            }
            held.check_receivable(self, has_memo)?;
            return Ok(Destination { account: recipient, is_open: true });
        }
        match recipient_account {
            // A token account nobody has opened has such an address too.
            None if !recipient.is_on_curve() => return Err(SolanaError::MissingVault),
            Some(account) if account.owner != SYSTEM_PROGRAM => {
                // No program can sign for an address on the curve, so it couldn't move the tokens
                // either.
                return Err(if recipient.is_on_curve() {
                    SolanaError::ProgramRecipient { token: self.token }
                } else {
                    SolanaError::OffCurveRecipient { token: self.token }
                });
            }
            None | Some(_) => {}
        }
        let Some(held) = self.associated(associated_account)? else {
            return Ok(Destination { account: associated, is_open: false });
        };
        if held.owner != recipient {
            return Err(SolanaError::ForeignTokenAccount { token: self.token });
        }
        held.check_receivable(self, has_memo)?;
        Ok(Destination { account: associated, is_open: true })
    }

    fn held_by(
        self,
        owner: &Pubkey,
        account: Option<&RawAccount>,
    ) -> Result<Option<TokenAccount>, SolanaError> {
        Ok(self.associated(account)?.filter(|held| held.owner == *owner))
    }

    /// The associated-token program never makes anything else at this address, so anything
    /// else is refused rather than read as empty.
    fn associated(self, account: Option<&RawAccount>) -> Result<Option<TokenAccount>, SolanaError> {
        let Some(account) = account.filter(|account| account.owner != SYSTEM_PROGRAM) else {
            return Ok(None);
        };
        TokenAccount::read(account)
            .filter(|held| held.is_of(self))
            .map(Some)
            .ok_or(SolanaError::UnreadableTokenAccount { token: self.token })
    }
}

/// A token the user added joins once its mint has been read, since its accounts can't be found
/// without knowing its program.
#[derive(Debug)]
pub(crate) struct TokenTable {
    custom: Vec<(CustomToken, Pubkey)>,
    known: RwLock<Arc<[SolanaToken]>>,
}

impl TokenTable {
    pub(crate) fn new(custom: &[CustomToken]) -> Self {
        let custom =
            custom.iter().filter_map(|token| Some((*token, token.contract().parse().ok()?)));
        Self { custom: custom.collect(), known: RwLock::new(Arc::from(TOKENS)) }
    }

    pub(crate) fn known(&self) -> Arc<[SolanaToken]> {
        Arc::clone(&self.known.read())
    }

    pub(crate) async fn load(
        &self,
        client: &SolanaClient,
    ) -> Result<Arc<[SolanaToken]>, SolanaError> {
        let known = self.known();
        let unread: Vec<(CustomToken, Pubkey)> = self
            .custom
            .iter()
            .copied()
            .filter(|(token, _)| known.iter().all(|held| held.token != Token::from(*token)))
            .collect();
        if unread.is_empty() {
            return Ok(known);
        }
        let mints: Vec<Pubkey> = unread.iter().map(|(_, mint)| *mint).collect();
        let accounts = client.accounts(&mints).await?;
        let read = unread.iter().zip(accounts).filter_map(|((token, mint), account)| {
            SolanaToken::custom(*token, *mint, account.as_ref()?)
        });
        let tokens: Arc<[SolanaToken]> = known.iter().copied().chain(read).collect();
        // Two reads at once find the same mints, so whichever writes last changes nothing.
        *self.known.write() = Arc::clone(&tokens);
        Ok(tokens)
    }

    pub(crate) async fn of_asset(
        &self,
        client: &SolanaClient,
        asset: AssetId,
    ) -> Result<Option<SolanaToken>, SolanaError> {
        match asset {
            NATIVE => Ok(None),
            AssetId::Token(wanted) if wanted.chain() == CHAIN => {
                let find = |tokens: &[SolanaToken]| {
                    tokens.iter().copied().find(|held| held.token == wanted)
                };
                let found = match find(&self.known()) {
                    Some(found) => Some(found),
                    None => find(&self.load(client).await?),
                };
                found.map(Some).ok_or(SolanaError::ForeignAsset { asset })
            }
            AssetId::Native(_) | AssetId::Token(_) => Err(SolanaError::ForeignAsset { asset }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Destination {
    pub(crate) account: Pubkey,
    pub(crate) is_open: bool,
}

/// Token-2022's reader reads a classic account too, which is the same layout without
/// extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TokenAccount {
    program: TokenProgram,
    mint: Pubkey,
    /// A classic account's owner can be reassigned, so it may differ from the one its
    /// associated address came from.
    owner: Pubkey,
    amount: u64,
    is_frozen: bool,
    is_memo_required: bool,
}

impl TokenAccount {
    fn read(account: &RawAccount) -> Option<Self> {
        let program = TokenProgram::of(account.owner)?;
        let state = StateWithExtensions::<Account>::unpack(account.data.as_deref()?).ok()?;
        Some(Self {
            program,
            mint: state.base.mint,
            owner: state.base.owner,
            amount: state.base.amount,
            is_frozen: state.base.is_frozen(),
            is_memo_required: memo_required(&state),
        })
    }

    fn is_of(&self, token: SolanaToken) -> bool {
        self.program == token.layout.program && self.mint == token.mint
    }

    const fn check_receivable(
        &self,
        token: SolanaToken,
        has_memo: bool,
    ) -> Result<(), SolanaError> {
        if self.is_frozen {
            return Err(SolanaError::FrozenDestination { token: token.token });
        }
        if self.is_memo_required && !has_memo {
            return Err(SolanaError::MemoRequired { token: token.token });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use spl_token_2022_interface::extension::confidential_mint_burn::ConfidentialMintBurn;
    use spl_token_2022_interface::extension::group_member_pointer::GroupMemberPointer;
    use spl_token_2022_interface::extension::group_pointer::GroupPointer;
    use spl_token_2022_interface::extension::interest_bearing_mint::InterestBearingConfig;
    use spl_token_2022_interface::extension::permissioned_burn::PermissionedBurnConfig;
    use spl_token_2022_interface::extension::scaled_ui_amount::ScaledUiAmountConfig;
    use spl_token_2022_interface::extension::{
        BaseStateWithExtensionsMut as _, StateWithExtensionsMut,
    };

    use super::*;
    use crate::fixtures::{OFF_CURVE, OWNER, PEER, listed, token_account, usdc};
    use crate::test_util::TokenState;

    const LINK_MINT: &str = "LinkhB3afbBKb2EQQu7s7umdZceV3wcvAUJhQAfQ23L";
    const WBTC_MINT: &str = "5XZw2LKTyrfvfiskJ78AMpackRjPcyCif1WhUsPDuVqQ";
    const ENA_MINT: &str = "72QvBVwpxqmheEPfaCwWSWqEFsUy3rhWt6JhQBMNTwD1";
    const PUMP_MINT: &str = "pumpCmXqMfrsAkQ5r49WcJnRayYRqmXz6ae8H7H9Dfn";
    const JUP_MINT: &str = "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN";
    const USDT_MINT: &str = "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB";
    const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
    const USDG_MINT: &str = "2u1tszSeqZ3qBWF3uNGPFc8TzMk2tdiwknnRMWGWjGWH";
    const USDS_MINT: &str = "USDSwr9ApdHk5bvJKMjzff41FfuX8bSxdKcR81vTwcA";
    const PYUSD_MINT: &str = "2b1kV6DkPAnxd5ixfnxCpjxmKwqjjaYmCZfHsFu24GXo";
    const XAUT_MINT: &str = "AymATz4TCL9sWNEEV9Kvyz45CHVhDZ6kUgjTJPzLpU9P";
    const PAXG_MINT: &str = "5GgRAEmv8ZxF2PR5hY72Qs5x1bnQ6UK2RbTPoqJ3wSwW";
    const VECTORS: &str = include_str!("../tests/vectors/instructions.json");

    /// Spelled apart from `TokenId::contract`, so a typo there fails here.
    #[test]
    fn every_carried_token_reads_its_issued_mint() {
        let carried: Vec<(Token, String)> =
            TOKENS.iter().map(|token| (token.token, token.mint().to_string())).collect();
        let issued = [
            (TokenId::LinkSpl, LINK_MINT),
            (TokenId::WbtcSpl, WBTC_MINT),
            (TokenId::EnaSpl, ENA_MINT),
            (TokenId::PumpSpl, PUMP_MINT),
            (TokenId::JupSpl, JUP_MINT),
            (TokenId::UsdtSpl, USDT_MINT),
            (TokenId::UsdcSpl, USDC_MINT),
            (TokenId::UsdsSpl, USDS_MINT),
            (TokenId::UsdgSpl, USDG_MINT),
            (TokenId::PyusdSpl, PYUSD_MINT),
            (TokenId::XautSpl, XAUT_MINT),
            (TokenId::PaxgSpl, PAXG_MINT),
        ];
        assert_eq!(carried, issued.map(|(id, mint)| (Token::Listed(id), mint.to_owned())));
    }

    #[test]
    fn the_registry_carries_every_solana_token_in_declaration_order() {
        let declared: Vec<Token> = TokenId::on(CHAIN).map(Token::Listed).collect();
        assert_eq!(TOKENS.map(|token| token.token).as_slice(), declared);
    }

    fn recorded_mint(name: &str) -> RawAccount {
        let mut recorded: Value =
            serde_json::from_str(include_str!("../tests/fixtures/mints.json")).unwrap();
        // The recordings leave the balance out.
        recorded[name]["lamports"] = 1.into();
        serde_json::from_value(recorded[name].take()).unwrap()
    }

    fn mint_data(account: &mut RawAccount) -> &mut Vec<u8> {
        account.data.as_mut().expect("a recorded mint carries its data")
    }

    #[test]
    fn the_recorded_mints_match_the_registry_and_account_sizes() {
        let pump = listed(TokenId::PumpSpl);
        let usdg = listed(TokenId::UsdgSpl);
        let usds = listed(TokenId::UsdsSpl);
        let pyusd = listed(TokenId::PyusdSpl);
        let paxg = listed(TokenId::PaxgSpl);
        pump.validate_mint(&recorded_mint("pump")).unwrap();
        assert_ne!(
            pump.account_of(&OWNER),
            get_associated_token_address_with_program_id(&OWNER, &pump.mint(), &TOKEN_PROGRAM)
        );
        paxg.validate_mint(&recorded_mint("paxg")).unwrap();
        usdg.validate_mint(&recorded_mint("usdg")).unwrap();
        usds.validate_mint(&recorded_mint("usds")).unwrap();
        pyusd.validate_mint(&recorded_mint("pyusd")).unwrap();
    }

    const FEE_AND_HOOK_MINTS: [(TokenId, &str); 2] =
        [(TokenId::UsdgSpl, "usdg"), (TokenId::PaxgSpl, "paxg")];

    #[test]
    fn current_or_scheduled_transfer_fees_stop_a_build() {
        for (id, name) in FEE_AND_HOOK_MINTS {
            let token = listed(id);
            for is_newer in [false, true] {
                let mut account = recorded_mint(name);
                let mut mint =
                    StateWithExtensionsMut::<Mint>::unpack(mint_data(&mut account)).unwrap();
                let fees = mint.get_extension_mut::<TransferFeeConfig>().unwrap();
                let fee = if is_newer {
                    &mut fees.newer_transfer_fee
                } else {
                    &mut fees.older_transfer_fee
                };
                fee.transfer_fee_basis_points = 1u16.into();
                fee.maximum_fee = 1u64.into();
                assert!(
                    matches!(token.validate_mint(&account), Err(SolanaError::TokenConfiguration)),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn an_active_hook_or_unrecognized_extension_stops_a_build() {
        for (id, name) in FEE_AND_HOOK_MINTS.into_iter().chain([(TokenId::PumpSpl, "pump")]) {
            let token = listed(id);
            let mut account = recorded_mint(name);
            let mut mint = StateWithExtensionsMut::<Mint>::unpack(mint_data(&mut account)).unwrap();
            mint.get_extension_mut::<TransferHook>().unwrap().program_id = OWNER.into();
            assert!(
                matches!(token.validate_mint(&account), Err(SolanaError::TokenConfiguration)),
                "{name}"
            );
        }

        let token = listed(TokenId::UsdgSpl);
        let mut account = recorded_mint("usdg");
        let data = mint_data(&mut account);
        data.extend(u16::from(ExtensionType::DefaultAccountState).to_le_bytes());
        data.extend(1u16.to_le_bytes());
        data.push(2);
        assert!(matches!(token.validate_mint(&account), Err(SolanaError::TokenConfiguration)));
    }

    fn with_extension(name: &str, extension: ExtensionType, bytes: usize) -> RawAccount {
        let mut account = recorded_mint(name);
        let data = mint_data(&mut account);
        data.extend(u16::from(extension).to_le_bytes());
        data.extend(u16::try_from(bytes).unwrap().to_le_bytes());
        data.resize(data.len() + bytes, 0);
        account
    }

    #[test]
    fn a_mint_whose_extensions_leave_the_amount_alone_has_facts() {
        for name in ["cash", "ousd", "europ"] {
            assert_eq!(facts(&recorded_mint(name), None).unwrap().unwrap().decimals, 6, "{name}");
        }
        for (extension, bytes) in [
            (ExtensionType::GroupPointer, size_of::<GroupPointer>()),
            (ExtensionType::TokenGroup, 80),
            (ExtensionType::GroupMemberPointer, size_of::<GroupMemberPointer>()),
            (ExtensionType::TokenGroupMember, 72),
            (ExtensionType::PermissionedBurn, size_of::<PermissionedBurnConfig>()),
        ] {
            let mint = with_extension("cash", extension, bytes);
            assert!(facts(&mint, None).unwrap().is_some(), "{extension:?}");
        }
    }

    #[test]
    fn a_mint_its_issuer_can_take_back_says_so() {
        for (name, is_expected) in [("pyusd", true), ("usdg", true), ("pump", false)] {
            let read = facts(&recorded_mint(name), None).unwrap().unwrap();
            assert_eq!(read.has_permanent_delegate, is_expected, "{name}");
        }
    }

    #[test]
    fn a_mint_whose_extensions_change_or_stop_a_transfer_is_refused() {
        for (extension, bytes) in [
            (ExtensionType::InterestBearingConfig, size_of::<InterestBearingConfig>()),
            (ExtensionType::ScaledUiAmount, size_of::<ScaledUiAmountConfig>()),
            (ExtensionType::NonTransferable, 0),
            (ExtensionType::ConfidentialMintBurn, size_of::<ConfidentialMintBurn>()),
        ] {
            let mint = with_extension("cash", extension, bytes);
            let refused = facts(&mint, None).expect_err("no plain transfer");
            assert!(matches!(refused, SolanaError::TokenConfiguration), "{extension:?}");
        }
        assert!(matches!(
            facts(&recorded_mint("nvdax"), None),
            Err(SolanaError::TokenConfiguration)
        ));
    }

    #[test]
    fn a_mint_that_is_paused_or_freezes_new_accounts_stops_a_build() {
        let token = |name: &str| {
            let contract = PYUSD_MINT;
            let custom = CustomToken::new(CHAIN, contract, 6).unwrap();
            SolanaToken::custom(custom, contract.parse().unwrap(), &recorded_mint(name)).unwrap()
        };
        for name in ["ousd", "europ"] {
            let mut account = recorded_mint(name);
            token(name).validate_mint(&account).unwrap();
            let mut mint = StateWithExtensionsMut::<Mint>::unpack(mint_data(&mut account)).unwrap();
            mint.get_extension_mut::<PausableConfig>().unwrap().paused = true.into();
            let refused = token(name).validate_mint(&account).expect_err("a paused token");
            assert!(matches!(refused, SolanaError::TokenPaused), "{name}: {refused:?}");
        }
        let mut account = recorded_mint("cash");
        token("cash").validate_mint(&account).unwrap();
        let mut mint = StateWithExtensionsMut::<Mint>::unpack(mint_data(&mut account)).unwrap();
        mint.get_extension_mut::<DefaultAccountState>().unwrap().state =
            AccountState::Frozen.into();
        let refused = token("cash").validate_mint(&account).expect_err("a frozen token");
        assert!(matches!(refused, SolanaError::TokenConfiguration), "{refused:?}");
    }

    #[test]
    fn wrong_program_scale_or_malformed_mint_stops_a_build() {
        let token = listed(TokenId::UsdgSpl);
        let mut account = recorded_mint("usdg");
        account.owner = TOKEN_PROGRAM;
        assert!(matches!(token.validate_mint(&account), Err(SolanaError::TokenConfiguration)));
        let mut account = recorded_mint("usdg");
        mint_data(&mut account)[44] = 9;
        assert!(matches!(token.validate_mint(&account), Err(SolanaError::TokenConfiguration)));
        account.data = None;
        assert!(matches!(token.validate_mint(&account), Err(SolanaError::TokenConfiguration)));
    }

    #[test]
    fn a_classic_and_a_token_2022_account_read_alike_with_their_rules() {
        let usdg = listed(TokenId::UsdgSpl);
        for (token, state) in [
            (usdc(), TokenState::default()),
            (usdc(), TokenState { is_frozen: true, ..TokenState::default() }),
            (usdg, TokenState { is_memo_required: true, ..TokenState::default() }),
        ] {
            let held = TokenAccount::read(&token_account(&token, &PEER, 7, state))
                .expect("a token account");
            assert!(held.is_of(token));
            assert_eq!((held.owner, held.amount), (PEER, 7));
            assert_eq!(held.is_frozen, state.is_frozen);
            assert_eq!(held.is_memo_required, state.is_memo_required);
            assert!(!held.is_of(if token == usdc() { usdg } else { usdc() }));
        }
    }

    #[test]
    fn only_a_token_programs_initialized_account_is_a_token_account() {
        let mut foreign = token_account(&usdc(), &PEER, 7, TokenState::default());
        foreign.owner = SYSTEM_PROGRAM;
        assert_eq!(TokenAccount::read(&foreign), None, "another program's data is not read");

        let mint = recorded_mint("usdg");
        assert_eq!(TokenAccount::read(&mint), None, "a mint is not a token account");

        let mut empty = token_account(&usdc(), &PEER, 0, TokenState::default());
        empty.data = Some(vec![0; 165]);
        assert_eq!(TokenAccount::read(&empty), None, "an uninitialized account holds nothing");
    }

    #[test]
    fn an_associated_address_is_nothing_lamports_or_this_tokens_account() {
        assert_eq!(usdc().associated(None).unwrap(), None);
        let funded = RawAccount { lamports: 1, owner: SYSTEM_PROGRAM, data: Some(Vec::new()) };
        assert_eq!(usdc().associated(Some(&funded)).unwrap(), None, "lamports are no account");
        let held = token_account(&usdc(), &PEER, 3, TokenState::default());
        assert_eq!(usdc().associated(Some(&held)).unwrap().map(|held| held.amount), Some(3));
        let usdg = listed(TokenId::UsdgSpl);
        assert!(matches!(
            usdg.associated(Some(&held)),
            Err(SolanaError::UnreadableTokenAccount { .. })
        ));
    }

    #[test]
    fn an_associated_account_reassigned_away_holds_none_of_the_owners_tokens() {
        let account = token_account(&usdc(), &OWNER, 50_000_000, TokenState::default());
        assert_eq!(usdc().balance_of(&PEER, Some(&account)).expect("a balance"), None);
        assert_eq!(usdc().spendable_by(&PEER, Some(&account)).expect("nothing to spend"), 0);
    }

    #[test]
    fn an_associated_address_holding_only_lamports_holds_no_tokens() {
        let funded = RawAccount { lamports: 1, owner: SYSTEM_PROGRAM, data: Some(Vec::new()) };
        assert_eq!(usdc().balance_of(&OWNER, Some(&funded)).expect("a balance"), None);
    }

    #[test]
    fn an_associated_address_holding_another_mints_account_stops_the_read() {
        let usdt = listed(TokenId::UsdtSpl);
        let account = token_account(&usdt, &OWNER, 1, TokenState::default());
        let error = usdc().balance_of(&OWNER, Some(&account)).expect_err("the wrong mint");
        assert!(matches!(error, SolanaError::UnreadableTokenAccount { .. }), "{error:?}");
    }

    #[test]
    fn a_frozen_account_still_reports_its_balance_but_refuses_to_send() {
        let frozen = token_account(
            &usdc(),
            &OWNER,
            50_000_000,
            TokenState { is_frozen: true, ..TokenState::default() },
        );
        assert_eq!(usdc().balance_of(&OWNER, Some(&frozen)).expect("a balance"), Some(50_000_000));
        assert!(matches!(
            usdc().spendable_by(&OWNER, Some(&frozen)),
            Err(SolanaError::FrozenSource { token: Token::Listed(TokenId::UsdcSpl) })
        ));
        let open = token_account(&usdc(), &OWNER, 50_000_000, TokenState::default());
        assert_eq!(
            usdc().spendable_by(&OWNER, Some(&open)).expect("a spendable balance"),
            50_000_000
        );
    }

    fn credited(
        recipient: Pubkey,
        recipient_account: Option<&RawAccount>,
        associated_account: Option<&RawAccount>,
    ) -> Result<Destination, SolanaError> {
        usdc().destination(
            recipient,
            recipient_account,
            usdc().account_of(&recipient),
            associated_account,
            false,
        )
    }

    #[test]
    fn a_wallet_is_credited_at_its_associated_account_whether_or_not_it_exists() {
        let associated = usdc().account_of(&PEER);
        assert_eq!(
            credited(PEER, None, None).expect("a destination"),
            Destination { account: associated, is_open: false }
        );
        let open = token_account(&usdc(), &PEER, 0, TokenState::default());
        assert_eq!(
            credited(PEER, None, Some(&open)).expect("a destination"),
            Destination { account: associated, is_open: true }
        );
    }

    #[test]
    fn a_token_account_of_the_mint_is_credited_directly() {
        let direct = token_account(&usdc(), &PEER, 0, TokenState::default());
        assert_eq!(
            credited(OFF_CURVE, Some(&direct), None).expect("a destination"),
            Destination { account: OFF_CURVE, is_open: true },
            "no associated address is derived from a token account"
        );
    }

    #[test]
    fn an_address_without_a_key_is_credited_only_as_a_vault_that_exists() {
        let owned_by = |owner: Pubkey| RawAccount { lamports: 1, owner, data: Some(Vec::new()) };
        let refused = credited(OFF_CURVE, Some(&owned_by(Pubkey::new_unique())), None)
            .expect_err("a program address");
        assert!(matches!(refused, SolanaError::OffCurveRecipient { .. }), "{refused:?}");
        assert!(refused.to_string().contains("token account address instead"));
        let refused = credited(OFF_CURVE, None, None).expect_err("nothing there");
        assert!(matches!(refused, SolanaError::MissingVault), "{refused:?}");
        assert_eq!(
            credited(OFF_CURVE, Some(&owned_by(SYSTEM_PROGRAM)), None).expect("a vault"),
            Destination { account: usdc().account_of(&OFF_CURVE), is_open: false }
        );
    }

    #[test]
    fn a_mints_own_labels_win_over_its_metaplex_account() {
        let bonk = recorded_mint("bonk");
        let metaplex = recorded_mint("bonkMetaplex");
        let labels = |mint: &RawAccount, metaplex: Option<&RawAccount>| {
            let facts = facts(mint, metaplex).unwrap().unwrap();
            (facts.decimals, facts.name, facts.symbol)
        };
        let bonk_labels = (5, Some(String::from("Bonk")), Some(String::from("Bonk")));
        assert_eq!(labels(&bonk, Some(&metaplex)), bonk_labels, "the padding is stripped");
        assert_eq!(labels(&bonk, None), (5, None, None));
        let pump_labels = (6, Some(String::from("Pump")), Some(String::from("PUMP")));
        assert_eq!(labels(&recorded_mint("pump"), Some(&metaplex)), pump_labels);

        let mint: Pubkey = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263".parse().unwrap();
        assert_eq!(
            metaplex_address(&mint).to_string(),
            "FDZZbyY9XGpL3CNKUZxLk3wFTTQYL3TkDiDzqxrizcPN"
        );
    }

    #[test]
    fn only_a_mint_jelly_can_send_has_facts() {
        let wallet = RawAccount { lamports: 1, owner: SYSTEM_PROGRAM, data: Some(Vec::new()) };
        let holding = token_account(&usdc(), &PEER, 7, TokenState::default());
        for no_mint in [&wallet, &holding] {
            assert_eq!(facts(no_mint, None).unwrap(), None);
        }
        let mut hooked = recorded_mint("pump");
        let mut mint = StateWithExtensionsMut::<Mint>::unpack(mint_data(&mut hooked)).unwrap();
        mint.get_extension_mut::<TransferHook>().unwrap().program_id = OWNER.into();
        assert!(matches!(facts(&hooked, None), Err(SolanaError::TokenConfiguration)));
    }

    #[test]
    fn a_custom_token_takes_its_program_from_its_mint_and_keeps_its_scale() {
        for (name, contract, twin) in [
            ("usds", USDS_MINT, listed(TokenId::UsdsSpl)),
            ("pump", PUMP_MINT, listed(TokenId::PumpSpl)),
            ("paxg", PAXG_MINT, listed(TokenId::PaxgSpl)),
        ] {
            let mint: Pubkey = contract.parse().unwrap();
            let custom = CustomToken::new(CHAIN, contract, 6).unwrap();
            let read = SolanaToken::custom(custom, mint, &recorded_mint(name)).unwrap();
            assert_eq!((read.mint, read.layout), (twin.mint, twin.layout), "{name}");
            assert_eq!(read.asset(), AssetId::Token(Token::Custom(custom)));

            let rescaled = CustomToken::new(CHAIN, contract, 9).unwrap();
            assert_eq!(SolanaToken::custom(rescaled, mint, &recorded_mint(name)), None);
        }
    }

    #[test]
    fn every_pinned_associated_address_derives_to_the_same_value() {
        let root: Value = serde_json::from_str(VECTORS).unwrap();
        let rows = root["associatedTokenAddresses"].as_array().unwrap();
        assert!(!rows.is_empty(), "the vector file lists derivations");
        for row in rows {
            let owner: Pubkey = row["owner"].as_str().unwrap().parse().unwrap();
            let mint = row["mint"].as_str().unwrap();
            let expected = row["address"].as_str().unwrap();
            let token = match mint {
                USDC_MINT => TokenId::UsdcSpl,
                USDT_MINT => TokenId::UsdtSpl,
                other => panic!("the vector names a mint this build does not carry: {other}"),
            };
            assert_eq!(listed(token).account_of(&owner).to_string(), expected, "{owner} {mint}");
        }
    }

    #[test]
    fn a_token_2022_associated_address_matches_the_published_one() {
        let root: Value = serde_json::from_str(VECTORS).unwrap();
        let row = &root["token2022AssociatedAddress"];
        let text = |field: &str| row[field].as_str().unwrap();
        let owner: Pubkey = text("owner").parse().unwrap();
        let mint: Pubkey = text("mint").parse().unwrap();
        let custom = CustomToken::new(CHAIN, text("mint"), 6).unwrap();
        let token = SolanaToken::custom(custom, mint, &recorded_mint("paxg")).unwrap();
        assert!(token.is_token_2022(), "the mint's account belongs to Token-2022");
        assert_eq!(token.account_of(&owner).to_string(), text("address"));
    }
}
