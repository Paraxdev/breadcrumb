mod common;

use anyhow::Result;
use breadcrumb::secrets::{self, Backend, Io, RunSpec, Store, mask::Masker};
use std::io::Write;
use std::process::Command;
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

#[derive(Default)]
struct FakeIo {
    stdin_tty: bool,
    stdout_tty: bool,
    agent: bool,
    typed: Mutex<Vec<String>>,
    piped: Vec<u8>,
}

impl Io for FakeIo {
    fn stdin_is_tty(&self) -> bool {
        self.stdin_tty
    }
    fn stdout_is_tty(&self) -> bool {
        self.stdout_tty
    }
    fn agent_session(&self) -> bool {
        self.agent
    }
    fn hidden_line(&self, _: &str) -> Result<Zeroizing<String>> {
        Ok(Zeroizing::new(self.typed.lock().unwrap().remove(0)))
    }
    fn read_stdin(&self) -> Result<Zeroizing<Vec<u8>>> {
        Ok(Zeroizing::new(self.piped.clone()))
    }
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Sink {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

fn store(backend: Backend) -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::at(d.path().join("secrets"));
    s.init(backend).unwrap();
    (d, s)
}

fn echo(var: &str) -> Vec<String> {
    let line = if cfg!(windows) { format!("echo before-%{var}%-after") } else { format!("echo before-${var}-after") };
    if cfg!(windows) { vec!["cmd".into(), "/c".into(), line] } else { vec!["sh".into(), "-c".into(), line] }
}

fn run_with(s: &Store, spec: &RunSpec, cmd: &[String]) -> (i32, String, String) {
    let (o, e) = (Sink::default(), Sink::default());
    let code = secrets::run(s, spec, cmd, Box::new(o.clone()), Box::new(e.clone())).unwrap();
    (code, o.text(), e.text())
}

fn spec(env: &[(&str, &str)]) -> RunSpec {
    RunSpec { env: env.iter().map(|(v, n)| (v.to_string(), n.to_string())).collect(), files: vec![] }
}

#[test]
fn user_mode_round_trip_with_the_native_backend() {
    let (_d, s) = store(Backend::Native);
    assert!(s.set("blitz/panel-key", b"tok-1234567890", Some("panel")).unwrap());
    assert!(!s.set("blitz/panel-key", b"tok-1234567890", None).unwrap(), "a second set is an update");
    s.set("other", b"zzz-other-value", None).unwrap();
    let list = s.list().unwrap();
    assert_eq!(list.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["blitz/panel-key", "other"]);
    assert_eq!(list[0].note.as_deref(), Some("panel"), "an update without a note keeps the note");
    assert!(!format!("{list:?}").contains("tok-1234567890"));
    let (code, out, _) = run_with(&s, &spec(&[("TOK", "blitz/panel-key")]), &echo("TOK"));
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "before-***-after", "{out}");
    let file = std::fs::read_to_string(s.path()).unwrap();
    assert!(!file.contains("tok-1234567890") && file.contains("\"wrap\": \"dpapi\"") == cfg!(windows), "{file}");
    s.remove("other").unwrap();
    assert_eq!(s.list().unwrap().len(), 1);
    assert!(s.remove("other").is_err());
}

#[test]
fn the_key_file_backend_keeps_the_key_beside_the_store_not_in_it() {
    let (_d, s) = store(Backend::File);
    s.set("a", b"value-aaaaaaaa", None).unwrap();
    let key_file = std::fs::read_to_string(s.dir.join("master.key")).unwrap();
    assert_eq!(key_file.trim().len(), 64);
    assert!(!std::fs::read_to_string(s.path()).unwrap().contains(key_file.trim()));
    let (_, out, _) = run_with(&s, &spec(&[("V", "a")]), &echo("V"));
    assert_eq!(out.trim(), "before-***-after");
    #[cfg(unix)]
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(s.dir.join("master.key")).unwrap().permissions()) & 0o777, 0o600);
}

