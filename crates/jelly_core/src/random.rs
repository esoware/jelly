//! Never fall back to a userspace RNG on failure.
//!
//! `jelly_monero` passes `rand_core_06::OsRng` instead, because its Monero library takes a
//! `rand_core` 0.6 RNG.

use zeroize::Zeroizing;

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
