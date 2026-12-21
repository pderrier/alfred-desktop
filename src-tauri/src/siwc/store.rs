//! Local persistence for Sign in with ChatGPT.
//!
//! Two files under `<data dir>/chatgpt-auth/`, both written atomically with
//! owner-only permissions (0600 on Unix):
//!
//! - `registration.json` — NOT secret: this host's `ext_agent_host_id`, the
//!   issued `client_id`, the validated identity (`subject`, `email`) and
//!   whether ChatGPT is the selected auth source for the native backend.
//!   Survives sign-out (docs: "Retain its account/client mapping and this
//!   host's ID for a later sign-in").
//! - `tokens.bin` — the token set (access, rotating refresh, ID token,
//!   expiry, granted scopes), AES-256-GCM encrypted with a random 32-byte key
//!   held in the OS credential store (Windows Credential Manager, macOS
//!   Keychain, Linux kernel keyutils) through the `keyring` crate.
//!
//! Why not the whole token set in the OS store directly: Windows Credential
//! Manager caps a secret at 2560 bytes, and access + refresh + ID token JWTs
//! routinely exceed that. The encrypted-file + keychain-key split keeps every
//! secret out of plain files and settings, on every platform, with one record
//! that is replaced atomically on refresh (docs: "Replace the access token,
//! expiry, granted scopes, and rotating refresh token together").

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

const REGISTRATION_FILE: &str = "registration.json";
const TOKENS_FILE: &str = "tokens.bin";
const TOKENS_MAGIC: &[u8] = b"ALFSIWC1";
const KEYRING_SERVICE: &str = "alfred-desktop";
const KEYRING_ACCOUNT: &str = "chatgpt-credentials-key";

/// Non-secret registration record of this host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    pub ext_agent_host_id: String,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    /// ChatGPT is the selected auth source of the native backend: set by a
    /// successful sign-in, cleared only by an explicit sign-out. While set,
    /// the native backend NEVER silently uses the API key instead.
    #[serde(default)]
    pub active: bool,
}

/// The secret token set of the signed-in account.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub id_token: Option<String>,
    pub expires_at_ms: i64,
    #[serde(default)]
    pub earliest_refresh_at_ms: Option<i64>,
    pub scopes: Vec<String>,
    pub saved_at: String,
}

impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSet")
            .field("expires_at_ms", &self.expires_at_ms)
            .field("scopes", &self.scopes)
            .field("saved_at", &self.saved_at)
            .finish_non_exhaustive()
    }
}

impl TokenSet {
    pub fn plan_usage_granted(&self) -> bool {
        self.scopes.iter().any(|s| s == super::oauth::PLAN_USAGE_SCOPE)
    }
}

/// Where the 32-byte file-encryption key lives.
pub trait KeyVault: Send + Sync {
    fn load(&self) -> Result<Option<Vec<u8>>>;
    fn save(&self, key: &[u8]) -> Result<()>;
    fn delete(&self) -> Result<()>;
}

/// The OS credential store, via `keyring`.
pub struct OsKeyVault;

impl OsKeyVault {
    fn entry() -> Result<keyring::Entry> {
        keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
            .map_err(|e| anyhow!("chatgpt_secure_storage_unavailable:{e}"))
    }
}

impl KeyVault for OsKeyVault {
    fn load(&self) -> Result<Option<Vec<u8>>> {
        match Self::entry()?.get_password() {
            Ok(encoded) => STANDARD
                .decode(encoded.trim())
                .map(Some)
                .map_err(|_| anyhow!("chatgpt_credentials_unreadable:corrupt keychain entry")),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(anyhow!("chatgpt_secure_storage_unavailable:{e}")),
        }
    }

    fn save(&self, key: &[u8]) -> Result<()> {
        Self::entry()?
            .set_password(&STANDARD.encode(key))
            .map_err(|e| anyhow!("chatgpt_secure_storage_unavailable:{e}"))
    }

    fn delete(&self) -> Result<()> {
        match Self::entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(anyhow!("chatgpt_secure_storage_unavailable:{e}")),
        }
    }
}

/// Registration + encrypted token persistence.
pub struct CredentialStore {
    dir: PathBuf,
    vault: Box<dyn KeyVault>,
}

impl CredentialStore {
    pub fn new(dir: PathBuf, vault: Box<dyn KeyVault>) -> Self {
        Self { dir, vault }
    }

