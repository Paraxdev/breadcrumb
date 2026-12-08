//! Password mode: the master key is sealed under a key derived from a password with Argon2id, and `unlock` caches it for a while.

use super::{Io, Store, hex, unhex, wrap};
use anyhow::{Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const SESSION_FILE: &str = "session.json";
const MASTER_AAD: &[u8] = b"breadcrumb-secrets-master-v1";
const MIN_PASSWORD: usize = 8;
const MAX_UNLOCK_SECS: u64 = 30 * 24 * 3600;

#[derive(Clone, Copy, Debug)]
pub struct Kdf {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

impl Default for Kdf {
    fn default() -> Kdf {
        Kdf { m_kib: 64 * 1024, t: 3, p: 1 }
    }
}

#[derive(Serialize, Deserialize)]
struct Session {
    expires: i64,
    wrap: String,
    key: String,
}

fn derive(password: &str, salt: &[u8], m_kib: u32, t: u32, p: u32) -> Result<Zeroizing<[u8; 32]>> {
    // Note: the parameters come from the store file, so cap the memory a doctored file can ask for.
    if m_kib > 1024 * 1024 || t > 100 || p > 16 {
        bail!("the store asks for unreasonable Argon2 parameters");
    }
    let params = Params::new(m_kib, t, p, Some(32)).map_err(|e| anyhow!("bad Argon2 parameters: {e}"))?;
    let mut out = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params).hash_password_into(password.as_bytes(), salt, &mut out[..]).map_err(|e| anyhow!("deriving the key failed: {e}"))?;
    Ok(out)
}

fn wrap_master(master: &[u8], password: &str, kdf: Kdf) -> Result<wrap::KeyBlock> {
    if password.chars().count() < MIN_PASSWORD {
        bail!("the password needs at least {MIN_PASSWORD} characters");
    }
    let (mut salt, mut nonce) = ([0u8; 16], [0u8; 24]);
    getrandom::fill(&mut salt).map_err(|e| anyhow!("no random numbers: {e}"))?;
    getrandom::fill(&mut nonce).map_err(|e| anyhow!("no random numbers: {e}"))?;
    let kek = derive(password, &salt, kdf.m_kib, kdf.t, kdf.p)?;
    let sealed = XChaCha20Poly1305::new_from_slice(&kek[..]).map_err(|_| anyhow!("bad key length"))?.encrypt(XNonce::from_slice(&nonce), Payload { msg: master, aad: MASTER_AAD }).map_err(|_| anyhow!("encryption failed"))?;
    Ok(wrap::KeyBlock::Password { salt: hex(&salt), m_kib: kdf.m_kib, t: kdf.t, p: kdf.p, nonce: hex(&nonce), sealed: hex(&sealed) })
}

fn unwrap_master(block: &wrap::KeyBlock, password: &str) -> Result<Zeroizing<Vec<u8>>> {
    let wrap::KeyBlock::Password { salt, m_kib, t, p, nonce, sealed } = block else { bail!("this store is not password protected") };
    let kek = derive(password, &unhex(salt)?, *m_kib, *t, *p)?;
    let nonce = unhex(nonce)?;
    if nonce.len() != 24 {
        bail!("malformed nonce in the secret store");
    }
    XChaCha20Poly1305::new_from_slice(&kek[..])
        .map_err(|_| anyhow!("bad key length"))?
        .decrypt(XNonce::from_slice(&nonce), Payload { msg: &unhex(sealed)?, aad: MASTER_AAD })
        .map(Zeroizing::new)
        .map_err(|_| anyhow!("wrong password"))
}

pub fn parse_duration(s: &str) -> Result<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let n: u64 = n.parse().map_err(|_| anyhow!("'{s}' is not a duration like 30m, 8h or 2d"))?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        "d" => n * 86400,
        _ => bail!("'{s}' is not a duration like 30m, 8h or 2d"),
    };
    if secs == 0 || secs > MAX_UNLOCK_SECS {
        bail!("an unlock lasts from 1 second to 30 days");
    }
    Ok(secs)
}

impl Store {
    /// A store whose master key sits behind a password.
    pub fn init_password(&self, password: &str, kdf: Kdf) -> Result<()> {
        let _lock = self.lock()?;
        if self.exists() {
            bail!("a secret store already exists at {}", self.path().display());
        }
        let mut master = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut master[..]).map_err(|e| anyhow!("no random numbers: {e}"))?;
        self.create("password", wrap_master(&master[..], password, kdf)?)
    }

    pub fn is_password(&self) -> Result<bool> {
        Ok(matches!(self.load()?.key, wrap::KeyBlock::Password { .. }))
    }

    /// Checks the password and caches the master key for `secs` seconds, for runs without a terminal.
    pub fn unlock(&self, password: &str, secs: u64, backend: wrap::Backend) -> Result<()> {
        let _lock = self.lock()?;
        let f = self.load()?;
        let master = unwrap_master(&f.key, password)?;
        let (kind, data) = wrap::seal_session(&master, backend)?;
        let session = Session { expires: crate::util::now().timestamp() + secs as i64, wrap: kind.into(), key: data };
        super::write_private(&self.dir.join(SESSION_FILE), serde_json::to_string(&session)?.as_bytes())
    }

    pub fn lock_session(&self) -> bool {
        self.primed.lock().unwrap().take();
        std::fs::remove_file(self.dir.join(SESSION_FILE)).is_ok()
    }

    /// The cached master key while an unlock is still valid, an expired cache is deleted.
    pub(super) fn session_key(&self) -> Option<Zeroizing<Vec<u8>>> {
        let path = self.dir.join(SESSION_FILE);
        let s: Session = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
        if s.expires <= crate::util::now().timestamp() {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        wrap::open_session(&s.wrap, &s.key).ok()
    }

    /// Gets the master key of a password store into memory from an unlock session, else by asking for the password on the terminal.
    pub fn prime(&self, io: &dyn Io) -> Result<()> {
        let f = self.load()?;
        if !matches!(f.key, wrap::KeyBlock::Password { .. }) || self.primed.lock().unwrap().is_some() || self.session_key().is_some() {
            return Ok(());
        }
        if !io.stdin_is_tty() {
            bail!("the store is locked and there is no terminal to ask for the password, the owner runs `crumb secret unlock` in their own terminal");
        }
        let pw = io.hidden_line("password: ")?;
        let master = unwrap_master(&f.key, &pw)?;
        *self.primed.lock().unwrap() = Some(master);
        Ok(())
    }

    pub fn passwd(&self, old: &str, new: &str, kdf: Kdf) -> Result<()> {
        let _lock = self.lock()?;
        let mut f = self.load()?;
        let master = unwrap_master(&f.key, old)?;
        f.key = wrap_master(&master, new, kdf)?;
        self.save(&f)?;
        self.lock_session();
        Ok(())
    }

    /// A new password typed twice, for init and passwd.
    pub fn read_new_password(io: &dyn Io) -> Result<Zeroizing<String>> {
        if !io.stdin_is_tty() {
            bail!("the password is typed in a terminal");
        }
        let a = io.hidden_line("new password: ")?;
        let b = io.hidden_line("again: ")?;
        if *a != *b {
            bail!("the two entries differ");
        }
        Ok(a)
    }
}
