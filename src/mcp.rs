//! MCP server: JSON-RPC 2.0 over newline-delimited stdio, no async runtime.

use crate::backlog::{self, BoardFilter, MoveReq};
use crate::format;
use crate::kind::{self, FieldDef, FieldType, KindDef};
use crate::note::Link;
use crate::question;
use crate::ops::{self, AddReq, ContextOpts, FieldInput, Filter, ScopeSel, SortKey, StatusFilter, UpdateReq};
use crate::vault::Vault;
use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub const SUPPORTED_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];
pub const LATEST_VERSION: &str = "2025-06-18";

pub const INSTRUCTIONS: &str = "breadcrumb is your memory and backlog across sessions. The digest comes at session start, call context if it is missing. Search before add, update not duplicate, one fact per note, no secrets. Save decisions, gotchas, preferences and handoffs, pin what every session needs, expires for one night rules. Track work with next, claim and move. Ask the user with question, act on answered items first.";

const LIST_LIMIT: usize = 20;

pub struct Server {
    pub vault_root: PathBuf,
    pub cwd: PathBuf,
}

pub fn run_stdio(vault_root: PathBuf, cwd: PathBuf) -> Result<()> {
    eprintln!("breadcrumb mcp: serving vault {} on stdio", crate::util::path_str(&vault_root));
    let srv = Server { vault_root, cwd };
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    srv.serve(stdin.lock(), stdout.lock())
}

