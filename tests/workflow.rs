mod common;

use breadcrumb::note::yaml_scalar_string;
use breadcrumb::ops::{self, Scope};
use breadcrumb::vault::Vault;
use breadcrumb::digest::ContextOpts;
use breadcrumb::workflow::{self, State, SyncAction};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const SCRIPT: &str = r#"// Reviews a change set.
export const meta = {
  name: 'review-changes',
  description: "Review the diff, then fix what it finds",
  whenToUse: `after a feature branch is ready`,
  phases: [
    { title: 'Scan', detail: "it's quick" },
    { title: "Fix" },
  ],
};

export default async function run(ctx) {
  return { ok: true };
}
"#;

fn commits(v: &Vault) -> usize {
    common::git(&v.root, &["rev-list", "--count", "HEAD"]).trim().parse().unwrap()
}

fn setup() -> (tempfile::TempDir, Vault, PathBuf, PathBuf) {
    let (d, v) = common::vault();
    let proj = d.path().join("demo-app");
    let wf_dir = proj.join(".claude").join("workflows");
    fs::create_dir_all(&wf_dir).unwrap();
    ops::project_link(&v, "demo-app", &proj, None).unwrap();
    let file = wf_dir.join("review.js");
    fs::write(&file, SCRIPT).unwrap();
    (d, v, proj, file)
}

#[test]
fn meta_parsing_is_tolerant() {
    let m = workflow::parse_meta(SCRIPT, "review");
    assert_eq!(m.name, "review-changes");
    assert_eq!(m.description, "Review the diff, then fix what it finds");
    assert_eq!(m.when_to_use, "after a feature branch is ready");
    assert_eq!(m.phases, vec!["Scan", "Fix"]);

    let m = workflow::parse_meta("export const meta = { \"description\": 'Say \\'hi\\'' }", "greet");
    assert_eq!(m.name, "greet");
    assert_eq!(m.description, "Say 'hi'");
    assert!(m.phases.is_empty());

    let m = workflow::parse_meta("export default function () {}", "bare");
    assert_eq!(m, workflow::Meta { name: "bare".into(), ..Default::default() });

    let m = workflow::parse_meta("export const meta = { name: 'unclosed', description: 'still read'", "x");
    assert_eq!((m.name.as_str(), m.description.as_str()), ("unclosed", "still read"));

    assert_eq!(workflow::note_title(&workflow::parse_meta(SCRIPT, "review")), "review-changes: Review the diff, then fix what it finds");
}

