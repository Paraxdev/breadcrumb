//! `crumb wt`: git worktrees made with a warm build dir leased from a fixed pool, tracked per project, and cleaned
//! once their branch is merged. Records and slot leases live in `.local/worktrees.json`, written whole under
//! `.local/worktrees.lock`, since worktree and build dir paths belong to this machine.

use crate::project::normalize_path;
use crate::util::{atomic_write, now, path_str};
use crate::vault::{LockGuard, Vault, lock_file};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};

const LOCK_SECS: u64 = 10;
pub const STALE_DAYS: u64 = 14;
const DIGEST_NAMES: usize = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub project: String,
    pub name: String,
    pub path: String,
    pub branch: String,
    pub base: String,
    /// The base commit the branch started at, a tip still there means no work yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u32>,
    /// What CARGO_TARGET_DIR points at, the slot's dir or a fresh one, None once released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub machine: String,
    pub created: DateTime<Utc>,
}

/// Where a project's worktrees and build dirs go, from its settings.
#[derive(Clone, Debug, Serialize)]
pub struct Layout {
    pub project: String,
    pub repo: PathBuf,
    pub root: PathBuf,
    pub build_root: Option<String>,
    pub pool: u32,
    pub base: String,
}

impl Layout {
    pub fn slot_dir(&self, n: u32) -> Option<String> {
        self.build_root.as_ref().map(|b| format!("{b}pool-{n}"))
    }

    pub fn fresh_dir(&self, name: &str) -> Option<String> {
        self.build_root.as_ref().map(|b| format!("{b}{name}"))
    }

    fn is_slot(&self, dir: &str) -> bool {
        (1..=self.pool.max(64)).any(|n| self.slot_dir(n).is_some_and(|s| normalize_path(&s) == normalize_path(dir)))
    }

    /// A build dir gc may delete: strictly under the build root, not a pool slot, no `..`, and the root is more than a
    /// bare drive.
    pub fn deletable(&self, dir: &str) -> bool {
        let Some(b) = &self.build_root else { return false };
        let (b, d) = (normalize_path(b), normalize_path(dir));
        let b_trim = b.trim_end_matches('/');
        b_trim.contains('/') && !b_trim.ends_with(':') && d.len() > b.len() && d.starts_with(&b) && !d.split('/').any(|c| c == "..") && !self.is_slot(dir)
    }
}

fn file(root: &Path) -> PathBuf {
    root.join(".local").join("worktrees.json")
}

fn lock(root: &Path) -> Result<LockGuard> {
    let dir = root.join(".local");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    lock_file(&dir.join("worktrees.lock"), LOCK_SECS)
}

pub fn read(root: &Path) -> Result<Vec<Record>> {
    let p = file(root);
    match std::fs::read_to_string(&p) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("parsing {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

fn save(root: &Path, all: &[Record]) -> Result<()> {
    atomic_write(&file(root), serde_json::to_string_pretty(all)?.as_bytes())
}

fn same(a: &str, b: &str) -> bool {
    normalize_path(a) == normalize_path(b)
}

/// The main checkout of the project: the one holding `cwd` when it is this project's, else its first bound repo.
pub fn repo_of(v: &Vault, slug: &str, cwd: &Path) -> Result<PathBuf> {
    let dir = crate::workflow::target_dir(v, slug, None, cwd)?;
    let dir = crate::git::main_checkout(&dir).map_or(dir, |(_, main)| main);
    let top = crate::git::toplevel(&dir).with_context(|| format!("{} is not in a git repo, bind the project to its checkout", path_str(&dir)))?;
    let top = PathBuf::from(top);
    Ok(crate::git::main_checkout(&top).map_or(top, |(_, main)| main))
}

pub fn layout(v: &Vault, slug: &str, cwd: &Path) -> Result<Layout> {
    let repo = repo_of(v, slug, cwd)?;
    let cfg = crate::config::effective(v, Some(slug));
    let root = match cfg.worktree_root.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(r) => PathBuf::from(r.trim()),
        None => {
            let name = repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "repo".into());
            repo.with_file_name(format!("{name}-wt"))
        }
    };
    let base = match cfg.worktree_base.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => b.to_string(),
        None => crate::git::current_branch(&repo).unwrap_or_else(|| "main".into()),
    };
    let build_root = cfg.build_root.map(|b| b.trim().replace('\\', "/")).filter(|b| !b.is_empty());
    Ok(Layout { project: slug.to_string(), repo, root, build_root, pool: cfg.worktree_pool.min(64) as u32, base })
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 80 || name.starts_with('.') || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        bail!("a worktree name is letters, digits, '-', '_' or '.', at most 80, got '{name}'");
    }
    Ok(())
}

