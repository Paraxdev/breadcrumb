mod common;

use breadcrumb::ops::{self, AddReq, Scope};
use std::process::{Command, Stdio};

fn add(v: &breadcrumb::vault::Vault, title: &str, kind: &str, tags: &[&str]) -> breadcrumb::note::Note {
    ops::add(v, AddReq { title: title.into(), kind: Some(kind.into()), project: Some("app".into()), tags: tags.iter().map(|t| t.to_string()).collect(), ..Default::default() }).unwrap()
}

fn similar(v: &breadcrumb::vault::Vault, n: &breadcrumb::note::Note) -> Vec<String> {
    ops::similar(v, n).into_iter().map(|x| x.note.id).collect()
}

#[test]
fn similar_needs_shared_title_words_and_tags_help() {
    let (_d, v) = common::vault();
    let limits = add(&v, "HDRI size limits on Linux", "gotcha", &["render"]);
    let other = add(&v, "Linux packaging needs a desktop file", "note", &[]);
    let n = add(&v, "HDRI limit for big files", "note", &[]);
    assert_eq!(similar(&v, &n), vec![limits.id.clone()], "limit matches limits, hdri is shared");
    let n = add(&v, "Size of HDRI previews in the render tab", "note", &["render"]);
    assert_eq!(similar(&v, &n), vec![limits.id.clone()], "a third of the words plus a shared tag");
    let n = add(&v, "Size of HDRI previews in the export tab", "note", &[]);
    assert!(!similar(&v, &n).contains(&limits.id), "the same words without a tag stay below half");
    let n = add(&v, "Linux release notes", "note", &[]);
    assert!(similar(&v, &n).is_empty(), "one shared word: {:?}", similar(&v, &n));
    let _ = other;
}

#[test]
fn similar_skips_handoffs_lapsed_and_archived_notes_and_keeps_two() {
    let (_d, v) = common::vault();
    let old = add(&v, "Release checklist for the beta", "note", &[]);
    ops::set_status(&v, &old.id, "archived").unwrap();
    let replaced = add(&v, "Release checklist for the beta channel", "decision", &[]);
    let newer = add(&v, "Release checklist", "decision", &[]);
    ops::link(&v, &newer.id, &replaced.id, Some("supersedes"), false).unwrap();
    for i in 0..3 {
        add(&v, &format!("Release checklist for the beta {i}"), "note", &[]);
    }
    let n = add(&v, "Release checklist for the beta", "note", &[]);
    let found = similar(&v, &n);
    assert_eq!(found.len(), 2);
    assert!(!found.contains(&old.id) && !found.contains(&replaced.id), "{found:?}");
    let h1 = add(&v, "Handoff 2026-10-22", "handoff", &[]);
    let h2 = add(&v, "Handoff 2026-10-23", "handoff", &[]);
    assert!(ops::similar(&v, &h2).is_empty() && !similar(&v, &add(&v, "Handoff notes for 2026-10-22", "note", &[])).contains(&h1.id));
}

#[test]
fn cli_add_names_possible_duplicates_and_search_is_a_short_list() {
    let (_d, v) = common::vault();
    let first = add(&v, "Shared cargo target lives on D", "note", &[]);
    let o = Command::new(env!("CARGO_BIN_EXE_breadcrumb"))
        .arg("--vault")
        .arg(&v.root)
        .args(["add", "-p", "app", "-t", "Shared cargo target on drive D"])
        .env_remove("BREADCRUMB_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && out.contains(&format!("possible duplicates, update one instead if it holds the same fact: {} \"Shared cargo target lives on D\"", first.id)), "{out}");

    for i in 0..8 {
        add(&v, &format!("Cargo note {i}"), "note", &[]);
    }
    let r = ops::search(&v, "cargo", &Scope::All, &ops::Filter::default()).unwrap();
    assert_eq!(r.hits.len(), ops::DEFAULT_SEARCH_LIMIT);
    assert!(breadcrumb::format::search_rows(&r, Some("app")).ends_with("5 more, refine the query or narrow with filters\n"));
    let r = ops::search(&v, "cargo target drive windows", &Scope::All, &ops::Filter::default()).unwrap();
    let rows = breadcrumb::format::search_rows(&r, Some("app"));
    assert!(rows.starts_with(&format!("{} note Shared cargo target on drive D (3/4 terms: cargo, target, drive)", r.hits[0].note.handle())), "{rows}");
    assert!(rows.contains(&format!("{} note Shared cargo target lives on D (2/4 terms: cargo, target)", first.handle())) && !rows.contains("Cargo note"), "{rows}");
}

