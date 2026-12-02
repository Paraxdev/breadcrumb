mod common;

use breadcrumb::backlog::{self, BoardFilter, Index, MoveReq, QueuePos};
use breadcrumb::ops::{self, Scope};
use serde_yaml::Value;

fn mv(v: &breadcrumb::vault::Vault, id: &str, state: &str, by: Option<&str>) -> backlog::MoveResult {
    backlog::move_item(v, id, MoveReq { state: state.into(), by: by.map(Into::into), ..Default::default() }).unwrap()
}

fn fresh(v: &breadcrumb::vault::Vault, id: &str) -> breadcrumb::note::Note {
    v.get(id).unwrap()
}

#[test]
fn blocked_computation() {
    let (_d, v) = common::vault();
    let a = common::add(&v, "A", "task", None, &[]);
    let b = common::add(&v, "B", "task", None, &[]);
    let c = common::add(&v, "C", "task", None, &[]);
    ops::link(&v, &a.id, &b.id, Some("depends-on"), false).unwrap();
    let blocked = |id: &str| {
        let all = v.load_notes();
        let idx = Index::new(&all);
        idx.is_blocked(all.iter().find(|n| n.id == id).unwrap())
    };
    assert!(blocked(&a.id));
    assert!(!blocked(&b.id));
    mv(&v, &b.id, "done", None);
    assert!(!blocked(&a.id), "a done dependency no longer blocks");
    ops::link(&v, &c.id, &a.id, Some("blocks"), false).unwrap();
    assert!(blocked(&a.id), "target of an open blocks link is blocked");
    backlog::move_item(&v, &c.id, MoveReq { state: "rejected".into(), resolution: Some("not needed".into()), ..Default::default() }).unwrap();
    assert!(!blocked(&a.id));
    ops::link(&v, &a.id, &c.id, Some("relates"), false).unwrap();
    assert!(!blocked(&a.id), "other rels never block");
}

#[test]
fn next_ordering_skips_blocked_and_claims() {
    let (_d, v) = common::vault();
    let low = common::add(&v, "low prio", "task", Some("app"), &[("priority", "p3")]);
    let first = common::add(&v, "p1 first", "feature", Some("app"), &[("priority", "p1")]);
    let second = common::add(&v, "p1 second", "bug", Some("app"), &[("priority", "p1")]);
    let urgent_blocked = common::add(&v, "p0 blocked", "task", Some("app"), &[("priority", "p0")]);
    let blocker = common::add(&v, "blocker", "task", Some("app"), &[("priority", "p3")]);
    ops::link(&v, &urgent_blocked.id, &blocker.id, Some("depends-on"), false).unwrap();
    for n in [&low, &second, &first, &urgent_blocked] {
        backlog::queue(&v, &n.id, QueuePos::End, None).unwrap();
    }
    backlog::queue(&v, &first.id, QueuePos::Top, None).unwrap();
    let scope = Scope::Project { slug: "app".into(), with_global: false };
    let pick = |claim: Option<&str>| backlog::next(&v, &scope, None, claim).unwrap().map(|n| n.id);
    assert_eq!(pick(None), Some(first.id.clone()), "highest priority, lowest rank, not blocked");
    assert_eq!(pick(Some("agent-1")), Some(first.id.clone()));
    let claimed = fresh(&v, &first.id);
    assert_eq!(backlog::state(&claimed), "in-progress");
    assert_eq!(backlog::assignee(&claimed).as_deref(), Some("agent-1"));
    assert!(claimed.body.contains("state queued -> in-progress (by agent-1)"));
    assert_eq!(pick(Some("agent-2")), Some(second.id.clone()));
    assert_eq!(pick(None), Some(low.id.clone()), "blocked p0 is skipped");
    mv(&v, &blocker.id, "done", None);
    assert_eq!(pick(None), Some(urgent_blocked.id.clone()));
    assert_eq!(backlog::next(&v, &Scope::Global, None, None).unwrap().map(|n| n.id), None);
}

