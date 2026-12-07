mod common;

use breadcrumb::backlog::{self, MoveReq, ReleaseOpts};
use breadcrumb::vault::Vault;
use std::process::Command;

fn crumb(v: &Vault, args: &[&str]) -> (bool, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_crumb")).args(args).current_dir(&v.root).env("BREADCRUMB_HOME", &v.root).env_remove("CLAUDE_CODE_SESSION_ID").env_remove("BREADCRUMB_SESSION").output().unwrap();
    (o.status.success(), String::from_utf8_lossy(&o.stdout).to_string(), String::from_utf8_lossy(&o.stderr).to_string())
}

#[test]
fn release_by_assignee_frees_every_item_a_dead_session_holds_and_requeues_them() {
    let (_d, v) = common::vault();
    let a = common::add(&v, "First", "task", Some("app"), &[]);
    let b = common::add(&v, "Second", "task", Some("app"), &[]);
    let c = common::add(&v, "Kept", "task", Some("app"), &[]);
    backlog::claim(&v, &a.id, "dead-sess", false).unwrap();
    backlog::claim(&v, &b.id, "dead-sess", false).unwrap();
    backlog::claim(&v, &c.id, "alive", false).unwrap();
    let opts = ReleaseOpts { force: true, note: Some("Stopped after the parser, tests not run.".into()), ..Default::default() };
    let freed = backlog::release_held_by(&v, "dead-sess", "me", &opts).unwrap();
    assert_eq!(freed.len(), 2);
    for id in [&a.id, &b.id] {
        let n = v.get(id).unwrap();
        assert_eq!(backlog::state(&n), "queued");
        assert!(backlog::assignee(&n).is_none() && n.body.contains("Stopped after the parser"), "{}", n.body);
    }
    assert_eq!(backlog::assignee(&v.get(&c.id).unwrap()).as_deref(), Some("alive"));

    let r = backlog::release(&v, &c.id, "alive", &ReleaseOpts { keep_state: true, ..Default::default() }).unwrap().unwrap();
    assert!(!r.requeued && backlog::state(&r.note) == "in-progress", "keep_state leaves it in progress");
}

#[test]
fn agent_review_refuses_a_session_skipping_review_but_not_the_user() {
    let (_d, mut v) = common::vault();
    breadcrumb::config::set(&mut v, "review_by", "agent").unwrap();
    let a = common::add(&v, "Thing", "task", Some("app"), &[]);
    backlog::claim(&v, &a.id, "builder", false).unwrap();
    let e = backlog::move_item(&v, &a.id, MoveReq { state: "done".into(), by: Some("builder".into()), ..Default::default() }).unwrap_err().to_string();
    assert!(e.contains("closes through review") && e.contains(&format!("breadcrumb move {} review", a.id)), "{e}");
    let r = backlog::move_item(&v, &a.id, MoveReq { state: "done".into(), by_user: true, ..Default::default() }).unwrap();
    assert_eq!(r.to, "done");
}

#[test]
fn next_in_a_project_names_a_waiting_global_item_instead_of_claiming_it() {
    let (_d, v) = common::vault();
    common::add(&v, "App home", "note", Some("app"), &[]);
    common::add(&v, "Global chore", "task", None, &[("state", "queued")]);
    let (ok, out, err) = crumb(&v, &["next", "--claim", "--by", "me", "-p", "app"]);
    assert!(ok && out.contains("a global one waits") && out.contains("next --claim --global"), "{out}{err}");
    let (ok, out, err) = crumb(&v, &["next", "--claim", "--by", "me", "--global"]);
    assert!(ok && out.contains("Global chore"), "{out}{err}");
}

#[test]
fn a_done_item_on_an_unmerged_branch_is_counted_apart_and_keeps_its_handoff_open() {
    let (_d, v) = common::vault();
    let a = common::add(&v, "Branch work", "task", Some("app"), &[("state", "done")]);
    let mut n = v.get(&a.id).unwrap();
    breadcrumb::ops::edit_refs(&mut n, &["branch:feat/x".into()]).unwrap();
    v.write_note(&mut n).unwrap();
    assert!(backlog::done_on_branch(&v.get(&a.id).unwrap()));
    let (_, out, _) = crumb(&v, &["context", "-p", "app"]);
    assert!(out.contains("done 1 (1 on a branch, not merged)"), "{out}");
    n.set_field("shipped_in", serde_yaml::Value::String("abc1234".into()));
    v.write_note(&mut n).unwrap();
    assert!(!backlog::done_on_branch(&v.get(&a.id).unwrap()));
}

#[test]
fn a_global_handoff_that_names_the_project_reaches_its_digest_with_a_move_hint() {
    let (_d, v) = common::vault();
    common::add(&v, "App home", "note", Some("app"), &[]);
    let (ok, out, err) = crumb(&v, &["add", "-k", "handoff", "-t", "Relay state", "--global", "--body", "Work on app went halfway.\n\n## Next\nRun the app migration."]);
    assert!(ok, "{out}{err}");
    let (_, d, _) = crumb(&v, &["context", "-p", "app"]);
    assert!(d.contains("Relay state"), "{d}");
    assert!(d.contains("Run the app migration") || d.contains("--project app"), "{d}");
}