#[test]
fn similar_skips_the_notes_it_links_to_code_maps_and_a_shared_label() {
    let (_d, v) = common::vault();
    let feedback = add(&v, "Release checklist misses the beta channel", "feedback", &[]);
    let n = ops::add(&v, AddReq { title: "Release checklist covers the beta channel".into(), kind: Some("task".into()), project: Some("app".into()), links: vec![breadcrumb::note::Link { to: feedback.id.clone(), rel: "relates".into() }], ..Default::default() }).unwrap();
    assert!(similar(&v, &n).is_empty(), "the note it links to is known: {:?}", similar(&v, &n));
    let unlinked = add(&v, "Release checklist covers the beta channels", "task", &[]);
    assert!(similar(&v, &unlinked).contains(&feedback.id) && similar(&v, &unlinked).contains(&n.id));

    let fields = vec![("area".to_string(), ops::FieldInput::Raw("release checklist beta channel".into()))];
    let map = ops::add(&v, AddReq { title: "release checklist beta channel".into(), kind: Some("map".into()), project: Some("app".into()), fields, ..Default::default() }).unwrap();
    assert!(!similar(&v, &add(&v, "Release checklist for the beta channel", "bug", &[])).contains(&map.id));

    let beam = add(&v, "Turret idea: Beam Projector (board pick 1 of 4)", "idea", &["turret"]);
    let fence = add(&v, "Turret idea: Laser Fence (board pick 2 of 4)", "idea", &["turret"]);
    assert!(!similar(&v, &fence).contains(&beam.id), "a shared label and an aside are not the fact");
    let again = add(&v, "Turret idea: Laser Fence", "idea", &[]);
    assert!(similar(&v, &again).contains(&fence.id), "the rest of the title still counts");
}

#[test]
fn similar_leaves_out_a_phrase_many_titles_share_and_the_hint_names_the_shared_words() {
    let (_d, v) = common::vault();
    for what in ["The menu bar", "The keyboard shortcuts window", "The ribbon tooltips"] {
        add(&v, &format!("{what} speaks the chosen language"), "feature", &["i18n"]);
    }
    let n = add(&v, "The Stress results and their warnings speak the chosen language", "feature", &["i18n"]);
    assert!(similar(&v, &n).is_empty(), "{:?}", similar(&v, &n));
    let lines = add(&v, "Plugins ship their own language lines, with English as their fallback", "feature", &["i18n"]);
    let n = add(&v, "Returned English problem lines in value boxes and plugin installs read in the chosen language", "feature", &["i18n"]);
    assert!(!similar(&v, &n).contains(&lines.id), "four common words of eleven, even with a tag");

    let first = add(&v, "Shared cargo target dir links a stale crate", "gotcha", &[]);
    let n = add(&v, "Two worktrees sharing one cargo target dir test a stale crate", "gotcha", &[]);
    let hint = ops::similar_hint(&ops::similar(&v, &n)).unwrap();
    assert!(hint.contains(&format!("{} \"Shared cargo target dir links a stale crate\" (shares cargo, target, dir, stale, crate)", first.id)), "{hint}");
}

fn pref(v: &breadcrumb::vault::Vault, title: &str, body: &str, tags: &[&str]) -> breadcrumb::note::Note {
    ops::add(v, AddReq { title: title.into(), kind: Some("feedback".into()), project: Some("app".into()), body: Some(body.into()), tags: tags.iter().map(|t| t.to_string()).collect(), ..Default::default() }).unwrap()
}

#[test]
fn a_new_preference_names_the_ones_it_may_contradict() {
    let (_d, v) = common::vault();
    let ipa = pref(&v, "feedback-no-ipa-unless-asked", "Test builds are APK only, build the IPA when Henning asks for it.", &["imported"]);
    let short = pref(&v, "Replies stay short", "Answer in a few lines, no headings.", &[]);
    let n = pref(&v, "Every client change ships on all platforms", "Each change builds the arm64 APK, the v7a APK and the iOS IPA together.", &["imported"]);
    let hits: Vec<String> = ops::pref_overlap(&v, &n, &[]).into_iter().map(|x| x.note.id).collect();
    assert_eq!(hits, vec![ipa.id.clone()], "shares apk, ipa and build, not the reply style");
    let hint = ops::pref_hint(&n, &ops::pref_overlap(&v, &n, &[])).unwrap();
    assert!(hint.starts_with(&format!("may contradict {} \"feedback-no-ipa-unless-asked\" (shares ", ipa.id)), "{hint}");
    assert!(hint.contains(&format!("`breadcrumb update {} --supersedes {}`", n.id, ipa.id)), "{hint}");
    assert!(ops::pref_overlap(&v, &n, std::slice::from_ref(&ipa.id)).is_empty(), "a note `similar` named already is not named twice");

    let note = ops::add(&v, AddReq { title: "APK and IPA build notes".into(), kind: Some("note".into()), project: Some("app".into()), body: Some("Build the APK, then the IPA.".into()), ..Default::default() }).unwrap();
    assert!(ops::pref_overlap(&v, &note, &[]).is_empty(), "only preferences are checked");
    let _ = short;
}

#[test]
fn cli_add_of_a_preference_prints_the_possible_contradiction() {
    let (_d, v) = common::vault();
    let ipa = pref(&v, "No IPA unless asked", "Test builds are APK only, build the IPA when asked.", &[]);
    let out = Command::new(env!("CARGO_BIN_EXE_crumb"))
        .args(["add", "-k", "feedback", "-p", "app", "-t", "Ship every platform together", "--body", "Every change builds the APK and the IPA at once."])
        .env("BREADCRUMB_HOME", &v.root)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(&format!("may contradict {}", ipa.id)), "{text}");
}