#[test]
fn run_passes_the_exit_code_through_and_masks_stderr() {
    let (_d, s) = store(Backend::File);
    s.set("k", b"abcdef-secret", None).unwrap();
    let cmd: Vec<String> = if cfg!(windows) { vec!["cmd".into(), "/c".into(), "echo %K% 1>&2 & exit 7".into()] } else { vec!["sh".into(), "-c".into(), "echo $K >&2; exit 7".into()] };
    let (code, out, err) = run_with(&s, &spec(&[("K", "k")]), &cmd);
    assert_eq!((code, out.trim(), err.trim()), (7, "", "***"));
}

#[test]
fn run_file_hands_over_a_path_and_deletes_the_file_afterwards() {
    let (_d, s) = store(Backend::File);
    s.set("keyfile", b"-----BEGIN KEY-----\nline-one-of-the-key\nline-two-of-the-key\n-----END KEY-----", None).unwrap();
    let cmd: Vec<String> = if cfg!(windows) { vec!["cmd".into(), "/c".into(), "echo %KF%& type %KF%".into()] } else { vec!["sh".into(), "-c".into(), "echo $KF; cat $KF".into()] };
    let sp = RunSpec { env: vec![], files: vec![("KF".into(), "keyfile".into())] };
    let (code, out, _) = run_with(&s, &sp, &cmd);
    assert_eq!(code, 0);
    assert!(out.contains("***") && !out.contains("line-one") && !out.contains("line-two"), "{out}");
    let path = out.lines().next().unwrap().trim().trim_end_matches('*').to_string();
    assert!(path.contains("crumb-secret-"), "{out}");
    assert!(!std::path::Path::new(&path).exists(), "the temp file is gone");
}

#[test]
fn run_refuses_unknown_names_and_bad_specs() {
    let (_d, s) = store(Backend::File);
    let sink = || -> Box<dyn Write + Send> { Box::new(Sink::default()) };
    let err = secrets::run(&s, &spec(&[("X", "nope")]), &echo("X"), sink(), sink()).unwrap_err();
    assert!(err.to_string().contains("no secret named 'nope'"), "{err}");
    assert!(secrets::run(&s, &spec(&[]), &echo("X"), sink(), sink()).is_err());
    assert!(RunSpec::parse_pair("1BAD=a").is_err() && RunSpec::parse_pair("novalue").is_err() && RunSpec::parse_pair("OK=Bad").is_err());
    assert_eq!(RunSpec::parse_pair("TOKEN=blitz/x").unwrap(), ("TOKEN".to_string(), "blitz/x".to_string()));
}

#[test]
fn an_entry_moved_to_another_name_does_not_decrypt() {
    let (_d, s) = store(Backend::File);
    s.set("alpha", b"alpha-value-1", None).unwrap();
    s.set("beta", b"beta-value-22", None).unwrap();
    let mut j: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(s.path()).unwrap()).unwrap();
    let (a, b) = (j["entries"]["alpha"].clone(), j["entries"]["beta"].clone());
    j["entries"]["alpha"]["nonce"] = b["nonce"].clone();
    j["entries"]["alpha"]["ct"] = b["ct"].clone();
    j["entries"]["beta"]["nonce"] = a["nonce"].clone();
    j["entries"]["beta"]["ct"] = a["ct"].clone();
    std::fs::write(s.path(), serde_json::to_string(&j).unwrap()).unwrap();
    let sink = || -> Box<dyn Write + Send> { Box::new(Sink::default()) };
    for name in ["alpha", "beta"] {
        let err = secrets::run(&s, &spec(&[("V", name)]), &echo("V"), sink(), sink()).unwrap_err();
        assert!(err.to_string().contains("does not decrypt"), "{err}");
    }
}

#[test]
fn a_changed_ciphertext_does_not_decrypt() {
    let (_d, s) = store(Backend::File);
    s.set("alpha", b"alpha-value-1", None).unwrap();
    let mut j: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(s.path()).unwrap()).unwrap();
    let ct = j["entries"]["alpha"]["ct"].as_str().unwrap().to_string();
    j["entries"]["alpha"]["ct"] = format!("{}{}", if ct.starts_with('0') { "1" } else { "0" }, &ct[1..]).into();
    std::fs::write(s.path(), serde_json::to_string(&j).unwrap()).unwrap();
    let sink = || -> Box<dyn Write + Send> { Box::new(Sink::default()) };
    assert!(secrets::run(&s, &spec(&[("V", "alpha")]), &echo("V"), sink(), sink()).is_err());
}

