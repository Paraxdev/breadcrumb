mod common;

use breadcrumb::ops;
use breadcrumb::vault::Vault;
use breadcrumb::worktree::{self as wt, NewReq, State};
use std::fs;
use std::path::{Path, PathBuf};

struct Env {
    _d: tempfile::TempDir,
    v: Vault,
    repo: PathBuf,
    build: String,
}

fn commit(dir: &Path, file: &str, msg: &str) {
    fs::write(dir.join(file), msg).unwrap();
    common::git(dir, &["add", "-A"]);
    common::git(dir, &["commit", "-q", "-m", msg]);
}

fn setup(pool: u32) -> Env {
    let (d, v) = common::vault();
    let repo = d.path().join("app");
    fs::create_dir_all(&repo).unwrap();
    for args in [&["init", "-q", "-b", "dev"][..], &["config", "user.email", "t@example.com"], &["config", "user.name", "t"], &["config", "commit.gpgsign", "false"], &["config", "core.hooksPath", "no-hooks"]] {
        common::git(&repo, args);
    }
    commit(&repo, "a.txt", "init");
    ops::project_link(&v, "app", &repo, None).unwrap();
    let build = format!("{}/fxt-", breadcrumb::util::path_str(d.path()));
    breadcrumb::config::set_in(&v, "app", "build_root", &build).unwrap();
    breadcrumb::config::set_in(&v, "app", "worktree_pool", &pool.to_string()).unwrap();
    breadcrumb::config::set_in(&v, "app", "worktree_base", "dev").unwrap();
    Env { _d: d, v, repo, build }
}

impl Env {
    fn layout(&self) -> wt::Layout {
        wt::layout(&self.v, "app", &self.repo).unwrap()
    }

    fn new(&self, name: &str) -> anyhow::Result<wt::Made> {
        wt::new(&self.v, &self.layout(), NewReq { name, ..Default::default() })
    }

    fn state(&self, name: &str) -> State {
        wt::entries(&self.v, &self.layout(), wt::STALE_DAYS).unwrap().into_iter().find(|e| e.name == name).unwrap().state
    }
}

#[test]
fn new_makes_the_worktree_and_leases_a_slot() {
    let e = setup(2);
    let item = common::add(&e.v, "Fix the thing", "todo", Some("app"), &[]);
    let l = e.layout();
    assert!(l.root.ends_with("app-wt"), "{}", l.root.display());
    let m = wt::new(&e.v, &l, NewReq { name: "fix-a", item: Some(&item.id), ..Default::default() }).unwrap();
    let r = &m.record;
    assert!(Path::new(&r.path).join("a.txt").exists());
    assert_eq!((r.branch.as_str(), r.base.as_str(), r.slot), ("fix-a", "dev", Some(1)));
    assert_eq!(r.build_dir.as_deref(), Some(format!("{}pool-1", e.build).as_str()));
    assert_eq!(r.item.as_deref(), Some(item.id.as_str()));
    assert_eq!(common::git(Path::new(&r.path), &["branch", "--show-current"]), "fix-a");
    let text = wt::new_text(&m, &l);
    assert!(text.contains(&format!("CARGO_TARGET_DIR={}pool-1", e.build)), "{text}");
    let found = wt::find(&e.v, "app", "fix-a").unwrap();
    assert_eq!(wt::env_text(&found, Some("sh")).unwrap(), format!("export CARGO_TARGET_DIR='{}pool-1'", e.build));
    assert_eq!(wt::env_text(&found, None).unwrap(), format!("{}pool-1", e.build));
    assert_eq!(e.state("fix-a"), State::New);
    assert!(e.new("fix-a").is_err(), "a name in use is refused");
}