#[test]
fn queue_positions() {
    let (_d, v) = common::vault();
    let ids: Vec<String> = (0..3).map(|i| common::add(&v, &format!("t{i}"), "task", None, &[]).id).collect();
    for id in &ids {
        backlog::queue(&v, id, QueuePos::End, None).unwrap();
    }
    let x = common::add(&v, "x", "task", None, &[]);
    backlog::queue(&v, &x.id, QueuePos::After(ids[0].clone()), None).unwrap();
    let rank = |id: &str| backlog::rank(&fresh(&v, id)).unwrap();
    assert!(rank(&ids[0]) < rank(&x.id) && rank(&x.id) < rank(&ids[1]));
    backlog::queue(&v, &ids[2], QueuePos::Top, None).unwrap();
    assert!(rank(&ids[2]) < rank(&ids[0]));
    let cols = backlog::board(&v, &Scope::Global, &BoardFilter::default()).unwrap();
    let queued: Vec<&str> = cols.iter().find(|c| c.state == "queued").unwrap().items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(queued, vec![ids[2].as_str(), ids[0].as_str(), x.id.as_str(), ids[1].as_str()]);
}

#[test]
fn move_records_history_and_acceptance() {
    let (_d, v) = common::vault();
    let f = common::add(&v, "Feature", "feature", Some("web"), &[("acceptance", "[works, '[x] documented', fast]")]);
    assert_eq!(backlog::state(&f), "backlog");
    mv(&v, &f.id, "in-progress", Some("claude"));
    ops::append(&v, &f.id, "progress note").unwrap();
    let r = backlog::move_item(&v, &f.id, MoveReq { state: "done".into(), shipped_in: Some("v1.2".into()), by: Some("claude".into()), ..Default::default() }).unwrap();
    assert_eq!(r.unmet, vec!["works", "fast"]);
    let n = fresh(&v, &f.id);
    assert_eq!(n.field("shipped_in"), Some(&Value::String("v1.2".into())));
    let body = &n.body;
    let hist = body.find("## History").unwrap();
    assert!(body.find("progress note").unwrap() < hist, "appended text stays above history: {body}");
    let lines: Vec<&str> = body[hist..].lines().filter(|l| l.starts_with("- ")).collect();
    assert_eq!(lines.len(), 2, "{body}");
    assert!(lines[0].ends_with("state backlog -> in-progress (by claude)"));
    assert!(lines[1].ends_with("state in-progress -> done (by claude)"));
    assert!(lines[0].len() > 20 && lines[0][2..].starts_with("20") && lines[0].contains("Z: state"));

    let e = backlog::move_item(&v, &f.id, MoveReq { state: "rejected".into(), ..Default::default() });
    assert!(e.unwrap_err().to_string().contains("resolution"));
    assert!(backlog::move_item(&v, &f.id, MoveReq { state: "bogus".into(), ..Default::default() }).is_err());

    ops::update(&v, &f.id, ops::UpdateReq { fields: vec![("state".into(), ops::FieldInput::Raw("review".into()))], by: Some("web".into()), ..Default::default() }).unwrap();
    assert!(fresh(&v, &f.id).body.ends_with("state done -> review (by web)"), "update also records state changes");
    let note = common::add(&v, "plain", "note", None, &[]);
    assert!(backlog::move_item(&v, &note.id, MoveReq { state: "done".into(), ..Default::default() }).is_err());
}

#[test]
fn deps_and_tree_are_cycle_safe() {
    let (_d, v) = common::vault();
    let a = common::add(&v, "A", "task", None, &[]);
    let b = common::add(&v, "B", "task", None, &[]);
    let c = common::add(&v, "C", "task", None, &[]);
    ops::link(&v, &a.id, &b.id, Some("depends-on"), false).unwrap();
    ops::link(&v, &b.id, &c.id, Some("depends-on"), false).unwrap();
    ops::link(&v, &c.id, &a.id, Some("depends-on"), false).unwrap();
    let d = backlog::deps(&v, &a.id).unwrap();
    let by: Vec<(&str, usize)> = d.blocked_by.iter().map(|e| (e.id.as_str(), e.depth)).collect();
    assert_eq!(by, vec![(b.id.as_str(), 1), (c.id.as_str(), 2)]);
    assert_eq!(d.blocks.len(), 2);
    assert!(d.blocked);

    ops::update(&v, &a.id, ops::UpdateReq { fields: vec![("parent".into(), ops::FieldInput::Raw(b.id.clone()))], ..Default::default() }).unwrap();
    ops::update(&v, &b.id, ops::UpdateReq { fields: vec![("parent".into(), ops::FieldInput::Raw(a.id.clone()))], ..Default::default() }).unwrap();
    let t = backlog::tree(&v, &a.id).unwrap();
    assert!(t.contains("cycle"), "{t}");
    assert!(t.lines().count() < 10);
}