fn rpc_error(id: Value, code: i64, msg: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

impl Server {
    pub fn serve<R: BufRead, W: Write>(&self, mut reader: R, mut writer: W) -> Result<()> {
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf)? == 0 {
                return Ok(());
            }
            // Invalid UTF-8 is a parse error for that one message, the server keeps going.
            let resp = match std::str::from_utf8(&buf) {
                Ok(line) if line.trim().is_empty() => continue,
                Ok(line) => self.handle_line(line.trim_end_matches(['\r', '\n'])),
                Err(_) => Some(rpc_error(Value::Null, -32700, "Parse error")),
            };
            if let Some(resp) = resp {
                writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
                writer.flush()?;
            }
        }
    }

    pub fn handle_line(&self, line: &str) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => return Some(rpc_error(Value::Null, -32700, "Parse error")),
        };
        match msg {
            Value::Array(items) => {
                if items.is_empty() {
                    return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
                }
                let out: Vec<Value> = items.into_iter().filter_map(|m| self.handle_message(m)).collect();
                if out.is_empty() { None } else { Some(Value::Array(out)) }
            }
            m => self.handle_message(m),
        }
    }

    pub fn handle_message(&self, msg: Value) -> Option<Value> {
        let Value::Object(obj) = msg else {
            return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            // A response from the client to a request we never send, or garbage.
            if obj.contains_key("result") || obj.contains_key("error") {
                return None;
            }
            return Some(rpc_error(id.unwrap_or(Value::Null), -32600, "Invalid Request"));
        };
        // Notifications carry no id and get no response.
        let id = id?;
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
                let version = if SUPPORTED_VERSIONS.contains(&requested) { requested } else { LATEST_VERSION };
                rpc_result(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {"name": "breadcrumb", "title": "breadcrumb knowledge vault", "version": env!("CARGO_PKG_VERSION")},
                        "instructions": INSTRUCTIONS,
                    }),
                )
            }
            "ping" => rpc_result(id, json!({})),
            "tools/list" => rpc_result(id, json!({"tools": tool_defs()})),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let defs = tool_defs();
                if !defs.iter().any(|t| t["name"] == name) {
                    let nearest = crate::util::nearest(name, defs.iter().filter_map(|t| t["name"].as_str()));
                    let near = nearest.map(|n| format!(", did you mean {n}?")).unwrap_or_default();
                    let msg = format!("Unknown tool: {name}{near}");
                    crate::usage::begin();
                    crate::usage::printed(&msg);
                    self.log_call(crate::usage::Line::new("mcp", "unknown_tool").missed(name, nearest), &Map::new());
                    return Some(rpc_error(id, -32602, &msg));
                }
                let args = match params.get("arguments") {
                    Some(Value::Object(m)) => m.clone(),
                    _ => Map::new(),
                };
                let (seen, _) = self.top_level_fields(name, &args);
                crate::usage::begin();
                let mut refused = None;
                let (text, outcome) = match self.call_tool(name, &args) {
                    Ok(text) => (format!("{text}{}", ignored_note(name, &seen)), "ok"),
                    Err(e) => {
                        eprintln!("breadcrumb mcp: tool {name} failed: {e:#}");
                        refused = crate::usage::value_miss(&e);
                        let e = format!("{e:#}");
                        let kind = if refused.is_some() { "bad_value" } else { crate::usage::kind_of(&e) };
                        (format!("error: {e}{}", arg_help(name, &seen, &e)), kind)
                    }
                };
                crate::usage::printed(&text);
                let mut line = crate::usage::Line::new(call_path(name, &seen), outcome);
                if let Some((w, h)) = refused.or_else(|| miss_of(name, &seen)) {
                    line = line.missed(&w, h.as_deref());
                }
                self.log_call(line, &seen);
                rpc_result(id, text_result(text, outcome != "ok"))
            }
            _ => rpc_error(id, -32601, &format!("Method not found: {method}")),
        })
    }

    fn vault(&self) -> Result<Vault> {
        Vault::open(&self.vault_root)
    }

    /// The call's usage line, in the project it names or the one its cwd is in, and the judgment for a miss enough
    /// sessions repeat.
    fn log_call(&self, line: crate::usage::Line, a: &Map<String, Value>) {
        let line = line.with_project(s(a, "project").as_deref());
        crate::usage::record(&self.vault_root, line.clone(), Some(&self.cwd_of(a)));
        crate::usage::adapt(&self.vault_root, &line);
    }

    fn cwd_of(&self, a: &Map<String, Value>) -> PathBuf {
        match s(a, "cwd") {
            Some(c) => crate::util::absolutize(Path::new(&c)),
            None => self.cwd.clone(),
        }
    }

    fn scope(&self, v: &Vault, a: &Map<String, Value>) -> Result<ops::Scope> {
        let p = s(a, "project");
        let is = |x: &str| p.as_deref().is_some_and(|p| p.trim().eq_ignore_ascii_case(x));
        let sel = ScopeSel { project: p.clone().filter(|_| !is("global") && !is("all")), global: b(a, "global") || is("global"), all: b(a, "all") || is("all") };
        ops::resolve_scope(v, &sel, &self.cwd_of(a))
    }

    fn question(&self, v: &Vault, a: &Map<String, Value>) -> Result<String> {
        let by = backlog::session_name(s(a, "by").as_deref());
        match s(a, "action").as_deref().unwrap_or("list") {
            "ask" => {
                let options: Vec<question::Opt> = match a.get("options") {
                    Some(Value::Array(xs)) => xs
                        .iter()
                        .map(|x| match x {
                            Value::Object(o) => question::Opt { label: s(o, "label").unwrap_or_default(), desc: s(o, "desc").unwrap_or_default() },
                            other => question::parse_options(&[other.as_str().unwrap_or_default().to_string()]).pop().unwrap_or(question::Opt { label: String::new(), desc: String::new() }),
                        })
                        .collect(),
                    _ => vec![],
                };
                let id = s(a, "id");
                let project = if id.is_none() { self.target_project(v, a)? } else { None };
                let req = question::AskReq { id, text: req_s(a, "text")?, options, multi: b(a, "multi"), free: b(a, "free"), soft: b(a, "soft"), by, project };
                let (n, q) = question::ask(v, req)?;
                Ok(question::asked_line(&n, &q))
            }
            "answer" => {
                let tokens: Vec<String> = match a.get("choices") {
                    Some(Value::Array(xs)) => xs.iter().map(s_of).collect(),
                    Some(x) => vec![s_of(x)],
                    None => vec![],
                };
                let text = s(a, "answer").or_else(|| s(a, "text"));
                let (n, q) = question::answer(v, &req_s(a, "id")?, &question::parse_choices(&tokens)?, text.as_deref(), by.as_deref().unwrap_or("user"), b(a, "replace"))?;
                Ok(format!("answered {}: {}", question::qid(&n, &q), q.answer_text()))
            }
            "ack" => Ok(match question::ack(v, &req_s(a, "id")?, by.as_deref().unwrap_or("agent"))? {
                Some(n) => format::ack("acknowledged", &n),
                None => "no unacknowledged answer".to_string(),
            }),
            "defer" => Ok(match question::defer(v, &req_s(a, "id")?, by.as_deref().unwrap_or("agent"))? {
                Some(n) => format::ack("deferred to its claimer", &n),
                None => "no answer to defer".to_string(),
            }),
            "withdraw" => Ok(format::ack("withdrew the question on", &question::withdraw(v, &req_s(a, "id")?, by.as_deref().unwrap_or("agent"))?)),
            "list" => {
                let has_scope = s(a, "project").is_some() || b(a, "global") || v.detect_project(&self.cwd_of(a)).is_some();
                let all = v.load_notes();
                let notes = if has_scope { ops::filter_notes(all.clone(), &self.scope(v, a)?, &Filter::default())? } else { all.clone() };
                let mut text: String = question::open_in(&notes).iter().map(|(n, q)| question::render(n, q)).collect();
                for n in notes.iter().filter(|n| question::answered_unseen(n)) {
                    text.push_str(&question::notice(n));
                }
                let elsewhere = question::elsewhere_line(&all, &notes);
                Ok(match (text.is_empty(), elsewhere.is_empty()) {
                    (true, true) => "no open questions".to_string(),
                    (true, false) => format!("no open questions here, {}", elsewhere.trim_end()),
                    _ => text + &elsewhere,
                })
            }
            other => bail!("action must be ask, list, answer, ack or withdraw, got '{other}'"),
        }
    }

    fn target_project(&self, v: &Vault, a: &Map<String, Value>) -> Result<Option<String>> {
        let p = s(a, "project");
        let global = b(a, "global") || p.as_deref().is_some_and(|p| p.trim().eq_ignore_ascii_case("global"));
        ops::target_project(v, p.as_deref().filter(|_| !global), global, &self.cwd_of(a))
    }

    /// Project the rows are relative to: an explicit slug, else the one detected from cwd.
    fn current(&self, v: &Vault, a: &Map<String, Value>) -> Option<String> {
        match s(a, "project").map(|p| if matches!(p.trim().to_ascii_lowercase().as_str(), "all" | "global") { p.trim().to_ascii_lowercase() } else { p }).as_deref() {
            Some("global") => None,
            Some("all") | None if b(a, "global") => None,
            Some("all") | None => v.detect_project(&self.cwd_of(a)),
            Some(p) => Some(p.to_string()),
        }
    }

    pub fn call_tool(&self, name: &str, a: &Map<String, Value>) -> Result<String> {
        let (a, notes) = self.top_level_fields(name, a);
        let writer = if matches!(name, "add" | "update" | "append") { s(&a, "by") } else { None };
        let out = crate::session::as_writer(writer.as_deref(), || self.run_tool(name, &a))?;
        Ok(notes.iter().fold(out, |o, m| format!("{o}\n{m}")))
    }

    /// Kind fields given beside `fields` on add or update moved into it, keys meant as another renamed, and a key
    /// only other kinds have dropped with a note saying so.
    fn top_level_fields(&self, name: &str, a: &Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
        let mut a = a.clone();
        let mut notes = vec![];
        let kind = if matches!(name, "add" | "update") { self.kind_fields(name, &mut a, &mut notes) } else { None };
        key_aliases(name, &mut a, &mut notes);
        if let Some(kind) = kind
            && let Ok(v) = self.vault()
        {
            let kinds = v.load_kinds();
            let (listed, extra) = (schema_keys(name), unlisted(name));
            for k in a.keys().filter(|k| !listed.contains(k) && !extra.contains(&k.as_str())).cloned().collect::<Vec<_>>() {
                let with: Vec<&str> = kinds.iter().filter(|d| d.fields.iter().any(|f| f.name == k)).map(|d| d.name.as_str()).collect();
                if !with.is_empty() {
                    a.remove(&k);
                    notes.push(format!("note: {k} not stored, a {kind} has no {k} field, kinds with it: {}", with.join(", ")));
                }
            }
        }
        (a, notes)
    }

    /// Kind fields given beside `fields`, moved into it, and the kind they were checked against.
    fn kind_fields(&self, name: &str, a: &mut Map<String, Value>, notes: &mut Vec<String>) -> Option<String> {
        let v = self.vault().ok()?;
        let kind = s(a, "kind").or_else(|| match name {
            "update" => s(a, "id").and_then(|id| v.get(&id).ok()).map(|n| n.kind),
            _ => Some(crate::config::effective(&v, s(a, "project").as_deref()).default_kind),
        });
        let def = kind.and_then(|k| v.load_kinds().into_iter().find(|d| d.name == k.trim()))?;
        let has = |f: &str| def.fields.iter().any(|d| d.name == f);
        let listed = schema_keys(name);
        let mut moved = Map::new();
        for k in a.keys().cloned().collect::<Vec<_>>() {
            if listed.contains(&k) {
                continue;
            }
            let state_word = || a.get(&k).and_then(Value::as_str).is_some_and(|x| backlog::check_state(x).is_ok());
            let to = if has(&k) {
                k.clone()
            } else if k == "status" && has("state") && state_word() {
                "state".to_string()
            } else {
                continue;
            };
            if let Some(val) = a.remove(&k) {
                notes.push(format!("note: {k} read as fields {{\"{to}\": {val}}}"));
                moved.insert(to, val);
            }
        }
        if !moved.is_empty()
            && let Value::Object(f) = a.entry("fields").or_insert_with(|| json!({}))
        {
            for (k, val) in moved {
                f.entry(k).or_insert(val);
            }
        }
        Some(def.name)
    }

    fn run_tool(&self, name: &str, a: &Map<String, Value>) -> Result<String> {
        let v = self.vault()?;
        match name {
            "context" => {
                let p = ops::digest_project(&v, s(a, "project").as_deref(), b(a, "global"), &self.cwd_of(a))?;
                ops::context_with(&v, p.as_deref(), ContextOpts { recent: u(a, "limit").unwrap_or_else(|| crate::digest::recent_rows(&v, p.as_deref(), crate::digest::CONTEXT_RECENT)), kinds: b(a, "kinds"), cwd: Some(self.cwd_of(a)), ..Default::default() })
            }
            "search" => {
                let q = req_s(a, "query")?;
                let sc = self.scope(&v, a)?;
                let r = ops::search(&v, &q, &sc, &filter(a)?)?;
                Ok(format::search_rows(&r, self.current(&v, a).as_deref()))
            }
            "list" => {
                let sc = self.scope(&v, a)?;
                let mut f = filter(a)?;
                f.limit = Some(f.limit.unwrap_or(LIST_LIMIT));
                let (notes, total) = ops::list_counted(&v, &sc, &f)?;
                let note = match s(a, "status").filter(|x| StatusFilter::parse(x).is_err()) {
                    Some(x) => format!("note: status is active, archived or all, {x} is a backlog state, read as state {x}\n"),
                    None => String::new(),
                };
                if f.since.is_some() || f.others {
                    return Ok(format!("{note}{}", format::recent_rows(&notes, total, self.current(&v, a).as_deref(), f.since.as_ref(), crate::session::current().as_deref())));
                }
                Ok(format!("{note}{}", format::rows(&notes, total, self.current(&v, a).as_deref())))
            }
            "get" => {
                let n = v.get(&req_s(a, "id")?)?;
                let all = v.load_notes();
                let lead = crate::merge::notice(&n, &all).map(|m| format!("{m}\n")).unwrap_or_default();
                if b(a, "body") {
                    let (text, cut) = format::body_only(&n, u(a, "tail"));
                    return Ok(format!("{lead}{}", cut.map_or(text.clone(), |c| format!("{c}\n{text}"))));
                }
                let shown = u(a, "tail").map(|t| format::tailed(&n, t)).or_else(|| if b(a, "full") { None } else { format::handoff_short(&n) });
                let note = format::note_compact(shown.as_ref().unwrap_or(&n), b(a, "full"));
                let drift = crate::drift::get_line(&v, &n, &self.cwd_of(a)).map(|d| format!("\n{d}\n")).unwrap_or_default();
                Ok(format!("{lead}{note}{}{}{drift}", format::inbound_text(&n, &all), question::notice(&n)))
            }
            "add" => {
                let project = self.target_project(&v, a)?;
                let req = AddReq {
                    title: req_s(a, "title")?,
                    kind: s(a, "kind"),
                    project,
                    tags: strs(a, "tags"),
                    fields: note_fields(a)?,
                    pinned: b(a, "pinned"),
                    body: s(a, "body").map(|x| crate::util::normalize_newlines(&x)),
                    source: s(a, "source"),
                    links: {
                        let mut l = links(a)?;
                        l.extend(strs(a, "supersedes").into_iter().map(|to| Link { to, rel: ops::SUPERSEDES.into() }));
                        l
                    },
                    paths: strs(a, "paths"),
                    slug: s(a, "slug"),
                    track: s(a, "track"),
                    require_existing_project: true,
                };
                let (n, slug_note) = if req.kind.as_deref().is_some_and(|k| k.trim() == crate::judge::JUDGMENT) {
                    let j = crate::judge::add(&v, req)?;
                    if j.counted {
                        return Ok(j.text());
                    }
                    (j.note, j.slug_note)
                } else {
                    ops::add_noted(&v, req)?
                };
                let mut out = format::ack("saved", &n);
                if let Some(l) = ops::landed(&n) {
                    out.push_str(&format!(" {l}"));
                }
                if let Some(m) = slug_note {
                    out.push_str(&format!("\n{m}"));
                }
                if ops::is_pref(&n) && !n.pinned {
                    out.push_str(&format!("\n{}", ops::PIN_HINT));
                }
                if ops::lacks_quote(&n) {
                    out.push_str(&format!("\n{}", ops::SAID_HINT));
                }
                for h in [crate::kind::kind_hint(&n).map(String::from), ops::paths_hint(&n)].into_iter().flatten() {
                    out.push_str(&format!("\n{h}"));
                }
                let alike = ops::similar(&v, &n);
                if let Some(h) = ops::similar_hint(&alike) {
                    out.push_str(&format!("\n{h}"));
                }
                if let Some(h) = ops::pref_hint(&n, &ops::pref_overlap(&v, &n, &alike.iter().map(|x| x.note.id.clone()).collect::<Vec<_>>())) {
                    out.push_str(&format!("\n{h}"));
                }
                if n.kind == ops::HANDOFF {
                    out.push_str(&format!("\n{}", crate::lifecycle::handoff_report(&v, &n, true)));
                }
                if let Some(h) = crate::judge::unrated_hint(&n, true) {
                    out.push_str(&format!("\n{h}"));
                }
                Ok(out)
            }
            "update" if b(a, "verify") && a.keys().all(|k| k == "id" || k == "verify") => {
                let ns = ops::verify(&v, &[req_s(a, "id")?])?;
                Ok(format::ack("verified", &ns[0]))
            }
            "update" => {
                let mut tags: Vec<String> = strs(a, "tags").into_iter().map(|t| if t.starts_with('-') { t } else { format!("+{t}") }).collect();
                tags.extend(strs(a, "add_tags").into_iter().map(|t| format!("+{t}")));
                tags.extend(strs(a, "remove_tags").into_iter().map(|t| format!("-{t}")));
                let (n, notes) = ops::update_noted(
                    &v,
                    &req_s(a, "id")?,
                    UpdateReq {
                        title: s(a, "title"),
                        kind: s(a, "kind"),
                        tags,
                        fields: note_fields(a)?,
                        unset: strs(a, "unset"),
                        body: s(a, "body").map(|x| crate::util::normalize_newlines(&x)),
                        pinned: a.get("pinned").and_then(Value::as_bool),
                        status: s(a, "status"),
                        links: if a.contains_key("links") { Some(links(a)?) } else { None },
                        by: s(a, "by"),
                        set_paths: if a.contains_key("paths") { Some(strs(a, "paths")) } else { None },
                        refs: strs(a, "refs"),
                        slug: s(a, "slug"),
                        supersedes: strs(a, "supersedes"),
                        ..Default::default()
                    },
                )?;
                let gone = crate::lifecycle::superseded_text(&v, &strs(a, "supersedes"));
                let mut notes: String = notes.iter().map(|m| format!("\n{m}")).collect();
                let n = match s(a, "move_to") {
                    Some(t) => match ops::rehome(&v, &n.id, (!t.trim().eq_ignore_ascii_case("global")).then_some(t.trim()))? {
                        Some(m) => {
                            notes.push_str(&format!("\nmoved to {}", m.project.as_deref().unwrap_or("global")));
                            m
                        }
                        None => n,
                    },
                    None => n,
                };
                Ok(format!("{}{notes}{gone}", format::ack(if n.is_archived() && s(a, "status").is_some() { "archived" } else { "updated" }, &n)))
            }
            "append" => Ok(format::ack("appended", &ops::append(&v, &req_s(a, "id")?, &req_s(a, "text")?)?)),
            "link" => {
                let rel = s(a, "rel");
                let remove = b(a, "remove");
                let n = ops::link(&v, &req_s(a, "from")?, &req_s(a, "to")?, rel.as_deref(), remove)?;
                let to = v.resolve_id(&req_s(a, "to")?).unwrap_or_else(|_| s(a, "to").unwrap_or_default());
                let rel = rel.unwrap_or_else(|| crate::note::DEFAULT_REL.into());
                Ok(if remove { format!("unlinked {} -> {to}", n.id) } else { format!("linked {} {rel} {to}", n.id) })
            }
            "merge" => {
                let id = req_s(a, "id")?;
                if b(a, "undo") {
                    return Ok(crate::merge::unmerged_text(&crate::merge::unmerge(&v, &id)?));
                }
                Ok(crate::merge::merged_text(&crate::merge::merge(&v, &id, &req_s(a, "into")?)?))
            }
            "delete" => {
                if !b(a, "confirm") {
                    bail!("delete needs confirm: true, or archive instead with update status archived");
                }
                Ok(format::ack("deleted", &ops::delete(&v, &req_s(a, "id")?)?))
            }
            "move" if matches!(a.get("id"), Some(Value::Array(_))) => move_many(&v, a),
            "move" => {
                let id = req_s(a, "id")?;
                let state = req_s(a, "state")?;
                if let Some(pos) = backlog::queue_position(&state, s(a, "position").or_else(|| s(a, "after")).as_deref())? {
                    let n = backlog::queue(&v, &id, pos, s(a, "by").as_deref())?;
                    return Ok(format::ack("queued", &n));
                }
                Ok(move_reply(&backlog::move_item(&v, &id, move_req(a)?)?))
            }
            "next" => {
                let sc = self.scope(&v, a)?;
                let me = backlog::session_name(s(a, "by").as_deref());
                let claim = if b(a, "claim") { Some(me.clone().unwrap_or_else(|| backlog::DEFAULT_ACTOR.into())) } else { None };
                let pick = backlog::claim_scope(&sc, claim.is_some());
                match backlog::next_notice(&v, &pick, s(a, "assignee").as_deref(), claim.as_deref(), me.as_deref())? {
                    Some((n, notice)) => Ok(format!("{}{}\n{notice}{}", if claim.is_some() { "claimed" } else { "next" }, backlog::outside_mark(&sc, &n), format::note_compact(&n, false))),
                    None => backlog::nothing_next_text(&v, &pick, &sc, s(a, "assignee").as_deref(), me.as_deref()),
                }
            }
            "claim" if b(a, "release") && s(a, "assignee").is_some() => {
                let by = backlog::session_name(s(a, "by").as_deref()).unwrap_or_else(|| backlog::DEFAULT_ACTOR.into());
                let who = req_s(a, "assignee")?;
                let opts = backlog::ReleaseOpts { force: b(a, "force"), keep_state: b(a, "keep_state"), note: s(a, "note") };
                let done = backlog::release_held_by(&v, &who, &by, &opts)?;
                Ok(if done.is_empty() { format!("{who} holds no open items") } else { done.iter().map(backlog::Released::text).collect::<Vec<_>>().join("\n") })
            }
            "claim" => {
                let id = req_s(a, "id")?;
                if let Some(h) = crate::lifecycle::claim_handoff(&v, &id, ops::track_project(&v, &id, s(a, "project").as_deref(), b(a, "global"), &self.cwd_of(a))?.as_deref(), s(a, "by").as_deref(), b(a, "release"), b(a, "force"))? {
                    return Ok(crate::lifecycle::take_text(&h, b(a, "release")));
                }
                let by = backlog::session_name(s(a, "by").as_deref()).unwrap_or_else(|| backlog::DEFAULT_ACTOR.into());
                if b(a, "release") {
                    let opts = backlog::ReleaseOpts { force: b(a, "force"), keep_state: b(a, "keep_state"), note: s(a, "note") };
                    return Ok(match backlog::release(&v, &id, &by, &opts)? {
                        Some(r) => format!("{}{}", format::ack("released", &r.note), if r.requeued { ", back to queued" } else { "" }),
                        None => format!("{id} has no claim to release"),
                    });
                }
                let notice = question::notice(&v.get(&id)?);
                let n = backlog::claim(&v, &id, &by, b(a, "force"))?;
                Ok(format!("{} for {by}\n{notice}", format::ack("claimed", &n)).trim_end().to_string())
            }
            "land" => crate::land::mcp(&v, self.target_project(&v, a)?.as_deref(), a, &self.cwd_of(a)),
            "question" => self.question(&v, a),
            "backlog" => match s(a, "view").as_deref().unwrap_or("board") {
                "board" => {
                    let sc = self.scope(&v, a)?;
                    let f = BoardFilter { kind: s(a, "kind"), assignee: s(a, "assignee"), include_closed: b(a, "include_closed") };
                    let cols = backlog::board(&v, &sc, &f)?;
                    Ok(backlog::filtered_empty(&v, &sc, &f, &cols)?.unwrap_or_else(|| backlog::board_compact(&cols)))
                }
                "review" => {
                    let sc = self.scope(&v, a)?;
                    Ok(backlog::review_text(&backlog::review_items(&v, &sc)?, &sc.label(), |p| crate::config::agent_review(&v, sc.project().or(p))))
                }
                "tree" => backlog::tree(&v, &req_s(a, "id")?),
                "deps" => {
                    let d = backlog::deps(&v, &req_s(a, "id")?)?;
                    let title = v.get(&d.id)?.title;
                    Ok(backlog::deps_text(&d, &title))
                }
                other => bail!("view must be board, review, tree or deps, got '{other}'"),
            },
            "project" => match s(a, "action").as_deref().unwrap_or("list") {
                "usage" => {
                    let days = u(a, "days").map_or(crate::usage::DEFAULT_DAYS, |d| d as u64);
                    Ok(crate::usage::report(&v.root, days, s(a, "slug").as_deref()).text())
                }
                "list" => {
                    let ps = v.load_projects();
                    let detected = v.detect_project(&self.cwd_of(a));
                    if ps.is_empty() {
                        return Ok("no projects yet, bind a directory with action link".into());
                    }
                    let mut out = format!("detected: {}\n", detected.as_deref().unwrap_or("none (global)"));
                    for p in ps {
                        out.push_str(&p.slug);
                        if !p.description.trim().is_empty() {
                            out.push_str(&format!(", {}", crate::util::one_line(&p.description)));
                        }
                        out.push('\n');
                    }
                    Ok(out)
                }
                "link" => {
                    let path = s(a, "path").map(PathBuf::from).unwrap_or_else(|| self.cwd_of(a));
                    let r = ops::project_link(&v, &req_s(a, "slug")?, &path, s(a, "description").as_deref())?;
                    Ok(format!("{} project {}, paths: {}", if r.created { "created" } else { "linked" }, r.project.slug, r.project.paths.join(", ")))
                }
                "config" => {
                    let value = a.get("value").filter(|x| !x.is_null()).map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string()));
                    crate::config::mcp(&v, s(a, "slug").as_deref(), s(a, "key").as_deref(), value.as_deref(), v.detect_project(&self.cwd_of(a)).as_deref())
                }
                "share" => {
                    let cwd = self.cwd_of(a);
                    let repo = s(a, "path").map(PathBuf::from);
                    let dry = b(a, "dry_run");
                    let driver = crate::share::driver_line(repo.as_deref(), &cwd).unwrap_or_default();
                    let done: Result<String> = match s(a, "mode").as_deref().unwrap_or("status") {
                        "status" => {
                            let (x, y) = crate::share::sync_at(&v, repo.as_deref(), &cwd, true)?;
                            Ok(format!("{}{}", crate::share::status_text(&x, &y), crate::share::pending_text(Path::new(&x.repo))))
                        }
                        "commit" => Ok(crate::share::commit_at(&v, repo.as_deref(), &cwd)?.text()),
                        "resolve" => Ok(crate::share::resolve_at(repo.as_deref(), &cwd)?.text()),
                        "sync" => {
                            let (x, y) = crate::share::sync_at(&v, repo.as_deref(), &cwd, dry)?;
                            Ok(crate::share::status_text(&x, &y))
                        }
                        "pull" => Ok(crate::share::pull_at(&v, repo.as_deref(), &cwd, dry)?.text()),
                        "push" => {
                            let opts = crate::share::PushOpts { ids: strs(a, "ids"), dry_run: dry, prune: b(a, "prune") };
                            Ok(crate::share::push_at(&v, repo.as_deref(), &cwd, &opts)?.text())
                        }
                        "init" => {
                            let r = crate::share::init(&v, s(a, "slug").as_deref(), repo.as_deref(), s(a, "auto").as_deref().unwrap_or("sync"), &cwd)?;
                            Ok(format!("{} {}/.breadcrumb for project {}\n{}", if r.created { "created" } else { "pushed into" }, r.repo, r.manifest.slug, r.push.text()))
                        }
                        other => bail!("mode must be status, sync, pull, push, init, commit or resolve, got '{other}'"),
                    };
                    done.map(|t| format!("{driver}{t}"))
                }
                other => bail!("action must be list, link, config, usage or share, got '{other}'"),
            },
            "kinds" => match a.get("define") {
                Some(Value::Object(d)) => {
                    let (k, created) = ops::define_kind(&v, kind_from_args(d)?, b(d, "replace"), &strs(d, "remove_fields"))?;
                    Ok(format!("{} kind {}", if created { "defined" } else { "updated" }, format::kind_text(&k).trim_end()))
                }
                Some(_) => bail!("define must be an object with at least a name"),
                None => Ok(format!("{}{}\n", format::kinds_compact(&v.load_kinds()), crate::kind::WHICH_KIND)),
            },
            "secrets" => Ok(crate::secrets::agent_list()),
            "workflow" => {
                let cwd = self.cwd_of(a);
                match s(a, "action").as_deref().unwrap_or("list") {
                    "list" => {
                        let sc = self.scope(&v, a)?;
                        Ok(crate::workflow::list_text(&crate::workflow::list(&v, &sc), &sc.label()))
                    }
                    "save" => {
                        let paths: Vec<PathBuf> = strs(a, "paths").into_iter().map(PathBuf::from).collect();
                        if paths.is_empty() {
                            bail!("save needs paths");
                        }
                        let p = s(a, "project");
                        let global = b(a, "global") || p.as_deref() == Some("global");
                        let saved = crate::workflow::save(&v, &paths, p.as_deref().filter(|p| *p != "global"), global, &cwd)?;
                        Ok(crate::workflow::save_text(&saved))
                    }
                    act @ ("install" | "status" | "sync") => {
                        let to = s(a, "to").map(PathBuf::from);
                        let (slug, dir) = crate::workflow::resolve_target(&v, s(a, "project").as_deref(), b(a, "global"), to.as_deref(), &cwd)?;
                        let slug = slug.as_deref();
                        match act {
                            "install" => Ok(crate::workflow::install_text(&crate::workflow::install(&v, slug, &dir, b(a, "force"))?)),
                            "status" => Ok(crate::workflow::status_text(&v, slug, &dir, &crate::workflow::status(&v, slug, &dir)?)),
                            _ => Ok(crate::workflow::sync_text(&crate::workflow::sync(&v, slug, &dir, b(a, "force"), b(a, "commit"), &cwd)?)),
                        }
                    }
                    other => bail!("action must be list, save, install, status or sync, got '{other}'"),
                }
            }
            "worktree" => {
                use crate::worktree as wt;
                let cwd = self.cwd_of(a);
                let slug = crate::workflow::resolve_project(&v, s(a, "project").as_deref(), &cwd)?;
                let name = || req_s(a, "name");
                match s(a, "action").as_deref().unwrap_or("list") {
                    "new" => {
                        let l = wt::layout(&v, &slug, &cwd)?;
                        let n = name()?;
                        let (base, branch, item) = (s(a, "base"), s(a, "branch"), s(a, "item"));
                        let req = wt::NewReq { name: &n, base: base.as_deref(), branch: branch.as_deref(), item: item.as_deref(), fresh: b(a, "fresh") };
                        Ok(wt::new_text(&wt::new(&v, &l, req)?, &l))
                    }
                    "list" => {
                        let l = wt::layout(&v, &slug, &cwd)?;
                        Ok(wt::list_text(&wt::entries(&v, &l, u(a, "stale").map_or(wt::STALE_DAYS, |d| d as u64))?, &l))
                    }
                    "release" => {
                        let n = name()?;
                        Ok(format!("released {} from {n}, the dir stays for the next worktree", wt::release(&v, &slug, &n)?))
                    }
                    "env" => wt::env_text(&wt::find(&v, &slug, &name()?)?, None),
                    "gc" => {
                        let l = wt::layout(&v, &slug, &cwd)?;
                        Ok(wt::gc_text(&wt::gc(&v, &l, u(a, "older").map(|d| d as u64), b(a, "yes"))?, &l))
                    }
                    other => bail!("action must be new, list, release, env or gc, got '{other}'"),
                }
            }
            "map" => {
                let cwd = self.cwd_of(a);
                let slug = crate::workflow::resolve_project(&v, s(a, "project").as_deref(), &cwd)?;
                let repo = || crate::map::repo_for(&v, &slug, s(a, "repo").as_deref().map(Path::new), &cwd);
                match s(a, "action").as_deref().unwrap_or("brief") {
                    "brief" => crate::map::brief(&v, &slug, &strs(a, "targets"), repo().ok().as_deref(), u(a, "budget").unwrap_or(crate::map::BRIEF_BUDGET)),
                    "list" => Ok(crate::map::list_text(&v, &slug, repo().ok().as_deref())),
                    "get" => crate::map::get_text(&v, &slug, &req_s(a, "area")?, repo().ok().as_deref()),
                    "put" => {
                        // Map lines hold commas, so a single string is split on newlines only.
                        let lines = match a.get("lines") {
                            Some(Value::String(x)) => vec![x.clone()],
                            _ => strs(a, "lines"),
                        };
                        let req = crate::map::PutReq { area: req_s(a, "area")?, project: slug.clone(), lines, paths: strs(a, "paths"), drop: strs(a, "drop") };
                        Ok(crate::map::put(&v, req, &repo()?)?.text())
                    }
                    other => bail!("action must be brief, list, get or put, got '{other}'"),
                }
            }
            "sync" => {
                let r = crate::export::sync(&v, s(a, "message").as_deref())?;
                Ok(format!("{}{}", if r.committed { "committed pending changes\n" } else { "" }, r.message))
            }
            "doctor" if b(a, "fix") => {
                let changes = crate::fix::plan(&v);
                let apply = b(a, "apply");
                let applied = if apply { Some(crate::fix::apply(&v, &changes)?) } else { None };
                let expired = if apply { crate::lifecycle::sweep(&v)? } else { crate::lifecycle::sweep_plan(&v) };
                let driver = crate::share::driver_fix(&self.cwd_of(a), apply).unwrap_or_default();
                Ok(format!("{}{}{driver}", crate::fix::text(&changes, applied), crate::lifecycle::sweep_text(&expired, apply)).replace("--yes", "apply: true"))
            }
            "doctor" => {
                let min = s(a, "severity").as_deref().map(crate::doctor::parse_severity).transpose()?;
                let p = s(a, "project");
                let is = |x: &str| p.as_deref() == Some(x);
                let sc = crate::doctor::scope_of(&v, p.as_deref().filter(|p| *p != "all" && *p != "global"), is("global"), is("all"), &self.cwd_of(a))?;
                let run = crate::doctor::run_at(&v, &sc, crate::importer::default_claude_dir().as_deref(), &self.cwd_of(a));
                Ok(run.text(min, "`project: all`"))
            }
            other => bail!("unknown tool '{other}'"),
        }
    }
}