#[test]
fn save_is_idempotent_and_updates_one_note() {
    let (_d, v, proj, file) = setup();
    let before = commits(&v);
    let saved = workflow::save(&v, std::slice::from_ref(&file), None, false, &proj).unwrap();
    assert_eq!(saved[0].action, "added");
    assert_eq!(saved[0].project.as_deref(), Some("demo-app"));
    assert_eq!(saved[0].script, "projects/demo-app/workflows/review.js");
    assert_eq!(commits(&v), before + 1);
    assert_eq!(fs::read_to_string(v.root.join(&saved[0].script)).unwrap(), SCRIPT);

    let n = v.get(&saved[0].note_id).unwrap();
    assert_eq!(n.kind, "workflow");
    assert!(n.has_tag("workflow"));
    assert_eq!(n.field("workflow_name").and_then(yaml_scalar_string).as_deref(), Some("review"));
    assert_eq!(n.field("when_to_use").and_then(yaml_scalar_string).as_deref(), Some("after a feature branch is ready"));
    assert!(n.body.contains(".claude/workflows/review.js"));
    assert!(n.body.contains("- Scan"));

    let other_cwd = tempfile::tempdir().unwrap();
    let again = workflow::save(&v, std::slice::from_ref(&file), Some("demo-app"), false, other_cwd.path()).unwrap();
    assert_eq!(again[0].action, "unchanged");
    assert_eq!(commits(&v), before + 1);

    let detected = workflow::save(&v, std::slice::from_ref(&file), None, false, other_cwd.path());
    assert_eq!(detected.unwrap()[0].action, "unchanged", "the project is detected from the file location");

    fs::write(&file, SCRIPT.replace("Review the diff", "Review every diff")).unwrap();
    let upd = workflow::save(&v, &[file], None, false, &proj).unwrap();
    assert_eq!(upd[0].action, "updated");
    assert_eq!(upd[0].note_id, saved[0].note_id);
    assert_eq!(commits(&v), before + 2);
    let notes: Vec<_> = v.load_notes().into_iter().filter(|n| n.kind == "workflow").collect();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].title.contains("Review every diff"));

    let ctx = ops::context(&v, Some("demo-app"), 10).unwrap();
    assert!(ctx.contains("Workflows: review (Review every diff"), "{ctx}");

    let lone = tempfile::tempdir().unwrap();
    let stray = lone.path().join("stray.js");
    fs::write(&stray, "export default 1").unwrap();
    assert!(workflow::save(&v, std::slice::from_ref(&stray), None, false, lone.path()).unwrap_err().to_string().contains("no project detected"));
    let g = workflow::save(&v, &[stray], None, true, lone.path()).unwrap();
    assert_eq!(g[0].script, "global/workflows/stray.js");
    assert_eq!(workflow::list(&v, &Scope::All).len(), 2);
    assert_eq!(workflow::list(&v, &Scope::Global).len(), 1);
}

#[test]
fn install_refuses_to_overwrite_differing_files() {
    let (d, v, proj, file) = setup();
    workflow::save(&v, &[file], None, false, &proj).unwrap();

    let clone = d.path().join("demo-app-clone");
    fs::create_dir_all(&clone).unwrap();
    let r = workflow::install(&v, Some("demo-app"), &clone, false).unwrap();
    assert_eq!(r.installed, vec!["review"]);
    let local = clone.join(".claude/workflows/review.js");
    assert_eq!(fs::read_to_string(&local).unwrap(), SCRIPT);

    let r = workflow::install(&v, Some("demo-app"), &clone, false).unwrap();
    assert_eq!(r.unchanged, vec!["review"]);

    fs::write(&local, "local edit").unwrap();
    let r = workflow::install(&v, Some("demo-app"), &clone, false).unwrap();
    assert_eq!(r.differ, vec!["review"]);
    assert!(r.installed.is_empty());
    assert_eq!(fs::read_to_string(&local).unwrap(), "local edit");
    assert!(workflow::install_text(&r).contains("--force"));

    let r = workflow::install(&v, Some("demo-app"), &clone, true).unwrap();
    assert_eq!(r.installed, vec!["review"]);
    assert_eq!(fs::read_to_string(&local).unwrap(), SCRIPT);

    assert_eq!(workflow::target_dir(&v, "demo-app", None, &proj.join(".claude")).unwrap(), PathBuf::from(breadcrumb::util::path_str(&proj)));
    let elsewhere = tempfile::tempdir().unwrap();
    assert_eq!(workflow::target_dir(&v, "demo-app", None, elsewhere.path()).unwrap(), PathBuf::from(breadcrumb::util::path_str(&proj)));
    assert_eq!(workflow::target_dir(&v, "demo-app", Some(Path::new("sub")), elsewhere.path()).unwrap(), elsewhere.path().join("sub"));
}

