use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hmac::{Hmac, KeyInit as _, Mac as _};
use jelly_core::{
    ChainEntry, ChainId, ChainTable, CoreError, KeyError, KeyMaterial, PassphrasePolicy,
    PhraseLength, SecretText,
};
use jelly_keypair::{PathTemplate, Seed};
use jelly_mnemonic::Mnemonic;
use jelly_store::WalletSettingsRow;
use jelly_vault::{BlobContent, BlobKind, SecretBlob, UnlockedVault, Vault, VaultPassword};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::account::ReplacedAccount;
use crate::error::{blocking, derivation_slot};
use crate::wallet::{ACCOUNT_INDEX, PassphraseInput};

/// Every existing wallet's verifier was computed under this exact string, so changing it
/// makes every wallet refuse its own passphrase.
const VERIFIER_LABEL: &[u8] = b"jelly-engine/v1/passphrase-verifier";

pub(crate) enum SeedSource {
    Generate(PhraseLength),
    Phrase(SecretText),
}

pub(crate) struct SeedKeys {
    pub(crate) seed: Seed,
    pub(crate) account_keys: BTreeMap<ChainId, Arc<KeyMaterial>>,
    pub(crate) imported_accounts: BTreeSet<ChainId>,
}

impl SeedKeys {
    fn derive(
        seed: Seed,
        imported: BTreeMap<ChainId, Arc<KeyMaterial>>,
        table: &ChainTable,
    ) -> Result<Self, CoreError> {
        let imported_accounts: BTreeSet<ChainId> = imported.keys().copied().collect();
        let mut account_keys = imported;
        for entry in table.entries() {
            let spec = entry.spec();
            if !spec.needs_account_key || imported_accounts.contains(&spec.chain) {
                continue;
            }
            let path = PathTemplate::parse(spec.default_path).path_at(ACCOUNT_INDEX)?;
            let key = seed.key_material_at(spec.key_kind, &path)?;
            account_keys.insert(spec.chain, Arc::new(key));
        }
        Ok(Self { seed, account_keys, imported_accounts })
    }
}

pub(crate) struct SeedSecrets {
    entropy: Zeroizing<Vec<u8>>,
    passphrase: Option<Zeroizing<String>>,
    verifier: Zeroizing<Vec<u8>>,
    account_key: Option<Arc<KeyMaterial>>,
}

pub(crate) struct NewSeed {
    pub(crate) secrets: SeedSecrets,
    pub(crate) keys: SeedKeys,
}

pub(crate) async fn derive_seed(
    source: SeedSource,
    passphrase: PassphraseInput,
    account: Option<ReplacedAccount>,
    table: &'static ChainTable,
) -> Result<(Zeroizing<String>, NewSeed), CoreError> {
    blocking(move || {
        let mnemonic = match source {
            SeedSource::Generate(words) => Mnemonic::generate(words)?,
            SeedSource::Phrase(phrase) => phrase
                .with_str(Mnemonic::parse)
                .map_err(|error| name_phrase(error, &phrase, table))?,
        };
        let phrase = mnemonic.phrase();
        let entropy = mnemonic.with_entropy(|bytes| Zeroizing::new(bytes.to_vec()));
        let passphrase_text = Zeroizing::new(
            passphrase.value().map_or_else(String::new, |value| value.with_str(str::to_owned)),
        );
        let seed = mnemonic.to_seed(&passphrase_text);
        drop(mnemonic);
        let verifier = verifier_tag(&seed);
        let account_key = account.as_ref().map(|account| Arc::clone(&account.key));
        let imported = account.map(|account| (account.chain, account.key));
        let keys = SeedKeys::derive(seed, imported.into_iter().collect(), table)?;
        let stored_passphrase = match passphrase.policy() {
            PassphrasePolicy::Stored => Some(passphrase_text),
            PassphrasePolicy::None | PassphrasePolicy::Prompt => None,
        };
        let secrets = SeedSecrets { entropy, passphrase: stored_passphrase, verifier, account_key };
        Ok::<_, CoreError>((phrase, NewSeed { secrets, keys }))
    })
    .await
}

