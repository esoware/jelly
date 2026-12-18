use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use alloy::primitives::Address;
use async_trait::async_trait;
use jelly_core::{
    BuildRequest, ChainId, Clock, Deadline, KeyService, SecretText,
    test_util::{build_request, endpoint},
};
use jelly_net::NetError;
use parking_lot::Mutex;
use serde::Deserialize;

use crate::error::EvmError;
use crate::etherscan;
use crate::history::{HistoryApi, HistoryPage, InternalRow, NativeRow, TokenRow};

/// The address the all-abandon test phrase derives at `m/44'/60'/0'/0/0`.
pub const PAYEE: &str = "0x9858EfFD232B4033E47d90003D41EC34EcaEda94";

#[derive(Debug, Deserialize)]
pub struct Vectors {
    pub phrase: String,
    pub secret_path: String,
    pub secret: String,
    pub derived: Vec<Derived>,
}

#[derive(Debug, Deserialize)]
pub struct Derived {
    pub path: String,
    pub address: String,
}

pub fn build_request_with_key(chain: ChainId, etherscan_key: &str) -> BuildRequest {
    BuildRequest {
        api_keys: BTreeMap::from([(
            KeyService::Etherscan,
            SecretText::new(etherscan_key.to_owned()),
        )]),
        ..build_request(&[chain])
    }
}

#[derive(Debug, Default)]
pub struct FakeHistory {
    native: Mutex<Vec<NativeRow>>,
    tokens: Mutex<Vec<TokenRow>>,
    internal: Mutex<Vec<InternalRow>>,
    is_truncated: AtomicBool,
    is_failing: AtomicBool,
    refusal: Mutex<Option<String>>,
    reads: Mutex<Vec<(Address, u64)>>,
    internal_reads: Mutex<Vec<(Address, u64)>>,
}

impl FakeHistory {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn serve(&self, native_body: &str, token_body: &str) {
        *self.native.lock() = etherscan::read_page(native_body).expect("a native page").rows;
        *self.tokens.lock() = etherscan::read_page(token_body).expect("a token page").rows;
    }

    pub fn serve_internal(&self, body: &str) {
        *self.internal.lock() = etherscan::read_page(body).expect("an internal page").rows;
    }

    pub fn truncate(&self) -> &Self {
        self.is_truncated.store(true, Ordering::SeqCst);
        self
    }

    pub fn fail(&self) -> &Self {
        self.is_failing.store(true, Ordering::SeqCst);
        self
    }

    pub fn refuse(&self, body: &str) -> &Self {
        *self.refusal.lock() = Some(body.to_owned());
        self
    }

    pub fn reads(&self) -> Vec<(Address, u64)> {
        self.reads.lock().clone()
    }

    pub fn internal_reads(&self) -> Vec<(Address, u64)> {
        self.internal_reads.lock().clone()
    }

    fn read(&self, owner: Address, start_block: u64) -> Result<(), EvmError> {
        self.reads.lock().push((owner, start_block));
        self.answer()
    }

    fn answer(&self) -> Result<(), EvmError> {
        if self.is_failing.load(Ordering::SeqCst) {
            return Err(EvmError::Net(NetError::protocol(&endpoint(), "down")));
        }
        if let Some(body) = self.refusal.lock().as_deref() {
            return Err(etherscan::read_page::<NativeRow>(body).expect_err("a refusal body"));
        }
        Ok(())
    }

    fn page<T>(&self, rows: Vec<T>) -> HistoryPage<T> {
        if self.is_truncated.load(Ordering::SeqCst) {
            HistoryPage::truncated(rows)
        } else {
            HistoryPage::complete(rows)
        }
    }
}

#[async_trait]
impl HistoryApi for FakeHistory {
    async fn native(
        &self,
        address: Address,
        start_block: u64,
        _deadline: Deadline,
        _clock: &dyn Clock,
    ) -> Result<HistoryPage<NativeRow>, EvmError> {
        self.read(address, start_block)?;
        Ok(self.page(self.native.lock().clone()))
    }

    async fn tokens(
        &self,
        address: Address,
        start_block: u64,
        _deadline: Deadline,
        _clock: &dyn Clock,
    ) -> Result<HistoryPage<TokenRow>, EvmError> {
        self.read(address, start_block)?;
        Ok(self.page(self.tokens.lock().clone()))
    }

    async fn internal(
        &self,
        address: Address,
        start_block: u64,
        _deadline: Deadline,
        _clock: &dyn Clock,
    ) -> Result<HistoryPage<InternalRow>, EvmError> {
        self.internal_reads.lock().push((address, start_block));
        self.answer()?;
        Ok(HistoryPage::complete(self.internal.lock().clone()))
    }
}
