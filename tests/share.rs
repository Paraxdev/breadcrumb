mod common;

use breadcrumb::note::Note;
use breadcrumb::ops;
use breadcrumb::share::{self, PushOpts};
use breadcrumb::vault::Vault;
use std::path::{Path, PathBuf};

fn repo(dir: &Path) -> PathBuf {
    let r = dir.join("repo");
    std::fs::create_dir_all(&r).unwrap();
    common::git(&r, &["init", "-q"]);
    common::git(&r, &["remote", "add", "origin", "https://github.com/example/shared.git"]);
    r
}

fn second_vault(dir: &Path) -> Vault {
    Vault::init(&dir.join("vault2"), None).unwrap().0
}

fn repo_files(r: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(r.join(".breadcrumb/notes")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    v.sort();
    v
}

fn repo_note(r: &Path, id: &str) -> (PathBuf, Note) {
    let name = repo_files(r).into_iter().find(|f| f.starts_with(id)).unwrap();
    let p = r.join(".breadcrumb/notes").join(&name);
    let n = Note::parse(&std::fs::read_to_string(&p).unwrap(), Some(&name)).unwrap();
    (p, n)
}

#[test]
fn init_pushes_shared_kinds_only_and_a_second_vault_pulls_them() {
    let (dir, v) = common::vault();
    let r = repo(dir.path());
    ops::project_link(&v, "shared", &r, Some("a shared repo")).unwrap();
    let task = common::add(&v, "Login times out", "task", Some("shared"), &[]);
    let dec = common::add(&v, "Use sqlite for the cache", "decision", Some("shared"), &[]);
    let fb = common::add(&v, "Keep replies short", "feedback", Some("shared"), &[]);
    let private = common::add(&v, "Scratch idea", "note", Some("shared"), &[("share", "false")]);
    let forced = common::add(&v, "Env of the CI box", "env", Some("shared"), &[("share", "true")]);
    let secret = common::add(&v, "Deploy key", "note", Some("shared"), &[("hint", "ghp_abcdefghijklmnopqrstuvwxyz0123456789")]);

    let rep = share::init(&v, None, Some(&r), "sync", &r).unwrap();
    assert!(rep.created);
    assert!(r.join(".breadcrumb/project.toml").is_file());
    assert!(r.join(".breadcrumb/README.md").is_file());
    let files = repo_files(&r).join(" ");
    for n in [&task, &dec, &forced] {
        assert!(files.contains(&n.id), "{} missing from {files}", n.title);
    }
    for n in [&fb, &private, &secret] {
        assert!(!files.contains(&n.id), "{} should stay in the vault", n.title);
    }
    assert!(rep.push.skipped.iter().any(|(id, why)| *id == secret.id && why.contains("GitHub token")));

    let v2 = second_vault(dir.path());
    let pulled = share::pull(&v2, &r, false).unwrap();
    assert!(pulled.bound);
    assert_eq!(pulled.project, "shared");
    assert_eq!(pulled.added.len(), 3);
    assert_eq!(v2.detect_project(&r).as_deref(), Some("shared"));
    assert_eq!(v2.get(&task.id).unwrap().title, "Login times out");
    assert_eq!(v2.get(&task.id).unwrap().project.as_deref(), Some("shared"));

    let again = share::pull(&v2, &r, false).unwrap();
    assert_eq!(again.changed(), 0);
    assert_eq!(again.unchanged, 3);
    let back = share::push(&v2, &r, &PushOpts::default()).unwrap();
    assert_eq!(back.changed(), 0, "{}", back.text());
}

#[test]
fn the_newer_copy_wins_both_ways() {
    let (dir, v) = common::vault();
    let r = repo(dir.path());
    ops::project_link(&v, "shared", &r, None).unwrap();
    let task = common::add(&v, "Login times out", "task", Some("shared"), &[]);
    share::init(&v, None, Some(&r), "sync", &r).unwrap();

    let v2 = second_vault(dir.path());
    share::pull(&v2, &r, false).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    ops::append(&v2, &task.id, "Reproduced on a fresh profile").unwrap();
    let pushed = share::push(&v2, &r, &PushOpts::default()).unwrap();
    assert_eq!(pushed.updated.len(), 1);
    assert!(repo_note(&r, &task.id).1.body.contains("fresh profile"));

    let stale = share::push(&v, &r, &PushOpts::default()).unwrap();
    assert_eq!(stale.updated.len(), 0);
    assert_eq!(stale.newer_there.len(), 1);
    assert!(repo_note(&r, &task.id).1.body.contains("fresh profile"), "an older vault copy must not overwrite the repo");

    let pulled = share::pull(&v, &r, false).unwrap();
    assert_eq!(pulled.updated.len(), 1);
    assert!(v.get(&task.id).unwrap().body.contains("fresh profile"));
}

#[test]
fn prune_removes_notes_no_longer_shared_and_status_changes_nothing() {
    let (dir, v) = common::vault();
    let r = repo(dir.path());
    ops::project_link(&v, "shared", &r, None).unwrap();
    let a = common::add(&v, "First task", "task", Some("shared"), &[]);
    let b = common::add(&v, "Second task", "task", Some("shared"), &[]);
    share::init(&v, None, Some(&r), "sync", &r).unwrap();
    assert_eq!(repo_files(&r).len(), 2);

    let path = v.get(&b.id).unwrap().path.unwrap();
    let text = std::fs::read_to_string(&path).unwrap().replacen("---\n", "---\nshare: false\n", 1);
    std::fs::write(&path, text).unwrap();
    let dry = share::push(&v, &r, &PushOpts { dry_run: true, prune: true, ..Default::default() }).unwrap();
    assert_eq!(dry.removed.len(), 1);
    assert_eq!(repo_files(&r).len(), 2);
    let done = share::push(&v, &r, &PushOpts { prune: true, ..Default::default() }).unwrap();
    assert_eq!(done.removed.len(), 1);
    let left = repo_files(&r);
    assert_eq!(left.len(), 1);
    assert!(left[0].starts_with(&a.id));
}

#[test]
fn find_repo_stops_at_the_git_root() {
    let (dir, v) = common::vault();
    let r = repo(dir.path());
    ops::project_link(&v, "shared", &r, None).unwrap();
    share::init(&v, None, Some(&r), "pull", &r).unwrap();
    let deep = r.join("src/a");
    std::fs::create_dir_all(&deep).unwrap();
    assert_eq!(share::find_repo(&deep).as_deref(), Some(r.as_path()));
    let nested = r.join("vendor/other");
    std::fs::create_dir_all(nested.join(".git")).unwrap();
    assert_eq!(share::find_repo(&nested), None);
    assert_eq!(share::load_manifest(&r).unwrap().auto, "pull");
}

#[test]
fn auto_pull_brings_notes_in_and_names_them_for_the_digest() {
    let (dir, v) = common::vault();
    let r = repo(dir.path());
    ops::project_link(&v, "shared", &r, None).unwrap();
    common::add(&v, "Login times out", "task", Some("shared"), &[]);
    share::init(&v, None, Some(&r), "sync", &r).unwrap();
    let v2 = second_vault(dir.path());
    let line = share::auto_pull(&v2.root, &r.join("src")).unwrap_or_default();
    assert!(line.contains("pulled 1 new"), "{line}");
    assert!(line.contains("bound this repo to project shared"), "{line}");
    assert_eq!(share::auto_pull(&v2.root, &r), None);
}

#[test]
fn secrets_are_recognised() {
    for s in [
        "token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "key sk-ant-abcdefghijklmnopqrstuvwxyz",
        "AKIAABCDEFGHIJKLMNOP",
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "password: hunter2hunter2",
        "postgres://app:s3cret@db.internal/app",
    ] {
        assert!(share::secret_in(s).is_some(), "{s}");
    }
    for s in ["the login token expires after 30s", "https://github.com/example/shared", "set password_min to 8"] {
        assert!(share::secret_in(s).is_none(), "{s}");
    }
}

fn committed_repo(dir: &Path, v: &Vault) -> PathBuf {
    let r = repo(dir);
    common::git(&r, &["config", "user.name", "tester"]);
    common::git(&r, &["config", "user.email", "tester@example.com"]);
    std::fs::write(r.join("app.txt"), "one\n").unwrap();
    common::git(&r, &["add", "app.txt"]);
    common::git(&r, &["commit", "-q", "-m", "start"]);
    ops::project_link(v, "shared", &r, None).unwrap();
    share::init(v, None, Some(&r), "sync", &r).unwrap();
    r
}

#[test]
fn commit_pushes_then_commits_only_the_shared_folder() {
    let (dir, v) = common::vault();
    let r = committed_repo(dir.path(), &v);
    let task = common::add(&v, "Login times out", "task", Some("shared"), &[]);
    std::fs::write(r.join("app.txt"), "two\n").unwrap();
    common::git(&r, &["add", "app.txt"]);

    let rep = share::commit_at(&v, None, &r).unwrap();
    assert!(rep.commit.is_some(), "{}", rep.text());
    assert!(rep.files.iter().any(|f| f.contains(&task.id)), "{:?}", rep.files);
    let last = common::git(&r, &["show", "--name-only", "--format=%s", "HEAD"]);
    assert!(last.starts_with(share::COMMIT_MSG), "{last}");
    assert!(last.lines().skip(1).filter(|l| !l.is_empty()).all(|l| l.starts_with(".breadcrumb/")), "{last}");
    assert_eq!(common::git(&r, &["diff", "--cached", "--name-only"]), "app.txt", "the staged code change stays staged");

    let again = share::commit_at(&v, None, &r).unwrap();
    assert!(again.commit.is_none());
    assert!(again.text().contains("nothing to commit"), "{}", again.text());
}

#[test]
fn a_worktree_gets_its_own_shared_folder_and_status_says_where_notes_wait() {
    let (dir, v) = common::vault();
    let r = committed_repo(dir.path(), &v);
    common::git(&r, &["add", ".breadcrumb"]);
    common::git(&r, &["commit", "-q", "-m", "share"]);
    let wt = dir.path().join("wt");
    common::git(&r, &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "lane"]);

    assert_eq!(share::find_repo(&wt.join("src")).as_deref(), Some(wt.as_path()));
    let task = common::add(&v, "Cache misses", "task", Some("shared"), &[]);
    share::push_at(&v, None, &r, &PushOpts::default()).unwrap();
    let pending = share::pending(&wt);
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(std::fs::canonicalize(&pending[0].0).unwrap(), std::fs::canonicalize(&r).unwrap());
    assert!(pending[0].1.iter().any(|f| f.contains(&task.id)));
    let text = share::pending_text(&wt);
    assert!(text.contains("uncommitted") && text.contains("breadcrumb share commit --repo"), "{text}");

    let rep = share::commit_at(&v, None, &wt.join("src")).unwrap();
    assert!(rep.commit.is_some());
    assert!(common::git(&wt, &["show", "--name-only", "--format=", "HEAD"]).contains(&task.id));
    assert_eq!(common::git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]), "lane");
    assert_eq!(share::pending(&wt).len(), 1, "the main checkout still waits, the worktree is clean");
}

