mod common;

use breadcrumb::map::{self, MapLine, PutReq};
use breadcrumb::mcp::Server;
use breadcrumb::vault::Vault;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

fn repo(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("app");
    std::fs::create_dir_all(&root).unwrap();
    common::git(&root, &["init", "-q"]);
    for (f, text) in files {
        write(&root, f, text);
    }
    (d, root)
}

fn write(root: &Path, f: &str, text: &str) {
    let p = root.join(f);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn setup(files: &[(&str, &str)]) -> (tempfile::TempDir, Vault, tempfile::TempDir, PathBuf) {
    let (vd, v) = common::vault();
    let (rd, root) = repo(files);
    breadcrumb::ops::project_link(&v, "app", &root, None).unwrap();
    (vd, v, rd, root)
}

fn put(v: &Vault, root: &Path, area: &str, lines: &[&str]) -> map::PutReport {
    let req = PutReq { area: area.into(), project: "app".into(), lines: lines.iter().map(|s| s.to_string()).collect(), ..Default::default() };
    map::put(v, req, root).unwrap()
}

fn get(v: &Vault, root: &Path, area: &str) -> String {
    map::get_text(v, "app", area, Some(root)).unwrap()
}

#[test]
fn an_edited_file_marks_its_lines_stale_and_a_deleted_one_gone() {
    let (_vd, v, _rd, root) = setup(&[("src/view/overlay.ts", "export function setOverlay() {}\n"), ("src/view/legend.ts", "export const legend = 1;\n")]);
    let r = put(&v, &root, "stress overlay", &["src/view/overlay.ts:1 setOverlay, turns the overlay on", "- src/view/legend.ts:1 legend, colour scale"]);
    assert!(r.created && r.added == 2, "{}", r.text());
    assert_eq!(common::git(&v.root, &["status", "--porcelain"]), "", "the map and its kind file are committed");
    let fresh = get(&v, &root, "stress overlay");
    assert!(fresh.starts_with(&format!("map stress overlay {}: 2 lines, all fresh\n", r.map.note.id)), "{fresh}");
    assert!(fresh.contains("\nsrc/view/overlay.ts:1 setOverlay, turns the overlay on\n"), "{fresh}");

    write(&root, "src/view/overlay.ts", "export function showOverlay(on: boolean) {}\n");
    let text = get(&v, &root, "Stress Overlay");
    let header = text.lines().next().unwrap();
    assert!(header.contains("1 stale (src/view/overlay.ts changed)"), "{text}");
    assert!(text.contains("[stale] src/view/overlay.ts:1 setOverlay"), "{text}");
    assert!(text.contains("\nsrc/view/legend.ts:1 legend"), "{text}");

    std::fs::remove_file(root.join("src/view/legend.ts")).unwrap();
    let text = get(&v, &root, "stress overlay");
    assert!(text.lines().next().unwrap().contains("2 stale (src/view/legend.ts gone, src/view/overlay.ts changed)"), "{text}");
    assert!(map::get_text(&v, "app", "stress overlay", None).unwrap().contains("freshness unknown"));
}

#[test]
fn a_put_into_a_reserved_slug_writes_nothing() {
    let (_vd, v, _rd, root) = setup(&[("src/a.rs", "fn alpha() {}\n")]);
    common::git(&v.root, &["rm", "-q", "kinds/map.toml"]);
    common::git(&v.root, &["commit", "-q", "-m", "a vault older than the map kind"]);
    let req = PutReq { area: "core".into(), project: "all".into(), lines: vec!["src/a.rs:1 alpha, first".into()], ..Default::default() };
    let e = map::put(&v, req, &root).unwrap_err().to_string();
    assert!(e.contains("'all' cannot be a project slug"), "{e}");
    assert!(!v.root.join("kinds/map.toml").exists(), "a refused put leaves no kind file");
    assert_eq!(common::git(&v.root, &["status", "--porcelain"]), "");

    common::git(&v.root, &["rm", "-q", "kinds/gotcha.toml"]);
    common::git(&v.root, &["commit", "-q", "-m", "a vault older than the gotcha kind"]);
    let req = breadcrumb::ops::AddReq { title: "A gotcha".into(), kind: Some("gotcha".into()), project: Some("all".into()), ..Default::default() };
    assert!(breadcrumb::ops::add(&v, req).is_err());
    assert!(!v.root.join("kinds/gotcha.toml").exists(), "a refused add leaves no kind file either");
    assert_eq!(common::git(&v.root, &["status", "--porcelain"]), "");
}

#[test]
fn two_areas_stay_apart_and_a_second_map_for_an_area_is_refused() {
    let (_vd, v, _rd, root) = setup(&[("src/view/overlay.ts", "a\n"), ("src/doc/session.ts", "b\n")]);
    put(&v, &root, "stress overlay", &["src/view/overlay.ts:1 setOverlay, turns it on"]);
    put(&v, &root, "document session", &["src/doc/session.ts:1 commitWithCascade, writes and rebuilds"]);
    let list = map::list_text(&v, "app", Some(&root));
    assert_eq!(list.lines().count(), 2, "{list}");
    assert!(list.contains("map document session") && list.contains("map stress overlay"), "{list}");
    let b = map::brief(&v, "app", &["document session".into()], Some(&root), map::BRIEF_BUDGET).unwrap();
    assert!(b.contains("commitWithCascade") && !b.contains("setOverlay"), "{b}");

    let dup = breadcrumb::ops::add(
        &v,
        breadcrumb::ops::AddReq { title: "overlay again".into(), kind: Some("map".into()), project: Some("app".into()), fields: vec![("area".into(), breadcrumb::ops::FieldInput::Raw("Stress overlay".into()))], ..Default::default() },
    );
    assert!(dup.unwrap_err().to_string().contains("map put"));
    assert_eq!(v.load_notes().iter().filter(|n| n.kind == "map").count(), 2);
}

#[test]
fn put_merges_by_file_and_symbol_and_keeps_each_line_its_own_hash() {
    let (_vd, v, _rd, root) = setup(&[("src/a.rs", "fn alpha() {}\nfn beta() {}\n")]);
    let first = put(&v, &root, "core", &["src/a.rs:1 alpha, old text", "src/a.rs:2 beta, second"]);
    let r = put(&v, &root, "core", &["src/a.rs:1 alpha, new text", "src/a.rs:1 gamma, third"]);
    assert_eq!((r.created, r.added, r.replaced, r.unchanged), (false, 1, 1, 0), "{}", r.text());
    assert_eq!(r.map.note.id, first.map.note.id);
    let text = get(&v, &root, "core");
    assert!(text.contains("alpha, new text") && !text.contains("old text") && text.contains("beta, second"), "{text}");
    assert_eq!(text.lines().count(), 4, "{text}");

    write(&root, "src/a.rs", "fn alpha(x: u8) {}\nfn beta() {}\nfn gamma() {}\n");
    let r = put(&v, &root, "core", &["src/a.rs:1 alpha, new text"]);
    assert_eq!((r.refreshed, r.added), (1, 0), "{}", r.text());
    let text = get(&v, &root, "core");
    assert!(text.contains("\nsrc/a.rs:1 alpha, new text") && text.contains("
src/a.rs:2 beta, second") && text.contains("
src/a.rs:3 gamma, third [moved from 1]"), "{text}");

    let req = PutReq { area: "core".into(), project: "app".into(), drop: vec!["src/a.rs gamma".into()], ..Default::default() };
    assert_eq!(map::put(&v, req, &root).unwrap().dropped, 1);
    assert_eq!(get(&v, &root, "core").lines().count(), 3);
}

#[test]
fn brief_names_the_gotchas_whose_globs_match_and_not_others() {
    let (_vd, v, _rd, root) = setup(&[("src/view/overlay.ts", "a\n"), ("src/db/store.ts", "b\n")]);
    put(&v, &root, "stress overlay", &["src/view/overlay.ts:1 setOverlay, turns it on"]);
    let add = |title: &str, kind: &str, project: Option<&str>, glob: &str| {
        breadcrumb::ops::add(
            &v,
            breadcrumb::ops::AddReq { title: title.into(), kind: Some(kind.into()), project: project.map(Into::into), body: Some(format!("{title} body")), paths: vec![glob.into()], ..Default::default() },
        )
        .unwrap()
    };
    let hit = add("Overlay needs a redraw after the mesh swaps", "gotcha", Some("app"), "src/view/**");
    let dec = add("Overlay colours come from the legend", "decision", Some("app"), "overlay.ts");
    let fb = add("Keep overlay code small", "feedback", None, "src/view/*.ts");
    let other = add("Store writes are batched", "gotcha", Some("app"), "src/db/**");
    let elsewhere = add("Other project overlay trap", "gotcha", Some("web"), "src/view/**");
    let plain = add("Overlay history", "note", Some("app"), "src/view/**");

    let b = map::brief(&v, "app", &["src/view/overlay.ts".into()], Some(&root), map::BRIEF_BUDGET).unwrap();
    for n in [&hit, &dec, &fb] {
        assert!(b.contains(&n.id), "{} missing from\n{b}", n.title);
    }
    for n in [&other, &elsewhere, &plain] {
        assert!(!b.contains(&n.id), "{} should not be in\n{b}", n.title);
    }
    assert!(b.find(&hit.id).unwrap() < b.find(&dec.id).unwrap() && b.find(&dec.id).unwrap() < b.find(&fb.id).unwrap(), "gotchas rank first\n{b}");
    assert!(b.contains("setOverlay") && b.starts_with("brief for src/view/overlay.ts: 1 map, 3 notes\n"), "{b}");

    let by_area = map::brief(&v, "app", &["stress overlay".into()], Some(&root), map::BRIEF_BUDGET).unwrap();
    assert!(by_area.contains(&hit.id) && !by_area.contains(&other.id), "an area brings the gotchas of its files\n{by_area}");
    let none = map::brief(&v, "app", &["src/db/store.ts".into()], Some(&root), map::BRIEF_BUDGET).unwrap();
    assert!(none.contains("no map covers these") && none.contains(&other.id), "{none}");
}

#[test]
fn brief_keeps_to_its_budget_and_says_what_it_cut() {
    let files: Vec<(String, String)> = (0..40).map(|i| (format!("src/m{i:02}.rs"), format!("fn f{i}() {{}}\n"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let (_vd, v, _rd, root) = setup(&refs);
    let lines: Vec<String> = (0..40).map(|i| format!("src/m{i:02}.rs:1 f{i}, {}", "does a fairly long thing worth describing ".repeat(2))).collect();
    let line_refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    put(&v, &root, "big", &line_refs);
    let g = breadcrumb::ops::add(
        &v,
        breadcrumb::ops::AddReq { title: "m39 has a trap".into(), kind: Some("gotcha".into()), project: Some("app".into()), paths: vec!["src/m39.rs".into()], ..Default::default() },
    )
    .unwrap();

    let b = map::brief(&v, "app", &["big".into(), "src/m39.rs".into()], Some(&root), 1500).unwrap();
    assert!(b.len() <= 1500, "{} chars\n{b}", b.len());
    assert!(b.contains("src/m39.rs:1 f39") && b.contains(&g.id), "the named file and its gotcha come first\n{b}");
    let cut = b.lines().last().unwrap();
    assert!(cut.starts_with("cut to fit 1500 chars: ") && cut.contains("map lines") && cut.contains("of big"), "{b}");
    let full = map::brief(&v, "app", &["big".into()], Some(&root), map::BRIEF_BUDGET).unwrap();
    assert!(!full.contains("cut to fit") && full.len() <= map::BRIEF_BUDGET, "{full}");
}

#[test]
fn the_mcp_map_tool_puts_and_briefs() {
    let (_vd, v, _rd, root) = setup(&[("src/a.ts", "x\n")]);
    let srv = Server { vault_root: v.root.clone(), cwd: root.clone() };
    let args = |x: Value| -> Map<String, Value> { x.as_object().unwrap().clone() };
    let put = srv.call_tool("map", &args(json!({"action": "put", "area": "core", "lines": ["src/a.ts:1 main, entry point"]}))).unwrap();
    assert!(put.starts_with("created map core "), "{put}");
    let again = srv.call_tool("map", &args(json!({"action": "put", "area": "core", "lines": "src/a.ts:1 main, entry point"}))).unwrap();
    assert!(again.contains("1 unchanged"), "{again}");
    let b = srv.call_tool("map", &args(json!({"targets": ["src/a.ts"]}))).unwrap();
    assert!(b.contains("src/a.ts:1 main, entry point") && b.contains("all fresh"), "{b}");
    assert!(srv.call_tool("map", &args(json!({"action": "list"}))).unwrap().contains("map core"));
    let names: Vec<String> = breadcrumb::mcp::tool_defs().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    assert!(names.contains(&"map".to_string()) && !names.contains(&"brief".to_string()), "one new tool");
}

const SRC: &str = "// top\nexport function setOverlay() {}\nexport function clearOverlay() {}\nexport const legend = 1;\n";

fn overlay_map() -> (tempfile::TempDir, Vault, tempfile::TempDir, PathBuf) {
    let (vd, v, rd, root) = setup(&[("src/a.ts", SRC)]);
    put(&v, &root, "overlay", &["src/a.ts:2 setOverlay, turns it on", "src/a.ts:3 clearOverlay, turns it off", "src/a.ts:4 legend, colour scale"]);
    (vd, v, rd, root)
}

#[test]
fn a_symbol_pushed_down_by_inserted_lines_is_fresh_at_its_new_line() {
    let (_vd, v, _rd, root) = overlay_map();
    write(&root, "src/a.ts", &format!("import x;\nimport y;\n{SRC}"));
    let text = get(&v, &root, "overlay");
    assert!(text.lines().next().unwrap().ends_with("3 lines, 0 fresh, 3 moved"), "{text}");
    assert!(text.contains("\nsrc/a.ts:4 setOverlay, turns it on [moved from 2]\n"), "{text}");
    assert!(text.contains("\nsrc/a.ts:6 legend, colour scale [moved from 4]\n"), "{text}");
    assert!(!text.contains("[stale]"), "{text}");
}

#[test]
fn a_deleted_symbol_is_stale_while_the_others_stay_usable() {
    let (_vd, v, _rd, root) = overlay_map();
    write(&root, "src/a.ts", "// top\nexport function setOverlay() {}\nexport const legend = 1;\n");
    let text = get(&v, &root, "overlay");
    assert!(text.lines().next().unwrap().contains("1 fresh, 1 moved, 1 stale (src/a.ts changed)"), "{text}");
    assert!(text.contains("[stale] src/a.ts:3 clearOverlay, turns it off"), "{text}");
    assert!(text.contains("\nsrc/a.ts:2 setOverlay, turns it on\n"), "{text}");
    assert!(text.contains("\nsrc/a.ts:3 legend, colour scale [moved from 4]\n"), "{text}");
}

#[test]
fn the_occurrence_nearest_the_old_line_wins_and_a_longer_name_does_not_match() {
    let body = "legend_old();\nlegendary();\nlegend();\nx\nx\nx\nx\nx\nlegend();\n";
    let (_vd, v, _rd, root) = setup(&[("src/a.ts", "legend();\nx\nx\nx\nx\nx\nx\nx\nx\nx\nx\nx\n")]);
    put(&v, &root, "m", &["src/a.ts:10 legend, scale"]);
    write(&root, "src/a.ts", body);
    let text = get(&v, &root, "m");
    assert!(text.contains("\nsrc/a.ts:9 legend, scale [moved from 10]\n"), "{text}");
    write(&root, "src/a.ts", "legend_old();\nlegendary();\nlegend();\n");
    assert!(get(&v, &root, "m").contains("\nsrc/a.ts:3 legend, scale [moved from 10]\n"));
    write(&root, "src/a.ts", "legend_old();\nlegendary();\n");
    assert!(get(&v, &root, "m").contains("[stale] src/a.ts:10 legend"));
}

#[test]
fn an_unrelated_edit_leaves_the_other_lines_fresh() {
    let (_vd, v, _rd, root) = overlay_map();
    write(&root, "src/a.ts", &SRC.replace("// top", "// header changed"));
    let text = get(&v, &root, "overlay");
    assert!(text.lines().next().unwrap().ends_with("3 lines, all fresh"), "{text}");
    assert!(text.contains("\nsrc/a.ts:2 setOverlay, turns it on\n") && !text.contains("moved"), "{text}");
}

#[test]
fn an_unchanged_file_is_fresh_without_being_read() {
    let (_vd, v, _rd, root) = overlay_map();
    let m = map::find(&v, "app", "overlay").unwrap();
    let cur = map::current_blobs(&root, &m.files()).unwrap();
    assert!(m.changed_files(&cur).is_empty());
    assert!(m.states(Some(&cur), &Default::default()).iter().all(|s| *s == map::Fresh::Fresh));
    assert!(get(&v, &root, "overlay").lines().next().unwrap().ends_with("all fresh"));
}

#[test]
fn a_put_of_a_moved_line_makes_it_fresh_again() {
    let (_vd, v, _rd, root) = overlay_map();
    write(&root, "src/a.ts", &format!("import x;\n{SRC}"));
    put(&v, &root, "overlay", &["src/a.ts:3 setOverlay, turns it on"]);
    let text = get(&v, &root, "overlay");
    assert!(text.contains("\nsrc/a.ts:3 setOverlay, turns it on\n"), "{text}");
    assert!(text.lines().next().unwrap().ends_with("3 lines, 1 fresh, 2 moved"), "{text}");
}

#[test]
fn put_warns_about_each_line_that_misses_the_checkout_and_still_saves() {
    let rows: Vec<String> = (1..=60).map(|i| if i == 57 { "export function setStressOverlay() { markWindow(); }".into() } else if i == 20 { "function rangeTarget() {}".into() } else { format!("// row {i}") }).collect();
    let (_vd, v, _rd, root) = setup(&[("src/view/overlay.ts", &rows.join("\n")), ("src/a.rs", "fn alpha() {}\nfn beta() {}\n")]);
    let r = put(
        &v,
        &root,
        "stress overlay",
        &[
            "src/view/overlay.ts:42 setStressOverlay, turns the overlay on",
            "src/view/overlay.ts:56 markWindow, within the window",
            "src/view/overlay.ts:99 elsewhere, past the end",
            "src/view/overlay.ts:3 nowhereSymbol, not in the file",
            "src/a.rs:1 alpha, fine",
            "src/a.rs:2-9 beta, range past the end",
            "src/gone.rs:3 nope, no such file",
            "src/a.rs ranging, no line number",
            "src/view/overlay.ts:5-30 rangeTarget, the symbol lies inside the range",
        ],
    );
    assert_eq!(r.added, 9, "{}", r.text());
    let text = r.text();
    let warned: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(
        warned,
        [
            "src/view/overlay.ts:42 setStressOverlay is at line 57",
            "src/view/overlay.ts:99 is past the end, the file ends at line 60",
            "src/view/overlay.ts:3 nowhereSymbol is not in the file",
            "src/a.rs:2-9 is past the end, the file ends at line 2",
            "src/gone.rs:3 file not found",
        ],
        "{text}"
    );
    assert!(get(&v, &root, "stress overlay").contains("src/gone.rs:3 nope"), "the line is saved anyway");
    let clean = put(&v, &root, "stress overlay", &["src/view/overlay.ts:57 setStressOverlay, turns the overlay on"]);
    assert_eq!(clean.text().lines().count(), 1, "{}", clean.text());
}

#[test]
fn map_put_json_carries_the_warnings() {
    let (_vd, v, _rd, root) = setup(&[("src/a.rs", "fn alpha() {}\n")]);
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_breadcrumb"))
        .args(["--json", "map", "put", "core", "-p", "app", "--line", "src/a.rs:40 alpha, first"])
        .current_dir(&root)
        .env("BREADCRUMB_HOME", &v.root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["warnings"], json!(["src/a.rs:40 is past the end, the file ends at line 1"]), "{j}");
    assert_eq!(j["kind"], "map");
}

#[test]
fn the_map_tool_reply_carries_the_warnings() {
    let (vd, v, _rd, root) = setup(&[("src/a.rs", "fn alpha() {}\nfn beta() {}\n")]);
    let srv = Server { vault_root: v.root.clone(), cwd: root.clone() };
    let _keep = vd;
    let args: Map<String, Value> = json!({"action": "put", "area": "core", "project": "app", "lines": "src/a.rs:40 alpha, first\nsrc/a.rs:2 beta, ok"}).as_object().unwrap().clone();
    let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "map", "arguments": args}});
    let mut out = Vec::new();
    srv.serve(std::io::Cursor::new(format!("{msg}\n")), &mut out).unwrap();
    let reply: Value = serde_json::from_slice(&out).unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.ends_with("\nsrc/a.rs:40 is past the end, the file ends at line 2"), "{text}");
}

#[test]
fn lines_that_name_no_file_are_kept_as_notes_and_shown_with_the_map() {
    let (_vd, v, _rd, root) = setup(&[("src/a.rs", "fn alpha() {}\n")]);
    let r = put(
        &v,
        &root,
        "core",
        &[
            "src/a.rs:1 alpha, entry",
            "Trap: working copies mix CRLF and LF per file",
            "- Node.js caches the module per realm",
            "> src/a.rs is generated, edit the template",
            "https://example.com/docs explains the format",
        ],
    );
    let id = r.map.note.id.clone();
    let text = r.text();
    assert!(r.added == 1 && text.lines().next().unwrap().ends_with(", 1 lines, 4 notes (4 new)"), "{text}");
    assert_eq!(
        text.lines().skip(1).collect::<Vec<_>>(),
        [
            "taken as a note, not checked: Trap: working copies mix CRLF and LF per file",
            "taken as a note, no file Node.js here: Node.js caches the module per realm",
            "taken as a note, not checked: src/a.rs is generated, edit the template",
            "taken as a note, not checked: https://example.com/docs explains the format",
        ],
        "{text}"
    );
    let g = get(&v, &root, "core");
    assert!(g.starts_with(&format!("map core {id}: 1 line, 4 notes, all fresh\n> Trap: working copies mix CRLF and LF per file\n> Node.js caches")), "{g}");
    assert!(g.ends_with("\nsrc/a.rs:1 alpha, entry\n"), "{g}");
    let body = v.get(&id).unwrap().body;
    assert!(body.starts_with("> Trap: working copies mix CRLF and LF per file\n> Node.js caches the module per realm\n"), "{body}");
    for l in body.lines().filter(|l| l.starts_with('>')) {
        assert!(MapLine::parse(l, None).is_none(), "an older binary keeps '{l}' as a body line too");
    }

    let again = put(&v, &root, "core", &["trap: working copies mix CRLF and LF per file"]);
    assert!(again.text().lines().next().unwrap().ends_with(", 1 lines, 4 notes"), "{}", again.text());
    let req = PutReq { area: "core".into(), project: "app".into(), drop: vec!["> https://example.com/docs explains the format".into()], ..Default::default() };
    assert_eq!(map::put(&v, req, &root).unwrap().dropped, 1);
    let b = map::brief(&v, "app", &["src/a.rs".into()], Some(&root), map::BRIEF_BUDGET).unwrap();
    assert!(b.contains(&format!("\nmap core {id}: 1 line, 3 notes, all fresh\n> Trap: working copies")) && b.contains("\nsrc/a.rs:1 alpha, entry"), "{b}");
}

#[test]
fn a_symbol_after_a_colon_and_a_directory_are_read_as_such() {
    let (_vd, v, _rd, root) = setup(&[("src/a.rs", "fn alpha() {}\nfn beta() {}\n"), ("tools/harness/run.sh", "echo\n")]);
    let r = put(&v, &root, "core", &["src/a.rs:beta( second fn", "src/a.rs:1:alpha", "tools/harness drives the harness", "tools/ every tool", "src/gone/ an old dir"]);
    let text = r.text();
    assert_eq!(r.added, 5, "{text}");
    assert_eq!(
        text.lines().skip(1).collect::<Vec<_>>(),
        ["taken as src/a.rs beta: src/a.rs:beta( second fn", "taken as src/a.rs:1 alpha: src/a.rs:1:alpha", "taken as a directory: tools/harness drives the harness", "src/gone/ directory not found"],
        "{text}"
    );
    let g = get(&v, &root, "core");
    assert!(g.contains("\nsrc/a.rs beta, second fn\n") && g.contains("\ntools/harness/ drives the harness\n") && g.contains("\ntools/ every tool\n"), "{g}");
    assert!(g.contains("4 fresh, 1 stale (src/gone gone)") && g.contains("[stale] src/gone/ an old dir"), "{g}");
    let b = map::brief(&v, "app", &["tools/harness/run.sh".into()], Some(&root), map::BRIEF_BUDGET).unwrap();
    assert!(b.contains("tools/harness/ drives the harness"), "a directory line covers the files inside it\n{b}");

    std::fs::remove_dir_all(root.join("tools/harness")).unwrap();
    assert!(get(&v, &root, "core").contains("[stale] tools/harness/ drives"));
    let req = PutReq { area: "core".into(), project: "app".into(), drop: vec!["tools/harness/".into(), "src/gone".into()], ..Default::default() };
    assert_eq!(map::put(&v, req, &root).unwrap().dropped, 2);
}

#[test]
fn a_map_body_an_older_binary_wrote_reads_the_same_and_keeps_its_lines() {
    let (_vd, v, _rd, root) = setup(&[("src/a.rs", "fn alpha() {}\nfn beta() {}\n"), ("tools/harness/run.sh", "echo\n")]);
    let id = put(&v, &root, "core", &["src/a.rs:1 alpha, entry"]).map.note.id;
    let mut n = v.get(&id).unwrap();
    n.body = "Area prose written by hand\n\n- src/a.rs:1 alpha, entry\n- src/a.rs:beta( second\n- tools/harness the harness".into();
    v.write_note(&mut n).unwrap();
    let g = get(&v, &root, "core");
    assert!(g.starts_with(&format!("map core {id}: 3 lines, 1 note, all fresh\nArea prose written by hand\n")), "{g}");
    assert!(g.contains("\nsrc/a.rs beta, second\n") && g.contains("\ntools/harness the harness\n"), "{g}");

    put(&v, &root, "core", &["Trap: CRLF and LF mix"]);
    let body = v.get(&id).unwrap().body;
    assert!(body.starts_with("Area prose written by hand\n> Trap: CRLF and LF mix\n\n- "), "{body}");
    assert!(body.contains("\n- src/a.rs beta, second") && body.contains("\n- tools/harness the harness"), "{body}");
}

#[test]
fn a_put_in_a_linked_worktree_checks_the_files_its_branch_adds() {
    let (_vd, v, rd, root) = setup(&[("src/a.rs", "fn alpha() {}\n")]);
    common::git(&root, &["add", "."]);
    common::git(&root, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "first"]);
    let crumb = |dir: &Path, args: &[&str]| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_breadcrumb")).args(args).current_dir(dir).env("BREADCRUMB_HOME", &v.root).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    for (wt, area) in [(rd.path().join("app-wt").join("lane"), "outside"), (root.join(".claude").join("worktrees").join("inner"), "inside")] {
        common::git(&root, &["worktree", "add", "-q", &wt.to_string_lossy(), "-b", area]);
        write(&wt, "tools/harness/run.sh", "run\n");
        write(&wt, "src/new.rs", "fn fresh_one() {}\n");
        let text = crumb(&wt.join("src"), &["map", "put", area, "--line", "src/new.rs:1 fresh_one, added on the branch", "--line", "tools/harness the harness"]);
        assert!(!text.contains("not found") && text.contains("taken as a directory"), "{area}: {text}");
        assert!(crumb(&wt, &["map", "get", area]).contains("all fresh"), "{area}");
        let main = crumb(&root, &["map", "get", area]);
        assert!(main.contains("2 not in this checkout yet (") && !main.contains("stale ("), "{area}: the main checkout lacks the branch's files: {main}");
        assert!(main.contains("[not here yet] src/new.rs:1 fresh_one"), "{main}");
    }
}

#[test]
fn a_put_from_the_main_checkout_says_where_a_file_it_lacks_lives() {
    let (_vd, v, rd, root) = setup(&[("src/a.rs", "fn alpha() {}
")]);
    common::git(&root, &["add", "."]);
    common::git(&root, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "first"]);
    let wt = rd.path().join("app-wt").join("lane");
    common::git(&root, &["worktree", "add", "-q", &wt.to_string_lossy(), "-b", "lane"]);
    write(&wt, "src/new.rs", "fn fresh_one() {}
");
    let r = put(&v, &root, "lane", &["src/new.rs:1 fresh_one, added on the branch", "src/none.rs:1 nothing, nowhere"]);
    let text = r.text();
    let line = text.lines().find(|l| l.starts_with("src/new.rs:1 ")).unwrap_or_default();
    assert!(line.starts_with("src/new.rs:1 not in this checkout yet, it is in the worktree ") && line.ends_with("lane"), "{text}");
    assert!(text.contains("src/none.rs:1 file not found"), "{text}");
}
