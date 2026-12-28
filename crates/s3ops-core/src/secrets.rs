//! Account secret storage (ACC-6): OS credential store by default, or master-password encryption
//! (Argon2id → XChaCha20-Poly1305) with the ciphertext kept in `config.toml`.

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::config::{Account, SecretRef};
use crate::redact::{SecretString, redact_access_key};
use crate::{CoreError, Result};

/// Keyring service name; the keyring user is the account id.
pub const KEYRING_SERVICE: &str = "s3ops";

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;
const ARGON2_M_KIB: u32 = 64 * 1024;
const ARGON2_T: u32 = 3;
const ARGON2_P: u32 = 1;

/// S3 access key pair. `Debug` shows only the redacted access key.
#[derive(Clone)]
pub struct Credentials {
    pub access_key: String,
    pub secret_key: SecretString,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key", &redact_access_key(&self.access_key))
            .field("secret_key", &self.secret_key)
            .finish()
    }
}

impl Credentials {
    pub fn new(access_key: impl Into<String>, secret_key: impl Into<SecretString>) -> Self {
        Self {
            access_key: access_key.into(),
            secret_key: secret_key.into(),
        }
    }
}

/// What an account authenticates with. Everything that is not secret (user name, key file, …)
/// is part of the account's config instead.
#[derive(Clone, Debug)]
pub enum Secret {
    S3Keys(Credentials),
    /// Password of a login.
    Password(SecretString),
    /// Passphrase of a private key file.
    Passphrase(SecretString),
    /// Nothing secret is stored, see [`SecretRef::None`].
    None,
}

impl From<Credentials> for Secret {
    fn from(keys: Credentials) -> Self {
        Self::S3Keys(keys)
    }
}

/// JSON kept in the keyring and inside the ciphertext, told apart by its fields. The S3 form
/// `{access_key, secret_key}` is what every version so far has written.
#[derive(Serialize)]
#[serde(untagged)]
enum WireRef<'a> {
    S3Keys { access_key: &'a str, secret_key: &'a str },
    Password { password: &'a str },
    Passphrase { passphrase: &'a str },
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct WireOwned {
    access_key: Option<String>,
    secret_key: Option<String>,
    password: Option<String>,
    passphrase: Option<String>,
}

impl Secret {
    /// `None` for [`Secret::None`], which is never stored.
    fn to_json(&self) -> Option<Zeroizing<String>> {
        let wire = match self {
            Self::None => return None,
            Self::S3Keys(keys) => WireRef::S3Keys {
                access_key: &keys.access_key,
                secret_key: keys.secret_key.expose(),
            },
            Self::Password(password) => WireRef::Password {
                password: password.expose(),
            },
            Self::Passphrase(passphrase) => WireRef::Passphrase {
                passphrase: passphrase.expose(),
            },
        };
        Some(Zeroizing::new(
            serde_json::to_string(&wire).expect("serializing strings cannot fail"),
        ))
    }

    fn from_json(bytes: &[u8]) -> Result<Self> {
        let malformed = |why: String| CoreError::Crypto(format!("stored credentials are malformed: {why}"));
        let mut wire: WireOwned = serde_json::from_slice(bytes).map_err(|e| malformed(e.to_string()))?;
        match (
            wire.access_key.take(),
            wire.secret_key.take(),
            wire.password.take(),
            wire.passphrase.take(),
        ) {
            (Some(access_key), Some(secret_key), None, None) => Ok(Credentials::new(access_key, secret_key).into()),
            (None, None, Some(password), None) => Ok(Self::Password(password.into())),
            (None, None, None, Some(passphrase)) => Ok(Self::Passphrase(passphrase.into())),
            _ => Err(malformed("unexpected fields".into())),
        }
    }
}

/// Master-password ciphertext of the secret JSON; all fields base64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MasterSealed {
    pub salt: String,
    pub nonce: String,
    pub ciphertext: String,
}

fn crypto_err(e: impl std::fmt::Display) -> CoreError {
    CoreError::Crypto(e.to_string())
}

fn derive_key(password: &str, salt: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let params = Params::new(ARGON2_M_KIB, ARGON2_T, ARGON2_P, Some(KEY_LEN)).map_err(crypto_err)?;
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, key.as_mut())
        .map_err(crypto_err)?;
    Ok(key)
}

fn cipher(password: &str, salt: &[u8]) -> Result<XChaCha20Poly1305> {
    let key = derive_key(password, salt)?;
    XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(crypto_err)
}

/// Encrypts `secret` with a fresh random salt and nonce.
pub fn seal(password: &str, secret: &Secret) -> Result<MasterSealed> {
    if password.is_empty() {
        return Err(CoreError::Crypto("master password must not be empty".into()));
    }
    let json = secret.to_json().ok_or_else(|| crypto_err("nothing to encrypt"))?;
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut salt).map_err(crypto_err)?;
    getrandom::fill(&mut nonce).map_err(crypto_err)?;
    let ciphertext = cipher(password, &salt)?
        .encrypt(&XNonce::from(nonce), json.as_bytes())
        .map_err(crypto_err)?;
    Ok(MasterSealed {
        salt: B64.encode(salt),
        nonce: B64.encode(nonce),
        ciphertext: B64.encode(ciphertext),
    })
}