#[test]
fn status_reports_every_state() {
    let (_d, v, proj, file) = setup();
    let wf = proj.join(".claude/workflows");
    for name in ["older", "gone"] {
        fs::write(wf.join(format!("{name}.js")), format!("export const meta = {{ name: '{name}' }}")).unwrap();
    }
    let all: Vec<PathBuf> = ["review", "older", "gone"].iter().map(|n| wf.join(format!("{n}.js"))).collect();
    workflow::save(&v, &all, None, false, &proj).unwrap();

    fs::write(&file, "edited after save").unwrap();
    fs::write(wf.join("older.js"), "stale copy").unwrap();
    let older = fs::File::options().write(true).open(wf.join("older.js")).unwrap();
    older.set_modified(SystemTime::now() - Duration::from_secs(86_400 * 30)).unwrap();
    drop(older);
    fs::remove_file(wf.join("gone.js")).unwrap();
    fs::write(wf.join("draft.js"), "export default 0").unwrap();
    fs::write(wf.join("same.js"), "export default 1").unwrap();
    workflow::save(&v, &[wf.join("same.js")], None, false, &proj).unwrap();

    let st = workflow::status(&v, Some("demo-app"), &proj).unwrap();
    let state = |n: &str| st.iter().find(|s| s.name == n).map(|s| s.state);
    assert_eq!(state("review"), Some(State::LocalNewer));
    assert_eq!(state("older"), Some(State::VaultNewer));
    assert_eq!(state("gone"), Some(State::MissingLocally));
    assert_eq!(state("draft"), Some(State::OnlyLocal));
    assert_eq!(state("same"), Some(State::Same));
    assert_eq!(st.len(), 5);
}

#[test]
fn init_adds_the_workflow_kind_to_existing_vaults() {
    let (_d, v) = common::vault();
    let k = v.root.join("kinds/workflow.toml");
    assert!(k.exists());
    fs::remove_file(&k).unwrap();
    let (_, rep) = Vault::init(&v.root, None).unwrap();
    assert_eq!(rep.created_files, vec!["kinds/workflow.toml"]);
    let kd = v.require_kind("workflow").unwrap();
    let names: Vec<&str> = kd.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["script", "workflow_name", "when_to_use"]);
    let (_, rep) = Vault::init(&v.root, None).unwrap();
    assert!(rep.created_files.is_empty());
}

#[test]
fn install_into_a_repo_that_ignores_the_scripts_says_so() {
    let (d, v, proj, file) = setup();
    workflow::save(&v, &[file], None, false, &proj).unwrap();
    let repo = d.path().join("ignoring-clone");
    fs::create_dir_all(&repo).unwrap();
    common::git(&repo, &["init", "-q"]);
    let r = workflow::install(&v, Some("demo-app"), &repo, false).unwrap();
    assert!(r.ignored_by.is_none() && !workflow::install_text(&r).contains("git ignores"));

    fs::write(repo.join(".gitignore"), "target/\n.claude/\n").unwrap();
    let r = workflow::install(&v, Some("demo-app"), &repo, false).unwrap();
    assert_eq!(r.ignored_by.as_deref(), Some(".gitignore:2 .claude/"));
    assert!(workflow::install_text(&r).contains("note: git ignores them here (.gitignore:2 .claude/), keep them out of the repo's commits"));
}

/// A save from another PC: only the vault copy changes.
fn save_elsewhere(v: &Vault, root: &Path, name: &str, text: &str) {
    let other = root.join("other-pc").join(".claude").join("workflows");
    fs::create_dir_all(&other).unwrap();
    let f = other.join(format!("{name}.js"));
    fs::write(&f, text).unwrap();
    workflow::save(v, &[f], Some("demo-app"), false, root).unwrap();
}

fn stored(v: &Vault, name: &str) -> String {
    let w = workflow::list(v, &Scope::Project { slug: "demo-app".into(), with_global: false }).into_iter().find(|w| w.name == name).unwrap();
    fs::read_to_string(w.path).unwrap()
}

fn actions(r: &workflow::SyncReport) -> Vec<(String, SyncAction, bool)> {
    r.files.iter().map(|f| (f.name.clone(), f.action, f.forced)).collect()
}

fn age(path: &Path, days: u64) {
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(86_400 * days)).unwrap();
}

