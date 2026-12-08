//! An encrypted key/value store for credentials an agent may use through `secret run` but never read.
//!
//! One file per machine, `~/.breadcrumb-secrets/store.json`, outside every vault and repo. Each value is sealed with
//! XChaCha20-Poly1305 under a random master key, with the entry name as associated data. In user mode the master key is
//! wrapped by the OS account (Windows DPAPI, else a 0600 key file).

pub mod mask;
mod password;
mod run;
pub mod wrap;

use anyhow::{Context, Result, anyhow, bail};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

pub use password::{Kdf, parse_duration};
pub use run::{RunSpec, run};
pub use wrap::Backend;

pub const DIR_ENV: &str = "BREADCRUMB_SECRETS_DIR";
const STORE_FILE: &str = "store.json";
const VERSION: u32 = 1;
const MAX_NAME: usize = 128;

#[derive(Serialize, Deserialize)]
struct StoreFile {
    version: u32,
    mode: String,
    key: wrap::KeyBlock,
    entries: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Entry {
    note: Option<String>,
    created: String,
    updated: String,
    nonce: String,
    ct: String,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Meta {
    pub name: String,
    pub note: Option<String>,
    pub created: String,
    pub updated: String,
}

/// The terminal side of the commands, so tests can stand in for a person at a keyboard.
pub trait Io {
    fn stdin_is_tty(&self) -> bool;
    fn stdout_is_tty(&self) -> bool;
    /// A session run by an agent, which never gets to see a value through `reveal` whatever its terminal looks like.
    fn agent_session(&self) -> bool;
    /// One line typed without echo.
    fn hidden_line(&self, prompt: &str) -> Result<Zeroizing<String>>;
    fn read_stdin(&self) -> Result<Zeroizing<Vec<u8>>>;
}

pub struct TermIo;

impl Io for TermIo {
    fn stdin_is_tty(&self) -> bool {
        std::io::stdin().is_terminal()
    }
    fn stdout_is_tty(&self) -> bool {
        std::io::stdout().is_terminal()
    }
    fn agent_session(&self) -> bool {
        std::env::var_os("CLAUDECODE").is_some()
    }
    fn hidden_line(&self, prompt: &str) -> Result<Zeroizing<String>> {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        let line = rpassword::read_password().context("reading from the terminal")?;
        Ok(Zeroizing::new(line))
    }
    fn read_stdin(&self) -> Result<Zeroizing<Vec<u8>>> {
        let mut buf = Zeroizing::new(Vec::new());
        std::io::stdin().read_to_end(&mut buf).context("reading stdin")?;
        Ok(buf)
    }
}

/// What the MCP `secrets` tool returns: names and notes, and how to use one without seeing it.
pub fn agent_list() -> String {
    const USE: &str = "To use one, run `crumb secret run --env VAR=name -- <command>`, the value goes into the command's environment and is masked in its output. Never ask the user to paste a secret into chat, the owner stores one with `crumb secret set <name>` in their own terminal.";
    let listed = Store::open_default().and_then(|s| if s.exists() { s.list().map(Some) } else { Ok(None) });
    match listed {
        Ok(Some(metas)) if !metas.is_empty() => {
            let rows: Vec<String> = metas.iter().map(|m| format!("{}{}", m.name, m.note.as_deref().map(|n| format!("  {n}")).unwrap_or_default())).collect();
            format!("{}\n{USE}", rows.join("\n"))
        }
        Ok(_) => format!("no secrets stored. {USE}"),
        Err(e) => format!("secrets unavailable: {e:#}"),
    }
}

pub fn valid_name(name: &str) -> Result<()> {
    let bad = |why: &str| Err(anyhow!("secret name '{name}' {why}, use lowercase letters, digits, hyphen, underscore, dot and slash for scoping like blitz/panel-key"));
    if name.is_empty() || name.len() > MAX_NAME {
        return bad("must be 1 to 128 characters");
    }
    if !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.' | b'/')) {
        return bad("has characters outside the allowed set");
    }
    if !name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit()) || name.ends_with('/') || name.contains("//") || name.contains("..") {
        return bad("is malformed");
    }
    Ok(())
}

pub fn valid_var(var: &str) -> Result<()> {
    let ok = var.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if ok { Ok(()) } else { bail!("'{var}' is not an environment variable name") }
}

/// The default store folder, refused when it would sit in the vault or a `.breadcrumb` folder, since those are git synced.
pub fn default_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os(DIR_ENV).filter(|v| !v.is_empty()) {
        Some(d) => crate::util::absolutize(Path::new(&d)),
        None => dirs::home_dir().context("cannot determine the home directory, set BREADCRUMB_SECRETS_DIR")?.join(".breadcrumb-secrets"),
    };
    let vault = crate::vault::resolve_vault_path(None).ok();
    outside_vault(&dir, vault.as_deref())?;
    Ok(dir)
}

