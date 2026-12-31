use std::pin::pin;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::{ChainId, CoreError, CustomToken, Token, TokenLogo};
use jelly_engine::{IndexLabels, LogoRecord, TokenInspection, WalletTokens};
use jelly_tokens::{FoundToken, Listing, LogoError, SearchError};
use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::State;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::command::{with_engine, with_services};
use crate::error::IpcError;
use crate::services::Services;
use crate::state::AppState;

const TARGET: &str = "jelly::app::token";

/// Each one can allocate 256 MiB, and the blocking pool alone would run hundreds at once.
static DRAWINGS: Semaphore = Semaphore::const_new(8);

/// From when the chain gave both labels, so the index can only add that it has a logo.
const LOGO_WAIT: Duration = Duration::from_secs(1);

/// A suggestion, which `inspect_token` checks on the chain.
#[derive(Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenHit {
    contract: String,
    name: Option<String>,
    symbol: Option<String>,
    has_logo: bool,
    /// Set when the search already read the contract and the chain gave both labels.
    inspection: Option<TokenInspection>,
}

impl From<FoundToken> for TokenHit {
    fn from(found: FoundToken) -> Self {
        let FoundToken { contract, name, symbol, has_logo } = found;
        Self { contract, name: Some(name), symbol: Some(symbol), has_logo, inspection: None }
    }
}

#[derive(Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenListing {
    /// `None` when `CoinGecko` didn't answer, which says nothing about the token.
    is_on_coingecko: Option<bool>,
    logo: Option<LogoRecord>,
}

#[derive(Debug, Deserialize, Type)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(crate) enum LogoSource {
    /// The file's bytes as a `data:` URL.
    File(String),
    Link(String),
}

#[tauri::command]
pub(crate) async fn list_tokens(state: State<'_, AppState>) -> Result<WalletTokens, IpcError> {
    with_engine(&state, async move |engine| engine.list_tokens().await).await
}

/// `term` is a name, a ticker, or a contract.
#[tauri::command]
pub(crate) async fn search_tokens(
    state: State<'_, AppState>,
    chain: ChainId,
    term: String,
) -> Result<Vec<TokenHit>, IpcError> {
    with_services(&state, async move |services| search(&services, chain, &term).await).await
}

/// Only for a token the last searches found.
#[tauri::command]
pub(crate) async fn get_token_logo(
    state: State<'_, AppState>,
    chain: ChainId,
    contract: String,
) -> Result<Option<LogoRecord>, IpcError> {
    with_services(&state, async move |services| {
        Ok(services.token_index().logo(chain, contract).await.map(LogoRecord::from))
    })
    .await
}

/// Reads the contract from the chain itself. `name` and `symbol` are what the search called it.
#[tauri::command]
pub(crate) async fn inspect_token(
    state: State<'_, AppState>,
    chain: ChainId,
    contract: String,
    name: Option<String>,
    symbol: Option<String>,
) -> Result<TokenInspection, IpcError> {
    with_engine(&state, async move |engine| {
        let labels = IndexLabels { name: name.as_deref(), symbol: symbol.as_deref() };
        engine.inspect_token(chain, &contract, labels).await
    })
    .await
}

#[tauri::command]
pub(crate) async fn get_token_listing(
    state: State<'_, AppState>,
    chain: ChainId,
    contract: String,
) -> Result<TokenListing, IpcError> {
    with_services(&state, async move |services| {
        let Listing { is_on_coingecko, logo } =
            services.token_index().listing(chain, contract).await;
        Ok(TokenListing { is_on_coingecko, logo: logo.map(LogoRecord::from) })
    })
    .await
}

#[tauri::command]
pub(crate) async fn draw_token_logo(
    state: State<'_, AppState>,
    source: LogoSource,
) -> Result<LogoRecord, IpcError> {
    with_services(&state, async move |services| {
        let drawn = match source {
            LogoSource::File(image) => draw(image).await?,
            LogoSource::Link(link) => {
                services.token_index().logo_at(&link).await.map_err(CoreError::from)?
            }
        };
        Ok(LogoRecord::from(drawn))
    })
    .await
}

/// `logo` is the image of a [`LogoRecord`]. It's drawn again, since the webview could send
/// anything.
#[tauri::command]
pub(crate) async fn add_token(
    state: State<'_, AppState>,
    token: CustomToken,
    name: String,
    symbol: String,
    logo: Option<String>,
) -> Result<(), IpcError> {
    let logo = drawn_again(logo).await?;
    with_engine(&state, async move |engine| engine.add_token(token, &name, &symbol, logo).await)
        .await
}

#[tauri::command]
pub(crate) async fn update_token(
    state: State<'_, AppState>,
    token: CustomToken,
    name: String,
    symbol: String,
    logo: Option<String>,
) -> Result<(), IpcError> {
    let logo = drawn_again(logo).await?;
    with_engine(&state, async move |engine| engine.update_token(token, &name, &symbol, logo).await)
        .await
}

#[tauri::command]
pub(crate) async fn remove_token(
    state: State<'_, AppState>,
    token: CustomToken,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.remove_token(token).await).await
}

#[tauri::command]
pub(crate) async fn set_token_hidden(
    state: State<'_, AppState>,
    token: Token,
    is_hidden: bool,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.set_token_hidden(token, is_hidden).await).await
}

async fn drawn_again(logo: Option<String>) -> Result<Option<TokenLogo>, IpcError> {
    match logo {
        Some(image) => draw(image).await.map(Some),
        None => Ok(None),
    }
}