/// A phrase one chain's wallets make fails BIP-39's checksum, though nothing is wrong with it.
fn name_phrase(error: KeyError, phrase: &SecretText, table: &ChainTable) -> KeyError {
    if matches!(error, KeyError::InvalidWordCount { .. })
        && let Some(chain) = chain_of_account_words(phrase, table)
    {
        return KeyError::AccountSeedPhrase { chain };
    }
    let is_named_by_its_words = matches!(error, KeyError::PhraseChecksum | KeyError::ElectrumSeed);
    match is_named_by_its_words.then(|| chain_of_phrase(phrase, table)).flatten() {
        Some(chain) => KeyError::ChainSeedPhrase { chain },
        None => error,
    }
}

/// Mistyped words don't count. The English Polyseed list is BIP-39's, so 16 words of a longer
/// phrase are listed too.
fn chain_of_account_words(words: &SecretText, table: &ChainTable) -> Option<ChainId> {
    let is_account = |entry: &&&dyn ChainEntry| {
        let read = words.with_str(|words| entry.import_account(words, None));
        matches!(read, Ok(_) | Err(KeyError::SeedPassphraseRequired))
    };
    table.entries().iter().find(is_account).map(|entry| entry.spec().chain)
}

/// The chain that reads `phrase` as a key of its own.
pub(crate) fn chain_of_phrase(phrase: &SecretText, table: &ChainTable) -> Option<ChainId> {
    phrase.with_str(|phrase| {
        table
            .entries()
            .iter()
            .find(|entry| {
                matches!(entry.import_key(phrase, None), Ok(_) | Err(KeyError::PasswordRequired))
            })
            .map(|entry| entry.spec().chain)
    })
}

pub(crate) async fn provision(
    handle: Vault,
    password: VaultPassword,
    secrets: SeedSecrets,
) -> Result<UnlockedVault, CoreError> {
    let slot = derivation_slot().await;
    blocking(move || {
        let _slot = slot;
        let SeedSecrets { entropy, passphrase, verifier, account_key } = secrets;
        let passphrase = passphrase.map(|passphrase| {
            let bytes = Zeroizing::new(passphrase.as_bytes().to_vec());
            SecretBlob::new(BlobContent::SeedPassphrase, bytes)
        });
        let account_key = account_key.map(|key| {
            let bytes = key.with_bytes(|bytes| Zeroizing::new(bytes.to_vec()));
            SecretBlob::new(BlobContent::AccountKey(key.kind()), bytes)
        });
        let blobs = [
            SecretBlob::new(BlobContent::SeedEntropy, entropy),
            SecretBlob::new(BlobContent::PassphraseVerifier, verifier),
        ];
        handle.create(&password, blobs.into_iter().chain(passphrase).chain(account_key))
    })
    .await
}

pub(crate) struct OpenedSeed {
    pub(crate) vault: UnlockedVault,
    pub(crate) keys: SeedKeys,
    /// What the vault says, which the database can have lost.
    pub(crate) policy: PassphrasePolicy,
}

pub(crate) async fn unlock_vault_and_keys(
    handle: Vault,
    password: VaultPassword,
    settings: WalletSettingsRow,
    supplied: Option<SecretText>,
    table: &'static ChainTable,
) -> Result<OpenedSeed, CoreError> {
    let slot = derivation_slot().await;
    blocking(move || {
        let _slot = slot;
        let vault = handle.unlock(&password)?;
        let (seed, policy) = open_seed(&vault, settings.passphrase_policy, supplied)?;
        let keys = SeedKeys::derive(seed, imported_accounts(&vault, table)?, table)?;
        Ok::<_, CoreError>(OpenedSeed { vault, keys, policy })
    })
    .await
}