/// Decrypts `sealed`; an authentication failure is reported as [`CoreError::WrongPassword`].
pub fn open(password: &str, sealed: &MasterSealed) -> Result<Secret> {
    let corrupt = |what: &str| CoreError::Crypto(format!("stored {what} is corrupt"));
    let salt = B64.decode(&sealed.salt).map_err(|_| corrupt("salt"))?;
    let nonce: [u8; NONCE_LEN] = B64
        .decode(&sealed.nonce)
        .ok()
        .and_then(|n| n.try_into().ok())
        .ok_or_else(|| corrupt("nonce"))?;
    let ciphertext = B64.decode(&sealed.ciphertext).map_err(|_| corrupt("ciphertext"))?;
    let plaintext = Zeroizing::new(
        cipher(password, &salt)?
            .decrypt(&XNonce::from(nonce), ciphertext.as_slice())
            .map_err(|_| CoreError::WrongPassword)?,
    );
    Secret::from_json(&plaintext)
}

fn keyring_err(e: keyring::Error) -> CoreError {
    CoreError::Keyring(e.to_string())
}

fn entry(id: Uuid) -> Result<keyring::v1::Entry> {
    keyring::v1::Entry::new(KEYRING_SERVICE, &id.to_string()).map_err(keyring_err)
}

fn keyring_store(id: Uuid, secret: &Secret) -> Result<()> {
    let json = secret.to_json().ok_or_else(|| crypto_err("nothing to store"))?;
    entry(id)?.set_password(&json).map_err(keyring_err)
}

fn keyring_load(id: Uuid) -> Result<Secret> {
    match entry(id)?.get_password() {
        Ok(json) => Secret::from_json(Zeroizing::new(json).as_bytes()),
        Err(keyring::Error::NoEntry) => Err(CoreError::SecretMissing),
        Err(e) => Err(keyring_err(e)),
    }
}

fn keyring_delete(id: Uuid) -> Result<()> {
    match entry(id)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(keyring_err(e)),
    }
}

/// Target storage mode when saving an account's secret.
#[derive(Clone, Copy, Debug)]
pub enum StorageMode<'a> {
    Keyring,
    Master { password: &'a str },
}

/// A keyring copy made obsolete by switching an account to master-password mode. Purge it
/// only after the updated config has been saved, so a crash in between never loses the keys.
#[derive(Debug)]
#[must_use = "purge the obsolete secret after saving the config"]
pub struct Obsolete(Option<Uuid>);

impl Obsolete {
    pub fn purge(self) -> Result<()> {
        self.0.map_or(Ok(()), keyring_delete)
    }
}

/// Stores `secret` in the requested mode and updates `account.secret`; the caller saves the
/// config and then purges the returned [`Obsolete`] copy. Switching master → keyring needs no
/// purge: the ciphertext disappears with the config save.
pub fn store_secret(account: &mut Account, secret: &Secret, mode: StorageMode<'_>) -> Result<Obsolete> {
    let was_keyring = account.secret == SecretRef::Keyring;
    if matches!(secret, Secret::None) {
        account.secret = SecretRef::None;
        return Ok(Obsolete(was_keyring.then_some(account.id)));
    }
    match mode {
        StorageMode::Keyring => {
            keyring_store(account.id, secret)?;
            account.secret = SecretRef::Keyring;
            Ok(Obsolete(None))
        }
        StorageMode::Master { password } => {
            let sealed = seal(password, secret)?;
            account.secret = SecretRef::Master(sealed);
            Ok(Obsolete(was_keyring.then_some(account.id)))
        }
    }
}

/// Loads the account's secret. Master-mode accounts need `password`, else
/// [`CoreError::NeedPassword`].
pub fn load_secret(account: &Account, password: Option<&str>) -> Result<Secret> {
    match &account.secret {
        SecretRef::Keyring => keyring_load(account.id),
        SecretRef::Master(sealed) => open(password.ok_or(CoreError::NeedPassword)?, sealed),
        SecretRef::None => Ok(Secret::None),
    }
}