pub fn outside_vault(dir: &Path, vault: Option<&Path>) -> Result<()> {
    let norm = |p: &Path| -> String {
        let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        p.to_string_lossy().replace('\\', "/").trim_start_matches("//?/").trim_end_matches('/').to_lowercase()
    };
    let d = norm(dir);
    if let Some(v) = vault {
        let v = norm(v);
        if d == v || d.starts_with(&format!("{v}/")) {
            bail!("the secret store folder {} is inside the vault, which is git synced, pick a folder outside it", dir.display());
        }
    }
    if d.split('/').any(|c| c == ".breadcrumb" || c == ".git") {
        bail!("the secret store folder {} is inside a .breadcrumb or .git folder, which are committed and pushed", dir.display());
    }
    Ok(())
}

pub struct Store {
    pub dir: PathBuf,
    /// The master key once `prime` has got it from a password or an unlock session.
    primed: std::sync::Mutex<Option<Zeroizing<Vec<u8>>>>,
}

impl Store {
    pub fn open_default() -> Result<Store> {
        Ok(Store::at(default_dir()?))
    }

    /// A store in `dir`, which the caller has kept out of the vault.
    pub fn at(dir: impl Into<PathBuf>) -> Store {
        Store { dir: dir.into(), primed: std::sync::Mutex::new(None) }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(STORE_FILE)
    }

    pub fn exists(&self) -> bool {
        self.path().is_file()
    }

    fn lock(&self) -> Result<crate::vault::LockGuard> {
        std::fs::create_dir_all(&self.dir).with_context(|| format!("creating {}", self.dir.display()))?;
        #[cfg(unix)]
        std::fs::set_permissions(&self.dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        crate::vault::lock_file(&self.dir.join("store.lock"), 10)
    }

    fn load(&self) -> Result<StoreFile> {
        let path = self.path();
        if !path.is_file() {
            bail!("no secret store yet, the owner makes one in their own terminal with `crumb secret init`");
        }
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let f: StoreFile = serde_json::from_str(&text).with_context(|| format!("{} is not a secret store", path.display()))?;
        if f.version != VERSION {
            bail!("{} is version {}, this build reads version {VERSION}", path.display(), f.version);
        }
        Ok(f)
    }

    fn save(&self, f: &StoreFile) -> Result<()> {
        write_private(&self.path(), serde_json::to_string_pretty(f)?.as_bytes())
    }

    pub fn init(&self, backend: Backend) -> Result<()> {
        let _lock = self.lock()?;
        if self.exists() {
            bail!("a secret store already exists at {}", self.path().display());
        }
        let mut key = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut key[..]).map_err(|e| anyhow!("no random numbers: {e}"))?;
        let block = wrap::protect(&self.dir, &key[..], backend)?;
        self.save(&StoreFile { version: VERSION, mode: "user".into(), key: block, entries: BTreeMap::new() })
    }

    fn create(&self, mode: &str, block: wrap::KeyBlock) -> Result<()> {
        self.save(&StoreFile { version: VERSION, mode: mode.into(), key: block, entries: BTreeMap::new() })
    }

    pub fn mode(&self) -> Result<String> {
        Ok(self.load()?.mode)
    }

    fn master(&self, f: &StoreFile) -> Result<Zeroizing<Vec<u8>>> {
        let key = match &f.key {
            wrap::KeyBlock::Password { .. } => self.primed.lock().unwrap().clone().or_else(|| self.session_key()).ok_or_else(|| anyhow!("the store is locked, the owner runs `crumb secret unlock` in their own terminal"))?,
            block => wrap::unprotect(&self.dir, block)?,
        };
        if key.len() != 32 {
            bail!("the master key is {} bytes, expected 32", key.len());
        }
        Ok(key)
    }

    /// Stores or replaces a value, true when the name is new. A missing note keeps the old one.
    pub fn set(&self, name: &str, value: &[u8], note: Option<&str>) -> Result<bool> {
        valid_name(name)?;
        let value = std::str::from_utf8(value).map_err(|_| anyhow!("a secret value must be UTF-8 text"))?;
        if value.is_empty() {
            bail!("a secret value cannot be empty");
        }
        if value.contains('\0') {
            bail!("a secret value cannot contain a NUL byte");
        }
        let _lock = self.lock()?;
        let mut f = self.load()?;
        let key = self.master(&f)?;
        let (nonce, ct) = seal(&key, name, value.as_bytes())?;
        let now = crate::util::fmt_time(&crate::util::now());
        let old = f.entries.get(name);
        let created = old.map_or_else(|| now.clone(), |e| e.created.clone());
        let note = note.map(str::to_string).or_else(|| old.and_then(|e| e.note.clone()));
        let is_new = old.is_none();
        f.entries.insert(name.to_string(), Entry { note, created, updated: now, nonce, ct });
        self.save(&f)?;
        Ok(is_new)
    }

