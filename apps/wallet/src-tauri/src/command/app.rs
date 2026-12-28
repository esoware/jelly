use jelly_core::{
    AssetId, ChainId, Coin, CustomFee, FeeLevel, KeyKind, ProxySetting, ScriptKind, Token,
};
use jelly_net::SystemRoute;
use serde::Serialize;
use specta::Type;
use tauri::{AppHandle, State};

use crate::command::open_in_browser;
use crate::error::IpcError;
use crate::state::{AppState, StartupStatus};
use crate::window::{WINDOW_CONTROLS, WindowBackdrop, WindowControls};

const DOWNLOAD_PAGE_URL: &str = "https://jelly.cash/download/";

/// Templates take `{index}`, `{txid}`, and `{address}` placeholders.
#[derive(Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChainMeta {
    chain: ChainId,
    name: &'static str,
    fee_rate_unit: Option<&'static str>,
    /// Slowest first. Empty when the protocol fixes the fee.
    fee_levels: &'static [FeeLevel],
    custom_fee: Option<CustomFee>,
    can_pin_nonce: bool,
    can_carry_data: bool,
    settled_confirmations: u32,
    default_path: &'static str,
    script_kinds: &'static [ScriptKind],
    default_script: Option<ScriptKind>,
    explorer_tx_url: Option<&'static str>,
    explorer_address_url: Option<&'static str>,
    can_bump_fee: bool,
    can_cancel: bool,
    can_delete_account: bool,
    has_destination_tags: bool,
    has_comments: bool,
    has_subaddresses: bool,
    has_tokens: bool,
    /// Who answers a token search.
    token_index: Option<&'static str>,
    can_hold_standalone_keys: bool,
    can_pool_sources: bool,
    /// One address's private key and the account's public key together give every private key
    /// of the account.
    has_account_key: bool,
}

#[derive(Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CoinMeta {
    coin: Coin,
    symbol: &'static str,
    name: &'static str,
    is_real_world_asset: bool,
}