fn branch_exists(repo: &Path, b: &str) -> bool {
    crate::git::ok(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{b}")]).is_ok()
}

fn resolve(repo: &Path, rev: &str) -> Option<String> {
    crate::git::ok(repo, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")]).ok()
}

#[derive(Debug, Default)]
pub struct NewReq<'a> {
    pub name: &'a str,
    pub base: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub item: Option<&'a str>,
    pub fresh: bool,
}

#[derive(Debug, Serialize)]
pub struct Made {
    pub record: Record,
    /// The branch existed and was checked out rather than made.
    pub existing_branch: bool,
}

/// Picks the lowest free slot of the pool. A record whose worktree dir is gone gives its slot back, unless it is
/// young enough that `git worktree add` may still be making it.
fn free_slot(l: &Layout, all: &mut [Record]) -> Option<u32> {
    let settled = now() - chrono::Duration::minutes(10);
    for r in all.iter_mut() {
        if r.slot.is_some() && r.created < settled && !Path::new(&r.path).exists() {
            r.slot = None;
            r.build_dir = None;
        }
    }
    let held: HashSet<String> = all.iter().filter_map(|r| r.slot.and(r.build_dir.as_deref())).map(normalize_path).collect();
    (1..=l.pool).find(|n| l.slot_dir(*n).is_some_and(|d| !held.contains(&normalize_path(&d))))
}

fn busy_text(l: &Layout, all: &[Record]) -> String {
    let mut held: Vec<String> = all
        .iter()
        .filter(|r| r.slot.is_some() && r.build_dir.as_deref().is_some_and(|d| l.is_slot(d)))
        .map(|r| format!("pool-{} ({})", r.slot.unwrap_or(0), r.name))
        .collect();
    held.sort();
    held.join(", ")
}

pub fn new(v: &Vault, l: &Layout, r: NewReq) -> Result<Made> {
    let name = r.name.trim();
    check_name(name)?;
    let path = l.root.join(name);
    let path_s = path_str(&path);
    if path.exists() {
        bail!("{path_s} exists already, pick another name or `crumb wt list`");
    }
    let base = r.base.map(str::trim).filter(|b| !b.is_empty()).unwrap_or(&l.base).to_string();
    let branch = r.branch.map(str::trim).filter(|b| !b.is_empty()).unwrap_or(name).to_string();
    let existing = branch_exists(&l.repo, &branch);
    let start = resolve(&l.repo, &base);
    if !existing && start.is_none() {
        bail!("base '{base}' is no branch or commit in {}", path_str(&l.repo));
    }
    let item = match r.item {
        Some(id) => Some(v.get(id.trim())?.id),
        None => None,
    };
    let mut rec = Record {
        project: l.project.clone(),
        name: name.to_string(),
        path: path_s.clone(),
        branch: branch.clone(),
        base: base.clone(),
        start: if existing { None } else { start },
        slot: None,
        build_dir: None,
        item,
        session: crate::session::current().map(|s| crate::session::short(&s)),
        machine: crate::util::machine_name(),
        created: now(),
    };
    {
        let _g = lock(&v.root)?;
        let mut all = read(&v.root)?;
        if all.iter().any(|x| x.project == l.project && (x.name == name || same(&x.path, &path_s))) {
            bail!("{name} is recorded already, `crumb wt list` shows it");
        }
        if l.build_root.is_some() {
            let fresh = r.fresh || l.pool == 0;
            match if fresh { None } else { free_slot(l, &mut all) } {
                Some(n) => {
                    rec.slot = Some(n);
                    rec.build_dir = l.slot_dir(n);
                }
                None if fresh => rec.build_dir = l.fresh_dir(name),
                None => bail!(
                    "all {} build slots are busy: {}, `crumb wt release <name>` on a finished worktree frees one, or pass --fresh to build in {} (a full first build)",
                    l.pool,
                    busy_text(l, &all),
                    l.fresh_dir(name).unwrap_or_default()
                ),
            }
        }
        all.push(rec.clone());
        save(&v.root, &all)?;
    }
    let made = if existing {
        crate::git::ok(&l.repo, &["worktree", "add", &path_s, &branch])
    } else {
        crate::git::ok(&l.repo, &["worktree", "add", "-b", &branch, &path_s, &base])
    };
    if let Err(e) = made {
        let _g = lock(&v.root)?;
        let mut all = read(&v.root)?;
        all.retain(|x| !(x.project == l.project && x.name == name));
        save(&v.root, &all)?;
        return Err(e);
    }
    if let Some(d) = &rec.build_dir {
        let _ = std::fs::create_dir_all(d);
    }
    Ok(Made { record: rec, existing_branch: existing })
}

pub fn new_text(m: &Made, l: &Layout) -> String {
    let r = &m.record;
    let how = if m.existing_branch { format!("checked out existing branch {}", r.branch) } else { format!("on new branch {} from {}", r.branch, r.base) };
    let mut s = format!("created {} {how}", r.path);
    if let Some(i) = &r.item {
        write!(s, ", for item {i}").ok();
    }
    s.push('\n');
    match (&r.build_dir, r.slot) {
        (Some(d), Some(n)) => writeln!(s, "build slot pool-{n} of {}, warm, builds incrementally: CARGO_TARGET_DIR={d}", l.pool).ok(),
        (Some(d), None) => writeln!(s, "fresh build dir, the first build is a full one: CARGO_TARGET_DIR={d}").ok(),
        _ => writeln!(s, "no build dir leased, set build_root with `crumb config set build_root <prefix> -p {}`", l.project).ok(),
    };
    if let Some(d) = &r.build_dir {
        writeln!(s, "set it with `export CARGO_TARGET_DIR={d}` or `$env:CARGO_TARGET_DIR = '{d}'`, `crumb wt env {}` prints it again, `crumb wt release {}` frees the slot when done", r.name, r.name).ok();
    }
    s
}

pub fn find(v: &Vault, project: &str, name: &str) -> Result<Record> {
    read(&v.root)?
        .into_iter()
        .find(|r| r.project == project && (r.name == name || same(&r.path, name)))
        .with_context(|| format!("no worktree '{name}' recorded for {project}, `crumb wt list` shows them"))
}

/// The build dir of a recorded worktree, written for `shell`: sh, ps, cmd, or the bare path.
pub fn env_text(r: &Record, shell: Option<&str>) -> Result<String> {
    let d = r.build_dir.as_deref().with_context(|| format!("{} holds no build dir, its slot was released", r.name))?;
    Ok(match shell.unwrap_or("") {
        "" | "path" => d.to_string(),
        "sh" | "bash" => format!("export CARGO_TARGET_DIR='{d}'"),
        "ps" | "pwsh" | "powershell" => format!("$env:CARGO_TARGET_DIR = '{d}'"),
        "cmd" => format!("set CARGO_TARGET_DIR={d}"),
        other => bail!("shell is sh, ps or cmd, got '{other}'"),
    })
}

/// Frees the worktree's slot, the dir stays so the next worktree builds incrementally. Returns the dir it held.
pub fn release(v: &Vault, project: &str, name: &str) -> Result<String> {
    let _g = lock(&v.root)?;
    let mut all = read(&v.root)?;
    let r = all
        .iter_mut()
        .find(|r| r.project == project && (r.name == name || same(&r.path, name)))
        .with_context(|| format!("no worktree '{name}' recorded for {project}, `crumb wt list` shows them"))?;
    let d = r.build_dir.take().with_context(|| format!("{name} holds no build dir"))?;
    r.slot = None;
    save(&v.root, &all)?;
    Ok(d)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Missing,
    Merged,
    New,
    Pushed,
    Stale,
    Unmerged,
    Detached,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Missing => "missing",
            State::Merged => "merged",
            State::New => "new",
            State::Pushed => "pushed",
            State::Stale => "stale",
            State::Unmerged => "unmerged",
            State::Detached => "detached",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub branch: Option<String>,
    pub base: String,
    pub state: State,
    /// Unix seconds of the branch tip's commit.
    pub last_commit: Option<i64>,
    /// Breadcrumb made it, otherwise adopted from `git worktree list`.
    pub recorded: bool,
    pub slot: Option<u32>,
    pub build_dirs: Vec<String>,
    pub item: Option<String>,
    pub session: Option<String>,
}

struct GitWt {
    path: String,
    branch: Option<String>,
}

fn git_worktrees(repo: &Path) -> Result<Vec<GitWt>> {
    let text = crate::git::ok(repo, &["worktree", "list", "--porcelain"])?;
    let mut out = vec![];
    for block in text.split("\n\n") {
        let mut path = None;
        let mut branch = None;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(p.trim().replace('\\', "/"));
            } else if let Some(b) = line.strip_prefix("branch ") {
                branch = Some(b.trim().trim_start_matches("refs/heads/").to_string());
            }
        }
        if let Some(path) = path {
            out.push(GitWt { path, branch });
        }
    }
    Ok(out)
}

