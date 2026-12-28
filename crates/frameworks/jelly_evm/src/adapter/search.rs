use alloy::primitives::Address as Account;
use async_trait::async_trait;
use jelly_core::{Address, AddressSearch, ChainError};

use crate::adapter::EvmAdapter;
use crate::address;
use crate::client::BalanceRead;
use crate::error::EvmError;

#[async_trait]
impl AddressSearch for EvmAdapter {
    /// An address that only ever received tokens has no coins and no nonce.
    async fn search(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        let owners = addresses
            .iter()
            .map(|address| address::parse(self.params.chain, address.value()))
            .collect::<Result<Vec<Account>, _>>()
            .map_err(EvmError::InvalidAddress)?;
        let tokens = self.tokens.all();
        let reads: Vec<BalanceRead> = owners
            .into_iter()
            .flat_map(|owner| {
                let tokens = tokens.iter().map(move |&token| BalanceRead::Token { owner, token });
                [BalanceRead::Native { owner }, BalanceRead::Nonce { owner }]
                    .into_iter()
                    .chain(tokens)
            })
            .collect();
        let (held, _) = self.client.balances(&reads, None).await?;
        for (address, held) in addresses.iter().zip(held.chunks(tokens.len() + 2)) {
            if held.iter().flatten().any(|amount| !amount.is_zero()) {
                found(address.clone());
            }
        }
        Ok(())
    }
}