#[derive(Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AssetMeta {
    asset: AssetId,
    chain: ChainId,
    coin: Coin,
    decimals: u8,
    /// `None` for a native coin.
    contract: Option<&'static str>,
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn get_app_version(handle: AppHandle) -> Result<String, IpcError> {
    Ok(handle.package_info().version.to_string())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn get_data_dir(state: State<'_, AppState>) -> Result<String, IpcError> {
    Ok(state.data_dir().display().to_string())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn open_download_page() -> Result<(), IpcError> {
    open_in_browser(String::from(DOWNLOAD_PAGE_URL)).await
}

/// Answers at once, unlike the commands that wait for startup.
#[tauri::command]
#[specta::specta]
pub(crate) async fn get_startup_status(
    state: State<'_, AppState>,
) -> Result<StartupStatus, IpcError> {
    Ok(state.status())
}

/// Takes effect once Jelly is reopened.
#[tauri::command]
#[specta::specta]
pub(crate) async fn repair_proxy(
    state: State<'_, AppState>,
    proxy: Option<ProxySetting>,
) -> Result<(), IpcError> {
    state.repair_proxy(proxy).await
}

/// Answers during a proxy repair too.
#[tauri::command]
#[specta::specta]
pub(crate) async fn get_system_route() -> Result<SystemRoute, IpcError> {
    Ok(SystemRoute::read())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn get_window_backdrop(
    backdrop: State<'_, WindowBackdrop>,
) -> Result<WindowBackdrop, IpcError> {
    Ok(*backdrop)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn get_window_controls() -> Result<WindowControls, IpcError> {
    Ok(WINDOW_CONTROLS)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn list_chain_metadata() -> Result<Vec<ChainMeta>, IpcError> {
    let metadata = jelly_chains::chains().entries().iter().map(|entry| {
        let spec = entry.spec();
        ChainMeta {
            chain: spec.chain,
            name: spec.chain.display_name(),
            fee_rate_unit: spec.fee_rate_unit,
            fee_levels: spec.fee_levels,
            custom_fee: spec.custom_fee,
            can_pin_nonce: spec.can_pin_nonce,
            can_carry_data: spec.can_carry_data,
            settled_confirmations: spec.settled_confirmations,
            default_path: spec.default_path,
            script_kinds: spec.script_kinds,
            default_script: spec.default_script,
            explorer_tx_url: spec.explorer_tx_url,
            explorer_address_url: spec.explorer_address_url,
            can_bump_fee: spec.can_bump_fee,
            can_cancel: spec.can_cancel,
            can_delete_account: spec.can_delete_account,
            has_destination_tags: spec.has_destination_tags,
            has_comments: spec.has_comments,
            has_subaddresses: spec.has_subaddresses,
            has_tokens: spec.has_tokens,
            token_index: jelly_tokens::index_name(spec.chain),
            can_hold_standalone_keys: spec.can_hold_standalone_keys(),
            can_pool_sources: spec.chain.is_utxo(),
            has_account_key: spec.key_kind == KeyKind::Secp256k1,
        }
    });
    Ok(metadata.collect())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn list_coin_metadata() -> Result<Vec<CoinMeta>, IpcError> {
    let metadata = Coin::ALL.into_iter().map(|coin| CoinMeta {
        coin,
        symbol: coin.symbol(),
        name: coin.display_name(),
        is_real_world_asset: coin.is_real_world_asset(),
    });
    Ok(metadata.collect())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn list_asset_metadata() -> Result<Vec<AssetMeta>, IpcError> {
    let metadata = AssetId::all().filter_map(|asset| {
        Some(AssetMeta {
            asset,
            chain: asset.chain(),
            coin: asset.coin()?,
            decimals: asset.decimals(),
            contract: match asset {
                AssetId::Token(Token::Listed(token)) => Some(token.contract()),
                AssetId::Token(Token::Custom(_)) | AssetId::Native(_) => None,
            },
        })
    });
    Ok(metadata.collect())
}

#[cfg(test)]
mod tests {
    use jelly_core::{AssetId, ChainId, Coin, TokenId};

    use super::{list_asset_metadata, list_chain_metadata, list_coin_metadata};

    #[tokio::test]
    async fn chain_metadata_carries_every_chains_spec_in_chain_order() {
        let all = list_chain_metadata().await.unwrap();
        assert_eq!(all.iter().map(|metadata| metadata.chain).collect::<Vec<_>>(), ChainId::ALL);
        for metadata in &all {
            let chain = metadata.chain;
            let spec = jelly_chains::chains().spec(chain);
            assert_eq!(metadata.name, chain.display_name());
            assert!(!metadata.name.is_empty(), "{}", chain.as_str());
            assert_eq!(metadata.fee_rate_unit, spec.fee_rate_unit, "{}", chain.as_str());
            assert_eq!(metadata.fee_levels, spec.fee_levels, "{}", chain.as_str());
            assert_eq!(metadata.custom_fee, spec.custom_fee, "{}", chain.as_str());
            assert_eq!(metadata.can_pin_nonce, spec.can_pin_nonce, "{}", chain.as_str());
            assert_eq!(metadata.can_carry_data, spec.can_carry_data, "{}", chain.as_str());
            assert_eq!(metadata.settled_confirmations, spec.settled_confirmations);
            assert_eq!(metadata.default_path, spec.default_path);
            assert_eq!(metadata.script_kinds, spec.script_kinds);
            assert_eq!(metadata.default_script, spec.default_script);
            assert_eq!(metadata.explorer_tx_url, spec.explorer_tx_url);
            assert_eq!(metadata.explorer_address_url, spec.explorer_address_url);
            assert_eq!(metadata.can_bump_fee, spec.can_bump_fee, "{}", chain.as_str());
            assert_eq!(metadata.can_cancel, spec.can_cancel, "{}", chain.as_str());
            assert_eq!(metadata.can_delete_account, spec.can_delete_account);
            assert_eq!(metadata.has_destination_tags, spec.has_destination_tags);
            assert_eq!(metadata.has_comments, spec.has_comments);
            assert_eq!(metadata.has_subaddresses, spec.has_subaddresses);
            assert_eq!(metadata.has_tokens, spec.has_tokens);
            assert_eq!(metadata.token_index, jelly_tokens::index_name(chain));
            assert_eq!(metadata.can_hold_standalone_keys, spec.can_hold_standalone_keys());
            assert_eq!(metadata.can_pool_sources, chain.is_utxo(), "{}", chain.as_str());
        }
        let without_account_key: Vec<ChainId> = all
            .iter()
            .filter(|metadata| !metadata.has_account_key)
            .map(|metadata| metadata.chain)
            .collect();
        assert_eq!(without_account_key, [ChainId::Solana, ChainId::Ton, ChainId::Monero]);
    }

    #[tokio::test]
    async fn coin_metadata_carries_the_symbol_name_and_real_world_flag() {
        let all = list_coin_metadata().await.unwrap();
        let find = |coin| {
            all.iter().find(|metadata| metadata.coin == coin).expect("the coin has metadata")
        };
        let usdt = find(Coin::Usdt);
        assert_eq!(usdt.symbol, "USDT");
        assert_eq!(usdt.name, "Tether USD");
        assert!(usdt.is_real_world_asset);
        let bnb = find(Coin::Bnb);
        assert_eq!(bnb.name, "BNB");
        assert!(!bnb.is_real_world_asset);
    }

    #[tokio::test]
    async fn asset_metadata_carries_every_asset_in_asset_order() {
        let all = list_asset_metadata().await.unwrap();
        assert_eq!(
            all.iter().map(|metadata| metadata.asset).collect::<Vec<_>>(),
            AssetId::all().collect::<Vec<_>>()
        );
        let find = |asset| {
            all.iter().find(|metadata| metadata.asset == asset).expect("the asset has metadata")
        };
        let bep = find(AssetId::Token(TokenId::UsdtBep20.into()));
        assert_eq!(bep.decimals, 18);
        assert_eq!(bep.chain, ChainId::Bsc);
        assert_eq!(bep.coin, Coin::Usdt);
        assert_eq!(bep.contract, Some("0x55d398326f99059fF775485246999027B3197955"));
        assert_eq!(find(AssetId::Native(ChainId::Bsc)).coin, Coin::Bnb);
        assert_eq!(find(AssetId::Native(ChainId::Arbitrum)).coin, Coin::Eth);
    }
}