#[test]
fn a_slot_is_never_leased_twice_and_release_frees_it() {
    let e = setup(2);
    let a = e.new("a").unwrap().record;
    let b = e.new("b").unwrap().record;
    assert_eq!((a.slot, b.slot), (Some(1), Some(2)));
    let busy = e.new("c").unwrap_err().to_string();
    assert!(busy.contains("all 2 build slots are busy") && busy.contains("pool-1 (a)") && busy.contains("--fresh"), "{busy}");
    assert!(!e.layout().root.join("c").exists(), "nothing is made when no slot is free");

    let fresh = wt::new(&e.v, &e.layout(), NewReq { name: "c", fresh: true, ..Default::default() }).unwrap().record;
    assert_eq!((fresh.slot, fresh.build_dir.clone()), (None, Some(format!("{}c", e.build))));

    let freed = wt::release(&e.v, "app", "a").unwrap();
    assert_eq!(freed, format!("{}pool-1", e.build));
    assert!(Path::new(&freed).is_dir(), "release keeps the warm dir");
    assert!(wt::release(&e.v, "app", "a").is_err(), "nothing left to release");
    assert!(wt::env_text(&wt::find(&e.v, "app", "a").unwrap(), None).is_err());
    assert_eq!(e.new("d").unwrap().record.slot, Some(1), "the released slot goes to the next worktree");
}

#[test]
fn leases_from_threads_never_share_a_slot() {
    let e = setup(3);
    let l = e.layout();
    let slots: Vec<Option<u32>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..5).map(|i| {
            let (v, l) = (&e.v, &l);
            s.spawn(move || wt::new(v, l, NewReq { name: &format!("t{i}"), ..Default::default() }).ok().and_then(|m| m.record.slot))
        }).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut got: Vec<u32> = slots.into_iter().flatten().collect();
    got.sort();
    assert_eq!(got, vec![1, 2, 3], "three slots, each leased once");
}

#[test]
fn state_follows_git() {
    let e = setup(4);
    let merged = PathBuf::from(e.new("merged").unwrap().record.path);
    commit(&merged, "m.txt", "merged work");
    common::git(&e.repo, &["merge", "-q", "--no-ff", "merged", "-m", "merge"]);
    let open = PathBuf::from(e.new("open").unwrap().record.path);
    commit(&open, "o.txt", "open work");
    let gone = PathBuf::from(e.new("gone").unwrap().record.path);
    fs::remove_dir_all(&gone).unwrap();
    // A worktree made by hand is adopted from git worktree list.
    let hand = e.layout().root.join("hand");
    common::git(&e.repo, &["worktree", "add", "-q", "-b", "hand", &breadcrumb::util::path_str(&hand), "dev"]);
    commit(&hand, "h.txt", "hand work");
    common::git(&e.repo, &["merge", "-q", "--no-ff", "hand", "-m", "merge hand"]);

    assert_eq!(e.state("merged"), State::Merged);
    assert_eq!(e.state("open"), State::Unmerged);
    assert_eq!(e.state("gone"), State::Missing);
    assert_eq!(e.state("hand"), State::Merged);
    let es = wt::entries(&e.v, &e.layout(), 0).unwrap();
    assert!(es.iter().find(|x| x.name == "hand").is_some_and(|x| !x.recorded));
    assert_eq!(es.iter().find(|x| x.name == "open").unwrap().state, State::Stale, "stale after 0 days without a commit");
    let remote = e.repo.with_file_name("remote.git");
    common::git(e.repo.parent().unwrap(), &["init", "-q", "--bare", &breadcrumb::util::path_str(&remote)]);
    common::git(&e.repo, &["remote", "add", "origin", &breadcrumb::util::path_str(&remote)]);
    common::git(&open, &["push", "-q", "-u", "origin", "open"]);
    assert_eq!(e.state("open"), State::Pushed);
    commit(&open, "o2.txt", "more open work");
    assert_eq!(e.state("open"), State::Unmerged, "ahead of its upstream is not pushed");
    assert_eq!(e.new("next").unwrap().record.slot, Some(4), "a young record keeps its slot, it may still be in the making");
}

