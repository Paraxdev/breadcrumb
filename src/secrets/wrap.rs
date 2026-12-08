//! How the master key is kept at rest: Windows DPAPI for the current user, or a 0600 key file elsewhere.

use anyhow::{Context, Result, bail};
use std::path::Path;
use zeroize::Zeroizing;

pub const KEY_FILE: &str = "master.key";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// DPAPI on Windows, the key file everywhere else.
    Native,
    /// The key file on any platform.
    File,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
#[serde(tag = "wrap", rename_all = "lowercase")]
pub enum KeyBlock {
    Dpapi { blob: String },
    File,
    /// The master key sealed under a key derived from a password with Argon2id.
    Password { salt: String, m_kib: u32, t: u32, p: u32, nonce: String, sealed: String },
}

pub fn protect(dir: &Path, key: &[u8], backend: Backend) -> Result<KeyBlock> {
    #[cfg(windows)]
    if backend == Backend::Native {
        return Ok(KeyBlock::Dpapi { blob: super::hex(&dpapi::protect(key)?) });
    }
    let _ = backend;
    super::write_private(&dir.join(KEY_FILE), super::hex(key).as_bytes())?;
    Ok(KeyBlock::File)
}

pub fn unprotect(dir: &Path, block: &KeyBlock) -> Result<Zeroizing<Vec<u8>>> {
    match block {
        KeyBlock::Dpapi { blob } => {
            #[cfg(windows)]
            return dpapi::unprotect(&super::unhex(blob)?);
            #[cfg(not(windows))]
            {
                let _ = blob;
                bail!("this store is wrapped with Windows DPAPI and can only be opened on the Windows account that made it")
            }
        }
        KeyBlock::Password { .. } => bail!("this store is password protected, the key comes from the password"),
        KeyBlock::File => {
            let path = dir.join(KEY_FILE);
            let text = Zeroizing::new(std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?);
            super::unhex(text.trim()).map(Zeroizing::new)
        }
    }
}

/// Wraps a short lived key for the unlock cache, as (kind, data) for the cache file.
pub fn seal_session(key: &[u8], backend: Backend) -> Result<(&'static str, String)> {
    #[cfg(windows)]
    if backend == Backend::Native {
        return Ok(("dpapi", super::hex(&dpapi::protect(key)?)));
    }
    let _ = backend;
    Ok(("plain", super::hex(key)))
}

pub fn open_session(kind: &str, data: &str) -> Result<Zeroizing<Vec<u8>>> {
    match kind {
        #[cfg(windows)]
        "dpapi" => dpapi::unprotect(&super::unhex(data)?),
        "plain" => super::unhex(data).map(Zeroizing::new),
        other => bail!("unknown session wrap '{other}'"),
    }
}

#[cfg(windows)]
mod dpapi {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData};

    const ENTROPY: &[u8] = b"breadcrumb-secrets-v1";

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    /// Copies a blob DPAPI allocated, then zeroes and frees the original.
    fn take(out: CRYPT_INTEGER_BLOB) -> Zeroizing<Vec<u8>> {
        let copy = Zeroizing::new(unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec());
        unsafe {
            std::ptr::write_bytes(out.pbData, 0, out.cbData as usize);
            LocalFree(out.pbData as _);
        }
        copy
    }

    pub fn protect(key: &[u8]) -> Result<Vec<u8>> {
        let (input, entropy) = (blob(key), blob(ENTROPY));
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
        if unsafe { CryptProtectData(&input, null(), &entropy, null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out) } == 0 {
            bail!("DPAPI could not protect the key: {}", std::io::Error::last_os_error());
        }
        Ok(take(out).to_vec())
    }

    pub fn unprotect(wrapped: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        let (input, entropy) = (blob(wrapped), blob(ENTROPY));
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
        if unsafe { CryptUnprotectData(&input, null_mut(), &entropy, null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out) } == 0 {
            bail!("DPAPI could not unprotect the key, the store was made by another Windows account or machine: {}", std::io::Error::last_os_error());
        }
        Ok(take(out))
    }
}