fn masked(m: &mut Masker, chunks: &[&[u8]]) -> String {
    let mut out = vec![];
    for c in chunks {
        m.feed(c, &mut out);
    }
    m.finish(&mut out);
    String::from_utf8(out).unwrap()
}

#[test]
fn the_masker_replaces_a_value_split_across_chunks() {
    let pats = || vec![b"sk-live-12345".to_vec()];
    assert_eq!(masked(&mut Masker::new(pats()), &[b"a sk-live-12345 b"]), "a *** b");
    assert_eq!(masked(&mut Masker::new(pats()), &[b"a sk-li", b"ve-123", b"45 b"]), "a *** b");
    let text = b"x sk-live-12345 y sk-live-12345";
    let bytes: Vec<&[u8]> = text.chunks(1).collect();
    assert_eq!(masked(&mut Masker::new(pats()), &bytes), "x *** y ***");
    for cut in 0..text.len() {
        assert_eq!(masked(&mut Masker::new(pats()), &[&text[..cut], &text[cut..]]), "x *** y ***", "cut at {cut}");
    }
}

#[test]
fn the_masker_flushes_a_held_tail_that_never_became_a_value() {
    let mut m = Masker::new(vec![b"secret-value".to_vec()]);
    assert_eq!(masked(&mut m, &[b"ends with secret-v"]), "ends with secret-v");
    let mut m = Masker::new(vec![b"secret-value".to_vec()]);
    let mut out = vec![];
    m.feed(b"abc secret-v", &mut out);
    assert_eq!(out, b"abc ", "only the possible start of a value waits");
}

#[test]
fn the_masker_handles_several_values_and_overlap() {
    let mut m = Masker::new(vec![b"abcd".to_vec(), b"abcdefgh".to_vec(), b"zz-other".to_vec()]);
    assert_eq!(masked(&mut m, &[b"1 abcdefgh 2 abcd 3 zz-ot", b"her 4 abc"]), "1 *** 2 *** 3 *** 4 abc");
    let mut m = Masker::new(vec![]);
    assert_eq!(masked(&mut m, &[b"nothing to mask"]), "nothing to mask");
}

#[test]
fn reveal_prints_only_to_a_real_terminal_on_both_ends() {
    let (_d, s) = store(Backend::File);
    s.set("k", b"the-secret-value", None).unwrap();
    let io = |stdin_tty, stdout_tty, agent| FakeIo { stdin_tty, stdout_tty, agent, ..Default::default() };
    for (i, o, a) in [(false, false, false), (true, false, false), (false, true, false), (true, true, true)] {
        let mut out = vec![];
        let err = s.reveal("k", &io(i, o, a), &mut out).unwrap_err();
        assert!(err.to_string().contains("secret run") && out.is_empty(), "{err}");
        assert!(!err.to_string().contains("the-secret-value"));
    }
    let mut out = vec![];
    s.reveal("k", &io(true, true, false), &mut out).unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "the-secret-value\n");
}

#[test]
fn set_reads_the_value_twice_from_a_terminal_or_from_stdin() {
    let io = FakeIo { stdin_tty: true, typed: Mutex::new(vec!["v1-abcdefgh".into(), "v1-abcdefgh".into()]), ..Default::default() };
    assert_eq!(&**Store::read_value(&io, false).unwrap(), b"v1-abcdefgh");
    let io = FakeIo { stdin_tty: true, typed: Mutex::new(vec!["one".into(), "two".into()]), ..Default::default() };
    assert!(Store::read_value(&io, false).unwrap_err().to_string().contains("differ"));
    let io = FakeIo { stdin_tty: false, ..Default::default() };
    assert!(Store::read_value(&io, false).unwrap_err().to_string().contains("--stdin"));
    let io = FakeIo { piped: b"from-a-pipe\r\n".to_vec(), ..Default::default() };
    assert_eq!(&**Store::read_value(&io, true).unwrap(), b"from-a-pipe");
}

