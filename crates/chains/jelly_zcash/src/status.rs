use serde_json::Value;

use crate::config::is_mainnet_status;
use crate::error::ZcashError;

const MAX_INDEXER_LAG_BLOCKS: u32 = 10;

#[derive(Debug)]
pub(crate) struct Status {
    pub(crate) height: u32,
    pub(crate) backend_height: u32,
    pub(crate) next_branch: Option<String>,
}

impl Status {
    /// Fails unless the endpoint is synchronized.
    pub(crate) fn read(document: &Value) -> Result<Self, ZcashError> {
        if !is_mainnet_status(document)
            || document.pointer("/blockbook/inSync").and_then(Value::as_bool) != Some(true)
            || document.pointer("/blockbook/initialSync").and_then(Value::as_bool) != Some(false)
            || document.pointer("/blockbook/inSyncMempool").and_then(Value::as_bool) != Some(true)
        {
            return Err(ZcashError::Invalid(
                "The Zcash endpoint is not synchronized. Try another endpoint.",
            ));
        }
        let height_at = |pointer: &str| {
            document
                .pointer(pointer)
                .and_then(Value::as_u64)
                .and_then(|height| u32::try_from(height).ok())
                .filter(|height| *height < u32::MAX)
                .ok_or(ZcashError::Protocol)
        };
        let height = height_at("/blockbook/bestHeight")?;
        let backend_height = height_at("/backend/blocks")?;
        if backend_height.checked_sub(height).is_none_or(|lag| lag > MAX_INDEXER_LAG_BLOCKS) {
            return Err(ZcashError::Invalid(
                "The Zcash indexer is catching up. Try again shortly.",
            ));
        }
        let next_branch = document
            .pointer("/backend/consensus/nextblock")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Self { height, backend_height, next_branch })
    }
}