    /// Production store: `<data dir>/chatgpt-auth` + the OS keychain.
    pub fn os_default() -> Self {
        let dir = crate::paths::resolve_runtime_settings_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(crate::paths::default_data_dir)
            .join("chatgpt-auth");
        Self::new(dir, Box::new(OsKeyVault))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn load_registration(&self) -> Result<Option<Registration>> {
        let path = self.path(REGISTRATION_FILE);
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read(&path).map_err(|e| anyhow!("chatgpt_registration_unreadable:{e}"))?;
        serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|e| anyhow!("chatgpt_registration_unreadable:{e}"))
    }

    pub fn save_registration(&self, registration: &Registration) -> Result<()> {
        write_private_atomic(&self.path(REGISTRATION_FILE), &serde_json::to_vec_pretty(registration)?)
    }

    /// The registration, creating and persisting this host's ID before its
    /// first sign-in (docs: "Choose and persist ... before its first sign-in").
    pub fn ensure_registration(&self) -> Result<Registration> {
        if let Some(existing) = self.load_registration()? {
            if !existing.ext_agent_host_id.is_empty() {
                return Ok(existing);
            }
        }
        let registration = Registration {
            ext_agent_host_id: super::oauth::new_host_id()?,
            ..Registration::default()
        };
        self.save_registration(&registration)?;
        Ok(registration)
    }

    pub fn load_tokens(&self) -> Result<Option<TokenSet>> {
        let path = self.path(TOKENS_FILE);
        if !path.exists() {
            return Ok(None);
        }
        let key = self
            .vault
            .load()?
            .ok_or_else(|| anyhow!("chatgpt_credentials_unreadable:encryption key missing from the OS keychain"))?;
        let blob = fs::read(&path).map_err(|e| anyhow!("chatgpt_credentials_unreadable:{e}"))?;
        let plain = decrypt(&key, &blob)?;
        serde_json::from_slice(&plain)
            .map(Some)
            .map_err(|_| anyhow!("chatgpt_credentials_unreadable:corrupt token record"))
    }

    pub fn save_tokens(&self, tokens: &TokenSet) -> Result<()> {
        let key = match self.vault.load()? {
            Some(k) if k.len() == 32 => k,
            _ => {
                let mut k = vec![0u8; 32];
                SystemRandom::new()
                    .fill(&mut k)
                    .map_err(|_| anyhow!("siwc_random_unavailable"))?;
                self.vault.save(&k)?;
                k
            }
        };
        let blob = encrypt(&key, &serde_json::to_vec(tokens)?)?;
        write_private_atomic(&self.path(TOKENS_FILE), &blob)
    }

    /// Delete the token file and its keychain key (sign-out / unusable grant).
    pub fn clear_tokens(&self) -> Result<()> {
        let path = self.path(TOKENS_FILE);
        if path.exists() {
            fs::remove_file(&path).map_err(|e| anyhow!("chatgpt_credentials_clear_failed:{e}"))?;
        }
        self.vault.delete()
    }
}

fn aead_key(key: &[u8]) -> Result<LessSafeKey> {
    UnboundKey::new(&AES_256_GCM, key)
        .map(LessSafeKey::new)
        .map_err(|_| anyhow!("chatgpt_credentials_unreadable:invalid encryption key"))
}

/// `MAGIC || nonce || AES-256-GCM(ciphertext || tag)`, MAGIC as AAD.
fn encrypt(key: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow!("siwc_random_unavailable"))?;
    let mut sealed = plain.to_vec();
    aead_key(key)?
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(TOKENS_MAGIC), &mut sealed)
        .map_err(|_| anyhow!("chatgpt_credentials_encrypt_failed"))?;
    let mut out = Vec::with_capacity(TOKENS_MAGIC.len() + NONCE_LEN + sealed.len());
    out.extend_from_slice(TOKENS_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

fn decrypt(key: &[u8], blob: &[u8]) -> Result<Vec<u8>> {
    let unreadable = || anyhow!("chatgpt_credentials_unreadable:token record cannot be decrypted");
    let rest = blob.strip_prefix(TOKENS_MAGIC).ok_or_else(unreadable)?;
    if rest.len() < NONCE_LEN {
        return Err(unreadable());
    }
    let (nonce, sealed) = rest.split_at(NONCE_LEN);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| unreadable())?;
    let mut buf = sealed.to_vec();
    let plain = aead_key(key)?
        .open_in_place(nonce, Aad::from(TOKENS_MAGIC), &mut buf)
        .map_err(|_| unreadable())?;
    Ok(plain.to_vec())
}

