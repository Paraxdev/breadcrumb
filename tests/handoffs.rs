mod common;

use breadcrumb::lifecycle::SUPERSEDES;
use breadcrumb::vault::Vault;
use std::process::Command;

const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";

fn crumb(v: &Vault, session: &str, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_crumb"))
        .args(args)
        .env("BREADCRUMB_HOME", &v.root)
        .env("BREADCRUMB_CLAUDE_DIR", v.root.join("no-claude"))
        .env("CLAUDE_CODE_SESSION_ID", session)
        .env("BREADCRUMB_SESSION", "")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn handoff(v: &Vault, session: &str, title: &str, extra: &[&str]) -> (String, String) {
    let mut args = vec!["add", "-k", "handoff", "-t", title, "-p", "app"];
    args.extend_from_slice(extra);
    let out = crumb(v, session, &args);
    (out.split_whitespace().nth(1).unwrap().to_string(), out)
}

fn superseded(v: &Vault, id: &str) -> Vec<String> {
    v.get(id).unwrap().links.iter().filter(|l| l.rel == SUPERSEDES).map(|l| l.to.clone()).collect()
}

fn digest(v: &Vault) -> String {
    breadcrumb::ops::context(v, Some("app"), 15).unwrap()
}

fn tick() {
    std::thread::sleep(std::time::Duration::from_millis(1100));
}

fn age(v: &Vault, id: &str, days: i64) {
    let mut n = v.get(id).unwrap();
    n.created = breadcrumb::util::now() - chrono::Duration::days(days);
    n.updated = n.created;
    v.write_note(&mut n).unwrap();
}

#[test]
fn another_sessions_handoff_stays_live_and_add_says_so() {
    let (_d, v) = common::vault();
    let (first, out) = handoff(&v, A, "Engine state", &[]);
    assert!(out.contains("superseded nothing, no other live handoff"), "{out}");
    tick();
    let (second, out) = handoff(&v, B, "UI state", &[]);
    assert!(superseded(&v, &second).is_empty());
    assert!(out.contains("superseded nothing, other live handoffs") && out.contains(&first) && out.contains("aaaaaaaa") && out.contains("Engine state"), "{out}");

    let d = digest(&v);
    assert!(d.contains(&format!("Latest handoff {} (", v.get(&second).unwrap().handle())), "{d}");
    assert!(d.contains("Other live handoffs:\n") && d.contains(&format!("{} aaaaaaaa ", v.get(&first).unwrap().handle())) && d.contains(": Engine state\n"), "{d}");
}

#[test]
fn the_same_session_replaces_its_own_and_prints_it() {
    let (_d, v) = common::vault();
    let (other, _) = handoff(&v, B, "Their state", &[]);
    tick();
    let (first, _) = handoff(&v, A, "My state", &[]);
    let (second, out) = handoff(&v, A, "My newer state", &[]);
    assert_eq!(superseded(&v, &second), vec![first.clone()]);
    assert!(out.contains("superseded ") && out.contains(&first) && !out.contains("superseded nothing"), "{out}");
    let d = digest(&v);
    assert!(!d.contains("My state") && d.contains(&other), "{d}");
}

#[test]
fn a_track_replaces_its_own_across_sessions_and_leaves_the_rest() {
    let (_d, v) = common::vault();
    let (plain, _) = handoff(&v, A, "Plain state", &[]);
    let (eng, _) = handoff(&v, A, "Engine state", &["--track", "Engine"]);
    assert!(superseded(&v, &eng).is_empty(), "a track does not replace the session's plain handoff");
    assert_eq!(v.get(&eng).unwrap().field("track").and_then(|x| x.as_str()), Some("engine"));
    let (ui, _) = handoff(&v, A, "UI state", &["--track", "ui"]);
    assert!(superseded(&v, &ui).is_empty());
    let (next, out) = handoff(&v, B, "Engine state two", &["--track", "engine"]);
    assert_eq!(superseded(&v, &next), vec![eng.clone()], "{out}");
    let (again, _) = handoff(&v, A, "Plain state two", &[]);
    assert_eq!(superseded(&v, &again), vec![plain]);
    assert!(digest(&v).contains("track ui"), "{}", digest(&v));
}

#[test]
fn supersedes_asks_for_another_sessions_by_id_or_slug() {
    let (_d, v) = common::vault();
    let (a, _) = handoff(&v, A, "Engine state of things", &[]);
    v.get(&a).unwrap();
    let (b, out) = handoff(&v, B, "Taking over", &["--supersedes", &a]);
    assert_eq!(superseded(&v, &b), vec![a.clone()], "{out}");
    assert!(out.contains(&format!("superseded {}", v.get(&a).unwrap().handle())), "{out}");

    let slug = v.get(&b).unwrap().slug().unwrap();
    let (c, _) = handoff(&v, A, "Taking it back", &["--supersedes", &slug]);
    assert_eq!(superseded(&v, &c), vec![b]);
}

#[test]
fn a_handoff_without_a_stamp_is_never_replaced_by_itself() {
    let (_d, v) = common::vault();
    let old = common::add(&v, "Legacy handoff", "handoff", Some("app"), &[]);
    let (mine, out) = handoff(&v, A, "New handoff", &[]);
    assert!(superseded(&v, &mine).is_empty() && out.contains(&old.id), "{out}");
    let next = common::add(&v, "Handoff outside a session", "handoff", Some("app"), &[]);
    assert!(next.links.is_empty());
}

#[test]
fn only_what_a_handoff_replaces_gets_unpinned() {
    let (_d, v) = common::vault();
    let (theirs, _) = handoff(&v, B, "Their state", &["--pin"]);
    let (mine, _) = handoff(&v, A, "My state", &["--pin"]);
    handoff(&v, A, "My newer state", &[]);
    assert!(v.get(&theirs).unwrap().pinned);
    assert!(!v.get(&mine).unwrap().pinned);
}

#[test]
fn old_others_leave_the_digest_unless_pinned_and_at_most_three_show() {
    let (_d, v) = common::vault();
    let stale = common::add(&v, "Stale legacy", "handoff", Some("app"), &[]);
    let kept = common::add(&v, "Pinned legacy", "handoff", Some("app"), &[]);
    breadcrumb::ops::update(&v, &kept.id, breadcrumb::ops::UpdateReq { pinned: Some(true), ..Default::default() }).unwrap();
    age(&v, &stale.id, 8);
    age(&v, &kept.id, 8);
    let newest = common::add(&v, "Newest", "handoff", Some("app"), &[]);
    let d = digest(&v);
    assert!(!d.contains(&stale.id) && d.contains(&kept.id) && d.contains(": Pinned legacy\n") && d.contains(&newest.id), "{d}");

    let mut recent = vec![];
    for i in 0..4 {
        let n = common::add(&v, &format!("Recent {i}"), "handoff", Some("app"), &[]);
        age(&v, &n.id, 6 - i);
        recent.push(n.id);
    }
    let d = digest(&v);
    let others: Vec<&str> = d.lines().skip_while(|l| *l != "Other live handoffs:").skip(1).take_while(|l| !l.starts_with("Recent")).collect();
    assert_eq!(others.iter().filter(|l| l.contains(": Recent ") || l.contains(": Pinned legacy")).count(), 3, "{d}");
    assert!(others.contains(&"+2 more"), "a count and no ids, they would push Recent out: {d}");
}

#[test]
fn the_newest_stays_in_full_however_old_it_is() {
    let (_d, v) = common::vault();
    let old = breadcrumb::ops::add(&v, breadcrumb::ops::AddReq { title: "Long ago".into(), kind: Some("handoff".into()), project: Some("app".into()), body: Some("Where we stopped".into()), ..Default::default() }).unwrap();
    age(&v, &old.id, 30);
    let d = digest(&v);
    assert!(d.contains("Latest handoff") && d.contains("Where we stopped"), "{d}");
}

#[test]
fn the_digest_fits_with_many_live_handoffs() {
    let (_d, v) = common::vault();
    for i in 0..20 {
        let n = common::add(&v, &format!("Standing rule number {i} with a title long enough to matter for the budget"), "decision", Some("app"), &[]);
        breadcrumb::ops::update(&v, &n.id, breadcrumb::ops::UpdateReq { pinned: Some(true), ..Default::default() }).unwrap();
    }
    let body: String = (0..200).map(|i| format!("- step {i} of a long handoff that goes on\n")).collect();
    for i in 0..6 {
        breadcrumb::ops::add(&v, breadcrumb::ops::AddReq { title: format!("Handoff {i} whose title is long enough to take up most of a whole digest line"), kind: Some("handoff".into()), project: Some("app".into()), body: Some(body.clone()), ..Default::default() }).unwrap();
    }
    let ctx = digest(&v);
    assert!(ctx.chars().count() <= breadcrumb::digest::DIGEST_BUDGET, "{} chars", ctx.chars().count());
}

#[test]
fn a_track_is_one_word() {
    let (_d, v) = common::vault();
    let out = Command::new(env!("CARGO_BIN_EXE_crumb")).args(["add", "-k", "handoff", "-t", "x", "--track", "two words"]).env("BREADCRUMB_HOME", &v.root).output().unwrap();
    assert!(!out.status.success());
}

#[test]
fn the_mcp_add_takes_track_and_supersedes() {
    let (d, v) = common::vault();
    let srv = breadcrumb::mcp::Server { vault_root: v.root.clone(), cwd: d.path().to_path_buf() };
    let call = |args: serde_json::Value| srv.call_tool("add", args.as_object().unwrap()).unwrap();
    breadcrumb::ops::project_link(&v, "app", d.path(), None).unwrap();
    let first = call(serde_json::json!({"title": "First", "kind": "handoff", "track": "engine"}));
    assert!(first.contains("superseded nothing"), "{first}");
    let second = call(serde_json::json!({"title": "Second", "kind": "handoff", "track": "engine"}));
    assert!(second.contains("superseded ") && second.contains("First"), "{second}");
    let n = v.load_notes().into_iter().find(|n| n.title == "Second").unwrap();
    let third = call(serde_json::json!({"title": "Third", "kind": "handoff", "supersedes": [n.id]}));
    assert!(third.contains("Second"), "{third}");
    let t = v.load_notes().into_iter().find(|n| n.title == "Third").unwrap();
    assert!(t.links.iter().any(|l| l.to == n.id && l.rel == SUPERSEDES));
}

const C: &str = "cccccccc-0000-4000-8000-000000000003";

#[test]
fn add_lists_the_others_with_their_marks_and_update_supersedes_retires_one_after_the_fact() {
    let (_d, v) = common::vault();
    let (old, _) = handoff(&v, A, "Engine state", &["--pin"]);
    tick();
    let (mid, _) = handoff(&v, B, "Engine follow up", &["--body", &format!("Continues {old}.")]);
    tick();
    let (new, out) = handoff(&v, C, "UI state", &[]);
    let (old_h, mid_h) = (v.get(&old).unwrap().handle(), v.get(&mid).unwrap().handle());
    assert!(out.contains(&format!("superseded nothing, other live handoffs, each with the command that retires it if this handoff replaces it:\n  {mid_h} bbbbbbbb ")), "{out}");
    assert!(out.contains(&format!(": Engine follow up\n    breadcrumb update {new} --supersedes {mid}\n  {old_h} aaaaaaaa ")), "{out}");
    assert!(out.trim_end().ends_with(&format!(": Engine state [covered by {mid_h}]\n    breadcrumb update {new} --supersedes {old}")), "{out}");

    let written = v.get(&new).unwrap().updated;
    tick();
    let out = crumb(&v, C, &["update", &new, "--supersedes", &old]);
    assert!(out.contains(&format!("\nsuperseded {old_h} aaaaaaaa ")), "{out}");
    assert_eq!(v.get(&new).unwrap().updated, written, "a link only update keeps updated, so the handoff's age holds");
    assert_eq!(superseded(&v, &new), vec![old.clone()]);
    assert!(!v.get(&old).unwrap().pinned);
    let d = digest(&v);
    assert!(!d.contains(": Engine state") && d.contains(&mid), "{d}");
    assert!(breadcrumb::ops::update(&v, &new, breadcrumb::ops::UpdateReq { supersedes: vec![new.clone()], ..Default::default() }).is_err());
}

#[test]
fn add_names_every_live_handoff_past_the_listed_ones_in_one_retire_command_and_a_mutual_supersede_is_refused() {
    let (_d, v) = common::vault();
    let mut ids = vec![];
    for t in ["one", "two", "three", "four", "five"] {
        ids.push(handoff(&v, A, &format!("State {t}"), &["--track", t]).0);
        tick();
    }
    let (new, out) = handoff(&v, A, "State six", &["--track", "six"]);
    let (h1, h2) = (v.get(&ids[0]).unwrap().handle(), v.get(&ids[1]).unwrap().handle());
    assert!(out.trim_end().ends_with(&format!("\n  +2 more: {h2}, {h1}\n    breadcrumb update {new} --supersedes {} --supersedes {}", ids[1], ids[0])), "{out}");
    for id in &ids[2..] {
        assert!(out.contains(&format!("\n    breadcrumb update {new} --supersedes {id}\n")), "{out}");
    }

    crumb(&v, A, &["update", &new, "--supersedes", &ids[1], "--supersedes", &ids[0]]);
    let err = breadcrumb::ops::update(&v, &ids[0], breadcrumb::ops::UpdateReq { supersedes: vec![new.clone()], ..Default::default() }).unwrap_err().to_string();
    assert_eq!(err, format!("{new} already supersedes {}, a note cannot supersede the one that replaced it", ids[0]));
}

#[test]
fn the_mcp_add_names_the_retire_call_and_update_takes_supersedes() {
    let (d, v) = common::vault();
    let srv = breadcrumb::mcp::Server { vault_root: v.root.clone(), cwd: d.path().to_path_buf() };
    let call = |tool: &str, args: serde_json::Value| srv.call_tool(tool, args.as_object().unwrap()).unwrap();
    breadcrumb::ops::project_link(&v, "app", d.path(), None).unwrap();
    call("add", serde_json::json!({"title": "First", "kind": "handoff", "track": "engine", "pinned": true}));
    let out = call("add", serde_json::json!({"title": "Second", "kind": "handoff", "track": "ui"}));
    let first = v.load_notes().into_iter().find(|n| n.title == "First").unwrap();
    let second = v.load_notes().into_iter().find(|n| n.title == "Second").unwrap();
    assert!(out.ends_with(&format!(": First\n    update {{\"id\": \"{}\", \"supersedes\": [\"{}\"]}}", second.id, first.id)), "{out}");
    let out = call("update", serde_json::json!({"id": second.id, "supersedes": [first.id]}));
    assert!(out.contains("\nsuperseded ") && out.contains("First"), "{out}");
    assert!(superseded(&v, &second.id) == vec![first.id.clone()] && !v.get(&first.id).unwrap().pinned);
}

#[test]
fn get_shows_a_long_handoffs_newest_updates_and_full_prints_the_whole_body() {
    let (d, v) = common::vault();
    let filler = "the build is green and the bench numbers are in the log. ".repeat(6);
    let (id, _) = handoff(&v, A, "Engine state", &["--body", &format!("Plan at the start, {filler}")]);
    for i in 1..=6 {
        crumb(&v, A, &["append", &id, &format!("Update {i}: {filler}")]);
    }
    let short = crumb(&v, A, &["get", &id]);
    assert!(short.contains(&format!("(3 older updates and the first text left out, `breadcrumb get {id} --full` (MCP full) prints the whole body)")), "{short}");
    assert!(short.contains("Update 4: ") && short.contains("Update 6: ") && !short.contains("Update 3: ") && !short.contains("Plan at the start"), "{short}");
    assert!(short.find("Update 4: ") < short.find("Update 6: "), "{short}");
    for whole in [crumb(&v, A, &["get", &id, "--full"]), crumb(&v, A, &["get", &id, "--json"]), crumb(&v, A, &["get", &id, "--body"])] {
        assert!(whole.contains("Plan at the start") && whole.contains("Update 1: ") && whole.contains("Update 6: "), "{whole}");
    }

    let srv = breadcrumb::mcp::Server { vault_root: v.root.clone(), cwd: d.path().to_path_buf() };
    let get = |args: serde_json::Value| srv.call_tool("get", args.as_object().unwrap()).unwrap();
    let short = get(serde_json::json!({"id": id}));
    assert!(short.contains("3 older updates") && !short.contains("Update 3: "), "{short}");
    assert!(get(serde_json::json!({"id": id, "full": true})).contains("Update 1: "));

    let (brief, _) = handoff(&v, A, "Short state", &["--body", "One line."]);
    for i in 1..=6 {
        crumb(&v, A, &["append", &brief, &format!("Update {i}.")]);
    }
    assert!(crumb(&v, A, &["get", &brief]).contains("Update 1."), "a short handoff prints whole");
}

#[test]
fn a_link_leaves_a_stale_handoff_stale() {
    let (_d, v) = common::vault();
    let (old, _) = handoff(&v, A, "Engine state", &[]);
    age(&v, &old, 30);
    let was = v.get(&old).unwrap().updated;
    let other = common::add(&v, "Engine notes", "note", Some("app"), &[]).id;
    breadcrumb::ops::link(&v, &old, &other, None, false).unwrap();
    assert_eq!(v.get(&old).unwrap().updated, was);
}

#[test]
fn the_same_session_keeps_its_older_handoff_live_while_it_names_open_items() {
    let (_d, v) = common::vault();
    let open = common::add(&v, "Release 43 crash", "bug", Some("app"), &[("state", "queued")]);
    let (release, _) = handoff(&v, A, "Dev release 43", &["--body", &format!("Still open: {}.", open.id)]);
    tick();
    let (playtest, out) = handoff(&v, A, "Hit assist playtest", &["--body", "Tuned the cone."]);
    assert!(superseded(&v, &playtest).is_empty(), "{out}");
    assert!(out.contains(&format!("kept {} live, it names open items {}", v.get(&release).unwrap().handle(), open.id)), "{out}");
    assert!(out.contains(&format!("breadcrumb update {playtest} --supersedes {release}")), "{out}");
    assert!(digest(&v).contains("Dev release 43"));

    tick();
    let (carried, out) = handoff(&v, A, "Release 43 again", &["--body", &format!("Carried over: {}.", open.id)]);
    assert!(superseded(&v, &carried).contains(&release), "{out}");
}

#[test]
fn an_older_handoff_whose_items_landed_or_that_the_new_one_names_is_replaced() {
    let (_d, v) = common::vault();
    let item = common::add(&v, "Release 43 crash", "bug", Some("app"), &[("state", "done")]);
    let (release, _) = handoff(&v, A, "Dev release 43", &["--body", &format!("Fixed {}.", item.id)]);
    tick();
    let (next, _) = handoff(&v, A, "Hit assist playtest", &[]);
    assert_eq!(superseded(&v, &next), vec![release]);

    let open = common::add(&v, "Cone too wide", "bug", Some("app"), &[("state", "queued")]);
    let (older, _) = handoff(&v, A, "Playtest two", &["--body", &format!("Open: {}.", open.id)]);
    tick();
    let (newer, _) = handoff(&v, A, "Playtest three", &["--body", &format!("Follows {older}.")]);
    assert!(superseded(&v, &newer).contains(&older));
}

#[test]
fn a_track_still_replaces_its_own_and_names_the_open_items_it_dropped() {
    let (_d, v) = common::vault();
    let open = common::add(&v, "Cone too wide", "bug", Some("app"), &[("state", "queued")]);
    let (first, _) = handoff(&v, A, "Aim state", &["--track", "aim", "--body", &format!("Open: {}.", open.id)]);
    tick();
    let (second, out) = handoff(&v, B, "Aim state two", &["--track", "aim"]);
    assert_eq!(superseded(&v, &second), vec![first]);
    assert!(out.contains(&format!("it named open items {} that this handoff does not", open.id)), "{out}");
}