#[test]
fn tree_progress_promote_and_context() {
    let (_d, v) = common::vault();
    let epic = common::add(&v, "Epic", "epic", Some("app"), &[]);
    let f1 = common::add(&v, "F1", "feature", Some("app"), &[("parent", &epic.id)]);
    let f2 = common::add(&v, "F2", "feature", Some("app"), &[("parent", &epic.id)]);
    let t1 = common::add(&v, "T1", "task", Some("app"), &[("parent", &f1.id)]);
    mv(&v, &f2.id, "shipped", None);
    let t = backlog::tree(&v, &epic.id).unwrap();
    assert!(!t.contains("APP-") && t.contains("    - ") && t.contains(&t1.id), "{t}");
    let cols = backlog::board(&v, &Scope::All, &BoardFilter { include_closed: true, ..Default::default() }).unwrap();
    let e = cols.iter().flat_map(|c| &c.items).find(|i| i.id == epic.id).unwrap();
    assert_eq!(e.progress, Some((1, 2)));
    assert!(e.line().contains("(1/2 done)"));
    assert!(e.key.starts_with("APP-"));

    let idea = backlog::capture_idea(&v, "Sync over LAN", None, Some("app".into()), vec![], None, false).unwrap();
    assert_eq!(backlog::state(&idea), "idea");
    ops::link(&v, &idea.id, &f1.id, Some("relates"), false).unwrap();
    let e = backlog::promote(&v, &idea.id, "Backlog", None).unwrap_err().to_string();
    assert_eq!(e, format!("backlog is a state, not a kind, promote takes feature, epic, task or bug and puts an idea in backlog, `breadcrumb move {} backlog` sets the state", idea.id));
    assert!(backlog::promote(&v, &idea.id, "story", None).unwrap_err().to_string().starts_with("promote target must be"));
    let p = backlog::promote(&v, &idea.id, "feature", Some("me")).unwrap();
    assert_eq!(p.id, idea.id);
    assert_eq!(p.kind, "feature");
    assert_eq!(backlog::state(&p), "backlog");
    assert_eq!(p.links.len(), 1);
    assert!(p.body.contains("kind idea -> feature (by me)"));
    assert_eq!(p.path, fresh(&v, &idea.id).path);

    backlog::queue(&v, &t1.id, QueuePos::End, None).unwrap();
    mv(&v, &f1.id, "in-progress", None);
    let ctx = ops::context(&v, Some("app"), 10).unwrap();
    let b = &ctx[ctx.find("Backlog: ").expect("backlog section")..];
    assert!(b.contains("in-progress 1") && b.contains("queued 1"));
    assert!(b.contains("In progress:\n") && b.contains(&format!("{} feature p2 F1", f1.id)));
    assert!(b.contains("Queued (next") && b.contains("T1"));
    assert!(!ctx.contains('#') && !ctx.contains("\n\n"), "{ctx}");
}

#[test]
fn noop_move_says_already_and_check_ticks_criteria() {
    let (_d, v) = common::vault();
    let f = common::add(&v, "Widget", "feature", None, &[("acceptance", "[renders, '[ ] saves', '[x] loads']")]);
    mv(&v, &f.id, "review", None);
    let before = fresh(&v, &f.id);
    let head = common::git(&v.root, &["rev-parse", "HEAD"]);
    let r = mv(&v, &f.id, "review", Some("agent"));
    assert!(!r.changed);
    assert!(backlog::move_text(&r).contains("already in review"), "{}", backlog::move_text(&r));
    assert_eq!(fresh(&v, &f.id).updated, before.updated);
    assert_eq!(common::git(&v.root, &["rev-parse", "HEAD"]), head, "no-op move does not commit");

    let r = mv(&v, &f.id, "done", None);
    let text = backlog::move_text(&r);
    assert!(text.contains(&format!("breadcrumb check {}", f.id)) && text.contains("  2. [ ] saves"), "{text}");

    let (n, changed) = backlog::check(&v, &f.id, &backlog::Check::parse("2").unwrap()).unwrap();
    assert_eq!(changed, 1);
    assert_eq!(backlog::unmet_acceptance(&n), vec!["renders"]);
    assert!(backlog::check(&v, &f.id, &backlog::Check::parse("4").unwrap()).is_err());
    let head = common::git(&v.root, &["rev-parse", "HEAD"]);
    assert_eq!(backlog::check(&v, &f.id, &backlog::Check::parse("2,3").unwrap()).unwrap().1, 0);
    assert_eq!(common::git(&v.root, &["rev-parse", "HEAD"]), head);

    let r = backlog::move_item(&v, &f.id, MoveReq { state: "done".into(), check: Some(backlog::Check::All), ..Default::default() }).unwrap();
    assert!(r.changed && r.unmet.is_empty());
    let acc = fresh(&v, &f.id).field("acceptance").cloned().unwrap();
    assert_eq!(acc, serde_yaml::from_str::<Value>("['[x] renders', '[x] saves', '[x] loads']").unwrap());
    assert!(backlog::Check::parse("0").is_err() && backlog::Check::parse("a").is_err());
}