fn branch_edit(r: &Path, id: &str, branch: &str, from: &str, mins: i64, f: impl Fn(&mut Note)) {
    common::git(r, &["checkout", "-q", "-b", branch, from]);
    let (p, mut n) = repo_note(r, id);
    n.updated += chrono::Duration::minutes(mins);
    f(&mut n);
    n.path = None;
    std::fs::write(&p, n.to_markdown()).unwrap();
    common::git(r, &["commit", "-qam", branch]);
}

fn two_edits(r: &Path, id: &str) {
    common::git(r, &["config", "user.name", "t"]);
    common::git(r, &["config", "user.email", "t@example.com"]);
    common::git(r, &["add", "-A"]);
    common::git(r, &["commit", "-qm", "base"]);
    common::git(r, &["branch", "base"]);
    branch_edit(r, id, "a", "base", 1, |n| {
        n.body = format!("{}\n\nFound the cause in the pool.\n\n## History\n\n- 2026-12-07T10:00Z: started (by a)\n", n.body.trim_end());
        n.tags.push("auth".into());
    });
    branch_edit(r, id, "b", "base", 2, |n| n.body = format!("{}\n\nRetry works around it.\n\n## History\n\n- 2026-12-07T09:00Z: queued (by b)\n", n.body.trim_end()));
}