struct Tip {
    sha: String,
    time: i64,
    pushed: bool,
}

fn tips(repo: &Path) -> Result<HashMap<String, Tip>> {
    let text = crate::git::ok(repo, &["for-each-ref", "--format=%(refname)%00%(objectname)%00%(committerdate:unix)%00%(upstream)%00%(upstream:track)", "refs/heads"])?;
    let mut out = HashMap::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\0').collect();
        if f.len() < 5 {
            continue;
        }
        let pushed = !f[3].is_empty() && !f[4].contains("ahead") && !f[4].contains("gone");
        out.insert(f[0].trim_start_matches("refs/heads/").to_string(), Tip { sha: f[1].to_string(), time: f[2].parse().unwrap_or(0), pushed });
    }
    Ok(out)
}

/// The base ref to compare with, the local branch or else its origin copy.
fn base_ref(repo: &Path, base: &str) -> Option<String> {
    [base.to_string(), format!("origin/{base}")].into_iter().find(|r| resolve(repo, r).is_some())
}

fn merged_into(repo: &Path, base: &str) -> HashSet<String> {
    let Some(b) = base_ref(repo, base) else { return HashSet::new() };
    crate::git::ok(repo, &["for-each-ref", "--merged", &b, "--format=%(refname)", "refs/heads"])
        .map(|t| t.lines().map(|l| l.trim_start_matches("refs/heads/").to_string()).collect())
        .unwrap_or_default()
}

