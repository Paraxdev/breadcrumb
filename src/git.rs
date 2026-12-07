use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Runs git with stdin closed and output captured, so it can never read or corrupt the MCP stdio stream.
pub fn run(dir: &Path, args: &[&str]) -> Result<Output> {
    crate::util::hidden(&mut Command::new("git"))
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // Read-only commands like status must not grab index.lock while another process commits.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to run git, is it installed and on PATH?")
}

pub fn ok(dir: &Path, args: &[&str]) -> Result<String> {
    let out = run(dir, args)?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Cached per process, every mutating operation checks it.
pub fn available() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| crate::util::hidden(&mut Command::new("git")).arg("--version").stdin(Stdio::null()).output().map(|o| o.status.success()).unwrap_or(false))
}

/// A rebase, merge, cherry-pick or revert that git left unfinished in the repo at `dir`.
pub fn in_progress(dir: &Path) -> Option<&'static str> {
    let g = dir.join(".git");
    if g.join("rebase-merge").exists() || g.join("rebase-apply").exists() {
        Some("rebase")
    } else if g.join("MERGE_HEAD").exists() {
        Some("merge")
    } else if g.join("CHERRY_PICK_HEAD").exists() {
        Some("cherry-pick")
    } else if g.join("REVERT_HEAD").exists() {
        Some("revert")
    } else {
        None
    }
}

pub fn is_repo_root(dir: &Path) -> bool {
    dir.join(".git").exists()
}

pub fn toplevel(dir: &Path) -> Option<String> {
    let out = run(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    if out.status.success() { Some(String::from_utf8_lossy(&out.stdout).trim().to_string()) } else { None }
}

pub fn remote_urls(dir: &Path) -> Vec<String> {
    let Ok(out) = run(dir, &["config", "--get-regexp", r"^remote\..*\.url$"]) else {
        return vec![];
    };
    if !out.status.success() {
        return vec![];
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(_, u)| u.trim().to_string()))
        .filter(|u| !u.is_empty())
        .collect()
}

pub fn origin_url(dir: &Path) -> Option<String> {
    let out = run(dir, &["remote", "get-url", "origin"]).ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
    } else {
        None
    }
}

pub fn has_staged(dir: &Path) -> Result<bool> {
    let out = run(dir, &["diff", "--cached", "--quiet"])?;
    match out.status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => {
            // A repo without commits has no HEAD to diff against.
            let st = ok(dir, &["status", "--porcelain"])?;
            Ok(st.lines().any(|l| !l.starts_with("??") && !l.starts_with(' ')))
        }
    }
}

pub fn is_dirty(dir: &Path) -> bool {
    ok(dir, &["status", "--porcelain"]).map(|s| !s.trim().is_empty()).unwrap_or(false)
}

/// Commits what is staged. Falls back to a generic identity if the user has none configured.
pub fn commit(dir: &Path, msg: &str) -> Result<()> {
    let out = run(dir, &["commit", "-q", "-m", msg])?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    if err.contains("user.email") || err.contains("Please tell me who you are") || err.contains("user.name") {
        ok(dir, &["-c", "user.name=breadcrumb", "-c", "user.email=breadcrumb@localhost", "commit", "-q", "-m", msg])?;
        return Ok(());
    }
    bail!("git commit failed: {}", err.trim())
}

pub fn current_branch(dir: &Path) -> Option<String> {
    ok(dir, &["symbolic-ref", "--short", "HEAD"]).ok().filter(|s| !s.is_empty())
}

pub fn commit_count(dir: &Path) -> usize {
    ok(dir, &["rev-list", "--count", "HEAD"]).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

/// Remote URLs read straight from the repo config file around `dir`, without spawning git.
pub fn config_remote_urls(dir: &Path) -> Vec<String> {
    let Some(git_dir) = dir.ancestors().map(|d| d.join(".git")).find(|g| g.exists()) else {
        return vec![];
    };
    let mut git_dir = git_dir;
    if git_dir.is_file() {
        let Ok(text) = std::fs::read_to_string(&git_dir) else { return vec![] };
        let Some(target) = text.lines().find_map(|l| l.strip_prefix("gitdir:")) else { return vec![] };
        let base = git_dir.parent().map(Path::to_path_buf).unwrap_or_default();
        git_dir = base.join(target.trim());
    }
    if let Ok(common) = std::fs::read_to_string(git_dir.join("commondir")) {
        git_dir = git_dir.join(common.trim());
    }
    let Ok(cfg) = std::fs::read_to_string(git_dir.join("config")) else { return vec![] };
    let mut in_remote = false;
    let mut out = vec![];
    for line in cfg.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_remote = l.starts_with("[remote ");
        } else if in_remote
            && let Some((k, v)) = l.split_once('=')
            && k.trim().eq_ignore_ascii_case("url")
        {
            let v = v.trim().trim_matches('"');
            if !v.is_empty() {
                out.push(v.to_string());
            }
        }
    }
    out
}