fn merged_ok(r: &Path, id: &str) {
    let (p, n) = repo_note(r, id);
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(!text.contains("<<<<<<<") && n.tags.contains(&"auth".to_string()), "{text}");
    let (cause, retry, b, a) = (text.find("Found the cause").unwrap(), text.find("Retry works").unwrap(), text.find("queued (by b)").unwrap(), text.find("started (by a)").unwrap());
    assert!(retry < cause && b < a, "the newer side's text first, history by time: {text}");
}

#[test]
fn two_branches_that_changed_one_note_merge_by_field_through_the_driver() {
    let (dir, v) = common::vault();
    let r = repo(dir.path());
    ops::project_link(&v, "shared", &r, None).unwrap();
    let t = common::add(&v, "Login times out", "task", Some("shared"), &[]);
    share::init(&v, Some("shared"), Some(&r), "sync", &r).unwrap();
    assert!(std::fs::read_to_string(r.join(".breadcrumb/.gitattributes")).unwrap().lines().any(|l| l == share::MERGE_ATTR));
    assert!(common::git(&r, &["config", "--get", "merge.breadcrumb.driver"]).ends_with("share merge %O %A %B"));
    let exe = env!("CARGO_BIN_EXE_breadcrumb").replace('\\', "/");
    common::git(&r, &["config", "merge.breadcrumb.driver", &format!("\"{exe}\" share merge %O %A %B")]);
    two_edits(&r, &t.id);
    common::git(&r, &["merge", "-q", "--no-edit", "a"]);
    merged_ok(&r, &t.id);
}