/// Write `bytes` to a sibling temp file created owner-only, then rename over
/// `path` (atomic on the same filesystem).
fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| anyhow!("chatgpt_storage_path_invalid"))?;
    fs::create_dir_all(parent).map_err(|e| anyhow!("chatgpt_storage_write_failed:{e}"))?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|_| f.sync_all()))
        .and_then(|_| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.map_err(|e| anyhow!("chatgpt_storage_write_failed:{e}"))
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// In-memory key vault (tests never touch the real OS keychain).
    #[derive(Clone, Default)]
    pub struct MemoryVault(pub Arc<Mutex<Option<Vec<u8>>>>);

    impl KeyVault for MemoryVault {
        fn load(&self) -> Result<Option<Vec<u8>>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn save(&self, key: &[u8]) -> Result<()> {
            *self.0.lock().unwrap() = Some(key.to_vec());
            Ok(())
        }
        fn delete(&self) -> Result<()> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::MemoryVault;
    use super::*;

    fn tokens() -> TokenSet {
        TokenSet {
            access_token: "AT-SECRET".into(),
            refresh_token: "RT-SECRET".into(),
            id_token: Some("ID-SECRET".into()),
            expires_at_ms: 42,
            earliest_refresh_at_ms: None,
            scopes: vec!["chatgpt.tokens.use.direct".into(), "openid".into()],
            saved_at: "2026-12-21T00:00:00Z".into(),
        }
    }

    #[test]
    fn host_id_is_created_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path().to_path_buf(), Box::new(MemoryVault::default()));
        let first = store.ensure_registration().unwrap();
        assert!(first.ext_agent_host_id.starts_with("urn:uuid:"));
        assert_eq!(store.ensure_registration().unwrap(), first);
    }

    #[test]
    fn tokens_round_trip_encrypted_and_never_in_clear_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let vault = MemoryVault::default();
        let store = CredentialStore::new(dir.path().to_path_buf(), Box::new(vault.clone()));
        store.save_tokens(&tokens()).unwrap();
        assert_eq!(store.load_tokens().unwrap(), Some(tokens()));
        let raw = fs::read(dir.path().join(TOKENS_FILE)).unwrap();
        let raw_text = String::from_utf8_lossy(&raw);
        assert!(!raw_text.contains("SECRET"), "token file must be encrypted");
        assert!(vault.0.lock().unwrap().as_ref().is_some_and(|k| k.len() == 32));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(TOKENS_FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn lost_keychain_key_or_tampering_is_an_explicit_unreadable_error() {
        let dir = tempfile::tempdir().unwrap();
        let vault = MemoryVault::default();
        let store = CredentialStore::new(dir.path().to_path_buf(), Box::new(vault.clone()));
        store.save_tokens(&tokens()).unwrap();
        let mut blob = fs::read(dir.path().join(TOKENS_FILE)).unwrap();
        let last = blob.len() - 1;
        blob[last] ^= 0xff;
        fs::write(dir.path().join(TOKENS_FILE), &blob).unwrap();
        assert!(store.load_tokens().unwrap_err().to_string().starts_with("chatgpt_credentials_unreadable:"));
        vault.delete().unwrap();
        assert!(store.load_tokens().unwrap_err().to_string().starts_with("chatgpt_credentials_unreadable:"));
    }

    #[test]
    fn clear_tokens_removes_file_and_key_but_keeps_registration() {
        let dir = tempfile::tempdir().unwrap();
        let vault = MemoryVault::default();
        let store = CredentialStore::new(dir.path().to_path_buf(), Box::new(vault.clone()));
        let reg = store.ensure_registration().unwrap();
        store.save_tokens(&tokens()).unwrap();
        store.clear_tokens().unwrap();
        assert_eq!(store.load_tokens().unwrap(), None);
        assert!(vault.0.lock().unwrap().is_none());
        assert_eq!(store.load_registration().unwrap(), Some(reg));
    }

    #[test]
    fn token_set_debug_is_redacted() {
        let dbg = format!("{:?}", tokens());
        assert!(!dbg.contains("SECRET"), "{dbg}");
        assert!(tokens().plan_usage_granted());
    }
}
