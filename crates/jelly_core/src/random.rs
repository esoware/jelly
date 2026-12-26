//! Never fall back to a userspace RNG on failure.
//!
//! `jelly_monero` passes `rand_core_06::OsRng` instead, because its Monero library takes a
//! `rand_core` 0.6 RNG.

use std::time::Duration;

use zeroize::Zeroizing;

use crate::clock::duration_millis;

#[derive(Debug, thiserror::Error)]
#[error("the OS entropy source failed")]
pub struct EntropyError(#[source] getrandom::Error);

#[expect(clippy::disallowed_methods, reason = "the only entropy source")]
pub fn random_fill(target: &mut [u8]) -> Result<(), EntropyError> {
    getrandom::fill(target).map_err(EntropyError)
}

pub fn random_bytes<const N: usize>() -> Result<Zeroizing<[u8; N]>, EntropyError> {
    let mut bytes = Zeroizing::new([0u8; N]);
    random_fill(bytes.as_mut())?;
    Ok(bytes)
}

pub fn full_jitter(ceiling: Duration) -> Duration {
    let Ok(bytes) = random_bytes::<8>() else {
        return ceiling;
    };
    Duration::from_millis(u64::from_be_bytes(*bytes) % (duration_millis(ceiling) + 1))
}
