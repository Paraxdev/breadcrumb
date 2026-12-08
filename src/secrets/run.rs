//! `secret run`: start a command with secrets in its environment, its output filtered of them.

use super::{Store, mask};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use zeroize::Zeroizing;

#[derive(Default, Debug, Clone)]
pub struct RunSpec {
    /// (environment variable, secret name) pairs, the value goes in the variable.
    pub env: Vec<(String, String)>,
    /// (environment variable, secret name) pairs, the value goes in a temp file whose path is in the variable.
    pub files: Vec<(String, String)>,
}

impl RunSpec {
    /// `VAR=name` as given on the command line.
    pub fn parse_pair(s: &str) -> Result<(String, String)> {
        let (var, name) = s.split_once('=').ok_or_else(|| anyhow!("'{s}' should be VAR=name"))?;
        super::valid_var(var)?;
        super::valid_name(name)?;
        Ok((var.to_string(), name.to_string()))
    }
}

/// The temp files of a run, zeroed and removed when it ends, however it ends.
struct TempFiles {
    dir: Option<PathBuf>,
    files: Vec<PathBuf>,
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        for f in &self.files {
            if let Ok(meta) = std::fs::metadata(f)
                && let Ok(mut h) = std::fs::OpenOptions::new().write(true).open(f)
            {
                let _ = h.write_all(&vec![0u8; meta.len() as usize]);
            }
            let _ = std::fs::remove_file(f);
        }
        if let Some(d) = &self.dir {
            let _ = std::fs::remove_dir(d);
        }
    }
}

fn temp_file(files: &mut TempFiles, var: &str, value: &str) -> Result<PathBuf> {
    let dir = match &files.dir {
        Some(d) => d.clone(),
        None => {
            let mut rnd = [0u8; 8];
            getrandom::fill(&mut rnd).map_err(|e| anyhow!("no random numbers: {e}"))?;
            let d = std::env::temp_dir().join(format!("crumb-secret-{}", super::hex(&rnd)));
            std::fs::create_dir(&d).with_context(|| format!("creating {}", d.display()))?;
            #[cfg(unix)]
            std::fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
            files.dir = Some(d.clone());
            d
        }
    };
    let path = dir.join(var.to_lowercase());
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    files.files.push(path.clone());
    opts.open(&path).with_context(|| format!("creating {}", path.display()))?.write_all(value.as_bytes())?;
    Ok(path)
}

fn spawn(cmd: &[String], configure: impl Fn(&mut Command)) -> Result<std::process::Child> {
    let mut names = vec![cmd[0].clone()];
    // Note: on Windows a bare name like npm is npm.cmd, which Command does not look for by itself.
    if cfg!(windows) && std::path::Path::new(&cmd[0]).extension().is_none() {
        names.extend([format!("{}.cmd", cmd[0]), format!("{}.bat", cmd[0])]);
    }
    let mut last = None;
    for n in names {
        let mut c = Command::new(&n);
        c.args(&cmd[1..]).stdin(Stdio::inherit()).stdout(Stdio::piped()).stderr(Stdio::piped());
        configure(&mut c);
        match c.spawn() {
            Ok(child) => return Ok(child),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => last = Some(e),
            Err(e) => return Err(e).with_context(|| format!("starting {}", cmd[0])),
        }
    }
    Err(last.unwrap()).with_context(|| format!("starting {}", cmd[0]))
}

fn pump(mut from: impl Read, mut to: Box<dyn Write + Send>, mut m: mask::Masker) {
    let (mut buf, mut out) = ([0u8; 8192], Vec::new());
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        out.clear();
        m.feed(&buf[..n], &mut out);
        if to.write_all(&out).and_then(|_| to.flush()).is_err() {
            // The reader is gone, keep draining so the child is not blocked on a full pipe.
            while from.read(&mut buf).is_ok_and(|n| n > 0) {}
            return;
        }
    }
    out.clear();
    m.finish(&mut out);
    let _ = to.write_all(&out).and_then(|_| to.flush());
}

/// Runs `cmd` with the secrets of `spec` injected and returns its exit code.
pub fn run(store: &Store, spec: &RunSpec, cmd: &[String], out: Box<dyn Write + Send>, err: Box<dyn Write + Send>) -> Result<i32> {
    if cmd.is_empty() {
        bail!("secret run needs a command after --");
    }
    if spec.env.is_empty() && spec.files.is_empty() {
        bail!("secret run needs at least one --env VAR=name or --file VAR=name");
    }
    let mut vars: Vec<&str> = spec.env.iter().chain(&spec.files).map(|(v, _)| v.as_str()).collect();
    vars.sort_unstable();
    if let Some(w) = vars.windows(2).find(|w| w[0] == w[1]) {
        bail!("{} is given twice", w[0]);
    }
    let mut values: BTreeMap<&str, Zeroizing<String>> = BTreeMap::new();
    for (_, name) in spec.env.iter().chain(&spec.files) {
        super::valid_name(name)?;
        if !values.contains_key(name.as_str()) {
            values.insert(name, store.get(name)?);
        }
    }
    let mut temp = TempFiles { dir: None, files: vec![] };
    let mut env: Vec<(&str, Zeroizing<String>)> = vec![];
    for (var, name) in &spec.env {
        if values[name.as_str()].contains('\0') {
            bail!("secret '{name}' cannot go in an environment variable");
        }
        env.push((var, values[name.as_str()].clone()));
    }
    for (var, name) in &spec.files {
        let path = temp_file(&mut temp, var, &values[name.as_str()])?;
        env.push((var, Zeroizing::new(path.to_string_lossy().into_owned())));
    }
    let pats: Vec<Vec<u8>> = values.values().flat_map(|v| mask::variants(v)).collect();
    let mut child = spawn(cmd, |c| {
        for (k, v) in &env {
            c.env(k, v.as_str());
        }
    })?;
    let (so, se) = (child.stdout.take().context("no stdout pipe")?, child.stderr.take().context("no stderr pipe")?);
    let (m1, m2) = (mask::Masker::new(pats.clone()), mask::Masker::new(pats));
    let t1 = std::thread::spawn(move || pump(so, out, m1));
    let t2 = std::thread::spawn(move || pump(se, err, m2));
    let status = child.wait().context("waiting for the command")?;
    let _ = (t1.join(), t2.join());
    drop(temp);
    Ok(exit_code(status))
}

fn exit_code(s: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&s) {
        return 128 + sig;
    }
    s.code().unwrap_or(1)
}