async fn draw(image: String) -> Result<TokenLogo, IpcError> {
    let slot = DRAWINGS.acquire().await.expect("the semaphore is never closed");
    let drawn = spawn_blocking(move || {
        let _slot = slot;
        let encoded = image.rsplit_once(',').map_or(image.as_str(), |(_, encoded)| encoded);
        let bytes = BASE64.decode(encoded).map_err(|_| LogoError::Unreadable)?;
        jelly_tokens::draw(&bytes)
    })
    .await?;
    Ok(drawn.map_err(CoreError::from)?)
}

async fn search(
    services: &Services,
    chain: ChainId,
    term: &str,
) -> Result<Vec<TokenHit>, IpcError> {
    let found = services.token_index().search(term, chain);
    let Ok(contract) = jelly_chains::chains().token_contract(chain, term) else {
        let tokens = found.await.map_err(|error| {
            tracing::warn!(target: TARGET, %error, "the token index did not answer");
            IpcError::token_search_unavailable()
        })?;
        return Ok(tokens.into_iter().map(TokenHit::from).collect());
    };
    // The chain knows every contract, so the index only adds to it here.
    let engine = services.engine()?;
    let inspection = engine.inspect_token(chain, &contract, IndexLabels::default());
    Ok(vec![pasted_hit(contract.clone(), found, inspection).await?])
}

/// A contract the chain refuses doesn't wait for the index.
async fn pasted_hit(
    contract: String,
    found: impl Future<Output = Result<Vec<FoundToken>, SearchError>>,
    inspection: impl Future<Output = Result<TokenInspection, CoreError>>,
) -> Result<TokenHit, CoreError> {
    // Reading it again with the index's labels could only change a missing one.
    let is_final = |read: &TokenInspection| read.name.is_some() && read.symbol.is_some();
    let mut found = pin!(found);
    let mut inspection = pin!(inspection);
    let (found, inspection) = tokio::select! {
        biased;
        read = &mut inspection => {
            let read = read?;
            let found = if is_final(&read) {
                timeout(LOGO_WAIT, found).await.map_or_default(Result::unwrap_or_default)
            } else {
                found.await.unwrap_or_default()
            };
            (found, read)
        }
        answer = &mut found => (answer.unwrap_or_default(), inspection.await?),
    };
    let listed = found.into_iter().find(|token| token.contract == contract);
    let has_logo = listed.as_ref().is_some_and(|token| token.has_logo);
    let (index_name, index_symbol) = listed.map(|token| (token.name, token.symbol)).unzip();
    Ok(TokenHit {
        contract,
        name: inspection.name.clone().or(index_name),
        symbol: inspection.symbol.clone().or(index_symbol),
        has_logo,
        inspection: is_final(&inspection).then_some(inspection),
    })
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use tokio::time::sleep;

    use super::*;

    const CONTRACT: &str = "0x6982508145454Ce325dDbE47a25d4ec3d2311933";

    fn inspected(name: Option<&str>) -> TokenInspection {
        TokenInspection {
            token: CustomToken::new(ChainId::Ethereum, CONTRACT, 18).unwrap(),
            name: name.map(str::to_owned),
            symbol: Some(String::from("PEPE")),
            resembles: None,
        }
    }

    fn listed() -> FoundToken {
        FoundToken {
            contract: CONTRACT.to_owned(),
            name: String::from("Pepe"),
            symbol: String::from("PEPE"),
            has_logo: true,
        }
    }

    async fn after<T>(wait: Duration, answer: T) -> T {
        sleep(wait).await;
        answer
    }

    #[tokio::test(start_paused = true)]
    async fn a_contract_the_chain_refuses_does_not_wait_for_the_index() {
        let refused = ready(Err(CoreError::invalid_input("There is no token here.")));
        let hit = pasted_hit(CONTRACT.to_owned(), pending(), refused);
        let hit = timeout(Duration::ZERO, hit).await.expect("the chain has answered");
        assert!(matches!(hit, Err(CoreError::InvalidInput { .. })), "{hit:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_index_that_hangs_costs_a_read_contract_only_its_logo() {
        let read = ready(Ok(inspected(Some("Pepe"))));
        let hit = pasted_hit(CONTRACT.to_owned(), pending(), read);
        let hit = timeout(LOGO_WAIT * 2, hit).await.expect("the index is given up").unwrap();
        assert!(!hit.has_logo);
        assert_eq!(hit.inspection, Some(inspected(Some("Pepe"))));
    }

    #[tokio::test(start_paused = true)]
    async fn the_index_has_a_moment_to_add_a_logo_and_longer_to_add_a_label() {
        for (index_wait, chain_wait, name, has_logo) in [
            (LOGO_WAIT / 2, Duration::ZERO, Some("Pepe"), true),
            (LOGO_WAIT * 2, Duration::ZERO, Some("Pepe"), false),
            (LOGO_WAIT * 9, Duration::ZERO, None, true),
            (Duration::ZERO, LOGO_WAIT * 5, Some("Pepe"), true),
        ] {
            let found = after(index_wait, Ok(vec![listed()]));
            let read = after(chain_wait, Ok(inspected(name)));
            let hit = pasted_hit(CONTRACT.to_owned(), found, read).await.unwrap();
            let case = format!("{index_wait:?}, {chain_wait:?}, {name:?}");
            assert_eq!(hit.name.as_deref(), Some("Pepe"), "{case}");
            assert_eq!(hit.has_logo, has_logo, "{case}");
            assert_eq!(hit.inspection, name.map(|_| inspected(name)), "{case}");
        }
    }
}