#[test]
fn gc_dry_runs_then_removes_merged_and_refuses_dirty_and_unmerged() {
    let e = setup(4);
    let merged = PathBuf::from(e.new("merged").unwrap().record.path);
    commit(&merged, "m.txt", "merged work");
    let dirty = PathBuf::from(e.new("dirty").unwrap().record.path);
    commit(&dirty, "d.txt", "dirty work");
    common::git(&e.repo, &["merge", "-q", "--no-ff", "merged", "-m", "merge"]);
    common::git(&e.repo, &["merge", "-q", "--no-ff", "dirty", "-m", "merge dirty"]);
    fs::write(dirty.join("scratch.txt"), "uncommitted").unwrap();
    let open = PathBuf::from(e.new("open").unwrap().record.path);
    commit(&open, "o.txt", "open work");
    // An adopted merged worktree with a fresh build dir under the build root.
    let hand = e.layout().root.join("hand");
    common::git(&e.repo, &["worktree", "add", "-q", "-b", "hand", &breadcrumb::util::path_str(&hand), "dev"]);
    commit(&hand, "h.txt", "hand work");
    common::git(&e.repo, &["merge", "-q", "--no-ff", "hand", "-m", "merge hand"]);
    let hand_build = format!("{}hand", e.build);
    fs::create_dir_all(format!("{hand_build}/debug")).unwrap();
    fs::write(format!("{hand_build}/debug/x.rlib"), vec![0u8; 5000]).unwrap();
    fs::create_dir_all(format!("{hand_build}/debug/deps")).unwrap();
    fs::hard_link(format!("{hand_build}/debug/x.rlib"), format!("{hand_build}/debug/deps/x.rlib")).unwrap();
    let outside = e.repo.join("kept.bin");
    fs::write(&outside, vec![0u8; 700]).unwrap();
    fs::hard_link(&outside, format!("{hand_build}/debug/kept.bin")).unwrap();

    let l = e.layout();
    let dry = wt::gc(&e.v, &l, None, false).unwrap();
    let names: Vec<&str> = dry.cleaned.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["dirty", "hand", "merged"], "only merged worktrees, open is left out");
    assert!(dry.cleaned.iter().find(|c| c.name == "dirty").unwrap().dirty);
    assert_eq!(dry.bytes, 5000, "a hardlinked file counts once, one with a link outside the build dirs frees nothing");
    let text = wt::gc_text(&dry, &l);
    assert!(text.contains("dry run: 2 merged worktrees") && text.contains("1 dirty left alone"), "{text}");
    assert!(merged.exists() && hand.exists() && Path::new(&hand_build).exists(), "a dry run touches nothing");

    let done = wt::gc(&e.v, &l, None, true).unwrap();
    assert!(!merged.exists() && !hand.exists(), "{}", wt::gc_text(&done, &l));
    assert!(dirty.exists() && open.exists());
    assert!(!Path::new(&hand_build).exists(), "a fresh build dir under the build root is deleted");
    assert!(Path::new(&format!("{}pool-1", e.build)).exists(), "a pool slot is kept");
    let branches = common::git(&e.repo, &["branch", "--format=%(refname:short)"]);
    assert!(!branches.lines().any(|b| b == "merged" || b == "hand") && branches.lines().any(|b| b == "dirty"), "{branches}");
    let left: Vec<String> = wt::read(&e.v.root).unwrap().into_iter().map(|r| r.name).collect();
    assert_eq!(left, ["dirty", "open"]);
    assert_eq!(e.new("again").unwrap().record.slot, Some(1), "the removed worktree's slot is free");

    let older = wt::gc(&e.v, &l, Some(30), false).unwrap();
    assert!(older.cleaned.is_empty(), "--older skips recent commits");
}

#[test]
fn deletable_stays_under_the_build_root() {
    let e = setup(2);
    let l = e.layout();
    assert!(l.deletable(&format!("{}x", e.build)));
    assert!(!l.deletable(&format!("{}pool-1", e.build)));
    assert!(!l.deletable(&format!("{}x/../../etc", e.build)));
    assert!(!l.deletable(&breadcrumb::util::path_str(&e.repo)));
    let bare = wt::Layout { build_root: Some("D:/".into()), ..l };
    assert!(!bare.deletable("D:/anything"));
}

#[test]
fn digest_counts_states_and_names_ones_to_clean() {
    let e = setup(2);
    let m = PathBuf::from(e.new("done").unwrap().record.path);
    commit(&m, "m.txt", "work");
    common::git(&e.repo, &["merge", "-q", "--no-ff", "done", "-m", "merge"]);
    e.new("fresh").unwrap();
    let line = wt::digest_line(&e.v, "app", &e.repo).unwrap();
    assert_eq!(line.trim_end(), "Worktrees: 2 (1 merged, 1 new), merged and ready to clean: done, `crumb wt gc`");
}
