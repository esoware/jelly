use std::fmt;
use std::sync::OnceLock;

use bitcoin::key::TapTweak as _;
use jelly_core::{KeyError, KeyKind, KeyMaterial, random_bytes};
use secp256k1::{Keypair, Message, PublicKey, Secp256k1, SecretKey, SignOnly, VerifyOnly};
use zeroize::Zeroizing;

use crate::keccak::keccak256;

/// Published beside the right signature, a wrong one can give the key away.
pub(crate) const FAULT: &str = "only a memory or CPU fault makes a signature that doesn't verify";

pub fn signing_context() -> &'static Secp256k1<SignOnly> {
    static CONTEXT: OnceLock<Secp256k1<SignOnly>> = OnceLock::new();
    CONTEXT.get_or_init(|| {
        let mut context = Secp256k1::signing_only();
        // Recommended against side channels, but signing works without it.
        if let Ok(seed) = random_bytes::<32>() {
            context.seeded_randomize(&seed);
        }
        context
    })
}

pub fn verification_context() -> &'static Secp256k1<VerifyOnly> {
    static CONTEXT: OnceLock<Secp256k1<VerifyOnly>> = OnceLock::new();
    CONTEXT.get_or_init(Secp256k1::verification_only)
}

pub struct Secp256k1Key {
    secret: Zeroizing<[u8; 32]>,
    public: PublicKey,
}

impl Secp256k1Key {
    pub fn from_secret_bytes(bytes: &[u8; 32]) -> Result<Self, KeyError> {
        let mut secret_key =
            SecretKey::from_slice(bytes).map_err(|_| KeyError::InvalidSecretKey)?;
        let public = PublicKey::from_secret_key(signing_context(), &secret_key);
        let secret = Zeroizing::new(secret_key.secret_bytes());
        secret_key.non_secure_erase();
        Ok(Self { secret, public })
    }

    pub fn with_secret_bytes<R>(&self, read: impl FnOnce(&[u8; 32]) -> R) -> R {
        read(&self.secret)
    }

    pub fn key_material(&self) -> KeyMaterial {
        KeyMaterial::new(KeyKind::Secp256k1, Zeroizing::new(self.secret.to_vec()))
    }

    pub fn public_compressed(&self) -> [u8; 33] {
        self.public.serialize()
    }

    pub fn public_uncompressed(&self) -> [u8; 65] {
        self.public.serialize_uncompressed()
    }

    pub fn keccak_address(&self) -> [u8; 20] {
        let [_, xy @ ..] = self.public_uncompressed();
        let digest = keccak256(&xy);
        let mut address = [0u8; 20];
        address.copy_from_slice(&digest[12..]);
        address
    }

    /// `r || s || recid` with a raw recovery id in `0..=3`. Ethereum's offsets are the
    /// chain crate's job.
    pub fn sign_prehash_recoverable(&self, digest: &[u8; 32]) -> [u8; 65] {
        let message = Message::from_digest(*digest);
        let signature = self
            .with_secret_key(|secret| signing_context().sign_ecdsa_recoverable(&message, secret));
        let signer = verification_context().recover_ecdsa(&message, &signature);
        assert_eq!(signer, Ok(self.public), "{FAULT}");
        let (recovery_id, compact) = signature.serialize_compact();
        let recovery_id = u8::try_from(recovery_id.to_i32()).expect("a recovery id is 0 to 3");
        let mut recoverable = [0u8; 65];
        let [signature @ .., recovery] = &mut recoverable;
        *signature = compact;
        *recovery = recovery_id;
        recoverable
    }

    pub fn sign_prehash_der(&self, digest: &[u8; 32]) -> Vec<u8> {
        let message = Message::from_digest(*digest);
        let signature =
            self.with_secret_key(|secret| signing_context().sign_ecdsa(&message, secret));
        verification_context().verify_ecdsa(&message, &signature, &self.public).expect(FAULT);
        signature.serialize_der().to_vec()
    }

    /// For an output with no script tree, as BIP-86 derives them.
    pub fn sign_taproot_key_spend(&self, digest: &[u8; 32]) -> Result<[u8; 64], KeyError> {
        let auxiliary = random_bytes::<32>()?;
        let message = Message::from_digest(*digest);
        let mut keypair =
            self.with_secret_key(|secret| Keypair::from_secret_key(signing_context(), secret));
        let mut tweaked = keypair.tap_tweak(verification_context(), None).to_keypair();
        keypair.non_secure_erase();
        let signature =
            signing_context().sign_schnorr_with_aux_rand(&message, &tweaked, &auxiliary);
        let (output_key, _) = tweaked.x_only_public_key();
        tweaked.non_secure_erase();
        verification_context().verify_schnorr(&signature, &message, &output_key).expect(FAULT);
        Ok(signature.serialize())
    }

    fn with_secret_key<R>(&self, run: impl FnOnce(&SecretKey) -> R) -> R {
        let mut secret = SecretKey::from_slice(self.secret.as_ref())
            .expect("the scalar was checked when the key was built");
        let result = run(&secret);
        secret.non_secure_erase();
        result
    }
}

impl TryFrom<&KeyMaterial> for Secp256k1Key {
    type Error = KeyError;

    fn try_from(material: &KeyMaterial) -> Result<Self, KeyError> {
        if material.kind() != KeyKind::Secp256k1 {
            return Err(KeyError::WrongKeyKind { got: material.kind() });
        }
        material.with_bytes(|bytes| {
            let secret = <&[u8; 32]>::try_from(bytes).map_err(|_| KeyError::InvalidSecretKey)?;
            Self::from_secret_bytes(secret)
        })
    }
}

impl fmt::Debug for Secp256k1Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secp256k1Key({}, <redacted>)", hex::encode(self.public_compressed()))
    }
}