/// For a `dir` inside a linked worktree: the worktree's top and the same place in the main checkout, read from the
/// `.git` file and the worktree's `commondir` without spawning git. A submodule or a worktree of a bare repo has no
/// main checkout and gives None.
pub fn main_checkout(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let top = dir.ancestors().find(|d| d.join(".git").exists())?;
    let dot = top.join(".git");
    if !dot.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let git_dir = top.join(text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim());
    let common = lexical(&git_dir.join(std::fs::read_to_string(git_dir.join("commondir")).ok()?.trim()));
    if common.file_name()? != ".git" {
        return None;
    }
    let main = common.parent()?;
    let rel = dir.strip_prefix(top).ok()?;
    Some((top.to_path_buf(), if rel.as_os_str().is_empty() { main.to_path_buf() } else { main.join(rel) }))
}

fn lexical(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::Normal(_))) => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Commits on HEAD that the remote tracking branch of origin does not have yet.
pub fn ahead_of_origin(dir: &Path) -> usize {
    let Some(branch) = current_branch(dir) else { return 0 };
    let range = format!("origin/{branch}..HEAD");
    match ok(dir, &["rev-list", "--count", &range]) {
        Ok(s) => s.trim().parse().unwrap_or(0),
        Err(_) => {
            if origin_url(dir).is_some() { commit_count(dir) } else { 0 }
        }
    }
}