/// Deletes the stored secret of a removed account (ACC-3). Master-mode ciphertext is removed with
/// the account entry itself.
pub fn delete_secret(account: &Account) -> Result<()> {
    match account.secret {
        SecretRef::Keyring => keyring_delete(account.id),
        SecretRef::Master(_) | SecretRef::None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AccountKind;

    fn creds() -> Secret {
        Credentials::new("AKIATESTKEY0000", "test/secret+key=密").into()
    }

    fn keys(secret: Secret) -> Credentials {
        match secret {
            Secret::S3Keys(keys) => keys,
            other => panic!("not S3 keys: {other:?}"),
        }
    }

    #[test]
    fn stored_json_keeps_the_s3_format_and_tells_secrets_apart() {
        assert_eq!(
            Secret::from(Credentials::new("AK", "SK")).to_json().unwrap().as_str(),
            r#"{"access_key":"AK","secret_key":"SK"}"#
        );
        let old = Secret::from_json(br#"{"access_key":"AK","secret_key":"SK"}"#).unwrap();
        assert_eq!(keys(old).secret_key.expose(), "SK");

        let password = Secret::Password("p\"w".to_owned().into());
        let back = Secret::from_json(password.to_json().unwrap().as_bytes()).unwrap();
        assert!(matches!(back, Secret::Password(p) if p.expose() == "p\"w"));
        let passphrase = Secret::Passphrase("pp".to_owned().into());
        let back = Secret::from_json(passphrase.to_json().unwrap().as_bytes()).unwrap();
        assert!(matches!(back, Secret::Passphrase(p) if p.expose() == "pp"));

        for bad in ["{}", r#"{"access_key":"AK"}"#, r#"{"password":"a","passphrase":"b"}"#] {
            assert!(
                matches!(Secret::from_json(bad.as_bytes()), Err(CoreError::Crypto(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn seal_open_round_trip() {
        let sealed = seal("correct horse", &creds()).unwrap();
        let back = keys(open("correct horse", &sealed).unwrap());
        assert_eq!(back.access_key, "AKIATESTKEY0000");
        assert_eq!(back.secret_key.expose(), "test/secret+key=密");
        assert!(!sealed.ciphertext.contains("AKIATESTKEY0000"));
    }

    #[test]
    fn wrong_password_and_tampering_are_rejected() {
        let sealed = seal("correct horse", &creds()).unwrap();
        assert!(matches!(open("wrong horse", &sealed), Err(CoreError::WrongPassword)));

        let mut raw = B64.decode(&sealed.ciphertext).unwrap();
        raw[0] ^= 1;
        let tampered = MasterSealed {
            ciphertext: B64.encode(raw),
            ..sealed
        };
        assert!(matches!(
            open("correct horse", &tampered),
            Err(CoreError::WrongPassword)
        ));
    }

    #[test]
    fn each_seal_uses_fresh_salt_and_nonce() {
        let a = seal("pw", &creds()).unwrap();
        let b = seal("pw", &creds()).unwrap();
        assert_ne!(a.salt, b.salt);
        assert_ne!(a.nonce, b.nonce);
        assert_ne!(a.ciphertext, b.ciphertext);
    }

    #[test]
    fn empty_master_password_is_rejected() {
        assert!(matches!(seal("", &creds()), Err(CoreError::Crypto(_))));
    }

    #[test]
    fn debug_output_redacts_keys() {
        let text = format!("{:?}", creds());
        assert!(text.contains("AKIA****"));
        assert!(!text.contains("AKIATESTKEY0000"));
        assert!(!text.contains("test/secret"));
    }

    #[test]
    fn switching_keyring_account_to_master_marks_keyring_copy_obsolete() {
        let mut account = Account::new("a", AccountKind::AmazonS3);
        let obsolete = store_secret(&mut account, &creds(), StorageMode::Master { password: "pw" }).unwrap();
        assert_eq!(obsolete.0, Some(account.id));
        assert!(matches!(account.secret, SecretRef::Master(_)));

        assert!(matches!(load_secret(&account, None), Err(CoreError::NeedPassword)));
        assert_eq!(
            keys(load_secret(&account, Some("pw")).unwrap()).access_key,
            "AKIATESTKEY0000"
        );

        // Already master: re-sealing leaves nothing in the keyring to purge.
        let again = store_secret(&mut account, &creds(), StorageMode::Master { password: "pw2" }).unwrap();
        assert_eq!(again.0, None);
    }

    /// Touches the real OS credential store; run with `cargo test -p s3ops-core -- --ignored`.
    #[test]
    #[ignore = "uses the real OS credential store"]
    fn os_keyring_store_switch_and_delete() {
        assert!(crate::platform::secret_backend_available());
        let mut account = Account::new("keyring-test", AccountKind::AmazonS3);

        store_secret(&mut account, &creds(), StorageMode::Keyring)
            .unwrap()
            .purge()
            .unwrap();
        let loaded = keys(load_secret(&account, None).unwrap());
        assert_eq!(loaded.secret_key.expose(), "test/secret+key=密");

        store_secret(&mut account, &creds(), StorageMode::Master { password: "pw" })
            .unwrap()
            .purge()
            .unwrap();
        assert!(matches!(keyring_load(account.id), Err(CoreError::SecretMissing)));

        store_secret(&mut account, &creds(), StorageMode::Keyring)
            .unwrap()
            .purge()
            .unwrap();
        delete_secret(&account).unwrap();
        assert!(matches!(keyring_load(account.id), Err(CoreError::SecretMissing)));
    }
}