#[test]
fn sync_copies_each_side_to_the_other_by_what_changed() {
    let (d, v, proj, file) = setup();
    let wf = proj.join(".claude/workflows");
    workflow::save(&v, &[file.clone()], None, false, &proj).unwrap();
    fs::write(wf.join("draft.js"), "export const meta = { name: 'draft' }").unwrap();
    save_elsewhere(&v, d.path(), "gone", "export const meta = { name: 'gone' }");

    let r = workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();
    assert_eq!(
        actions(&r),
        vec![("gone".into(), SyncAction::ToLocal, false), ("review".into(), SyncAction::Same, false), ("draft".into(), SyncAction::ToVault, false)]
    );
    assert_eq!(fs::read_to_string(wf.join("gone.js")).unwrap(), "export const meta = { name: 'gone' }");
    assert_eq!(stored(&v, "draft"), "export const meta = { name: 'draft' }");

    // The vault copy changed elsewhere and is older than the local file, the recorded base still sends it here.
    save_elsewhere(&v, d.path(), "review", "vault edit 2");
    fs::write(&file, SCRIPT).unwrap();
    let r = workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();
    assert_eq!(actions(&r)[2], ("review".into(), SyncAction::ToLocal, false));
    assert_eq!(fs::read_to_string(&file).unwrap(), "vault edit 2");

    fs::write(&file, "local edit 3").unwrap();
    age(&file, 30);
    let r = workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();
    assert_eq!(actions(&r)[2], ("review".into(), SyncAction::ToVault, false));
    assert_eq!(stored(&v, "review"), "local edit 3");

    let r = workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();
    assert!(r.files.iter().all(|f| f.action == SyncAction::Same), "{:?}", actions(&r));
    assert_eq!(r.files.len(), 3);
}

#[test]
fn sync_without_a_base_takes_the_newer_side() {
    let (d, v, proj, file) = setup();
    save_elsewhere(&v, d.path(), "review", "vault copy");
    age(&file, 30);
    let r = workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();
    assert_eq!(actions(&r), vec![("review".into(), SyncAction::ToLocal, false)]);
    assert_eq!(fs::read_to_string(&file).unwrap(), "vault copy");
}

#[test]
fn sync_reports_a_conflict_and_force_takes_the_newer_side() {
    let (d, v, proj, file) = setup();
    workflow::save(&v, &[file.clone()], None, false, &proj).unwrap();
    workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();

    save_elsewhere(&v, d.path(), "review", "vault side");
    fs::write(&file, "local side").unwrap();
    let r = workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();
    assert_eq!(actions(&r), vec![("review".into(), SyncAction::Conflict, false)]);
    assert_eq!(r.conflicts(), vec!["review"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), "local side");
    assert_eq!(stored(&v, "review"), "vault side");
    assert!(workflow::sync_text(&r).contains("--force"));

    // Still a conflict on the next run, the base only moves when a file is settled.
    let r = workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();
    assert_eq!(r.conflicts(), vec!["review"]);

    age(&file, 30);
    let r = workflow::sync(&v, Some("demo-app"), &proj, true, false, &proj).unwrap();
    assert_eq!(actions(&r), vec![("review".into(), SyncAction::ToLocal, true)]);
    assert_eq!(fs::read_to_string(&file).unwrap(), "vault side");
    let r = workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();
    assert_eq!(actions(&r), vec![("review".into(), SyncAction::Same, false)]);
}

fn git_repo(dir: &Path) {
    common::git(dir, &["init", "-q"]);
    common::git(dir, &["config", "user.email", "test@example.com"]);
    common::git(dir, &["config", "user.name", "test"]);
    common::git(dir, &["config", "core.hooksPath", "no-hooks"]);
    common::git(dir, &["config", "commit.gpgsign", "false"]);
}