fn s(a: &Map<String, Value>, k: &str) -> Option<String> {
    match a.get(k)? {
        Value::String(x) => Some(x.clone()).filter(|x| !x.trim().is_empty()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn s_of(v: &Value) -> String {
    match v {
        Value::String(x) => x.clone(),
        other => other.to_string(),
    }
}

fn move_req(a: &Map<String, Value>) -> Result<MoveReq> {
    let check = s(a, "check").map(|c| backlog::Check::parse(&c)).transpose()?;
    let evidence = s(a, "evidence");
    let (state, verdict) = match s(a, "verdict").as_deref() {
        None => (req_s(a, "state")?, None),
        Some("pass") => ("done".to_string(), Some(backlog::Verdict::Pass)),
        Some("fail") => ("queued".to_string(), Some(backlog::Verdict::Fail(evidence.clone().unwrap_or_default()))),
        Some(other) => bail!("verdict is pass or fail, got '{other}'"),
    };
    Ok(MoveReq { state, resolution: s(a, "resolution"), shipped_in: s(a, "shipped_in"), by: s(a, "by"), check, refs: strs(a, "refs"), steps: strs(a, "steps"), verdict, evidence, by_user: false, release_note: s(a, "release_note"), built_by: None, note: s(a, "note"), evidence_files: strs(a, "evidence_files") })
}

fn move_reply(r: &backlog::MoveResult) -> String {
    if let Some(w) = backlog::user_wait_text(r) {
        return w.trim_end().to_string();
    }
    let mut out = if r.changed { format!("{} {} -> {}", format::ack("moved", &r.note), r.from, r.to) } else { format!("{} already in {}", r.note.handle(), r.to) };
    if !r.unmet.is_empty() {
        let unmet: Vec<String> = backlog::unmet_numbered(&r.note).into_iter().map(|(i, c)| format!("{i}. {c}")).collect();
        out.push_str(&format!("\nwarning, acceptance criteria not marked [x], tick with move check \"all\" or \"2,3\": {}", unmet.join("; ")));
    }
    if r.replaced > 0 {
        out.push_str(&format!("\nreplaced {} open steps with the ones given, ticked ones stay", r.replaced));
    }
    if !r.kept_for_user.is_empty() {
        out.push_str(&format!("\n{}", backlog::kept_for_user_text(&r.note.id, &r.kept_for_user).trim_end()));
    }
    for w in &r.warnings {
        out.push_str(&format!("\nwarning: {w}"));
    }
    out
}

/// `id` as a list moves several items in one vault commit: each entry an id sharing the call's other arguments, or an
/// object with its own, like one verdict and its evidence per item.
fn move_many(v: &Vault, a: &Map<String, Value>) -> Result<String> {
    let Some(Value::Array(list)) = a.get("id") else { bail!("id is not a list") };
    if s(a, "position").or_else(|| s(a, "after")).is_some() {
        bail!("position takes one id, it would put each of them in the same place");
    }
    let mut reqs = vec![];
    for x in list {
        let mut item = a.clone();
        match x {
            Value::String(_) => {
                item.insert("id".into(), x.clone());
            }
            Value::Object(o) => item.extend(o.clone()),
            _ => bail!(r#"id takes an id or a list of ids or objects, like {{"id": ["abc12345", {{"id": "def67890", "verdict": "pass", "evidence": "ran the tests, 12 pass", "check": "1,2"}}], "state": "done", "by": "reviewer"}}"#),
        }
        reqs.push((req_s(&item, "id")?, move_req(&item)?));
    }
    let results = backlog::move_each(v, &reqs)?;
    let failed = results.iter().filter(|(_, r)| r.is_err()).count();
    let mut out: Vec<String> = results
        .iter()
        .map(|(id, r)| match r {
            Ok(r) => move_reply(r),
            Err(e) => format!("failed {id}: {}", crate::util::one_line(&format!("{e:#}"))),
        })
        .collect();
    if failed > 0 {
        out.push(backlog::batch_failed_text(failed, results.len()));
    }
    Ok(out.join("\n"))
}

fn req_s(a: &Map<String, Value>, k: &str) -> Result<String> {
    s(a, k).ok_or_else(|| anyhow!("missing required argument '{k}'"))
}

fn b(a: &Map<String, Value>, k: &str) -> bool {
    match a.get(k) {
        Some(Value::Bool(x)) => *x,
        Some(Value::String(x)) => matches!(x.to_ascii_lowercase().as_str(), "true" | "yes" | "1"),
        _ => false,
    }
}

fn u(a: &Map<String, Value>, k: &str) -> Option<usize> {
    match a.get(k)? {
        Value::Number(n) => n.as_u64().map(|x| x as usize),
        Value::String(x) => x.trim().parse().ok(),
        _ => None,
    }
}

/// Accepts a JSON array of strings or a comma separated string.
fn strs(a: &Map<String, Value>, k: &str) -> Vec<String> {
    match a.get(k) {
        Some(Value::Array(xs)) => xs.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect(),
        Some(Value::String(x)) => x.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        _ => vec![],
    }
}

fn fields(a: &Map<String, Value>, k: &str) -> Result<Vec<(String, FieldInput)>> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Object(m)) => Ok(m.iter().map(|(k, v)| (k.clone(), FieldInput::Value(kind::json_to_yaml(v)))).collect()),
        Some(_) => bail!("'{k}' must be an object of field name to value"),
    }
}

/// `fields` plus the options that are fields under the hood.
fn note_fields(a: &Map<String, Value>) -> Result<Vec<(String, FieldInput)>> {
    let f = ops::with_field(fields(a, "fields")?, crate::digest::SUMMARY_KEY, s(a, "summary"));
    let f = ops::with_field(f, backlog::RELEASE_NOTE_KEY, s(a, "release_note"));
    Ok(ops::with_said(ops::with_field(f, crate::note::EXPIRES_KEY, s(a, "expires")), s(a, "said"), s(a, "said_on")))
}

fn links(a: &Map<String, Value>) -> Result<Vec<Link>> {
    let mut out = vec![];
    if let Some(Value::Array(xs)) = a.get("links") {
        for x in xs {
            match x {
                Value::String(to) => out.push(Link { to: to.clone(), rel: crate::note::DEFAULT_REL.into() }),
                Value::Object(m) => {
                    let to = m.get("to").and_then(Value::as_str).ok_or_else(|| anyhow!("link needs 'to'"))?;
                    let rel = m.get("rel").and_then(Value::as_str).filter(|r| !r.trim().is_empty()).unwrap_or(crate::note::DEFAULT_REL);
                    out.push(Link { to: to.to_string(), rel: rel.to_string() });
                }
                _ => bail!("links must be ids or {{to, rel}} objects"),
            }
        }
    }
    Ok(out)
}

/// `state` and `track` are taken though the schema leaves them out to stay small, see `ACCEPTED`.
fn filter(a: &Map<String, Value>) -> Result<Filter> {
    let mut wheres = strs(a, "where");
    if let Some(Value::Object(m)) = a.get("where") {
        wheres = m.iter().map(|(k, v)| format!("{k}={}", v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))).collect();
    }
    wheres.extend(s(a, "track").map(|t| format!("{}={}", crate::lifecycle::TRACK_KEY, t.trim().to_lowercase())));
    let (status, mut states) = match s(a, "status") {
        Some(x) => ops::status_or_state(&x)?,
        None => (StatusFilter::Active, vec![]),
    };
    states.extend(ops::check_states(&strs(a, "state"))?);
    Ok(Filter {
        kind: s(a, "kind"),
        tags: strs(a, "tags"),
        status,
        states,
        wheres,
        pinned: b(a, "pinned"),
        limit: u(a, "limit"),
        sort: match s(a, "sort") {
            Some(x) => SortKey::parse(&x)?,
            None => SortKey::Updated,
        },
        since: s(a, "since").as_deref().map(ops::parse_since).transpose()?,
        others: b(a, "others"),
    })
}