#[test]
fn share_resolve_merges_a_note_a_merge_left_with_conflict_markers() {
    let (dir, v) = common::vault();
    let r = repo(dir.path());
    ops::project_link(&v, "shared", &r, None).unwrap();
    let t = common::add(&v, "Login times out", "task", Some("shared"), &[]);
    share::init(&v, Some("shared"), Some(&r), "sync", &r).unwrap();
    common::git(&r, &["config", "--remove-section", "merge.breadcrumb"]);
    two_edits(&r, &t.id);
    let e = breadcrumb::git::ok(&r, &["merge", "-q", "--no-edit", "a"]);
    assert!(e.is_err(), "a line merge conflicts");
    let pulled = share::pull(&v, &r, true).unwrap();
    assert!(pulled.skipped.iter().any(|(_, why)| why.contains("share resolve")), "{:?}", pulled.skipped);

    let res = share::resolve(&r).unwrap();
    assert_eq!(res.resolved.len(), 1, "{}", res.text());
    assert!(common::git(&r, &["diff", "--name-only", "--diff-filter=U"]).is_empty());
    merged_ok(&r, &t.id);
    assert!(common::git(&r, &["config", "--get", "merge.breadcrumb.driver"]).ends_with("share merge %O %A %B"), "resolve sets the driver up again");
}

#[test]
fn merge_texts_keeps_what_the_older_side_added_but_not_what_the_newer_side_removed() {
    let (_dir, v) = common::vault();
    let n = common::add(&v, "A note", "decision", Some("app"), &[]);
    let side = |mins: i64, body: &str| {
        let mut c = v.get(&n.id).unwrap();
        c.updated += chrono::Duration::minutes(mins);
        c.body = body.into();
        c.path = None;
        c.to_markdown()
    };
    let base = side(0, "One.\n\nTwo.\n");
    let older = side(1, "One.\n\nTwo.\n\nThree.\n");
    let newer = side(2, "One.\n");
    let m = share::merge_texts(Some(&base), &older, &newer).unwrap();
    let body = Note::parse(&m, None).unwrap().body;
    assert!(body.contains("One.") && body.contains("Three.") && !body.contains("Two."), "{body}");
    assert!(share::merge_texts(None, "not a note", &newer).is_none());
}

#[test]
fn a_clone_without_the_driver_config_gets_it_from_any_share_command_the_hook_or_doctor_fix_and_says_so() {
    let (dir, v) = common::vault();
    let r = repo(dir.path());
    ops::project_link(&v, "shared", &r, None).unwrap();
    common::add(&v, "Login times out", "task", Some("shared"), &[]);
    share::init(&v, Some("shared"), Some(&r), "off", &r).unwrap();
    let unset = || common::git(&r, &["config", "--remove-section", "merge.breadcrumb"]);
    let driver = || breadcrumb::git::ok(&r, &["config", "--get", "merge.breadcrumb.driver"]).ok();
    let crumb = |args: &[&str]| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_crumb")).args(args).current_dir(&r).env("BREADCRUMB_HOME", &v.root).env_remove("CLAUDE_CODE_SESSION_ID").env_remove("BREADCRUMB_SESSION").output().unwrap();
        (String::from_utf8_lossy(&o.stdout).to_string(), String::from_utf8_lossy(&o.stderr).to_string())
    };

    for args in [&["share", "status"][..], &["share", "commit"], &["share", "pull", "--dry-run"]] {
        unset();
        let (_, err) = crumb(args);
        assert!(err.contains(share::DRIVER_SET), "{args:?}: {err}");
        assert!(driver().is_some_and(|d| d.ends_with("share merge %O %A %B")), "{args:?}");
        let (_, err) = crumb(args);
        assert!(!err.contains(share::DRIVER_SET), "only when it set it: {err}");
    }

    unset();
    let line = share::auto_pull(&v.root, &r).unwrap_or_default();
    assert!(line.contains(share::DRIVER_SET), "the hook sets it even with auto = off: {line}");
    assert!(driver().is_some());

    unset();
    let (out, _) = crumb(&["doctor"]);
    assert!(out.contains("merge.breadcrumb.driver is not set"), "{out}");
    let (out, _) = crumb(&["doctor", "--fix"]);
    assert!(out.contains("would set git config merge.breadcrumb.driver") && driver().is_none(), "{out}");
    let (out, _) = crumb(&["doctor", "--fix", "--yes"]);
    assert!(out.contains(share::DRIVER_SET) && driver().is_some(), "{out}");
    let (out, _) = crumb(&["doctor"]);
    assert!(!out.contains("merge.breadcrumb.driver"), "{out}");
}