/// A branch whose reflog holds only its creation never got a commit, read from the file without spawning git.
fn never_committed(repo: &Path, branch: &str) -> bool {
    let p = repo.join(".git").join("logs").join("refs").join("heads").join(branch);
    std::fs::read_to_string(p).is_ok_and(|t| t.lines().filter(|l| !l.trim().is_empty()).count() == 1)
}

fn under(path: &str, root: &Path) -> bool {
    crate::project::path_has_prefix(&normalize_path(path), &normalize_path(&path_str(root))) && !same(path, &path_str(root))
}

/// Every worktree of the project: the recorded ones and those git lists under the worktree root.
pub fn entries(v: &Vault, l: &Layout, stale_days: u64) -> Result<Vec<Entry>> {
    let records: Vec<Record> = read(&v.root)?.into_iter().filter(|r| r.project == l.project).collect();
    let wts = git_worktrees(&l.repo)?;
    let tips = tips(&l.repo)?;
    let merged = merged_into(&l.repo, &l.base);
    let main = path_str(&l.repo);
    let mut out = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |path: &str, branch: Option<String>, rec: Option<&Record>| {
        if same(path, &main) || !seen.insert(normalize_path(path)) {
            return;
        }
        let base = rec.map_or(l.base.clone(), |r| r.base.clone());
        let tip = branch.as_deref().and_then(|b| tips.get(b));
        let state = if !Path::new(path).exists() {
            State::Missing
        } else if let Some(b) = branch.as_deref() {
            let in_base = if base == l.base { merged.contains(b) } else { merged_into(&l.repo, &base).contains(b) };
            let fresh = match rec.and_then(|r| r.start.as_deref()) {
                Some(s) => tip.is_some_and(|t| t.sha == s),
                None => in_base && never_committed(&l.repo, b),
            };
            if b == base || fresh {
                State::New
            } else if in_base {
                State::Merged
            } else if tip.is_some_and(|t| t.pushed) {
                State::Pushed
            } else if tip.is_some_and(|t| now().timestamp() - t.time >= stale_days as i64 * 86400) {
                State::Stale
            } else {
                State::Unmerged
            }
        } else {
            State::Detached
        };
        let name = rec.map_or_else(|| Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), |r| r.name.clone());
        let mut dirs: Vec<String> = rec.and_then(|r| r.build_dir.clone()).into_iter().collect();
        if let Some(f) = l.fresh_dir(&name)
            && Path::new(&f).is_dir()
            && !dirs.iter().any(|d| same(d, &f))
        {
            dirs.push(f);
        }
        out.push(Entry {
            name,
            path: path.to_string(),
            branch,
            base,
            state,
            last_commit: tip.map(|t| t.time),
            recorded: rec.is_some(),
            slot: rec.and_then(|r| r.slot),
            build_dirs: dirs,
            item: rec.and_then(|r| r.item.clone()),
            session: rec.and_then(|r| r.session.clone()),
        });
    };
    for r in &records {
        let git_branch = wts.iter().find(|w| same(&w.path, &r.path)).map_or(Some(r.branch.clone()), |w| w.branch.clone());
        push(&r.path, git_branch, Some(r));
    }
    for w in &wts {
        if under(&w.path, &l.root) {
            push(&w.path, w.branch.clone(), None);
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(out)
}

pub fn counts(es: &[Entry]) -> String {
    let order = [State::Merged, State::Unmerged, State::Pushed, State::Stale, State::New, State::Missing, State::Detached];
    order
        .iter()
        .filter_map(|s| {
            let n = es.iter().filter(|e| e.state == *s).count();
            (n > 0).then(|| format!("{n} {}", s.word()))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn list_text(es: &[Entry], l: &Layout) -> String {
    if es.is_empty() {
        return format!("no worktrees for {} under {}\n", l.project, path_str(&l.root));
    }
    let mut s = format!("{} worktrees for {} ({}), base {}\n", es.len(), l.project, counts(es), l.base);
    for e in es {
        let age = e.last_commit.and_then(|t| DateTime::from_timestamp(t, 0)).map(|t| format!(", {} ago", crate::util::short_age(&t))).unwrap_or_default();
        let slot = e.slot.map(|n| format!(", slot pool-{n}")).unwrap_or_default();
        let dir = if e.slot.is_none() && !e.build_dirs.is_empty() { format!(", build {}", e.build_dirs.join(" ")) } else { String::new() };
        let item = e.item.as_deref().map(|i| format!(", item {i}")).unwrap_or_default();
        let who = e.session.as_deref().map(|i| format!(", by {i}")).unwrap_or_default();
        let adopted = if e.recorded { "" } else { ", adopted" };
        writeln!(s, "  {:<9} {} [{}]{age}{slot}{dir}{item}{who}{adopted}", e.state.word(), e.name, e.branch.as_deref().unwrap_or("detached")).ok();
    }
    s
}

/// One line for the digest: the count by state and the merged ones ready to clean.
pub fn digest_line(v: &Vault, slug: &str, cwd: &Path) -> Option<String> {
    let cfg = crate::config::effective(v, Some(slug));
    let recorded = read(&v.root).ok()?.iter().any(|r| r.project == slug);
    if !recorded && cfg.worktree_root.is_none() && cfg.build_root.is_none() {
        return None;
    }
    let l = layout(v, slug, cwd).ok()?;
    let es = entries(v, &l, STALE_DAYS).ok()?;
    if es.is_empty() {
        return None;
    }
    let ready: Vec<&str> = es.iter().filter(|e| e.state == State::Merged).map(|e| e.name.as_str()).collect();
    let mut s = format!("Worktrees: {} ({})", es.len(), counts(&es));
    if !ready.is_empty() {
        let more = ready.len().saturating_sub(DIGEST_NAMES);
        let more = if more > 0 { format!(" +{more}") } else { String::new() };
        write!(s, ", merged and ready to clean: {}{more}, `crumb wt gc`", ready[..ready.len().min(DIGEST_NAMES)].join(", ")).ok();
    }
    s.push('\n');
    Some(s)
}

#[derive(Debug, Serialize)]
pub struct BuildDir {
    pub path: String,
    pub bytes: u64,
    /// A pool slot, released and kept rather than deleted.
    pub pool: bool,
    /// gc may delete it: under the build root and no pool slot.
    pub deletable: bool,
}

#[derive(Debug, Serialize)]
pub struct Cleaned {
    pub name: String,
    pub path: String,
    pub branch: Option<String>,
    pub build_dirs: Vec<BuildDir>,
    pub dirty: bool,
    /// What happened, or what would with --yes.
    pub outcome: String,
    pub removed: bool,
}

#[derive(Debug, Serialize)]
pub struct Gc {
    pub yes: bool,
    pub cleaned: Vec<Cleaned>,
    /// Bytes of deletable build dirs of worktrees that are not dirty.
    pub bytes: u64,
    /// Recorded worktrees whose dir is gone, their records and slots dropped with --yes.
    pub missing: Vec<String>,
}

/// A hardlinked file's (volume, file id, link count), None for a file with one link.
#[cfg(unix)]
fn link_id(e: &walkdir::DirEntry, m: &std::fs::Metadata) -> Option<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let _ = e;
    (m.nlink() > 1).then(|| (m.dev(), m.ino(), m.nlink()))
}

#[cfg(windows)]
fn link_id(e: &walkdir::DirEntry, _: &std::fs::Metadata) -> Option<(u64, u64, u64)> {
    let h = winapi_util::Handle::from_path_any(e.path()).ok()?;
    let i = winapi_util::file::information(&h).ok()?;
    (i.number_of_links() > 1).then(|| (i.volume_serial_number(), i.file_index(), i.number_of_links()))
}

#[cfg(not(any(unix, windows)))]
fn link_id(_: &walkdir::DirEntry, _: &std::fs::Metadata) -> Option<(u64, u64, u64)> {
    None
}

type Linked = Vec<((u64, u64, u64), u64)>;

fn dir_size(dir: &str) -> (u64, Linked) {
    let mut plain = 0;
    let mut linked = vec![];
    for e in walkdir::WalkDir::new(dir).into_iter().filter_map(|e| e.ok()).filter(|e| e.file_type().is_file()) {
        let Ok(m) = e.metadata() else { continue };
        match link_id(&e, &m) {
            Some(id) => linked.push((id, m.len())),
            None => plain += m.len(),
        }
    }
    (plain, linked)
}

/// Bytes each dir would free. Cargo hardlinks its outputs, so a hardlinked file counts once, in the dir where its
/// last link was seen, and only when every link is inside these dirs.
fn sizes(dirs: &[String]) -> HashMap<String, u64> {
    let chunks: Vec<&[String]> = dirs.chunks(dirs.len().div_ceil(8).max(1)).collect();
    let walked: Vec<(String, (u64, Linked))> = std::thread::scope(|sc| {
        let hs: Vec<_> = chunks.into_iter().map(|c| sc.spawn(move || c.iter().map(|d| (d.clone(), dir_size(d))).collect::<Vec<_>>())).collect();
        hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    let mut seen: HashMap<(u64, u64), u64> = HashMap::new();
    let mut out = HashMap::new();
    for (dir, (plain, linked)) in walked {
        let mut bytes = plain;
        for ((vol, id, links), len) in linked {
            let n = seen.entry((vol, id)).or_default();
            *n += 1;
            if *n == links {
                bytes += len;
            }
        }
        *out.entry(dir).or_default() += bytes;
    }
    out
}

fn is_dirty(path: &str) -> bool {
    crate::git::ok(Path::new(path), &["status", "--porcelain"]).map_or(true, |t| !t.trim().is_empty())
}

/// Worktrees whose branch is merged into the base, `older` keeps those with a commit in the last days. A dry run
/// unless `yes`: then `git worktree remove` (refusing a dirty one), `git branch -d`, the slot released and a fresh
/// build dir under the build root deleted.
pub fn gc(v: &Vault, l: &Layout, older: Option<u64>, yes: bool) -> Result<Gc> {
    let es = entries(v, l, STALE_DAYS)?;
    let cutoff = older.map(|d| now().timestamp() - d as i64 * 86400);
    let picked: Vec<&Entry> = es.iter().filter(|e| e.state == State::Merged && cutoff.is_none_or(|c| e.last_commit.is_some_and(|t| t <= c))).collect();
    let all_dirs: Vec<String> = picked.iter().flat_map(|e| e.build_dirs.iter().filter(|d| !l.is_slot(d)).cloned()).collect();
    let size = sizes(&all_dirs);
    let mut out = Gc { yes, cleaned: vec![], bytes: 0, missing: es.iter().filter(|e| e.state == State::Missing && e.recorded).map(|e| e.name.clone()).collect() };
    for e in picked {
        let dirty = is_dirty(&e.path);
        let build_dirs: Vec<BuildDir> = e
            .build_dirs
            .iter()
            .map(|d| BuildDir { path: d.clone(), bytes: size.get(d).copied().unwrap_or(0), pool: l.is_slot(d), deletable: l.deletable(d) })
            .collect();
        if !dirty {
            out.bytes += build_dirs.iter().filter(|d| d.deletable).map(|d| d.bytes).sum::<u64>();
        }
        let mut c = Cleaned { name: e.name.clone(), path: e.path.clone(), branch: e.branch.clone(), build_dirs, dirty, outcome: String::new(), removed: false };
        if dirty {
            c.outcome = "dirty, left alone".into();
        } else if !yes {
            c.outcome = "would remove".into();
        } else {
            clean_one(v, l, &mut c);
        }
        out.cleaned.push(c);
    }
    if yes && !out.missing.is_empty() {
        let _g = lock(&v.root)?;
        let mut all = read(&v.root)?;
        all.retain(|r| !(r.project == l.project && out.missing.contains(&r.name)));
        save(&v.root, &all)?;
    }
    Ok(out)
}

fn clean_one(v: &Vault, l: &Layout, c: &mut Cleaned) {
    if let Err(e) = crate::git::ok(&l.repo, &["worktree", "remove", &c.path]) {
        c.outcome = format!("kept, {}", crate::util::one_line(&e.to_string()));
        return;
    }
    c.removed = true;
    let mut notes = vec!["removed".to_string()];
    if let Some(b) = &c.branch {
        match crate::git::ok(&l.repo, &["branch", "-d", b]) {
            Ok(_) => notes.push(format!("branch {b} deleted")),
            Err(e) => notes.push(format!("branch {b} kept ({})", crate::util::one_line(&e.to_string()))),
        }
    }
    if let Ok(_g) = lock(&v.root)
        && let Ok(mut all) = read(&v.root)
    {
        all.retain(|r| !(r.project == l.project && same(&r.path, &c.path)));
        let held: Vec<String> = all.iter().filter_map(|r| r.build_dir.clone()).collect();
        let _ = save(&v.root, &all);
        for d in &mut c.build_dirs {
            if d.pool {
                notes.push(format!("slot {} released", d.path));
            } else if d.deletable && !held.iter().any(|h| same(h, &d.path)) {
                match std::fs::remove_dir_all(&d.path) {
                    Ok(()) => notes.push(format!("{} deleted", d.path)),
                    Err(e) => notes.push(format!("{} not deleted ({e})", d.path)),
                }
            } else {
                notes.push(format!("{} kept, not under the build root", d.path));
            }
        }
    }
    c.outcome = notes.join(", ");
}

pub fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

pub fn gc_text(g: &Gc, l: &Layout) -> String {
    let mut s = String::new();
    if g.cleaned.is_empty() {
        writeln!(s, "no worktree of {} is merged into {}", l.project, l.base).ok();
    }
    for c in &g.cleaned {
        let dirs: Vec<String> = c.build_dirs.iter().map(|d| format!("{} {}{}", d.path, gb(d.bytes), if d.pool { " (pool slot, kept)" } else if d.deletable { "" } else { " (kept, not under the build root)" })).collect();
        let dirs = if dirs.is_empty() { String::new() } else { format!(", build {}", dirs.join(", ")) };
        writeln!(s, "  {} [{}]{dirs}: {}", c.name, c.branch.as_deref().unwrap_or("detached"), c.outcome).ok();
    }
    let clean = g.cleaned.iter().filter(|c| !c.dirty).count();
    let dirty = g.cleaned.len() - clean;
    let dirty = if dirty > 0 { format!(", {dirty} dirty left alone") } else { String::new() };
    if g.yes {
        let removed = g.cleaned.iter().filter(|c| c.removed).count();
        writeln!(s, "removed {removed} of {} merged worktrees{dirty}, build dirs {}", g.cleaned.len(), gb(g.bytes)).ok();
    } else if !g.cleaned.is_empty() {
        writeln!(s, "dry run: {clean} merged worktrees into {} would go, freeing {} of build dirs{dirty}, `crumb wt gc --yes` removes them", l.base, gb(g.bytes)).ok();
    }
    if !g.missing.is_empty() {
        writeln!(s, "{} recorded worktrees are gone: {}{}", g.missing.len(), g.missing.join(", "), if g.yes { ", records dropped" } else { ", --yes drops their records" }).ok();
    }
    s
}