#[test]
fn values_and_names_are_validated() {
    let (_d, s) = store(Backend::File);
    for ok in ["a", "blitz/panel-key", "x_y.z-1", "0day/key"] {
        assert!(secrets::valid_name(ok).is_ok(), "{ok}");
    }
    for bad in ["", "Upper", "has space", "/lead", "trail/", "a//b", "a/../b", "-dash", ".dot", "a=b", "caf\u{e9}", &"a".repeat(129)] {
        assert!(secrets::valid_name(bad).is_err(), "{bad}");
    }
    assert!(s.set("Bad", b"v", None).is_err());
    assert!(s.set("ok", b"", None).is_err());
    assert!(s.set("ok", &[0xff, 0xfe], None).is_err());
    assert!(s.set("ok", b"a\0b", None).is_err());
    assert!(s.init(Backend::File).is_err(), "init does not overwrite a store");
}

#[test]
fn the_store_cannot_sit_in_a_vault_or_a_git_folder() {
    let d = tempfile::tempdir().unwrap();
    let vault = d.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    assert!(secrets::outside_vault(&vault.join("secrets"), Some(&vault)).is_err());
    assert!(secrets::outside_vault(&vault, Some(&vault)).is_err());
    assert!(secrets::outside_vault(&d.path().join("proj").join(".breadcrumb").join("s"), Some(&vault)).is_err());
    assert!(secrets::outside_vault(&d.path().join("proj").join(".git"), None).is_err());
    assert!(secrets::outside_vault(&d.path().join("vault-sibling"), Some(&vault)).is_ok());
    assert!(secrets::outside_vault(&d.path().join(".breadcrumb-secrets"), Some(&vault)).is_ok());
}