#[test]
fn append_names_the_writer_from_breadcrumb_session() {
    let (_d, v) = common::vault();
    let a = common::add(&v, "Thing", "task", Some("app"), &[]);
    let o = Command::new(env!("CARGO_BIN_EXE_crumb")).args(["append", &a.id, "Halfway there."]).env("BREADCRUMB_HOME", &v.root).env_remove("CLAUDE_CODE_SESSION_ID").env("BREADCRUMB_SESSION", "relay-7").output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && out.contains("relay-7"), "{out}");
    assert!(v.get(&a.id).unwrap().body.contains("relay-7"));
}

#[test]
fn a_done_item_whose_branch_git_shows_merged_no_longer_counts_as_on_a_branch() {
    let (d, v) = common::vault();
    let repo = d.path().join("app");
    std::fs::create_dir_all(&repo).unwrap();
    let g = |args: &[&str]| {
        let mut all = vec!["-c", "user.name=t", "-c", "user.email=t@example.com"];
        all.extend_from_slice(args);
        common::git(&repo, &all)
    };
    g(&["init", "-q", "-b", "main"]);
    g(&["commit", "-q", "--allow-empty", "-m", "base"]);
    for b in ["feat/kept", "feat/gone", "feat/open"] {
        g(&["checkout", "-q", "-b", b, "main"]);
        g(&["commit", "-q", "--allow-empty", "-m", b]);
    }
    g(&["checkout", "-q", "main"]);
    g(&["merge", "-q", "--no-ff", "feat/kept", "-m", "Merge branch 'feat/kept'"]);
    g(&["merge", "-q", "--no-ff", "feat/gone", "-m", "Merge branch 'feat/gone'"]);
    g(&["branch", "-q", "-D", "feat/gone"]);
    breadcrumb::ops::project_link(&v, "app", &repo, None).unwrap();
    for b in ["feat/kept", "feat/gone", "feat/open"] {
        let a = common::add(&v, &format!("Work on {b}"), "task", Some("app"), &[("state", "done")]);
        let mut n = v.get(&a.id).unwrap();
        breadcrumb::ops::edit_refs(&mut n, &[format!("branch:{b}")]).unwrap();
        v.write_note(&mut n).unwrap();
    }
    let (_, out, _) = crumb(&v, &["context", "-p", "app"]);
    assert!(out.contains("done 3 (1 on a branch, not merged)"), "a merged branch, kept or deleted, no longer counts: {out}");
}

#[test]
fn release_by_assignee_needs_force_while_a_claim_is_fresh() {
    let (_d, v) = common::vault();
    let a = common::add(&v, "First", "task", Some("app"), &[]);
    backlog::claim(&v, &a.id, "lane-a", false).unwrap();
    let (ok, out, err) = crumb(&v, &["release", "--assignee", "lane-a"]);
    assert!(!ok && err.contains("live or recent claim") && err.contains("--force"), "{out}{err}");
    assert_eq!(backlog::assignee(&v.get(&a.id).unwrap()).as_deref(), Some("lane-a"));
    let (ok, out, err) = crumb(&v, &["release", "--assignee", "lane-a", "--force"]);
    assert!(ok, "{out}{err}");
    assert!(backlog::assignee(&v.get(&a.id).unwrap()).is_none());
}

#[test]
fn next_skips_a_container_with_open_children_and_hands_out_the_child() {
    let (_d, v) = common::vault();
    let epic = common::add(&v, "Loader epic", "task", Some("app"), &[("state", "queued"), ("priority", "p0")]);
    let child = common::add(&v, "Loader step one", "task", Some("app"), &[("state", "queued"), ("priority", "p3"), ("parent", epic.id.as_str())]);
    let (ok, out, err) = crumb(&v, &["next", "-p", "app"]);
    assert!(ok && out.contains(&child.id) && !out.contains(&epic.id), "{out}{err}");
    let (ok, out, err) = crumb(&v, &["next", "--claim", "--by", "me", "-p", "app"]);
    assert!(ok && out.contains(&child.id), "{out}{err}");
    backlog::move_item(&v, &child.id, MoveReq { state: "done".into(), by_user: true, ..Default::default() }).unwrap();
    let (ok, out, err) = crumb(&v, &["next", "-p", "app"]);
    assert!(ok && out.contains(&epic.id), "once its children are closed the container is work again: {out}{err}");
}

#[test]
fn append_by_names_the_writer_in_the_stamp() {
    let (_d, v) = common::vault();
    let a = common::add(&v, "Notes", "note", Some("app"), &[]);
    let (ok, out, err) = crumb(&v, &["append", &a.id, "Found the cause.", "--by", "lane-a"]);
    assert!(ok && out.contains("as lane-a"), "{out}{err}");
    assert!(v.get(&a.id).unwrap().body.lines().any(|l| l.ends_with(" lane-a:")));
}