fn imported_accounts(
    vault: &UnlockedVault,
    table: &ChainTable,
) -> Result<BTreeMap<ChainId, Arc<KeyMaterial>>, CoreError> {
    let chain_of = |kind| {
        let mut specs = table.entries().iter().map(|entry| entry.spec());
        specs.find(|spec| spec.needs_account_key && spec.key_kind == kind).map(|spec| spec.chain)
    };
    vault
        .entries_of_kind(BlobKind::AccountKey)
        .map(|(id, _)| {
            let key = vault.key_material(id)?;
            let chain = chain_of(key.kind()).ok_or_else(|| {
                CoreError::internal_without_source("no chain has the account in this vault")
            })?;
            Ok((chain, Arc::new(key)))
        })
        .collect()
}

/// A stored passphrase or a verifier in the vault outranks `listed`, the policy in the database.
fn open_seed(
    vault: &UnlockedVault,
    listed: PassphrasePolicy,
    supplied: Option<SecretText>,
) -> Result<(Seed, PassphrasePolicy), CoreError> {
    let entropy = vault.read_first(BlobKind::SeedEntropy).ok_or_else(|| {
        CoreError::internal_without_source("this wallet has no seed in its vault")
    })?;
    let mnemonic = entropy.with_bytes(Mnemonic::from_entropy)?;
    if let Some(stored) = vault.read_first(BlobKind::SeedPassphrase) {
        let passphrase = stored.with_bytes(passphrase_text)?;
        return Ok((mnemonic.to_seed(&passphrase), PassphrasePolicy::Stored));
    }
    let bare = mnemonic.to_seed("");
    let is_bare = match vault.read_first(BlobKind::PassphraseVerifier) {
        Some(verifier) => verifier.with_bytes(|tag| is_verifier_match(&bare, tag)),
        None => listed == PassphrasePolicy::None,
    };
    if is_bare {
        return Ok((bare, PassphrasePolicy::None));
    }
    let passphrase = supplied.ok_or(CoreError::PassphraseRequired)?;
    Ok((passphrase.with_str(|text| mnemonic.to_seed(text)), PassphrasePolicy::Prompt))
}

pub(crate) fn passphrase_text(bytes: &[u8]) -> Result<Zeroizing<String>, CoreError> {
    str::from_utf8(bytes)
        .map(|text| Zeroizing::new(text.to_owned()))
        .map_err(|_| CoreError::internal_without_source("the stored passphrase is not text"))
}

/// BIP-39 can't detect a wrong passphrase, since every passphrase yields a valid seed for
/// a different wallet. The seed carries the passphrase, so a tag that verifies proves the
/// same one was supplied.
fn verifier_mac(seed: &Seed) -> Hmac<Sha256> {
    let mut mac = seed
        .with_bytes(|bytes| Hmac::<Sha256>::new_from_slice(bytes))
        .expect("HMAC takes a key of any length");
    mac.update(VERIFIER_LABEL);
    mac
}

fn verifier_tag(seed: &Seed) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(verifier_mac(seed).finalize().into_bytes().to_vec())
}

/// `verify_slice` compares in constant time.
pub(crate) fn is_verifier_match(seed: &Seed, tag: &[u8]) -> bool {
    verifier_mac(seed).verify_slice(tag).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_verifier_tag_is_frozen() {
        let seed = Seed::from_boxed(Box::new([7u8; Seed::LEN]));
        let tag = verifier_tag(&seed);
        assert_eq!(
            hex::encode(tag.as_slice()),
            "c9863bcb4ed9698c1086ca8f6db4cd8f7417acdba78f87299de61c9982b204d1"
        );
        assert!(is_verifier_match(&seed, &tag));

        let other = Seed::from_boxed(Box::new([8u8; Seed::LEN]));
        assert!(!is_verifier_match(&other, &tag));
    }
}
