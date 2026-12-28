use bitcoin::base58;
use jelly_core::{ImportedKey, KeyError, ScriptKind};
use jelly_keypair::{
    HEX_KEY_FORMAT, Secp256k1Key, decode_secret_hex, is_secret_hex, wif_decode, wif_encode,
    wif_version,
};
use zeroize::Zeroizing;

const ELECTRUM_PREFIXES: [(&str, ScriptKind); 4] = [
    ("p2pkh", ScriptKind::P2pkh),
    ("p2wpkh", ScriptKind::P2wpkh),
    ("p2wpkh-p2sh", ScriptKind::P2shP2wpkh),
    ("p2tr", ScriptKind::P2tr),
];

const P2WPKH_VERSION: u8 = 0x81;
const P2SH_P2WPKH_VERSION: u8 = 0x82;

#[derive(Debug, Clone, Copy)]
pub struct WifFormat {
    pub version: u8,
    /// Electrum 3.0 wrote the script type into the version byte. Electrum-LTC counted from
    /// Bitcoin's version too, so the bytes are the same on every chain.
    pub has_script_versions: bool,
    /// Shown in errors, such as `Bitcoin WIF key`.
    pub name: &'static str,
}

impl WifFormat {
    pub(crate) fn recognize(self, input: &str) -> Option<&'static str> {
        let trimmed = input.trim();
        if is_secret_hex(trimmed) {
            return Some(HEX_KEY_FORMAT);
        }
        let (wif, prefix) = split_electrum_prefix(trimmed);
        let named = self.script_of(wif_version(wif)?).ok()?;
        (prefix.is_none() || named.is_none()).then_some(self.name)
    }

    pub(crate) fn import(self, input: &str) -> Result<ImportedKey, KeyError> {
        let trimmed = input.trim();
        if let Some(secret) = decode_secret_hex(trimmed) {
            let key = Secp256k1Key::from_secret_bytes(&secret)?;
            return Ok(ImportedKey { material: key.key_material(), named_script: None });
        }
        let (wif, prefix) = split_electrum_prefix(trimmed);
        let decoded = wif_decode(wif)
            .map_err(|error| if is_bip38_key(wif) { KeyError::Bip38Key } else { error })?;
        let named = self.script_of(decoded.version)?;
        // Electrum reads the script type from the version byte only when there is no
        // prefix.
        if prefix.is_some() && named.is_some() {
            return Err(KeyError::UnknownFormat);
        }
        // A key's addresses all come from its compressed public key, and an
        // uncompressed WIF's funds sit at the uncompressed key's address.
        if !decoded.is_compressed {
            return Err(KeyError::UncompressedKey);
        }
        Ok(ImportedKey { material: decoded.key.key_material(), named_script: prefix.or(named) })
    }

    pub(crate) fn export(self, key: &Secp256k1Key) -> Zeroizing<String> {
        key.with_secret_bytes(|bytes| wif_encode(bytes, self.version))
    }

    const fn script_of(self, version: u8) -> Result<Option<ScriptKind>, KeyError> {
        match version {
            own if own == self.version => Ok(None),
            P2WPKH_VERSION if self.has_script_versions => Ok(Some(ScriptKind::P2wpkh)),
            P2SH_P2WPKH_VERSION if self.has_script_versions => Ok(Some(ScriptKind::P2shP2wpkh)),
            _ => Err(KeyError::UnknownFormat),
        }
    }
}

/// BIP-38 gives every one of its keys this length and start.
fn is_bip38_key(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.len() == 58 && trimmed.starts_with("6P") && base58::decode_check(trimmed).is_ok()
}

/// A colon after anything else, such as the list number in `1: abandon`, leaves the
/// text whole.
fn split_electrum_prefix(text: &str) -> (&str, Option<ScriptKind>) {
    let Some((prefix, wif)) = text.split_once(':') else {
        return (text, None);
    };
    ELECTRUM_PREFIXES
        .into_iter()
        .find_map(|(name, script)| prefix.trim().eq_ignore_ascii_case(name).then_some(script))
        .map_or((text, None), |script| (wif, Some(script)))
}