    pub fn list(&self) -> Result<Vec<Meta>> {
        Ok(self.load()?.entries.into_iter().map(|(name, e)| Meta { name, note: e.note, created: e.created, updated: e.updated }).collect())
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut f = self.load()?;
        if f.entries.remove(name).is_none() {
            bail!("no secret named '{name}'");
        }
        self.save(&f)
    }

    pub(crate) fn get(&self, name: &str) -> Result<Zeroizing<String>> {
        let f = self.load()?;
        let key = self.master(&f)?;
        decrypt(&key, name, &f)
    }

    /// Prints a value, only to a person at a terminal.
    pub fn reveal(&self, name: &str, io: &dyn Io, out: &mut dyn Write) -> Result<()> {
        if io.agent_session() || !io.stdin_is_tty() || !io.stdout_is_tty() {
            bail!("reveal prints a value only to a person at a terminal, an agent or a pipe gets none, use `crumb secret run --env VAR={name} -- <command>` to give a command the value");
        }
        self.prime(io)?;
        let v = self.get(name)?;
        writeln!(out, "{}", *v)?;
        Ok(())
    }

    /// The value for `set`: typed twice without echo, or all of stdin when `from_stdin`.
    pub fn read_value(io: &dyn Io, from_stdin: bool) -> Result<Zeroizing<Vec<u8>>> {
        if from_stdin {
            let mut v = io.read_stdin()?;
            if v.ends_with(b"\n") {
                v.pop();
                if v.ends_with(b"\r") {
                    v.pop();
                }
            }
            return Ok(v);
        }
        if !io.stdin_is_tty() {
            bail!("set reads the value from a terminal, type it in your own terminal, or pipe it in with --stdin");
        }
        let a = io.hidden_line("value (hidden): ")?;
        let b = io.hidden_line("again: ")?;
        if *a != *b {
            bail!("the two entries differ, nothing was stored");
        }
        Ok(Zeroizing::new(a.as_bytes().to_vec()))
    }
}

fn decrypt(key: &[u8], name: &str, f: &StoreFile) -> Result<Zeroizing<String>> {
    let e = f.entries.get(name).ok_or_else(|| anyhow!("no secret named '{name}', `crumb secret list` shows the names"))?;
    let plain = open(key, name, e)?;
    String::from_utf8(plain.to_vec()).map(Zeroizing::new).map_err(|_| anyhow!("secret '{name}' is not UTF-8 text"))
}

fn seal(key: &[u8], name: &str, value: &[u8]) -> Result<(String, String)> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| anyhow!("bad master key length"))?;
    let mut nonce = [0u8; 24];
    getrandom::fill(&mut nonce).map_err(|e| anyhow!("no random numbers: {e}"))?;
    let ct = cipher.encrypt(XNonce::from_slice(&nonce), Payload { msg: value, aad: name.as_bytes() }).map_err(|_| anyhow!("encryption failed"))?;
    Ok((hex(&nonce), hex(&ct)))
}

fn open(key: &[u8], name: &str, e: &Entry) -> Result<Zeroizing<Vec<u8>>> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| anyhow!("bad master key length"))?;
    let nonce = unhex(&e.nonce)?;
    if nonce.len() != 24 {
        bail!("secret '{name}' has a malformed nonce");
    }
    let ct = unhex(&e.ct)?;
    cipher
        .decrypt(XNonce::from_slice(&nonce), Payload { msg: &ct, aad: name.as_bytes() })
        .map(Zeroizing::new)
        .map_err(|_| anyhow!("secret '{name}' does not decrypt, the store file was edited or the entry moved from another name"))
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(crate) fn unhex(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        bail!("malformed hex in the secret store");
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| anyhow!("malformed hex in the secret store"))).collect()
}

/// Writes `bytes` to `path` through a temp file and a rename, readable by the owner only where the OS has such a mode.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("no parent folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut rnd = [0u8; 6];
    getrandom::fill(&mut rnd).map_err(|e| anyhow!("no random numbers: {e}"))?;
    let tmp = dir.join(format!(".tmp-{}", hex(&rnd)));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
    let res = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = res.map_err(anyhow::Error::from).and_then(|_| std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}