fn kind_from_args(a: &Map<String, Value>) -> Result<KindDef> {
    let mut k = KindDef::new(&req_s(a, "name")?, &s(a, "description").unwrap_or_default());
    k.template = s(a, "template");
    if let Some(Value::Array(fs)) = a.get("fields") {
        for f in fs {
            let fd = match f {
                Value::String(spec) => kind::parse_field_spec(spec)?,
                Value::Object(m) => {
                    let name = m.get("name").and_then(Value::as_str).ok_or_else(|| anyhow!("field needs a name"))?;
                    let ty = FieldType::parse(m.get("type").and_then(Value::as_str).unwrap_or("string"))?;
                    let mut fd = FieldDef::new(name, ty);
                    fd.required = m.get("required").and_then(Value::as_bool).unwrap_or(false);
                    fd.description = m.get("description").and_then(Value::as_str).map(str::to_string);
                    fd.values = m.get("values").and_then(Value::as_array).map(|xs| xs.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                    if let Some(d) = m.get("default").filter(|d| !d.is_null()) {
                        let y = kind::json_to_yaml(d);
                        let y = match &y {
                            serde_yaml::Value::String(raw) => fd.parse_value(raw).unwrap_or(y),
                            _ => y,
                        };
                        fd.default = kind::yaml_to_toml(&y);
                    }
                    fd
                }
                _ => bail!("fields must be objects {{name, type, ...}} or spec strings name:type"),
            };
            k.fields.push(fd);
        }
    }
    Ok(k)
}

fn obj(props: Value, required: &[&str]) -> Value {
    let mut o = json!({"type": "object", "properties": props});
    if !required.is_empty() {
        o["required"] = json!(required);
    }
    o
}

fn with(mut a: Value, b: Value) -> Value {
    if let (Value::Object(x), Value::Object(y)) = (&mut a, b) {
        x.extend(y);
    }
    a
}

/// Arguments tools take that tools/list leaves out to stay small, besides cwd, project and global, which every tool
/// takes.
const UNLISTED: &[(&str, &str)] = &[
    ("add", "summary expires said said_on release_note source by"),
    ("append", "by"),
    ("update", "summary expires said said_on add_tags remove_tags by"),
    ("list", "state track"),
    ("search", "status where sort since others state track"),
    ("move", "note after"),
    ("context", "limit"),
    ("next", "assignee"),
    ("backlog", "kind assignee"),
    ("land", "force by"),
    ("sync", "fix apply"),
    ("project", "days mode dry_run prune ids auto"),
    ("worktree", "yes base branch item fresh older stale"),
];

/// One call that works, per tool or per tool and action.
const EXAMPLES: &[(&str, &str)] = &[
    ("context", r#"{"project": "myproj"}"#),
    ("search", r#"{"query": "login timeout"}"#),
    ("list", r#"{"kind": "feature", "state": "queued"}"#),
    ("get", r#"{"id": "abc12345"}"#),
    ("add", r#"{"title": "Login times out after 30s", "kind": "bug", "fields": {"priority": "p1"}}"#),
    ("update", r#"{"id": "abc12345", "fields": {"priority": "p1"}}"#),
    ("append", r#"{"id": "abc12345", "text": "Tried a fresh profile, same timeout"}"#),
    ("link", r#"{"from": "abc12345", "to": "def67890", "rel": "blocks"}"#),
    ("merge", r#"{"id": "dup12345", "into": "keep6789"}"#),
    ("delete", r#"{"id": "abc12345", "confirm": true}"#),
    ("move", r#"{"id": "abc12345", "state": "review", "steps": ["open the login page, it loads"], "note": "built on fix/login"}"#),
    ("next", r#"{"claim": true}"#),
    ("claim", r#"{"id": "abc12345"}"#),
    ("question", r#"{"action": "list"}"#),
    ("question.ask", r#"{"action": "ask", "id": "abc12345", "text": "Which layout?", "options": ["A", "B"]}"#),
    ("question.answer", r#"{"action": "answer", "id": "abc12345.1", "choices": [1]}"#),
    ("question.ack", r#"{"action": "ack", "id": "abc12345.1"}"#),
    ("question.withdraw", r#"{"action": "withdraw", "id": "abc12345.1"}"#),
    ("backlog", r#"{"view": "board"}"#),
    ("backlog.tree", r#"{"view": "tree", "id": "abc12345"}"#),
    ("backlog.deps", r#"{"view": "deps", "id": "abc12345"}"#),
    ("project", r#"{"action": "list"}"#),
    ("project.link", r#"{"action": "link", "slug": "myproj", "path": "D:/dev/myproj"}"#),
    ("project.config", r#"{"action": "config", "key": "digest_budget", "value": "6000"}"#),
    ("project.usage", r#"{"action": "usage", "days": 7}"#),
    ("project.share", r#"{"action": "share", "mode": "status|sync|pull|push|init|commit|resolve", "path": "D:/dev/myproj"}"#),
    ("kinds", r#"{"define": {"name": "runbook", "fields": ["owner:string"]}}"#),
    ("secrets", r#"{}"#),
    ("workflow", r#"{"action": "list"}"#),
    ("workflow.save", r#"{"action": "save", "paths": ["flows/check.js"]}"#),
    ("workflow.sync", r#"{"action": "sync", "commit": true}"#),
    ("worktree", r#"{"action": "new", "name": "fix-x", "item": "abc12345"}"#),
    ("worktree.gc", r#"{"action": "gc", "older": 7}"#),
    ("map", r#"{"action": "brief", "targets": ["src/db"]}"#),
    ("map.get", r#"{"action": "get", "area": "db"}"#),
    ("map.put", r#"{"action": "put", "area": "db", "lines": ["src/db/pool.rs:12 Pool, owns the connections"]}"#),
    ("land", r#"{"action": "list"}"#),
    ("land.add", r#"{"action": "add", "sha": "abc1234", "items": ["abc12345"]}"#),
    ("land.pushed", r#"{"action": "pushed", "sha": "abc1234", "run": "123456"}"#),
    ("land.read", r#"{"action": "read", "sha": "abc1234", "result": "green"}"#),
    ("land.green", r#"{"action": "green", "sha": "abc1234"}"#),
    ("land.red", r#"{"action": "red", "sha": "abc1234"}"#),
    ("sync", r#"{}"#),
    ("doctor", r#"{"fix": true}"#),
];

fn schema_of(name: &str) -> Option<Value> {
    tool_defs().into_iter().find(|t| t["name"] == name).map(|t| t["inputSchema"].clone())
}

fn schema_keys(name: &str) -> Vec<String> {
    schema_of(name).and_then(|s| s["properties"].as_object().map(|p| p.keys().cloned().collect())).unwrap_or_default()
}

fn unlisted(name: &str) -> Vec<&'static str> {
    let own = UNLISTED.iter().find(|(t, _)| *t == name).map_or("", |(_, k)| *k);
    own.split_whitespace().chain(["cwd", "project", "global"]).collect()
}

/// Keys agents reach for and the key they meant, per tool or for any tool ("*"), used only when the tool takes the
/// meant key and not the given one.
const KEY_ALIASES: &[(&str, &str, &str)] = &[
    ("map", "id", "area"),
    ("map", "name", "area"),
    ("map", "target", "targets"),
    ("map", "line", "lines"),
    ("question", "qid", "id"),
    ("question", "question", "text"),
    ("question", "choice", "choices"),
    ("land", "commit", "sha"),
    ("*", "item", "id"),
    ("*", "item_id", "id"),
    ("*", "note_id", "id"),
    ("*", "type", "kind"),
    ("*", "status", "state"),
    ("add", "text", "body"),
    ("add", "content", "body"),
    ("add", "description", "body"),
    ("update", "text", "body"),
    ("update", "content", "body"),
    ("update", "description", "body"),
    ("append", "body", "text"),
    ("append", "content", "text"),
    ("append", "message", "text"),
    ("search", "text", "query"),
    ("search", "q", "query"),
    ("*", "reason", "resolution"),
    ("*", "labels", "tags"),
    ("*", "tag", "tags"),
];

/// Renames keys the tool does not take to the key they were meant as, with a note.
fn key_aliases(name: &str, a: &mut Map<String, Value>, notes: &mut Vec<String>) {
    let listed = schema_keys(name);
    let extra = unlisted(name);
    let takes = |k: &str| listed.iter().any(|l| l == k) || extra.contains(&k);
    for k in a.keys().filter(|k| !takes(k)).cloned().collect::<Vec<_>>() {
        let Some((_, _, to)) = KEY_ALIASES.iter().find(|(t, from, to)| (*t == name || *t == "*") && *from == k && takes(to)) else { continue };
        if a.contains_key(*to) {
            continue;
        }
        if let Some(val) = a.remove(&k) {
            notes.push(format!("note: {k} read as {to}"));
            a.insert(to.to_string(), val);
        }
    }
}

/// Arguments the tool does not read, each with the nearest one it does.
fn unknown_keys(name: &str, a: &Map<String, Value>) -> Vec<String> {
    let listed = schema_keys(name);
    let extra = unlisted(name);
    a.keys()
        .filter(|k| !listed.contains(k) && !extra.contains(&k.as_str()))
        .map(|k| match crate::util::nearest(k, listed.iter().map(String::as_str).chain(extra.iter().copied())) {
            Some(n) => format!("{k} is no argument of {name}, did you mean {n}?"),
            None => format!("{k} is no argument of {name}"),
        })
        .collect()
}

/// `mcp:land.read`, the action or view only when it is one the tool lists, so no typed text gets into the log.
fn call_path(name: &str, a: &Map<String, Value>) -> String {
    let schema = schema_of(name).unwrap_or_default();
    let listed = |k: &str| {
        let given = a.get(k).and_then(Value::as_str)?;
        schema["properties"][k]["enum"].as_array()?.iter().any(|e| e == given).then(|| given.to_string())
    };
    match listed("action").or_else(|| listed("view")) {
        Some(x) => format!("mcp:{name}.{x}"),
        None => format!("mcp:{name}"),
    }
}

/// The first argument the tool does not read, else the first value its list of values lacks, with the nearest one.
fn miss_of(name: &str, a: &Map<String, Value>) -> Option<(String, Option<String>)> {
    let listed = schema_keys(name);
    let extra = unlisted(name);
    if let Some(k) = a.keys().find(|k| !listed.contains(k) && !extra.contains(&k.as_str())) {
        let near = crate::util::nearest(k, listed.iter().map(String::as_str).chain(extra.iter().copied())).map(String::from);
        return Some((k.clone(), near));
    }
    let schema = schema_of(name)?;
    schema["properties"].as_object()?.iter().find_map(|(k, p)| {
        let options: Vec<&str> = p["enum"].as_array()?.iter().filter_map(Value::as_str).collect();
        let given = a.get(k)?.as_str()?;
        (!options.contains(&given)).then(|| (given.to_string(), crate::util::nearest(given, options.iter().copied()).map(String::from)))
    })
}

fn ignored_note(name: &str, a: &Map<String, Value>) -> String {
    unknown_keys(name, a).iter().map(|m| format!("\nnote: ignored, {m}")).collect()
}

/// For an error about the arguments: the nearest valid key or value, what the tool takes and a call that works.
fn arg_help(name: &str, a: &Map<String, Value>, err: &str) -> String {
    const ARG_ERRORS: &[&str] = &["missing required argument", "must be", "is required", "unknown land action", "needs ", "expects", "got '", "unknown state", "unknown kind"];
    let Some(schema) = schema_of(name) else { return String::new() };
    let unknown = unknown_keys(name, a);
    if unknown.is_empty() && !ARG_ERRORS.iter().any(|p| err.contains(p)) {
        return String::new();
    }
    let mut out: String = unknown.iter().map(|m| format!("\n{m}")).collect();
    let props = schema["properties"].as_object().cloned().unwrap_or_default();
    let required: Vec<&str> = schema["required"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let mut chosen = None;
    for (k, p) in &props {
        let (Some(e), Some(given)) = (p["enum"].as_array(), a.get(k).and_then(Value::as_str)) else { continue };
        let options: Vec<&str> = e.iter().filter_map(Value::as_str).collect();
        if options.contains(&given) {
            chosen = chosen.or(Some(given.to_string()));
        } else if let Some(n) = crate::util::nearest(given, options.iter().copied()) {
            out.push_str(&format!("\n{k} {given}: did you mean {n}?"));
            chosen = chosen.or(Some(n.to_string()));
        }
    }
    let shown = |k: &String, p: &Value| {
        let e: Vec<&str> = p["enum"].as_array().map(|e| e.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        match p["type"].as_str() {
            _ if !e.is_empty() => format!("{k}={}", e.join("|")),
            Some("array") => format!("{k}[]"),
            Some("object") => format!("{k}{{}}"),
            _ => k.clone(),
        }
    };
    let req: Vec<String> = props.iter().filter(|(k, _)| required.contains(&k.as_str())).map(|(k, p)| shown(k, p)).collect();
    let opt: Vec<String> = props.iter().filter(|(k, _)| !required.contains(&k.as_str())).map(|(k, p)| shown(k, p)).collect();
    let also = UNLISTED.iter().find(|(t, _)| *t == name).map(|(_, k)| format!(", also {}", k.split_whitespace().collect::<Vec<_>>().join(", "))).unwrap_or_default();
    let req = if req.is_empty() { String::new() } else { format!("{} (required), ", req.join(", ")) };
    out.push_str(&format!("\n{name} takes {req}{}{also}", opt.join(", ")));
    let key = chosen.map(|c| format!("{name}.{c}"));
    if let Some((_, ex)) = EXAMPLES.iter().find(|(t, _)| Some(*t) == key.as_deref()).or_else(|| EXAMPLES.iter().find(|(t, _)| *t == name)) {
        out.push_str(&format!("\nexample: {name} {ex}"));
    }
    out
}

fn tool(name: &str, description: &str, schema: Value) -> Value {
    json!({"name": name, "description": description, "inputSchema": schema})
}

pub fn tool_defs() -> Vec<Value> {
    let st = || json!({"type": "string"});
    let bl = || json!({"type": "boolean"});
    let int = || json!({"type": "integer"});
    let arr = || json!({"type": "array", "items": {"type": "string"}});
    let scope = || json!({"project": {"type": "string", "description": "slug, global or all"}});
    let target = || json!({"project": {"type": "string", "description": "slug or global"}});
    let filters = || json!({"kind": st(), "tags": arr(), "limit": int()});
    let fields = || json!({"type": "object", "description": "summary: digest line, expires: date, 3d or until:id, said: user's quote, scope: projects"});
    let links = || json!({"type": "array", "items": {"type": ["string", "object"]}, "description": "ids or {to, rel}"});
    let id = || json!({"id": st()});
    let refs = || json!({"type": "array", "items": {"type": "string"}, "description": "type:value, -ref drops"});
    let by = st;
    let paths = || json!({"type": "array", "items": {"type": "string"}, "description": "file globs, src/db/**"});
    vec![
        tool("context", "Reload the session start digest.", obj(with(target(), json!({"kinds": bl()})), &[])),
        tool("search", "Full-text search, project plus global.", obj(with(with(scope(), filters()), json!({"query": st()})), &["query"])),
        tool("list", "List notes, newest first.", obj(with(with(scope(), filters()), json!({
            "status": {"type": "string", "enum": ["active", "archived", "all"]},
            "where": {"type": ["object", "array"], "description": "{field: value} or k=v"},
            "sort": {"type": "string", "enum": ["updated", "created", "title"]},
            "since": {"type": "string", "description": "date, 2h or 3d"},
            "others": bl(),
        })), &[])),
        tool("get", "Read a note: full keys, body alone or last tail lines.", obj(with(id(), json!({"full": bl(), "body": bl(), "tail": int()})), &["id"])),
        tool("add", "Save one fact, decision, gotcha, preference, handoff, idea or env fact.", obj(with(target(), json!({
            "title": st(),
            "kind": {"type": "string", "description": "default note"},
            "body": st(),
            "tags": arr(),
            "fields": {"type": "object", "description": "kind fields (state, priority, parent); summary: digest line, expires: date, 3d or until:id, said: user's quote"},
            "links": links(),
            "pinned": bl(),
            "paths": paths(),
            "slug": {"type": "string", "description": "2-4 words, else from title"},
            "track": st(),
            "supersedes": arr(),
        })), &["title"])),
        tool("update", "Change a note.", obj(with(id(), json!({
            "title": st(),
            "slug": st(),
            "kind": st(),
            "body": {"type": "string", "description": "replaces"},
            "tags": {"type": "array", "items": {"type": "string"}, "description": "-tag removes"},
            "fields": fields(),
            "release_note": st(),
            "unset": {"type": "array", "items": {"type": "string"}, "description": "removes"},
            "links": {"type": "array", "items": {"type": ["string", "object"]}, "description": "replaces"},
            "supersedes": arr(),
            "pinned": bl(),
            "status": {"type": "string", "enum": ["active", "archived"]},
            "paths": paths(),
            "refs": refs(),
            "verify": {"type": "boolean", "description": "alone: mark accurate"},
            "move_to": {"type": "string", "description": "slug or global"},
        })), &["id"])),
        tool("append", "Append a paragraph, date and session stamped.", obj(with(id(), json!({"text": st()})), &["id", "text"])),
        tool("link", "Add or remove a link between notes.", obj(json!({
            "from": st(),
            "to": st(),
            "rel": {"type": "string", "description": "relates, blocks, depends-on, supersedes"},
            "remove": bl(),
        }), &["from", "to"])),
        tool("merge", "Merge a duplicate note into another, undo restores it.", obj(with(id(), json!({"into": st(), "undo": bl()})), &["id"])),
        tool("delete", "Delete a note, prefer archiving.", obj(with(id(), json!({"confirm": bl()})), &["id", "confirm"])),
        tool("move", "Change backlog items' state.", obj(with(json!({"id": {"type": ["string", "array"]}}), json!({
            "state": {"type": "string", "enum": backlog::STATES},
            "position": {"type": "string", "description": "queued: top or id"},
            "resolution": {"type": "string", "description": "for rejected"},
            "shipped_in": st(),
            "check": {"type": "string", "description": "tick: all or 2,3"},
            "steps": {"type": "array", "items": st(), "description": "what to try, user: prefix = user only"},
            "verdict": {"type": "string", "enum": ["pass", "fail"]},
            "evidence": st(),
            "evidence_files": arr(),
            "release_note": st(),
            "refs": refs(),
            "by": st(),
        })), &["id", "state"])),
        tool("next", "Top free queued item, claim starts it.", obj(with(json!({"project": st()}), json!({"claim": bl(), "by": by()})), &[])),
        tool("claim", "Claim an item, handoff or track:name, release requeues.", obj(with(id(), json!({"by": by(), "release": bl(), "keep_state": bl(), "note": st(), "assignee": st(), "force": {"type": "boolean", "description": "if another holds it"}})), &[])),
        tool("question", "Ask the user about an item (locks it unless soft) or act on an answer.", obj(json!({
            "action": {"type": "string", "enum": ["ask", "list", "answer", "ack", "defer", "withdraw"]},
            "id": {"type": "string", "description": "item id, abc123.1 to answer, none files an idea"},
            "text": st(),
            "options": {"type": "array", "items": {"type": ["string", "object"]}},
            "multi": bl(),
            "free": bl(),
            "soft": bl(),
            "choices": {"type": "array", "items": {"type": ["integer", "string"]}},
            "answer": st(),
            "replace": bl(),
            "project": st(),
            "by": by(),
        }), &[])),
        tool("backlog", "Board, review list, or tree or deps of one item.", obj(with(json!({"project": st()}), json!({
            "view": {"type": "string", "enum": ["board", "review", "tree", "deps"]},
            "id": st(),
            "include_closed": bl(),
        })), &[])),
        tool("project", "Projects: list, link, config (slug for one), share .breadcrumb.", obj(json!({
            "action": {"type": "string", "enum": ["list", "link", "config", "usage", "share"]},
            "slug": st(),
            "path": st(),
            "description": st(),
            "key": st(),
            "value": st(),
        }), &[])),
        tool("kinds", "List kinds, or define one.", obj(json!({"define": obj(json!({
            "name": st(),
            "description": st(),
            "template": st(),
            "fields": {"type": "array", "items": {"type": ["string", "object"]}, "description": "name:type[:required][:a|b] or {name, type}"},
            "replace": bl(),
            "remove_fields": arr(),
        }), &["name"])}), &[])),
        tool("secrets", "Secret names and notes, never values.", obj(json!({}), &[])),
        tool("workflow", "Vault workflow scripts.", obj(with(json!({"project": st()}), json!({
            "action": {"type": "string", "enum": ["list", "save", "install", "status", "sync"]},
            "paths": {"type": "array", "items": {"type": "string"}},
            "to": st(),
            "global": bl(),
            "force": bl(),
            "commit": bl(),
        })), &[])),
        tool("worktree", "Git worktrees with leased build dirs: new, list, release, gc (dry run unless yes).", obj(json!({
            "action": {"type": "string", "enum": ["new", "list", "release", "env", "gc"]},
            "name": st(),
        }), &[])),
        tool("map", "Code maps: brief (default) targets before editing, put lines.", obj(with(json!({"project": st()}), json!({
            "action": {"type": "string", "enum": ["brief", "list", "get", "put"]},
            "targets": {"type": "array", "items": {"type": "string"}, "description": "files, dirs or areas"},
            "area": st(),
            "lines": {"type": "array", "items": {"type": "string"}, "description": "file:line symbol, what it does"},
            "paths": paths(),
            "drop": {"type": "array", "items": {"type": "string"}, "description": "file, file symbol or note"},
            "repo": st(),
            "budget": int(),
        })), &[])),
        tool("land", "Landing queue of merges pushed in order, CI reads.", obj(with(json!({"project": st()}), json!({
            "action": {"type": "string", "enum": ["list", "show", "add", "replace", "approve", "verify", "pushed", "check", "green", "red", "infra", "read", "drop", "move"]},
            "sha": {"type": "string", "description": "several: pushed, green, red"},
            "result": {"type": "string", "enum": ["green", "red"]},
            "replaces": st(),
            "clear_approval": bl(),
            "all": bl(),
            "items": arr(),
            "piece": st(),
            "note": st(),
            "run": st(),
            "to": {"type": "string", "description": "session next"},
            "after": {"type": "string", "description": "move: sha, else first"},
        })), &[])),
        tool("sync", "Commit, pull and push the vault.", obj(json!({"message": st()}), &[])),
        tool("doctor", "Validate notes, fix repairs what it can.", obj(json!({"fix": bl(), "apply": bl(), "project": st(), "severity": st()}), &[])),
    ]
}

/// `breadcrumb mcp --tools`: each tool, then one line per argument, from `tool_defs()` so it never drifts from tools/list.
pub fn tools_text() -> String {
    use std::fmt::Write as _;
    fn kind(p: &Value) -> String {
        let t = match &p["type"] {
            Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" or "),
            t => t.as_str().unwrap_or("any").to_string(),
        };
        match p["items"]["type"].as_str() {
            Some(i) if t == "array" => format!("{i}[]"),
            _ => t,
        }
    }
    fn args(s: &mut String, schema: &Value, indent: usize) {
        let required: Vec<&str> = schema["required"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let Some(props) = schema["properties"].as_object() else { return };
        for (name, p) in props {
            let _ = write!(s, "{:indent$}{name} {}", "", kind(p));
            if let Some(e) = p["enum"].as_array() {
                let _ = write!(s, ": {}", e.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("|"));
            }
            if let Some(d) = p["description"].as_str() {
                let _ = write!(s, ", {d}");
            }
            if required.contains(&name.as_str()) {
                s.push_str(" (required)");
            }
            s.push('\n');
            if p["type"] == "object" {
                args(s, p, indent + 2);
            }
        }
    }
    let mut s = String::new();
    for t in tool_defs() {
        let _ = writeln!(s, "{}: {}", t["name"].as_str().unwrap_or_default(), t["description"].as_str().unwrap_or_default());
        args(&mut s, &t["inputSchema"], 2);
    }
    s
}