fn crumb(home: &std::path::Path, dir: &std::path::Path, stdin: Option<&str>, args: &[&str]) -> (i32, String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_crumb"));
    c.args(args).env("BREADCRUMB_HOME", home).env("BREADCRUMB_SECRETS_DIR", dir).env_remove("CLAUDECODE").env_remove("CLAUDE_CODE_SESSION_ID").env_remove("BREADCRUMB_SESSION");
    c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = c.spawn().unwrap();
    drop(child.stdin.take().map(|mut i| i.write_all(stdin.unwrap_or("").as_bytes())));
    let o = child.wait_with_output().unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

#[test]
fn the_cli_stores_lists_runs_and_never_prints_a_value() {
    common::isolate();
    let d = tempfile::tempdir().unwrap();
    let (home, dir) = (d.path().join("home"), d.path().join("store"));
    let (code, _, err) = crumb(&home, &dir, None, &["secret", "init"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(crumb(&home, &dir, None, &["secret", "init"]).0, 1, "a second init is refused");
    let value = "hunter2-very-secret";
    let (code, _, err) = crumb(&home, &dir, Some(&format!("{value}\n")), &["secret", "set", "blitz/panel-key", "--stdin", "--note", "panel login"]);
    assert_eq!(code, 0, "{err}");
    let (code, out, _) = crumb(&home, &dir, None, &["secret", "list"]);
    assert!(code == 0 && out.contains("blitz/panel-key") && out.contains("panel login") && !out.contains(value), "{out}");
    let (_, json, _) = crumb(&home, &dir, None, &["--json", "secret", "list"]);
    assert!(json.contains("\"name\": \"blitz/panel-key\"") && !json.contains(value), "{json}");
    let mut run = vec!["secret", "run", "--env", "TOK=blitz/panel-key", "--"];
    let line = if cfg!(windows) { ["cmd", "/c", "echo got-%TOK%"] } else { ["sh", "-c", "echo got-$TOK"] };
    run.extend(line);
    let (code, out, err) = crumb(&home, &dir, None, &run);
    assert!(code == 0 && out.trim() == "got-***", "{out} {err}");
    let (code, out, err) = crumb(&home, &dir, None, &["secret", "reveal", "blitz/panel-key"]);
    assert!(code != 0 && !out.contains(value) && !err.contains(value) && err.contains("secret run"), "{out} {err}");
    let (code, out, err) = crumb(&home, &dir, None, &["secrets", "set", "Bad Name", "--stdin"]);
    assert!(code != 0 && out.is_empty() && err.contains("secret name"), "{err}");
    assert!(!std::fs::read_to_string(dir.join("store.json")).unwrap().contains(value));
    assert_eq!(crumb(&home, &dir, None, &["secret", "rm", "blitz/panel-key"]).0, 0);
    assert_eq!(crumb(&home, &dir, None, &["secret", "rm", "blitz/panel-key"]).0, 1);
}

#[test]
fn a_mistyped_secret_command_leaves_no_trace_in_the_vault_usage_log() {
    common::isolate();
    let d = tempfile::tempdir().unwrap();
    let (home, dir) = (d.path().join("home"), d.path().join("store"));
    crumb(&home, &dir, None, &["init"]);
    crumb(&home, &dir, None, &["secret", "init"]);
    let pasted = "sk-pasted-by-mistake-99";
    let (code, _, _) = crumb(&home, &dir, None, &["secret", "set", "name", pasted]);
    assert_ne!(code, 0);
    let mut hits = vec![];
    for e in walkdir::WalkDir::new(&home).into_iter().flatten().filter(|e| e.file_type().is_file() && !e.path().components().any(|c| c.as_os_str() == ".git")) {
        if std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains(pasted)) {
            hits.push(e.path().to_path_buf());
        }
    }
    assert!(hits.is_empty(), "{hits:?}");
}

#[test]
fn the_cli_refuses_a_store_folder_inside_the_vault() {
    common::isolate();
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join("home");
    let (code, _, err) = crumb(&home, &home.join("secrets"), None, &["secret", "init"]);
    assert_ne!(code, 0);
    assert!(err.contains("inside the vault"), "{err}");
    assert!(!home.join("secrets").exists());
}

#[test]
fn the_mcp_secrets_tool_lists_names_and_cannot_set_or_read_a_value() {
    common::isolate();
    let defs = breadcrumb::mcp::tool_defs();
    let t = defs.iter().find(|t| t["name"] == "secrets").unwrap();
    assert!(t["inputSchema"]["properties"].as_object().unwrap().is_empty(), "the tool takes no arguments, so it cannot name a value to set");
    let d = tempfile::tempdir().unwrap();
    let store = Store::at(d.path().join("store"));
    store.init(Backend::File).unwrap();
    store.set("blitz/panel-key", b"mcp-hidden-value", Some("panel")).unwrap();
    // Note: the only test in this binary that sets the variable.
    unsafe { std::env::set_var(secrets::DIR_ENV, &store.dir) };
    let text = secrets::agent_list();
    unsafe { std::env::remove_var(secrets::DIR_ENV) };
    assert!(text.contains("blitz/panel-key  panel") && text.contains("crumb secret run --env VAR=name") && !text.contains("mcp-hidden-value"), "{text}");
    let (_vd, v) = common::vault();
    let srv = breadcrumb::mcp::Server { vault_root: v.root.clone(), cwd: d.path().to_path_buf() };
    assert!(srv.call_tool("secrets", &serde_json::Map::new()).is_ok());
}

const CHEAP: secrets::Kdf = secrets::Kdf { m_kib: 8, t: 1, p: 1 };

fn typing(lines: &[&str]) -> FakeIo {
    FakeIo { stdin_tty: true, typed: Mutex::new(lines.iter().map(|l| l.to_string()).collect()), ..Default::default() }
}

fn password_store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::at(d.path().join("secrets"));
    s.init_password("correct horse", CHEAP).unwrap();
    (d, s)
}

#[test]
fn password_mode_reports_a_wrong_password_and_accepts_the_right_one() {
    let (_d, s) = password_store();
    assert!(s.is_password().unwrap());
    assert!(!std::fs::read_to_string(s.path()).unwrap().contains("correct horse"));
    let err = s.prime(&typing(&["wrong password!"])).unwrap_err();
    assert!(err.to_string().contains("wrong password"), "{err}");
    s.prime(&typing(&["correct horse"])).unwrap();
    assert!(s.set("k", b"password-mode-value", None).unwrap());
    assert!(s.unlock("nope nope nope", 60, Backend::Native).unwrap_err().to_string().contains("wrong password"));
    let d2 = tempfile::tempdir().unwrap();
    assert!(Store::at(d2.path().join("s")).init_password("short", CHEAP).unwrap_err().to_string().contains("at least"));
}

#[test]
fn a_locked_password_store_needs_a_terminal_or_an_unlock_session() {
    let (_d, s) = password_store();
    s.prime(&typing(&["correct horse"])).unwrap();
    s.set("k", b"password-mode-value", None).unwrap();
    let fresh = Store::at(&s.dir);
    let no_tty = FakeIo::default();
    assert!(fresh.prime(&no_tty).unwrap_err().to_string().contains("unlock"));
    let sink = || -> Box<dyn Write + Send> { Box::new(Sink::default()) };
    assert!(secrets::run(&fresh, &spec(&[("V", "k")]), &echo("V"), sink(), sink()).unwrap_err().to_string().contains("locked"));
    fresh.unlock("correct horse", 3600, Backend::Native).unwrap();
    fresh.prime(&no_tty).unwrap();
    let (_, out, _) = run_with(&Store::at(&s.dir), &spec(&[("V", "k")]), &echo("V"));
    assert_eq!(out.trim(), "before-***-after", "{out}");
    assert!(!std::fs::read_to_string(s.dir.join("session.json")).unwrap().contains("correct horse"));
    assert!(fresh.lock_session());
    assert!(Store::at(&s.dir).prime(&no_tty).is_err());
}

#[test]
fn an_expired_unlock_is_ignored_and_deleted() {
    let (_d, s) = password_store();
    s.unlock("correct horse", 3600, Backend::Native).unwrap();
    let path = s.dir.join("session.json");
    let mut j: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    j["expires"] = 1.into();
    std::fs::write(&path, j.to_string()).unwrap();
    assert!(Store::at(&s.dir).prime(&FakeIo::default()).is_err());
    assert!(!path.exists());
}

#[test]
fn passwd_rewraps_the_key_and_leaves_the_entries_alone() {
    let (_d, s) = password_store();
    s.prime(&typing(&["correct horse"])).unwrap();
    s.set("k", b"password-mode-value", None).unwrap();
    let before = std::fs::read_to_string(s.path()).unwrap();
    let entry = |t: &str| serde_json::from_str::<serde_json::Value>(t).unwrap()["entries"]["k"].clone();
    assert!(s.passwd("not the password", "battery staple", CHEAP).is_err());
    s.passwd("correct horse", "battery staple", CHEAP).unwrap();
    let after = std::fs::read_to_string(s.path()).unwrap();
    assert_eq!(entry(&before), entry(&after));
    assert_ne!(before, after);
    let again = Store::at(&s.dir);
    assert!(again.prime(&typing(&["correct horse"])).is_err());
    again.prime(&typing(&["battery staple"])).unwrap();
    let mut out = vec![];
    again.reveal("k", &FakeIo { stdin_tty: true, stdout_tty: true, ..Default::default() }, &mut out).unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "password-mode-value\n");
}

#[test]
fn a_store_file_cannot_ask_for_absurd_argon2_cost() {
    let (_d, s) = password_store();
    let mut j: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(s.path()).unwrap()).unwrap();
    j["key"]["m_kib"] = 4_000_000.into();
    std::fs::write(s.path(), j.to_string()).unwrap();
    assert!(s.unlock("correct horse", 60, Backend::Native).unwrap_err().to_string().contains("unreasonable"));
}

#[test]
fn unlock_durations_parse() {
    assert_eq!(secrets::parse_duration("8h").unwrap(), 8 * 3600);
    assert_eq!(secrets::parse_duration("30m").unwrap(), 1800);
    assert_eq!(secrets::parse_duration("2d").unwrap(), 172_800);
    for bad in ["", "8", "h", "0h", "31d", "1w", "-1h"] {
        assert!(secrets::parse_duration(bad).is_err(), "{bad}");
    }
}