#[test]
fn refs_are_set_by_update_and_move_searchable_and_filterable() {
    let (_d, v) = common::vault();
    let f = common::add(&v, "Parser rewrite", "feature", None, &[]);
    let other = common::add(&v, "Unrelated", "task", None, &[]);
    ops::update(&v, &f.id, ops::UpdateReq { refs: vec!["run:wf_77".into(), "branch:fix/parser".into(), "PR:#12".into()], ..Default::default() }).unwrap();
    assert_eq!(fresh(&v, &f.id).refs(), vec!["run:wf_77", "branch:fix/parser", "pr:12"]);
    assert!(ops::update(&v, &f.id, ops::UpdateReq { refs: vec!["nocolon".into()], ..Default::default() }).is_err());
    ops::update(&v, &f.id, ops::UpdateReq { refs: vec!["-branch:fix/parser".into()], ..Default::default() }).unwrap();
    let sha = "0123abcd4567ef0123abcd4567ef0123abcd4567";
    let r = backlog::move_item(&v, &f.id, MoveReq { state: "done".into(), shipped_in: Some(sha.into()), refs: vec!["run:wf_78".into()], ..Default::default() }).unwrap();
    assert_eq!(r.note.refs(), vec!["run:wf_77".to_string(), "pr:12".into(), "run:wf_78".into(), format!("commit:{sha}")]);
    assert_eq!(fresh(&v, &f.id).field("shipped_in"), Some(&Value::String(sha.into())));
    backlog::move_item(&v, &other.id, MoveReq { state: "done".into(), shipped_in: Some("v1.2".into()), ..Default::default() }).unwrap();
    assert!(fresh(&v, &other.id).refs().is_empty(), "a version is not a commit");

    let compact = breadcrumb::format::note_compact(&fresh(&v, &f.id), false);
    assert!(compact.contains("refs: run:wf_77 pr:12 run:wf_78 commit:0123abcd"), "{compact}");

    let found = |w: &str| ops::list(&v, &Scope::All, &ops::Filter { wheres: vec![w.into()], ..Default::default() }).unwrap().into_iter().map(|n| n.id).collect::<Vec<_>>();
    assert_eq!(found("ref=commit:0123abcd"), vec![f.id.clone()]);
    assert_eq!(found("ref=wf_78"), vec![f.id.clone()]);
    assert_eq!(found("ref=branch:wf_78"), Vec::<String>::new());
    assert_eq!(found("ref!=pr:12"), vec![other.id.clone()]);
    let hits = ops::search(&v, "wf_77", &Scope::All, &ops::Filter::default()).unwrap();
    assert_eq!(hits.hits.first().map(|h| h.note.id.clone()), Some(f.id.clone()));
}

#[test]
fn board_kind_filter_reads_lists_and_plurals_and_explains_empty() {
    let (_d, v) = common::vault();
    let bug = common::add(&v, "a bug", "bug", None, &[]);
    let feat = common::add(&v, "a feature", "feature", None, &[]);
    let ids = |f: &BoardFilter| -> Vec<String> { backlog::board(&v, &Scope::Global, f).unwrap().into_iter().flat_map(|c| c.items).map(|i| i.id).collect() };
    let kind = |k: &str| BoardFilter { kind: Some(k.into()), ..Default::default() };
    assert_eq!(ids(&kind("bugs")), vec![bug.id.clone()]);
    let mut both = ids(&kind("bug,feature"));
    both.sort();
    let mut want = vec![bug.id.clone(), feat.id.clone()];
    want.sort();
    assert_eq!(both, want);
    let f = kind("note");
    let cols = backlog::board(&v, &Scope::Global, &f).unwrap();
    let why = backlog::filtered_empty(&v, &Scope::Global, &f, &cols).unwrap().unwrap();
    assert!(why.contains("No items match kind note, the board has 2"), "{why}");
    assert!(backlog::filtered_empty(&v, &Scope::Global, &kind("bug"), &backlog::board(&v, &Scope::Global, &kind("bug")).unwrap()).unwrap().is_none());
}