#[test]
fn sync_commit_commits_only_the_workflow_files_it_changed() {
    let (d, v, proj, file) = setup();
    git_repo(&proj);
    fs::write(proj.join("notes.txt"), "one").unwrap();
    common::git(&proj, &["add", "-A"]);
    common::git(&proj, &["commit", "-q", "-m", "init"]);
    workflow::save(&v, &[file.clone()], None, false, &proj).unwrap();
    workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();

    save_elsewhere(&v, d.path(), "review", "from the vault");
    save_elsewhere(&v, d.path(), "fresh", "new one");
    fs::write(proj.join("notes.txt"), "staged, not ours").unwrap();
    common::git(&proj, &["add", "notes.txt"]);
    let r = workflow::sync(&v, Some("demo-app"), &proj, false, true, &proj).unwrap();
    assert!(r.commit.is_some());
    assert_eq!(common::git(&proj, &["log", "-1", "--format=%B"]).trim(), workflow::SYNC_COMMIT_MSG);
    let files = common::git(&proj, &["show", "--name-only", "--format=", "HEAD"]);
    assert_eq!(files.lines().collect::<Vec<_>>(), vec![".claude/workflows/fresh.js", ".claude/workflows/review.js"]);
    assert_eq!(common::git(&proj, &["diff", "--cached", "--name-only"]), "notes.txt");
    assert_eq!(common::git(&proj, &["rev-list", "--count", "HEAD"]), "2");

    // Nothing changed, nothing committed.
    let r = workflow::sync(&v, Some("demo-app"), &proj, false, true, &proj).unwrap();
    assert_eq!(r.commit, None);
    assert_eq!(common::git(&proj, &["rev-list", "--count", "HEAD"]), "2");
}

#[test]
fn sync_commit_leaves_ignored_workflow_files_out() {
    let (d, v, proj, file) = setup();
    git_repo(&proj);
    fs::write(proj.join(".gitignore"), ".claude/\n").unwrap();
    common::git(&proj, &["add", "-A"]);
    common::git(&proj, &["commit", "-q", "-m", "init"]);
    workflow::save(&v, &[file], None, false, &proj).unwrap();
    save_elsewhere(&v, d.path(), "fresh", "new one");
    let r = workflow::sync(&v, Some("demo-app"), &proj, false, true, &proj).unwrap();
    assert_eq!((r.commit.clone(), r.ignored.clone()), (None, vec!["fresh".to_string()]));
    assert_eq!(common::git(&proj, &["rev-list", "--count", "HEAD"]), "1");
    assert!(workflow::sync_text(&r).contains("git ignores: fresh"));
}

#[test]
fn digest_names_drifted_workflows_in_one_line() {
    let (d, v, proj, file) = setup();
    let wf = proj.join(".claude/workflows");
    fs::write(wf.join("land.js"), "export const meta = { name: 'land' }").unwrap();
    workflow::save(&v, &[file.clone(), wf.join("land.js")], None, false, &proj).unwrap();
    let digest = |v: &Vault| breadcrumb::digest::context_with(v, Some("demo-app"), ContextOpts { cwd: Some(proj.clone()), ..Default::default() }).unwrap();
    assert!(!digest(&v).contains("drift"), "{}", digest(&v));

    fs::write(&file, "local edit").unwrap();
    fs::write(wf.join("draft.js"), "export default 0").unwrap();
    save_elsewhere(&v, d.path(), "land", "vault edit");
    age(&wf.join("land.js"), 30);
    let text = digest(&v);
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("drift")).collect();
    assert_eq!(
        lines,
        vec!["Workflows drift from the vault: land (vault newer), review (local newer), draft (only local), run `breadcrumb workflow sync`"]
    );

    workflow::sync(&v, Some("demo-app"), &proj, false, false, &proj).unwrap();
    assert!(!digest(&v).contains("drift"));
}