/// Ends `child` and every process it started. A process git spawned (a launcher style git.exe starts the real one)
/// inherits our handles, the hook's stdout among them on Windows, and would keep the hook's reader waiting.
pub(crate) fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        // Note: std cannot start a child suspended, so a job object would be assigned only after a launcher may have
        // started the real git, taskkill walks the tree at kill time instead.
        let _ = crate::util::hidden(&mut Command::new("taskkill"))
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        // run_within puts git in a process group of its own, a negative pid signals the whole group.
        if let Ok(pid) = i32::try_from(child.id()) {
            unsafe {
                kill(-pid, SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Windows hands a child every inheritable handle, our stdout and stderr among them, and a process that outlives git
/// would keep the hook's reader waiting on them. std passes a child fresh copies for the stdio it asks for, so this
/// only stops the handing on to processes that never asked.
#[cfg(windows)]
pub(crate) fn keep_own_output() {
    use std::os::windows::io::AsRawHandle;
    unsafe extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for h in [std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()] {
        if !h.is_null() {
            unsafe {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Like `run` but killed after `limit`, with what it started, None on any failure, for callers that must never wait on git.
fn run_within(dir: &Path, args: &[&str], limit: std::time::Duration) -> Option<Vec<u8>> {
    use std::io::Read;
    #[cfg(windows)]
    keep_own_output();
    let mut cmd = Command::new("git");
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = crate::util::hidden(&mut cmd)
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    // Read on a thread, a full pipe would block git and turn every call into a timeout.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = vec![];
        let _ = tx.send(out.read_to_end(&mut buf).ok().map(|_| buf));
    });
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            // A process git left behind can hold the pipe open after git is gone, so the output gets the time left, not forever.
            Ok(Some(status)) => return rx.recv_timeout(limit.saturating_sub(start.elapsed()).max(std::time::Duration::from_millis(100))).ok().flatten().filter(|_| status.success()),
            Ok(None) if start.elapsed() < limit => std::thread::sleep(std::time::Duration::from_millis(5)),
            _ => {
                kill_tree(&mut child);
                return None;
            }
        }
    }
}

/// What makes git ignore `rel` in the checkout at `dir`, as `<file>:<line> <pattern>`. None when it is not ignored,
/// `dir` is no checkout or git is missing.
pub fn ignored_by(dir: &Path, rel: &str) -> Option<String> {
    let out = run(dir, &["check-ignore", "-v", rel]).ok().filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let left = text.split('\t').next()?.trim();
    // A Windows source starts with a drive colon, the line number is the first run of digits between colons.
    let b = left.as_bytes();
    let i = (0..b.len()).find(|&i| {
        let digits = b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
        b[i] == b':' && digits > 0 && b.get(i + 1 + digits) == Some(&b':')
    })?;
    let (line, pattern) = left[i + 1..].split_once(':')?;
    Some(format!("{}:{line} {pattern}", &left[..i]))
}

/// Branch names merged into the default branch (origin/HEAD, else main or master) of the checkout at `dir`: the
/// branches that point into it, local and remote with the remote's name taken off, and the branches its recent merge
/// commits name, which also covers a branch deleted after its merge. None when git is missing or too slow.
pub fn merged_branches(dir: &Path, limit: std::time::Duration) -> Option<std::collections::HashSet<String>> {
    let base = ["origin/HEAD", "main", "master"].into_iter().find(|b| resolve_commit(dir, b, limit).is_some())?;
    let refs = run_within(dir, &["for-each-ref", "--merged", base, "--format=%(refname)", "refs/heads", "refs/remotes"], limit)?;
    let mut out: std::collections::HashSet<String> = String::from_utf8_lossy(&refs)
        .lines()
        .filter_map(|r| r.strip_prefix("refs/heads/").map(str::to_string).or_else(|| r.strip_prefix("refs/remotes/").and_then(|r| r.split_once('/')).map(|(_, b)| b.to_string())))
        .filter(|b| b != "HEAD")
        .collect();
    let subjects = run_within(dir, &["log", "--merges", "-n", "500", "--format=%s", base], limit).unwrap_or_default();
    for s in String::from_utf8_lossy(&subjects).lines() {
        let named = if let Some(r) = s.strip_prefix("Merge branch '").or_else(|| s.strip_prefix("Merge remote-tracking branch '")) {
            r.split('\'').next().map(|b| b.split_once('/').filter(|_| s.contains("remote-tracking")).map_or(b, |(_, b)| b))
        } else if let Some(r) = s.strip_prefix("Merge pull request #") {
            r.split_once(" from ").and_then(|(_, b)| b.split_whitespace().next()).and_then(|b| b.split_once('/')).map(|(_, b)| b)
        } else {
            None
        };
        if let Some(b) = named.filter(|b| !b.is_empty()) {
            out.insert(b.to_string());
        }
    }
    Some(out)
}

/// Whether `rev` holds commit `sha`, false when it does not, either is unknown or git takes longer than `limit`.
pub fn is_ancestor(dir: &Path, sha: &str, rev: &str, limit: std::time::Duration) -> bool {
    run_within(dir, &["merge-base", "--is-ancestor", sha, rev], limit).is_some()
}

/// The full sha of the commit `rev` names in the checkout at `dir`, None when it names none or git takes longer than `limit`.
pub fn resolve_commit(dir: &Path, rev: &str, limit: std::time::Duration) -> Option<String> {
    let spec = format!("{rev}^{{commit}}");
    let out = run_within(dir, &["rev-parse", "--verify", "--quiet", &spec], limit)?;
    Some(String::from_utf8_lossy(&out).trim().to_string()).filter(|s| !s.is_empty())
}

/// Commit times (unix seconds) on HEAD of the checkout at `dir` since `since`, newest first, limited to `paths` when
/// given. None when git is missing, `dir` is no checkout, git fails or takes longer than `limit`.
pub fn commit_times(dir: &Path, since: chrono::DateTime<chrono::Utc>, paths: &[String], limit: std::time::Duration) -> Option<Vec<i64>> {
    let since = format!("--since={}", since.format("%Y-%m-%d %H:%M:%S +0000"));
    let mut args = vec!["log", "--format=%ct", since.as_str(), "HEAD"];
    if !paths.is_empty() {
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
    }
    let out = run_within(dir, &args, limit)?;
    Some(String::from_utf8_lossy(&out).lines().filter_map(|l| l.trim().parse().ok()).collect())
}

/// Like `commit_times` with each commit's short sha and subject, `(time, sha, subject)` newest first. `paths` are
/// pathspecs relative to `dir`.
pub fn commit_subjects(dir: &Path, since: chrono::DateTime<chrono::Utc>, paths: &[String], limit: std::time::Duration) -> Option<Vec<(i64, String, String)>> {
    let since = format!("--since={}", since.format("%Y-%m-%d %H:%M:%S +0000"));
    let mut args = vec!["log", "--format=%ct %h %s", since.as_str(), "HEAD"];
    if !paths.is_empty() {
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
    }
    let out = run_within(dir, &args, limit)?;
    let parse = |l: &str| {
        let mut it = l.splitn(3, ' ');
        Some((it.next()?.trim().parse().ok()?, it.next()?.to_string(), it.next().unwrap_or("").trim().to_string()))
    };
    Some(String::from_utf8_lossy(&out).lines().filter_map(parse).collect())
}