#[test]
fn global_workflows_install_check_and_sync_with_global_and_a_project_run_points_at_them() {
    let (d, v, proj, file) = setup();
    workflow::save(&v, &[file], None, true, &proj).unwrap();
    let fresh = d.path().join("other-machine");
    fs::create_dir_all(&fresh).unwrap();

    let r = workflow::install(&v, Some("demo-app"), &fresh, false).unwrap();
    assert!(r.installed.is_empty() && r.hint.contains("1 global") && r.hint.contains("--global"), "{r:?}");
    let (slug, dir) = workflow::resolve_target(&v, None, true, Some(&fresh), &fresh).unwrap();
    assert!(slug.is_none() && dir == fresh);
    let r = workflow::install(&v, None, &fresh, false).unwrap();
    assert!(r.global && r.installed == vec!["review"], "{r:?}");
    let st = workflow::status(&v, None, &fresh).unwrap();
    assert_eq!(st.len(), 1, "{st:?}");

    fs::write(fresh.join(".claude/workflows/review.js"), format!("{SCRIPT}\n// tweak\n")).unwrap();
    let s = workflow::sync(&v, None, &fresh, false, false, &fresh).unwrap();
    assert!(s.global && !s.files.is_empty(), "{s:?}");
    assert!(fs::read_to_string(v.root.join("global/workflows/review.js")).unwrap().contains("// tweak"));
}

#[test]
fn cli_sync_exits_1_on_a_conflict_and_0_once_forced() {
    let (d, v, proj, file) = setup();
    workflow::save(&v, &[file.clone()], None, false, &proj).unwrap();
    let sync = |extra: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_crumb"))
            .args(["workflow", "sync", "--project", "demo-app"])
            .args(extra)
            .current_dir(&proj)
            .env("BREADCRUMB_HOME", &v.root)
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("BREADCRUMB_SESSION")
            .output()
            .unwrap()
    };
    assert_eq!(sync(&[]).status.code(), Some(0));
    save_elsewhere(&v, d.path(), "review", "vault side");
    fs::write(&file, "local side").unwrap();
    let o = sync(&[]);
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stdout));
    assert!(String::from_utf8_lossy(&o.stdout).contains("conflict"));
    assert_eq!(sync(&["--force"]).status.code(), Some(0));
}

#[test]
fn syncs_of_two_checkouts_at_once_both_keep_their_last_sync() {
    let (d, v, proj, file) = setup();
    workflow::save(&v, &[file.clone()], None, false, &proj).unwrap();
    let other = d.path().join("demo-copy");
    fs::create_dir_all(other.join(".claude").join("workflows")).unwrap();
    std::thread::scope(|s| {
        for dir in [&proj, &other] {
            let v = &v;
            s.spawn(move || {
                for _ in 0..5 {
                    workflow::sync(v, Some("demo-app"), dir, false, false, dir).unwrap();
                }
            });
        }
    });
    let state = fs::read_to_string(v.root.join(".local").join("workflow-sync.json")).unwrap();
    let keys = serde_json::from_str::<serde_json::Value>(&state).unwrap().as_object().unwrap().len();
    assert_eq!(keys, 2, "{state}");
}

#[test]
fn install_warns_about_absolute_paths_missing_on_this_machine() {
    let (d, v, proj, _) = setup();
    let here = d.path().to_string_lossy().replace('\\', "\\\\");
    let script = proj.join("port.js");
    fs::write(&script, format!("const out = 'Q:\\\\nowhere-xyz\\\\renders';\nconst repo = \"/home/nobody-xyz/app\";\nconst ok = '{here}';\nconst tpl = 'C:/Users/<you>/dev';\nexport default 1\n")).unwrap();
    workflow::save(&v, &[script], None, false, &proj).unwrap();
    let r = workflow::install(&v, Some("demo-app"), &d.path().join("clone"), false).unwrap();
    assert_eq!(r.missing_paths.len(), 1, "{:?}", r.missing_paths);
    assert_eq!(r.missing_paths[0].1, vec![r"Q:\nowhere-xyz\renders".to_string(), "/home/nobody-xyz/app".to_string()]);
    let text = workflow::install_text(&r);
    assert!(text.contains(r"warning: port names paths missing on this machine (Q:\nowhere-xyz\renders, /home/nobody-xyz/app)"), "{text}");
}
