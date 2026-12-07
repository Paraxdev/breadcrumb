//! Jira-like idea and feature tracking built on ordinary notes with seeded kinds and typed fields.

use crate::kind::{FieldDef, FieldType, KindDef};
use crate::note::{Note, yaml_display, yaml_scalar_string};
use crate::ops::{Filter, Scope, filter_notes};
use crate::util::now;
use crate::vault::Vault;
use anyhow::{Result, bail};
use serde::Serialize;
use serde_yaml::Value;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write;
use std::path::PathBuf;

pub const STATES: [&str; 8] = ["idea", "backlog", "queued", "in-progress", "review", "done", "shipped", "rejected"];
pub const CLOSED: [&str; 3] = ["done", "shipped", "rejected"];
pub const KINDS: [&str; 5] = ["idea", "epic", "feature", "task", "bug"];
pub const PRIORITIES: [&str; 4] = ["p0", "p1", "p2", "p3"];
pub const DEFAULT_ACTOR: &str = "user";
pub const PRIORITY_WORDS: &str = "p0 urgent, p1 high, p2 normal, p3 low";

/// The word given for a p0 to p3 priority field and the p value it reads as, like high as p1. None when the value
/// already holds or no word fits, so the field's own check speaks.
pub fn priority_word(fd: &FieldDef, input: &crate::ops::FieldInput) -> Option<(String, &'static str)> {
    if fd.name != "priority" || fd.ty != FieldType::Enum || !PRIORITIES.iter().all(|p| fd.values.iter().any(|v| v == p)) {
        return None;
    }
    let given = match input {
        crate::ops::FieldInput::Raw(s) => s.trim().to_string(),
        crate::ops::FieldInput::Value(v) => yaml_scalar_string(v)?.trim().to_string(),
    };
    if fd.values.contains(&given) {
        return None;
    }
    let p = match given.to_ascii_lowercase().as_str() {
        "p0" | "0" | "critical" | "urgent" | "blocker" | "highest" | "asap" => "p0",
        "p1" | "1" | "high" | "important" => "p1",
        "p2" | "2" | "medium" | "normal" | "mid" | "moderate" | "default" => "p2",
        "p3" | "3" | "low" | "lowest" | "minor" | "later" => "p3",
        _ => return None,
    };
    Some((given, p))
}

/// Why a word is no state, with the state it most likely means.
fn unknown_state(s: &str) -> (String, Option<&'static str>) {
    let all = STATES.join(", ");
    let meant = match s {
        "land" | "landed" | "landing" | "merged" => {
            let why = format!(
                "unknown state '{s}', landed work waits in review for its check, `breadcrumb move <id> review` (MCP move with state review), and the landing queue is `breadcrumb land add <sha> --items <id>`, whose green read moves its items to review. States: {all}"
            );
            return (why, Some("review"));
        }
        "todo" | "open" | "ready" | "pending" | "next" => "queued",
        "doing" | "started" | "active" | "working" | "progress" => "in-progress",
        "complete" | "completed" | "finished" | "closed" | "fixed" | "resolved" | "accepted" | "passed" => "done",
        "released" | "deployed" | "live" => "shipped",
        "cancelled" | "canceled" | "wontfix" | "dropped" | "declined" | "abandoned" | "duplicate" => "rejected",
        "testing" | "test" | "verify" | "check" | "checking" => "review",
        "archived" | "archive" => return (format!("unknown state '{s}', archiving is the status: `breadcrumb archive <id>` (MCP update with status archived). States: {all}"), None),
        _ => match crate::util::nearest(s, STATES) {
            Some(n) => n,
            None => return (format!("unknown state '{s}', expected one of: {all}"), None),
        },
    };
    (format!("unknown state '{s}', did you mean {meant}? `breadcrumb move <id> {meant}` (MCP move with state {meant}). States: {all}"), Some(meant))
}

pub fn seed_kinds() -> Vec<KindDef> {
    let enum_f = |name: &str, values: &[&str], default: &str, desc: &str| FieldDef {
        name: name.into(),
        ty: FieldType::Enum,
        required: false,
        description: Some(desc.into()),
        default: Some(toml::Value::String(default.into())),
        values: values.iter().map(|s| s.to_string()).collect(),
    };
    let plain = |name: &str, ty: FieldType, desc: &str| {
        let mut f = FieldDef::new(name, ty);
        f.description = Some(desc.into());
        f
    };
    let shared = |default_state: &str, acceptance: bool| {
        let mut f = vec![
            enum_f("state", &STATES, default_state, "workflow state"),
            enum_f("priority", &PRIORITIES, "p2", "p0 is most urgent"),
            plain("rank", FieldType::Float, "ordering within a state, lower first"),
            plain("parent", FieldType::Ref, "parent epic or feature id"),
            plain("assignee", FieldType::String, "human or agent working on it"),
            plain("estimate", FieldType::String, "rough size, e.g. 2h, 3d, M"),
            plain("resolution", FieldType::String, "outcome when done, shipped or rejected"),
            plain("shipped_in", FieldType::String, "version, commit or PR that shipped it"),
            plain(RELEASE_NOTE_KEY, FieldType::String, "one line for the release notes"),
        ];
        if acceptance {
            f.push(plain("acceptance", FieldType::List, "acceptance criteria, prefix met ones with [x]"));
        }
        f
    };
    let mk = |name: &str, desc: &str, state: &str, acc: bool, template: Option<&str>| KindDef {
        name: name.into(),
        description: desc.into(),
        template: template.map(Into::into),
        fields: shared(state, acc),
    };
    vec![
        mk("idea", "Backlog: a raw idea or concept, not yet committed to", "idea", false, None),
        mk("epic", "Backlog: a large body of work grouping features", "backlog", false, Some("## Goal\n\n## Scope\n")),
        mk("feature", "Backlog: a user visible capability to build", "backlog", true, None),
        mk("task", "Backlog: a concrete unit of work", "backlog", true, None),
        mk("bug", "Backlog: a defect to fix", "backlog", false, Some("## Steps to reproduce\n\n## Expected\n\n## Actual\n")),
    ]
}

pub fn is_item(n: &Note) -> bool {
    KINDS.contains(&n.kind.as_str()) || n.field("state").and_then(yaml_scalar_string).is_some_and(|s| STATES.contains(&s.as_str()))
}

pub fn is_closed(state: &str) -> bool {
    CLOSED.contains(&state)
}

fn str_field(n: &Note, key: &str) -> Option<String> {
    n.field(key).and_then(yaml_scalar_string).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn state(n: &Note) -> String {
    str_field(n, "state").unwrap_or_else(|| if n.kind == "idea" { "idea".into() } else { "backlog".into() })
}

/// The state for backlog items, "-" for other notes so nothing pretends they have one.
pub fn state_label(n: &Note) -> String {
    if is_item(n) { state(n) } else { "-".into() }
}

pub fn priority(n: &Note) -> String {
    str_field(n, "priority").filter(|p| PRIORITIES.contains(&p.as_str())).unwrap_or_else(|| "p2".into())
}

pub fn rank(n: &Note) -> Option<f64> {
    match n.field("rank") {
        Some(Value::Number(x)) => x.as_f64(),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    }
}

pub fn parent(n: &Note) -> Option<String> {
    str_field(n, "parent")
}

pub fn is_parent_rel(rel: &str) -> bool {
    matches!(rel.trim(), "parent" | "part-of")
}

/// Where every view places a note: the parent field, else an item's first `parent` link, else its first `part-of` link.
pub fn tree_parent(n: &Note) -> Option<String> {
    let link = |rel: &str| n.links.iter().find(|l| l.rel == rel).map(|l| l.to.clone());
    parent(n).or_else(|| if is_item(n) { link("parent").or_else(|| link("part-of")) } else { None })
}

pub fn assignee(n: &Note) -> Option<String> {
    str_field(n, "assignee")
}

pub const CLAIMED_KEY: &str = "claimed";
/// Who moved the item to review, the reviewer has to be someone else when agents review.
pub const BUILT_BY_KEY: &str = "built_by";
/// The Claude Code session that moved an item to review, so a reviewer in that same session is known whatever name it gives.
pub const BUILT_SESSION_KEY: &str = "built_session";
/// The pieces of an item that green land reads landed so far, one line each with its commit and run.
pub const PIECES_KEY: &str = "pieces";
pub const RELEASE_NOTE_KEY: &str = "release_note";
/// `<machine> <assignee> <pid>`, a claim's session can only be judged dead on the machine it ran on. The assignee is in
/// the value because an old binary claiming over it leaves this key behind, a value for another assignee means nothing.
/// The pid is what lives on when `/clear` changes the session id. Early claims have no pid.
pub const CLAIM_MACHINE_KEY: &str = "claim_machine";
pub const SESSION_ENV: &str = "BREADCRUMB_SESSION";
/// A claim with no write to its item for this long no longer keeps other sessions away.
pub const CLAIM_STALE_HOURS: i64 = 24;
/// Seconds a dead session's claim still keeps others away after its last write, a restart must not cost a session its work.
const DEAD_GRACE: i64 = 3600;

/// The name `user` is reserved for the user.
pub fn named_user(by: Option<&str>) -> bool {
    by.is_some_and(|b| b.trim().eq_ignore_ascii_case(DEFAULT_ACTOR))
}

/// `--by user` counts as the user's own verdict only where no agent session runs, a terminal of their own.
pub fn typed_by_user(by: Option<&str>) -> bool {
    named_user(by) && session_name(None).is_none()
}

/// An agent session runs here, so this terminal is not the user's own.
pub fn in_session() -> bool {
    session_name(None).is_some()
}

/// Where only the user acts, for a refusal to name.
pub const USER_PLACES: &str = "on the Review page of `breadcrumb serve` or in a terminal of their own (no CLAUDE_CODE_SESSION_ID or BREADCRUMB_SESSION set)";

/// Who this process works as: `by`, else BREADCRUMB_SESSION, else the start of the Claude Code session id.
pub fn session_name(by: Option<&str>) -> Option<String> {
    let given = |s: Option<String>| s.map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
    given(by.map(str::to_string))
        .or_else(|| given(std::env::var(SESSION_ENV).ok()))
        .or_else(|| given(std::env::var("CLAUDE_CODE_SESSION_ID").ok()).map(|s| s.chars().take(8).collect()))
}

pub fn claimed_at(n: &Note) -> Option<chrono::DateTime<chrono::Utc>> {
    str_field(n, CLAIMED_KEY).and_then(|s| crate::util::parse_time(&s))
}

fn last_activity(n: &Note) -> chrono::DateTime<chrono::Utc> {
    claimed_at(n).map_or(n.updated, |c| c.max(n.updated))
}

fn quiet_for_a_day(n: &Note) -> bool {
    (now() - last_activity(n)).num_hours() >= CLAIM_STALE_HOURS
}

/// This machine's record of the claim: Some with the pid when it has one, None when the claim was not recorded here.
fn claim_here(n: &Note) -> Option<Option<u32>> {
    let (a, rec) = (assignee(n)?, str_field(n, CLAIM_MACHINE_KEY)?);
    let machine = crate::util::machine_name();
    if machine == "unknown" {
        return None;
    }
    let rest = rec.strip_prefix(&format!("{machine} "))?;
    if rest.eq_ignore_ascii_case(&a) {
        return Some(None);
    }
    let (who, pid) = rest.rsplit_once(' ')?;
    who.eq_ignore_ascii_case(&a).then(|| pid.parse().ok().map(Some)).flatten()
}

/// The vault syncs between machines and sessions are only listed locally, so anything but a claim recorded on this
/// machine is left to the one day rule.
fn claim_dead_here(n: &Note) -> bool {
    let Some(a) = assignee(n) else { return false };
    match claim_here(n) {
        Some(Some(pid)) => crate::session::process_gone(pid, &a),
        Some(None) => crate::session::known_dead(&a),
        None => false,
    }
}

/// The machine a claim was taken on when that is not this one, so a reader elsewhere knows why it cannot be judged dead.
pub fn claim_machine_elsewhere(n: &Note) -> Option<String> {
    let (a, rec) = (assignee(n)?, str_field(n, CLAIM_MACHINE_KEY)?);
    let mut words = rec.split_whitespace();
    let (machine, who) = (words.next()?, words.next()?);
    (who.eq_ignore_ascii_case(&a) && !machine.eq_ignore_ascii_case(&crate::util::machine_name())).then(|| machine.to_string())
}

/// What the board shows, a dead session's claim reads as stale at once.
pub fn claim_stale(n: &Note) -> bool {
    claim_dead_here(n) || quiet_for_a_day(n)
}

/// Whether the claim stopped keeping others away.
fn claim_lapsed(n: &Note) -> bool {
    quiet_for_a_day(n) || ((now() - last_activity(n)).num_seconds() >= DEAD_GRACE && claim_dead_here(n))
}

fn set_claim(n: &mut Note, by: &str) {
    n.set_field("assignee", Value::String(by.to_string()));
    n.set_field(CLAIMED_KEY, Value::String(crate::util::fmt_time(&now())));
    // Note: only a session seen in the list can later be read as gone from it, `claude -p` may have no file at all.
    // A BREADCRUMB_SESSION name is no session in the list, its claim takes the pid of the session it runs in.
    let named_here = crate::session::agent_env().is_some_and(|e| e == by.trim()) && !by.trim().contains(char::is_whitespace);
    let found = crate::session::find(by).or_else(|| named_here.then(|| crate::session::current().and_then(|c| crate::session::find(&c))).flatten());
    match found {
        Some(s) => {
            let pid = s.pid.map(|p| format!(" {p}")).unwrap_or_default();
            n.set_field(CLAIM_MACHINE_KEY, Value::String(format!("{} {}{pid}", crate::util::machine_name(), by.trim())));
        }
        None if named_here => {
            n.set_field(CLAIM_MACHINE_KEY, Value::String(format!("{} {}", crate::util::machine_name(), by.trim())));
        }
        None => {
            n.unset_field(CLAIM_MACHINE_KEY);
        }
    }
}

fn clear_claim(n: &mut Note) {
    n.unset_field("assignee");
    n.unset_field(CLAIMED_KEY);
    n.unset_field(CLAIM_MACHINE_KEY);
}

/// Done with a `branch:` ref and no `shipped_in`: built and checked, but nothing says the branch merged.
pub fn done_on_branch(n: &Note) -> bool {
    state(n) == "done" && n.refs().iter().any(|r| r.starts_with("branch:")) && str_field(n, "shipped_in").is_none_or(|s| s.trim().is_empty())
}

/// `done_on_branch` with git asked: false once every branch the item names is in `merged`.
pub fn done_on_unmerged_branch(n: &Note, merged: &std::collections::HashSet<String>) -> bool {
    done_on_branch(n) && n.refs().iter().filter_map(|r| r.strip_prefix("branch:")).any(|b| !merged.contains(b.trim()))
}

fn is_build_ref(r: &str) -> bool {
    r.starts_with("branch:") || r.starts_with("run:")
}

/// In progress with no owner, or a lapsed claim, and no write for a day: `next` offers it back.
pub fn abandoned(n: &Note) -> bool {
    is_item(n) && state(n) == "in-progress" && quiet_for_a_day(n) && (assignee(n).is_none() || claim_lapsed(n))
}

/// The doctor line for an abandoned item.
pub fn abandoned_text(n: &Note) -> Option<String> {
    abandoned(n).then(|| {
        let age = crate::util::short_age(&last_activity(n));
        let who = assignee(n).map_or("no owner".to_string(), |a| format!("a lapsed claim by {a}"));
        format!("in progress with {who} and no write for {age}, `breadcrumb claim {id}` takes it or `breadcrumb move {id} queued` returns it", id = n.id)
    })
}

/// The ref showing work runs for a queued item. Leads start lanes with workflows, so the stored state stays queued.
/// A ref has no time of its own, so a lapsed claim ends it, or a lost lane would hide its item from `next` forever.
pub fn being_built(n: &Note) -> Option<String> {
    if state(n) != "queued" || claim_lapsed(n) {
        return None;
    }
    n.refs().into_iter().find(|r| is_build_ref(r))
}

/// Going back to the queue ends an earlier build, its refs would read as work still running. The history keeps them.
fn end_build_refs(n: &mut Note, from: &str, keep: &[String], by: Option<&str>) {
    if !matches!(from, "in-progress" | "review" | "done" | "shipped" | "rejected") {
        return;
    }
    let (ended, kept): (Vec<String>, Vec<String>) = n.refs().into_iter().partition(|r| is_build_ref(r) && !keep.contains(r));
    if !ended.is_empty() {
        n.set_refs(kept);
        n.body = append_history(&n.body, &event_line(&format!("build refs ended: {}", ended.join(" ")), &crate::session::attribute(by)));
    }
}

/// Whether `who` holds the item's claim, however it names itself. After `/clear` it has a new id in the same process.
fn is_holder(n: &Note, who: &str) -> bool {
    assignee(n).is_some_and(|a| crate::session::same_holder(&a, who) || claim_here(n).flatten().is_some_and(|pid| crate::session::is_process(who, pid)))
}

/// The assignee while the claim keeps others away, unless that is `who`.
pub fn held_by_other(n: &Note, who: Option<&str>) -> Option<String> {
    let a = assignee(n)?;
    if who.is_some_and(|w| is_holder(n, w)) || claim_lapsed(n) {
        return None;
    }
    Some(a)
}

/// The name to show for the holder of a claim, its current one when the process still runs.
pub fn holder_name(n: &Note) -> Option<String> {
    let a = assignee(n)?;
    let by_process = claim_here(n).flatten().and_then(crate::session::by_pid).and_then(|s| s.name);
    Some(by_process.unwrap_or_else(|| crate::session::holder(&a)))
}

fn age(n: &Note) -> String {
    let mins = (now() - n.updated).num_minutes().max(0);
    if mins < 120 { format!("{mins} min") } else { format!("{} h", mins / 60) }
}

pub(crate) fn event_line(what: &str, by: &str) -> String {
    format!("- {}: {what} (by {})", now().format("%Y-%m-%dT%H:%MZ"), crate::session::attribute(Some(by)))
}

/// Sets the assignee to `by` with a timestamp, so `next` in other sessions skips the item until the claim goes stale.
pub fn claim(v: &Vault, id: &str, by: &str, force: bool) -> Result<Note> {
    let by = actor(Some(by));
    let _g = v.lock()?;
    let mut n = get_item(v, id)?;
    if is_closed(&state(&n)) {
        bail!("{} is {}, claims are for open items", n.id, state(&n));
    }
    if let Some(q) = crate::question::open_questions(&n).iter().find(|q| !q.soft) {
        bail!("{} is waiting on the user, question {}: {}. Work on something else, the user answers with `breadcrumb answer {}`", n.id, crate::question::qid(&n, q), q.text, crate::question::qid(&n, q));
    }
    if held_by_other(&n, Some(&by)).is_some() && !force {
        match claim_machine_elsewhere(&n) {
            Some(m) => bail!("{} is claimed by {} on {m}, last written {} ago, a claim from another machine is only judged by its age, pass force to take it over if that machine is not coming back", n.id, holder_name(&n).unwrap_or_default(), age(&n)),
            None => bail!("{} is claimed by {}, last written {} ago, pass force to take it over", n.id, holder_name(&n).unwrap_or_default(), age(&n)),
        }
    }
    let mine = is_holder(&n, &by);
    let (what, by) = match assignee(&n) {
        Some(p) if !mine => (format!("claim taken over from {p}"), by),
        // After `/clear` the stored id names nobody any more, the caller's new one takes over the record.
        Some(p) if p.eq_ignore_ascii_case(&by) || crate::session::find(&p).is_some() => ("claim renewed".to_string(), p),
        Some(_) => ("claim renewed".to_string(), by),
        None => ("claimed".to_string(), by),
    };
    set_claim(&mut n, &by);
    n.body = append_history(&n.body, &event_line(&what, &by));
    let from = state(&n);
    if matches!(from.as_str(), "backlog" | "queued") {
        n.set_field("state", Value::String("in-progress".into()));
        record_state_change(&mut n, &from, "in-progress", Some(&by));
    }
    crate::question::ack_in(&mut n, &by);
    save(v, &mut n, "claim")?;
    Ok(n)
}

/// How a release leaves the item: an in-progress item goes back to the queue unless `keep_state`, with `note` appended.
#[derive(Debug, Clone, Default)]
pub struct ReleaseOpts {
    pub force: bool,
    pub keep_state: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Released {
    pub note: Note,
    pub requeued: bool,
}

impl Released {
    pub fn text(&self) -> String {
        let back = if self.requeued { ", back to queued" } else { "" };
        format!("released {}{back}", item_summary(&self.note))
    }
}

/// Clears the claim and, unless kept, puts an in-progress item back in the queue at its old rank (top when it has
/// none), so `next` hands it out again at once. Releasing another session's fresh claim needs `force`. Ok(None) when
/// nothing was claimed.
pub fn release(v: &Vault, id: &str, by: &str, opts: &ReleaseOpts) -> Result<Option<Released>> {
    let by = actor(Some(by));
    let _g = v.lock()?;
    let mut n = get_item(v, id)?;
    let Some(holder) = assignee(&n) else { return Ok(None) };
    if held_by_other(&n, Some(&by)).is_some() && !opts.force {
        bail!("{} is claimed by {}, not {}, pass force to release it anyway", n.id, holder_name(&n).unwrap_or_default(), crate::session::holder(&by));
    }
    let requeued = release_in(v, &mut n, &holder, &by, opts);
    save(v, &mut n, "release")?;
    Ok(Some(Released { note: n, requeued }))
}

fn release_in(v: &Vault, n: &mut Note, holder: &str, by: &str, opts: &ReleaseOpts) -> bool {
    let what = if is_holder(n, by) { "released".to_string() } else { format!("released the claim of {holder}") };
    clear_claim(n);
    n.body = append_history(&n.body, &event_line(&what, by));
    if let Some(t) = opts.note.as_deref().map(|t| crate::session::strip_own_stamp(&crate::util::normalize_newlines(t))).filter(|t| !t.trim().is_empty()) {
        n.body = insert_before_history(&n.body, &format!("{}\n{t}", crate::session::append_head()));
    }
    if opts.keep_state || state(n) != "in-progress" {
        return false;
    }
    if rank(n).is_none() {
        let all = v.load_notes();
        let top = queued_ranks(&all, &n.project, &n.id).first().map(|(r, _)| r - 1.0).unwrap_or(1.0);
        n.set_field("rank", Value::Number(top.into()));
    }
    n.set_field("state", Value::String("queued".into()));
    record_state_change(n, "in-progress", "queued", Some(by));
    end_build_refs(n, "in-progress", &[], Some(by));
    true
}

/// Releases every open item `who` holds, in one vault commit, for an orchestrator whose agent died. A claim that still
/// keeps others away (live, or written to within the grace period) needs `force`, as `release` of one item does.
pub fn release_held_by(v: &Vault, who: &str, by: &str, opts: &ReleaseOpts) -> Result<Vec<Released>> {
    let by = actor(Some(by));
    let _g = v.lock()?;
    let mut out = vec![];
    let held: Vec<(Note, String)> = v
        .load_notes()
        .into_iter()
        .filter(|n| is_item(n) && !is_closed(&state(n)) && !n.is_archived())
        .filter_map(|n| assignee(&n).filter(|a| crate::session::same_holder(a, who) || a.eq_ignore_ascii_case(who.trim())).map(|a| (n, a)))
        .collect();
    let fresh: Vec<&str> = held.iter().filter(|(n, _)| held_by_other(n, Some(&by)).is_some()).map(|(n, _)| n.id.as_str()).collect();
    if !fresh.is_empty() && !opts.force {
        bail!(
            "{} holds {} with a live or recent claim ({}), `breadcrumb release --assignee {} --force` (MCP force) frees them anyway",
            who.trim(),
            if fresh.len() == 1 { "1 item".to_string() } else { format!("{} items", fresh.len()) },
            fresh.join(", "),
            who.trim()
        );
    }
    for (mut n, holder) in held {
        let requeued = release_in(v, &mut n, &holder, &by, opts);
        crate::session::stamp_write(&mut n);
        n.updated = now();
        out.push(Released { note: n, requeued });
    }
    let mut paths = vec![];
    for r in &mut out {
        paths.push(v.write_note(&mut r.note)?);
    }
    if !paths.is_empty() {
        v.commit(&paths, &format!("breadcrumb: release {} items held by {}", paths.len(), who.trim()))?;
    }
    Ok(out)
}

/// `next --claim` in a detected project hands out that project's items only, a global one needs --global or --all.
pub fn claim_scope(scope: &Scope, claim: bool) -> Scope {
    match scope {
        Scope::Project { slug, with_global: true } if claim => Scope::Project { slug: slug.clone(), with_global: false },
        other => other.clone(),
    }
}

/// `(global, not app)` for a global item `next` offers inside a project.
pub fn outside_mark(scope: &Scope, n: &Note) -> String {
    match (scope.project(), &n.project) {
        (Some(p), None) => format!(" (global, not {p})"),
        _ => String::new(),
    }
}

/// What `next` says when it finds nothing, naming a global item a project-only claim left out.
pub fn nothing_next_text(v: &Vault, scope: &Scope, asked: &Scope, assignee_filter: Option<&str>, me: Option<&str>) -> Result<String> {
    if matches!(scope, Scope::Project { .. })
        && let Some(g) = next_as(v, &Scope::Global, assignee_filter, None, me)?
    {
        return Ok(format!(
            "no unblocked queued items in {}, a global one waits: {}, `breadcrumb next --claim --global` takes global ones (MCP next with project global)",
            scope.label(),
            item_summary(&g)
        ));
    }
    Ok(format!("no unblocked queued items in {}", asked.label()))
}

pub fn key(n: &Note) -> String {
    match &n.project {
        Some(p) => format!("{}-{}", p.to_ascii_uppercase(), n.id),
        None => n.id.clone(),
    }
}

pub fn check_state(s: &str) -> Result<String> {
    let s = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    let s = if s == "inprogress" || s == "wip" { "in-progress".to_string() } else { s };
    if STATES.contains(&s.as_str()) {
        return Ok(s);
    }
    let (why, meant) = unknown_state(&s);
    Err(crate::usage::BadValue::error(&s, meant, why))
}

fn actor(by: Option<&str>) -> String {
    by.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_ACTOR).to_string()
}

pub fn history_line(what: &str, from: &str, to: &str, by: &str) -> String {
    format!("- {}: {what} {from} -> {to} (by {})", now().format("%Y-%m-%dT%H:%MZ"), crate::session::attribute(Some(by)))
}

fn history_heading(line: &str) -> bool {
    line.trim().eq_ignore_ascii_case("## history")
}

fn section_end(lines: &[&str], start: usize) -> usize {
    lines.iter().enumerate().skip(start + 1).find(|(_, l)| l.starts_with("# ") || l.starts_with("## ")).map(|(i, _)| i).unwrap_or(lines.len())
}

/// The body without its History section, and that section.
/// Whether the item's history shows a claim that was given up, so a queued item is half done rather than untouched.
pub fn was_released(n: &Note) -> bool {
    split_history(&n.body).1.is_some_and(|h| h.lines().any(|l| l.contains(": released")))
}

pub fn split_history(body: &str) -> (String, Option<String>) {
    let lines: Vec<&str> = body.lines().collect();
    let Some(start) = lines.iter().position(|l| history_heading(l)) else {
        return (body.to_string(), None);
    };
    let end = section_end(&lines, start);
    let rest = [lines[..start].join("\n").trim_end().to_string(), lines[end..].join("\n")];
    (rest.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n"), Some(lines[start..end].join("\n").trim_end().to_string()))
}

/// Adds a line to the "## History" section, creating it at the end of the body when missing.
pub fn append_history(body: &str, line: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let Some(start) = lines.iter().position(|l| history_heading(l)) else {
        let b = body.trim_end();
        return if b.is_empty() { format!("## History\n\n{line}") } else { format!("{b}\n\n## History\n\n{line}") };
    };
    let mut end = section_end(&lines, start);
    while end > start + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    let mut out: Vec<String> = lines[..end].iter().map(|s| s.to_string()).collect();
    if end == start + 1 {
        out.push(String::new());
    }
    out.push(line.to_string());
    let rest = &lines[section_end(&lines, start)..];
    if !rest.is_empty() {
        out.push(String::new());
        out.extend(rest.iter().map(|s| s.to_string()));
    }
    out.join("\n")
}

/// Inserts text before the History section so the history stays last.
pub fn insert_before_history(body: &str, text: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    match lines.iter().position(|l| history_heading(l)) {
        Some(i) => {
            let head = lines[..i].join("\n");
            let head = head.trim_end();
            let tail = lines[i..].join("\n");
            if head.is_empty() { format!("{text}\n\n{tail}") } else { format!("{head}\n\n{text}\n\n{tail}") }
        }
        None if body.trim().is_empty() => text.to_string(),
        None => format!("{}\n\n{}", body.trim_end(), text),
    }
}

/// Records a state transition in the body. Called by every path that changes state.
pub fn record_state_change(n: &mut Note, from: &str, to: &str, by: Option<&str>) {
    if from != to {
        n.body = append_history(&n.body, &history_line("state", from, to, &crate::session::attribute(by)));
    }
}

pub struct Index<'a> {
    pub by_id: HashMap<&'a str, &'a Note>,
    pub notes: &'a [Note],
}

impl<'a> Index<'a> {
    pub fn new(notes: &'a [Note]) -> Index<'a> {
        Index { by_id: notes.iter().map(|n| (n.id.as_str(), n)).collect(), notes }
    }

    /// Only backlog items block, a link to an ordinary note has no state to finish.
    fn open(&self, id: &str) -> bool {
        self.by_id.get(id).is_some_and(|n| is_item(n) && !n.is_archived() && !is_closed(&state(n)))
    }

    /// Ids that directly block `n`: its depends-on targets and sources of blocks links pointing at it.
    pub fn blocked_by(&self, n: &Note) -> Vec<String> {
        let mut out: Vec<String> = n.links.iter().filter(|l| l.rel == "depends-on").map(|l| l.to.clone()).collect();
        for o in self.notes {
            if o.links.iter().any(|l| l.rel == "blocks" && l.to == n.id) {
                out.push(o.id.clone());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Ids that `n` directly blocks.
    pub fn blocks(&self, n: &Note) -> Vec<String> {
        let mut out: Vec<String> = n.links.iter().filter(|l| l.rel == "blocks").map(|l| l.to.clone()).collect();
        for o in self.notes {
            if o.links.iter().any(|l| l.rel == "depends-on" && l.to == n.id) {
                out.push(o.id.clone());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    pub fn open_blockers(&self, n: &Note) -> Vec<String> {
        self.blocked_by(n).into_iter().filter(|id| id != &n.id && self.open(id)).collect()
    }

    pub fn is_blocked(&self, n: &Note) -> bool {
        !self.open_blockers(n).is_empty()
    }

    /// A container: an item with a child that is still open, whose work is its children's.
    pub fn has_open_children(&self, id: &str) -> bool {
        self.children(id).iter().any(|c| is_item(c) && !is_closed(&state(c)))
    }

    pub fn children(&self, id: &str) -> Vec<&'a Note> {
        let mut c: Vec<&Note> = self.notes.iter().filter(|n| tree_parent(n).as_deref() == Some(id) && n.id != id && !n.is_archived()).collect();
        sort_items(&mut c);
        c
    }

    /// (done or shipped, total excluding rejected) over direct children.
    pub fn progress(&self, id: &str) -> Option<(usize, usize)> {
        let kids = self.children(id);
        if kids.is_empty() {
            return None;
        }
        let states: Vec<String> = kids.iter().map(|k| state(k)).collect();
        let total = states.iter().filter(|s| *s != "rejected").count();
        let done = states.iter().filter(|s| *s == "done" || *s == "shipped").count();
        Some((done, total))
    }
}

fn prio_num(n: &Note) -> usize {
    PRIORITIES.iter().position(|p| *p == priority(n)).unwrap_or(2)
}

/// Priority first, then rank (unranked last), then oldest first.
pub fn sort_items(items: &mut [&Note]) {
    items.sort_by(|a, b| {
        prio_num(a)
            .cmp(&prio_num(b))
            .then_with(|| match (rank(a), rank(b)) {
                (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then(a.created.cmp(&b.created))
            .then(a.id.cmp(&b.id))
    });
}

#[derive(Debug, Clone, Serialize)]
pub struct BoardItem {
    pub id: String,
    pub slug: Option<String>,
    pub key: String,
    pub kind: String,
    pub title: String,
    pub state: String,
    pub priority: String,
    pub rank: Option<f64>,
    pub assignee: Option<String>,
    /// The assignee under its current session name.
    pub holder: Option<String>,
    /// The machine the claim was taken on, when not this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// The last paragraph appended to an item in progress, review or queued (a released half done one), who wrote it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_progress: Option<String>,
    /// Queued again after someone worked on it, its appended notes say how far it got.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub resumable: bool,
    /// Since the last write or claim, like 45m, 3h, 2d.
    pub age: String,
    /// The branch or run ref of a queued item being built.
    pub building: Option<String>,
    /// When a session claimed it.
    pub claimed: Option<String>,
    /// A session claim on an open item with no write for a day.
    pub claim_stale: bool,
    /// In progress, unowned or with a lapsed claim, quiet for a day.
    pub abandoned: bool,
    pub project: Option<String>,
    pub parent: Option<String>,
    pub blocked: bool,
    pub blocked_by: Vec<String>,
    pub progress: Option<(usize, usize)>,
    /// An open question locks the item until the user answers.
    pub waiting: bool,
    /// An answer the agents have not acknowledged yet.
    pub answered: bool,
}

impl BoardItem {
    pub fn from_note(n: &Note, idx: &Index) -> BoardItem {
        BoardItem {
            id: n.id.clone(),
            slug: n.slug(),
            key: key(n),
            kind: n.kind.clone(),
            title: n.title.clone(),
            state: state(n),
            priority: priority(n),
            rank: rank(n),
            assignee: assignee(n),
            holder: holder_name(n),
            machine: claim_machine_elsewhere(n),
            last_progress: matches!(state(n).as_str(), "in-progress" | "review" | "queued").then(|| last_progress(n)).flatten(),
            resumable: state(n) == "queued" && was_released(n),
            age: crate::util::short_age(&last_activity(n)),
            building: being_built(n),
            claimed: str_field(n, CLAIMED_KEY),
            claim_stale: assignee(n).is_some() && claimed_at(n).is_some() && !is_closed(&state(n)) && claim_stale(n),
            abandoned: abandoned(n),
            project: n.project.clone(),
            parent: tree_parent(n),
            blocked: idx.is_blocked(n),
            blocked_by: idx.open_blockers(n),
            progress: idx.progress(&n.id),
            waiting: crate::question::locked(n),
            answered: crate::question::answered_unseen(n),
        }
    }

    /// `id kind priority title` plus assignee, blockers and progress, single spaced.
    pub fn short(&self) -> String {
        let name = self.slug.as_ref().map(|x| format!("{x} ")).unwrap_or_default();
        let mut s = format!("{name}{} {} {} {}", self.id, self.kind, self.priority, crate::format::fit_title(&self.title, self.slug.as_deref()));
        if let Some(a) = &self.holder {
            let _ = write!(s, " @{a}{}{}", self.on_machine(), if self.claim_stale { " (stale)" } else { "" });
        }
        s.push_str(&self.work_mark());
        if let Some(p) = &self.last_progress {
            let _ = write!(s, ", last {p}");
        }
        if self.blocked {
            let _ = write!(s, " [blocked by {}]", self.blocked_by.join(", "));
        }
        if let Some((d, t)) = self.progress {
            let _ = write!(s, " ({d}/{t} done)");
        }
        s.push_str(self.question_mark());
        s
    }

    pub fn line(&self) -> String {
        let name = self.slug.as_ref().map(|x| format!("{x}  ")).unwrap_or_default();
        let mut s = format!("{name}{}  {:<7} {}  {}", self.id, self.kind, self.priority, self.title);
        if let Some(a) = &self.holder {
            let _ = write!(s, "  @{a}{}{}", self.on_machine(), if self.claim_stale { " (stale claim)" } else { "" });
        }
        s.push_str(&self.work_mark());
        if let Some(p) = &self.last_progress {
            let _ = write!(s, "\n      last {p}");
        }
        if self.blocked {
            let _ = write!(s, "  [blocked by {}]", self.blocked_by.join(", "));
        }
        if let Some((d, t)) = self.progress {
            let _ = write!(s, "  ({d}/{t} done)");
        }
        s.push_str(self.question_mark());
        s
    }

    fn on_machine(&self) -> String {
        self.machine.as_ref().map(|m| format!(" on {m}")).unwrap_or_default()
    }

    /// The age for work under way, in progress without an owner says so.
    fn work_mark(&self) -> String {
        match (&self.building, self.state.as_str(), &self.holder) {
            (Some(b), ..) => format!(" [being built {b} {}]", self.age),
            (None, _, None) if self.abandoned => format!(" (no owner, quiet {}, next offers it)", self.age),
            (None, _, Some(_)) if self.abandoned => format!(" {} (next offers it)", self.age),
            (None, "in-progress", Some(_)) => format!(" {}", self.age),
            (None, "in-progress", None) => format!(" (no owner) {}", self.age),
            (None, "queued", _) if self.resumable => format!(" [resumable, {}]", self.age),
            _ => String::new(),
        }
    }

    fn question_mark(&self) -> &'static str {
        match (self.waiting, self.answered) {
            (true, _) => " [waiting on user]",
            (_, true) => " [answered]",
            _ => "",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Column {
    pub state: String,
    pub items: Vec<BoardItem>,
}

#[derive(Debug, Clone, Default)]
pub struct BoardFilter {
    pub kind: Option<String>,
    pub assignee: Option<String>,
    pub include_closed: bool,
}

impl BoardFilter {
    /// `kind` may list several kinds, and a plural like bugs reads as bug.
    pub fn kind_ok(&self, kind: &str) -> bool {
        let Some(want) = &self.kind else { return true };
        want.split([',', ' ']).map(str::trim).filter(|w| !w.is_empty()).any(|w| {
            let w = w.to_ascii_lowercase();
            kind.eq_ignore_ascii_case(&w) || w.strip_suffix('s').is_some_and(|x| KINDS.contains(&x) && kind.eq_ignore_ascii_case(x))
        })
    }

    fn narrows(&self) -> bool {
        self.kind.is_some() || self.assignee.is_some()
    }
}

/// Backlog items in scope, active status only. Returns all notes too so links outside the scope still resolve.
fn scoped_items(v: &Vault, scope: &Scope) -> Result<(Vec<Note>, Vec<String>)> {
    let all = v.load_notes();
    let ids: Vec<String> = filter_notes(all.clone(), scope, &Filter::default())?.into_iter().filter(is_item).map(|n| n.id).collect();
    Ok((all, ids))
}

/// Board column for items locked by an open question, whatever their state.
pub const WAITING: &str = "waiting-on-user";
/// Board column for queued items with a branch or run ref. Their stored state stays queued.
pub const BUILDING: &str = "being-built";

fn waiting_items(all: &[Note], ids: &HashSet<&str>, f: &BoardFilter, idx: &Index) -> Vec<BoardItem> {
    let mut items: Vec<&Note> = all
        .iter()
        .filter(|n| ids.contains(n.id.as_str()) && crate::question::locked(n))
        .filter(|n| f.kind_ok(&n.kind))
        .filter(|n| f.assignee.as_ref().is_none_or(|a| is_holder(n, a)))
        .collect();
    sort_items(&mut items);
    items.iter().map(|n| BoardItem::from_note(n, idx)).collect()
}

pub fn board(v: &Vault, scope: &Scope, f: &BoardFilter) -> Result<Vec<Column>> {
    let (all, ids) = scoped_items(v, scope)?;
    let idx = Index::new(&all);
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut cols = vec![];
    for st in STATES {
        if !f.include_closed && is_closed(st) {
            continue;
        }
        let mut items: Vec<&Note> = all
            .iter()
            .filter(|n| ids.contains(n.id.as_str()) && state(n) == st && !crate::question::locked(n) && being_built(n).is_none())
            .filter(|n| f.kind_ok(&n.kind))
            .filter(|n| f.assignee.as_ref().is_none_or(|a| is_holder(n, a)))
            .collect();
        sort_items(&mut items);
        cols.push(Column { state: st.to_string(), items: items.iter().map(|n| BoardItem::from_note(n, &idx)).collect() });
        if st == "in-progress" {
            let mut built: Vec<&Note> = all
                .iter()
                .filter(|n| ids.contains(n.id.as_str()) && being_built(n).is_some() && !crate::question::locked(n))
                .filter(|n| f.kind_ok(&n.kind))
                .filter(|n| f.assignee.as_ref().is_none_or(|a| is_holder(n, a)))
                .collect();
            sort_items(&mut built);
            if !built.is_empty() {
                cols.push(Column { state: BUILDING.to_string(), items: built.iter().map(|n| BoardItem::from_note(n, &idx)).collect() });
            }
            cols.push(Column { state: WAITING.to_string(), items: waiting_items(&all, &ids, f, &idx) });
        }
    }
    Ok(cols)
}

/// Why a filtered board came back empty, when the unfiltered one is not.
pub fn filtered_empty(v: &Vault, scope: &Scope, f: &BoardFilter, cols: &[Column]) -> Result<Option<String>> {
    if !f.narrows() || cols.iter().any(|c| !c.items.is_empty()) {
        return Ok(None);
    }
    let open: usize = board(v, scope, &BoardFilter { include_closed: f.include_closed, ..Default::default() })?.iter().map(|c| c.items.len()).sum();
    if open == 0 {
        return Ok(None);
    }
    let by: Vec<String> = [f.kind.as_ref().map(|k| format!("kind {k}")), f.assignee.as_ref().map(|a| format!("assignee {a}"))].into_iter().flatten().collect();
    Ok(Some(format!("No items match {}, the board has {open} without that filter (kinds: {})\n", by.join(" and "), KINDS.join(", "))))
}

pub fn board_text(cols: &[Column], scope_label: &str) -> String {
    let mut s = format!("# Board: {scope_label}\n");
    let total: usize = cols.iter().map(|c| c.items.len()).sum();
    if total == 0 {
        s.push_str("\nNo backlog items. Capture one with `breadcrumb idea \"...\"` or add a note of kind idea, epic, feature, task or bug.\n");
        return s;
    }
    for c in cols {
        let _ = writeln!(s, "\n## {} ({})", c.state, c.items.len());
        for it in &c.items {
            let _ = writeln!(s, "- {}", it.line());
        }
    }
    s
}

pub fn board_compact(cols: &[Column]) -> String {
    let mut s = String::new();
    for c in cols.iter().filter(|c| !c.items.is_empty()) {
        let _ = writeln!(s, "{} ({}):", c.state, c.items.len());
        for it in &c.items {
            let _ = writeln!(s, "{}", it.short());
        }
    }
    if s.is_empty() {
        s.push_str("no backlog items, add one with kind idea, epic, feature, task or bug\n");
    }
    s
}

pub fn capture_idea(v: &Vault, title: &str, body: Option<String>, project: Option<String>, tags: Vec<String>, priority: Option<String>, require_existing_project: bool) -> Result<Note> {
    crate::ops::add(
        v,
        crate::ops::AddReq {
            title: title.to_string(),
            kind: Some("idea".into()),
            project,
            tags,
            body,
            fields: crate::ops::with_field(vec![("state".into(), crate::ops::FieldInput::Raw("idea".into()))], "priority", priority),
            require_existing_project,
            ..Default::default()
        },
    )
}

pub(crate) fn get_item(v: &Vault, id: &str) -> Result<Note> {
    let n = v.get(id)?;
    crate::merge::refuse_merged(&n)?;
    if !is_item(&n) {
        bail!(
            "{} is a '{}' note, not a backlog item (kinds: {}). Change its kind to one of those first: update with kind (MCP or `breadcrumb update --kind`), or `breadcrumb promote {} --to feature` on the CLI",
            n.id,
            n.kind,
            KINDS.join(", "),
            n.id
        );
    }
    Ok(n)
}

fn queued_ranks(all: &[Note], project: &Option<String>, except: &str) -> Vec<(f64, String)> {
    let mut r: Vec<(f64, String)> = all
        .iter()
        .filter(|n| n.id != except && &n.project == project && is_item(n) && state(n) == "queued" && !n.is_archived())
        .filter_map(|n| rank(n).map(|r| (r, n.id.clone())))
        .collect();
    r.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    r
}

fn end_rank(all: &[Note], project: &Option<String>, except: &str) -> f64 {
    queued_ranks(all, project, except).last().map(|(r, _)| (r + 1.0).floor()).unwrap_or(1.0)
}

#[derive(Debug, Clone)]
pub enum QueuePos {
    End,
    Top,
    After(String),
}

pub(crate) fn save(v: &Vault, n: &mut Note, op: &str) -> Result<()> {
    save_with(v, n, op, vec![])
}

/// Writes `n` and the notes changed along with it in one commit.
fn save_with(v: &Vault, n: &mut Note, op: &str, mut also: Vec<Note>) -> Result<()> {
    let k = v.require_kind(&n.kind)?;
    k.validate(&mut n.extra)?;
    crate::session::stamp_write(n);
    n.updated = now();
    let mut paths = vec![v.write_note(n)?];
    for o in &mut also {
        paths.push(v.write_note(o)?);
    }
    v.commit(&paths, &format!("breadcrumb: {op} {} {}", n.id, crate::util::one_line(&n.title)))?;
    Ok(())
}

pub fn queue(v: &Vault, id: &str, pos: QueuePos, by: Option<&str>) -> Result<Note> {
    let _g = v.lock()?;
    let mut n = get_item(v, id)?;
    let all = v.load_notes();
    let ranks = queued_ranks(&all, &n.project, &n.id);
    let r = match pos {
        QueuePos::End => end_rank(&all, &n.project, &n.id),
        QueuePos::Top => ranks.first().map(|(r, _)| r - 1.0).unwrap_or(1.0),
        QueuePos::After(other) => {
            let oid = v.resolve_id(&other)?;
            let Some(i) = ranks.iter().position(|(_, id)| *id == oid) else {
                bail!("{oid} is not a ranked queued item in the same project, queue it first");
            };
            match ranks.get(i + 1) {
                Some((next, _)) => (ranks[i].0 + next) / 2.0,
                None => ranks[i].0 + 1.0,
            }
        }
    };
    let from = state(&n);
    n.set_field("state", Value::String("queued".into()));
    n.set_field("rank", Value::Number(r.into()));
    record_state_change(&mut n, &from, "queued", by);
    end_build_refs(&mut n, &from, &[], by);
    save(v, &mut n, "queue")?;
    Ok(n)
}

/// Best queued, unblocked item. With `claim`, moves it to in-progress and assigns it, atomically under the lock.
pub fn next(v: &Vault, scope: &Scope, assignee_filter: Option<&str>, claim: Option<&str>) -> Result<Option<Note>> {
    next_as(v, scope, assignee_filter, claim, claim)
}

/// Like `next`, skipping items another session holds a fresh claim on. Without `me` every fresh claim is someone else's.
pub fn next_as(v: &Vault, scope: &Scope, assignee_filter: Option<&str>, claim: Option<&str>, me: Option<&str>) -> Result<Option<Note>> {
    Ok(next_notice(v, scope, assignee_filter, claim, me)?.map(|(n, _)| n))
}

/// Like `next_as`, plus the question notice of the picked item as it was before a claim acknowledged its answers.
/// Items with an unacknowledged answer come before the rest, in any open or built state.
pub fn next_notice(v: &Vault, scope: &Scope, assignee_filter: Option<&str>, claim: Option<&str>, me: Option<&str>) -> Result<Option<(Note, String)>> {
    let who = me.or(assignee_filter);
    let _g = v.lock()?;
    let (all, ids) = scoped_items(v, scope)?;
    let idx = Index::new(&all);
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut cands: Vec<&Note> = all
        .iter()
        .filter(|n| ids.contains(n.id.as_str()) && !crate::question::locked(n))
        .filter(|n| (crate::question::answered_unseen(n) && state(n) != "rejected" || state(n) == "queued" || abandoned(n)) && !idx.is_blocked(n))
        .filter(|n| !idx.has_open_children(&n.id))
        .filter(|n| match (assignee_filter, assignee(n)) {
            (Some(want), Some(_)) => is_holder(n, want),
            _ => true,
        })
        .filter(|n| held_by_other(n, who).is_none())
        .filter(|n| being_built(n).is_none() || who.is_some_and(|w| is_holder(n, w)))
        .collect();
    sort_items(&mut cands);
    cands.sort_by_key(|n| !crate::question::answered_unseen(n));
    let Some(best) = cands.first() else { return Ok(None) };
    let mut n = (*best).clone();
    let notice = crate::question::notice(&n);
    if let Some(by) = claim {
        let by = actor(Some(by));
        let from = state(&n);
        if from == "queued" {
            n.set_field("state", Value::String("in-progress".into()));
            record_state_change(&mut n, "queued", "in-progress", Some(&by));
        }
        if !is_closed(&from) {
            set_claim(&mut n, &by);
        }
        crate::question::ack_in(&mut n, &by);
        save(v, &mut n, "claim")?;
    }
    Ok(Some((n, notice)))
}

#[derive(Debug, Clone, Default)]
pub struct MoveReq {
    pub state: String,
    pub resolution: Option<String>,
    pub shipped_in: Option<String>,
    pub by: Option<String>,
    /// Acceptance criteria to mark met in the same write.
    pub check: Option<Check>,
    /// `type:value` refs to add, `-type:value` removes.
    pub refs: Vec<String>,
    /// What the reviewer should try, added to the acceptance criteria when moving to review. On an item already in
    /// review they replace its open steps.
    pub steps: Vec<String>,
    /// The check of an item in review, refused for items in any other state.
    pub verdict: Option<Verdict>,
    /// What the reviewer ran and saw, a pass needs it when agents review.
    pub evidence: Option<String>,
    /// The user acts (the web page, a terminal with no session, `--by user` there for a verdict), so agent review rules
    /// do not apply: a check may tick `user:` steps and a plain move may close an item in review.
    pub by_user: bool,
    pub release_note: Option<String>,
    /// Who built the item, stamped as `built_by` on a move to review in place of the mover, empty leaves it unset.
    /// A green land read moves items for their builder.
    pub built_by: Option<String>,
    /// A paragraph appended to the item with the move, stamped like `append`.
    pub note: Option<String>,
    /// Files that show the check, absolute paths, recorded with their sha256 on the steps a pass ticks.
    pub evidence_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail(String),
}

#[derive(Debug, Clone)]
pub struct MoveResult {
    pub note: Note,
    pub from: String,
    pub to: String,
    pub unmet: Vec<String>,
    /// False when the item already had the state and nothing else changed, so nothing was written.
    pub changed: bool,
    pub warnings: Vec<String>,
    /// Open steps a re-review's new steps replaced.
    pub replaced: usize,
    /// The user's steps, with their position, still open after an agent's pass kept the item in review.
    pub waiting_for_user: Vec<(usize, String)>,
    /// The `user:` steps a session's `check all` left open.
    pub kept_for_user: Vec<(usize, String)>,
    /// Every file the move wrote.
    pub touched: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    All,
    /// 1 based positions in the acceptance list.
    Some(Vec<usize>),
}

impl Check {
    /// `all`, or positions like `2,3` or `1 4`.
    pub fn parse(s: &str) -> Result<Check> {
        let s = s.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("all") {
            return Ok(Check::All);
        }
        let mut out = vec![];
        for p in s.split([',', ' ']).map(str::trim).filter(|p| !p.is_empty()) {
            match p.parse::<usize>() {
                Ok(i) if i > 0 => out.push(i),
                _ => bail!("invalid criterion '{p}', expected all or 1 based numbers like 2,3, a step for the reviewer to try goes in --step (MCP steps)"),
            }
        }
        Ok(Check::Some(out))
    }
}

fn is_met(c: &str) -> bool {
    c.trim_start().to_ascii_lowercase().starts_with("[x]")
}

/// Marks the chosen criteria `[x]`. Returns how many changed. With `keep_user` (a session where agents review) `all`
/// leaves the `user:` steps open and naming an open one is refused.
fn apply_check(n: &mut Note, which: &Check, keep_user: bool, keep_gate: bool) -> Result<usize> {
    let Some(Value::Sequence(items)) = n.field("acceptance").cloned() else {
        if *which == Check::All {
            return Ok(0);
        }
        bail!("{} has no acceptance criteria, there is no step to tick by number, `all` passes with nothing to tick", n.id);
    };
    if let Check::Some(ix) = which
        && let Some(bad) = ix.iter().find(|i| **i > items.len())
    {
        bail!("{} has {} acceptance criteria, there is no {bad}", n.id, items.len());
    }
    if let Check::Some(ix) = which
        && keep_user
        && let Some((i, c)) = open_user_steps(n).into_iter().find(|(i, _)| ix.contains(i))
    {
        bail!("step {i} of {} is the user's ({c}), only the user ticks it, {USER_PLACES}, tick the other steps by number", n.id);
    }
    if let Check::Some(ix) = which
        && keep_gate
        && let Some((i, c)) = open_gate_steps(n).into_iter().find(|(i, _)| ix.contains(i))
    {
        bail!("step {i} of {} is a review_gate step ({c}), {}", n.id, gate_how(&n.id, i, &c));
    }
    let mut changed = 0;
    let out: Vec<Value> = items
        .into_iter()
        .enumerate()
        .map(|(i, v)| {
            let want = match which {
                Check::All => true,
                Check::Some(ix) => ix.contains(&(i + 1)),
            };
            match yaml_scalar_string(&v) {
                Some(c) if want && !is_met(&c) && !(keep_user && is_user_step(&c)) && !(keep_gate && is_gate_step(&c)) => {
                    changed += 1;
                    let t = c.trim_start();
                    let t = t.strip_prefix("[ ]").unwrap_or(t).trim_start();
                    Value::String(format!("[x] {t}"))
                }
                _ => v,
            }
        })
        .collect();
    n.set_field("acceptance", Value::Sequence(out));
    Ok(changed)
}

/// Marks acceptance criteria met without changing the state. Writes nothing when all chosen ones already were.
pub fn check(v: &Vault, id: &str, which: &Check) -> Result<(Note, usize)> {
    check_as(v, id, which, false).map(|c| (c.note, c.ticked.len()))
}

pub struct Checked {
    pub note: Note,
    /// Positions ticked, as `review` numbers the steps.
    pub ticked: Vec<usize>,
    /// The `user:` steps a session's `all` left open.
    pub kept_for_user: Vec<(usize, String)>,
}

/// `check` by the user or a session, see `MoveReq::by_user`.
pub fn check_as(v: &Vault, id: &str, which: &Check, by_user: bool) -> Result<Checked> {
    let _g = v.lock()?;
    let mut n = get_item(v, id)?;
    let keep_user = !by_user && crate::config::agent_review(v, n.project.as_deref());
    let open_before = unmet_numbered(&n);
    if apply_check(&mut n, which, keep_user, !by_user)? > 0 {
        save(v, &mut n, "check")?;
    }
    let open_after: Vec<usize> = unmet_numbered(&n).into_iter().map(|(i, _)| i).collect();
    let ticked = open_before.into_iter().map(|(i, _)| i).filter(|i| !open_after.contains(i)).collect();
    let kept = if keep_user && *which == Check::All { open_user_steps(&n) } else { vec![] };
    Ok(Checked { note: n, ticked, kept_for_user: kept })
}

/// One line naming the `user:` steps a session's check left open, empty when it left none.
pub fn kept_for_user_text(id: &str, kept: &[(usize, String)]) -> String {
    kept_text("left open for the user", id, kept)
}

fn kept_text(lead: &str, id: &str, kept: &[(usize, String)]) -> String {
    if kept.is_empty() {
        return String::new();
    }
    let steps: Vec<String> = kept.iter().map(|(i, c)| format!("{i}. {c}")).collect();
    let at: Vec<String> = kept.iter().map(|(i, _)| i.to_string()).collect();
    format!("{lead}: {}, only the user ticks these, with a pass on the Review page of `breadcrumb serve` or `breadcrumb check {id} {}` in a terminal of their own\n", steps.join("; "), at.join(","))
}

/// What an item in review waits for when agents review it, so a session cannot close it without a verdict.
pub fn review_hold(v: &Vault, n: &Note, by_user: bool) -> Option<String> {
    if by_user || state(n) != "review" || !crate::config::agent_review(v, n.project.as_deref()) {
        return None;
    }
    Some(if only_user_steps_open(n) {
        format!("waits for the user's steps (review_by = agent), only the user passes it, on the Review page of `breadcrumb serve` or with `breadcrumb review pass {} --by user` in a terminal of their own", n.id)
    } else {
        format!("waits for a check (review_by = agent), `breadcrumb review pass {} --by <name> --evidence \"...\"` (MCP move with verdict pass and evidence)", n.id)
    })
}

/// Why a session cannot close an item outside review where agents review: its open `user:` steps are the user's.
pub fn user_hold(v: &Vault, n: &Note, by_user: bool) -> Option<String> {
    if by_user || matches!(state(n).as_str(), "review" | "done" | "shipped") || !crate::config::agent_review(v, n.project.as_deref()) {
        return None;
    }
    let open: Vec<String> = open_user_steps(n).into_iter().map(|(i, c)| format!("{i}. {c}")).collect();
    (!open.is_empty()).then(|| format!("has steps only the user ticks ({}), so a session cannot close it (review_by = agent), `breadcrumb move {} review --by <name>` sends it to review, where the user passes them", open.join("; "), n.id))
}

/// Where agents review, a session closes an item only through review, a builder cannot skip the gate it built for.
pub fn skip_hold(v: &Vault, n: &Note, by_user: bool) -> Option<String> {
    let from = state(n);
    if by_user || matches!(from.as_str(), "review" | "done" | "shipped") || !crate::config::agent_review(v, n.project.as_deref()) {
        return None;
    }
    Some(format!(
        "{id} is {from} and agents review here (review_by = agent), so it closes through review: `breadcrumb move {id} review --step \"what to try\"` (MCP move state review with steps), then a session or subagent that did not build it passes it. The user closes it directly in a terminal of their own, rejected needs no review",
        id = n.id
    ))
}

/// The refusal for a session's move to done or shipped, from `review_hold`, `user_hold` or `skip_hold`.
pub fn close_hold(v: &Vault, n: &Note, by_user: bool) -> Option<String> {
    review_hold(v, n, by_user)
        .map(|why| format!("{} is in review and {why}", n.id))
        .or_else(|| user_hold(v, n, by_user).map(|why| format!("{} {why}", n.id)))
        .or_else(|| skip_hold(v, n, by_user))
        .or_else(|| gate_hold(n, by_user))
}

pub const GATE_PREFIX: &str = "gate:";

/// A step a `review_gate` rule added, only a pass that names it and brings an evidence file ticks it.
pub fn is_gate_step(c: &str) -> bool {
    criterion_text(c).get(..GATE_PREFIX.len()).is_some_and(|h| h.eq_ignore_ascii_case(GATE_PREFIX))
}

pub fn open_gate_steps(n: &Note) -> Vec<(usize, String)> {
    unmet_numbered(n).into_iter().filter(|(_, c)| is_gate_step(c)).map(|(i, c)| (i, criterion_text(&c).to_string())).collect()
}

pub const EVIDENCE_KINDS: [&str; 4] = ["image", "video", "text", "pdf"];

/// The kind of evidence a gate step asks for, the word before its first colon when it is one of EVIDENCE_KINDS, like
/// `gate: image: screenshot at 1080p`.
pub fn gate_kind(step: &str) -> Option<&'static str> {
    let rest = criterion_text(step);
    let rest = if is_gate_step(step) { &rest[GATE_PREFIX.len()..] } else { rest };
    let (word, _) = rest.split_once(':')?;
    EVIDENCE_KINDS.into_iter().find(|k| k.eq_ignore_ascii_case(word.trim()))
}

/// What a file holds, read from its first bytes: image, video, pdf or text, None for anything else.
pub fn sniff_kind(b: &[u8]) -> Option<&'static str> {
    let at = |i: usize, sig: &[u8]| b.get(i..i + sig.len()) == Some(sig);
    if at(0, b"\x89PNG") || at(0, b"\xFF\xD8\xFF") || at(0, b"GIF8") || at(0, b"BM") || (at(0, b"RIFF") && at(8, b"WEBP")) {
        return Some("image");
    }
    if at(4, b"ftyp") {
        let image = ["avif", "avis", "heic", "heix", "mif1"].iter().any(|brand| at(8, brand.as_bytes()));
        return Some(if image { "image" } else { "video" });
    }
    if at(0, b"\x1A\x45\xDF\xA3") || (at(0, b"RIFF") && at(8, b"AVI ")) {
        return Some("video");
    }
    if at(0, b"%PDF") {
        return Some("pdf");
    }
    let head = &b[..b.len().min(8192)];
    let text = !head.contains(&0) && std::str::from_utf8(head).map_or_else(|e| e.error_len().is_none(), |_| true);
    if !text {
        return None;
    }
    let lead = String::from_utf8_lossy(&head[..head.len().min(1024)]).to_ascii_lowercase();
    Some(if lead.contains("<svg") { "image" } else { "text" })
}

fn gate_how(id: &str, at: usize, step: &str) -> String {
    let file = match gate_kind(step) {
        Some("image") => "<screenshot>".to_string(),
        Some(k) => format!("<a {k} file>"),
        None => "<screenshot>".to_string(),
    };
    format!("a pass that names it with an evidence file ticks it: `breadcrumb review pass {id} --steps {at} --by <name> --evidence \"what you saw\" --evidence-file {file}` (MCP move verdict pass, check \"{at}\", evidence_files)")
}

fn gate_hold(n: &Note, by_user: bool) -> Option<String> {
    let (at, step) = open_gate_steps(n).into_iter().next().filter(|_| !by_user)?;
    Some(format!("{} has gate step {at} not ticked ({step}), {}", n.id, gate_how(&n.id, at, &step)))
}

/// The files the commits in an item's `commit:` refs changed, read in the project's checkout, empty when unknown.
fn commit_files(v: &Vault, n: &Note) -> Vec<String> {
    let shas: Vec<String> = n.refs().iter().filter_map(|r| r.strip_prefix("commit:").map(str::to_string)).take(5).collect();
    let Some(dir) = shas.first().and(n.project.as_deref()).and_then(|p| v.load_project(p).ok().flatten()).and_then(|p| crate::digest::checkout(&p, None)) else { return vec![] };
    shas.iter()
        .filter_map(|sha| crate::git::run(&dir, &["show", "--name-only", "--format=", sha]).ok().filter(|o| o.status.success()))
        .flat_map(|o| String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect::<Vec<_>>())
        .collect()
}

/// The `gate:` steps the project's `review_gate` rules ask of an item whose path globs or commits touch their globs.
pub fn gate_steps(v: &Vault, n: &Note) -> Vec<String> {
    let Some(text) = crate::config::effective(v, n.project.as_deref()).review_gate else { return vec![] };
    let rules = crate::config::gate_rules(&text).unwrap_or_default();
    if rules.is_empty() {
        return vec![];
    }
    let mut touched = n.path_globs();
    touched.extend(commit_files(v, n));
    let mut out: Vec<String> = vec![];
    for (glob, step) in rules {
        let step = format!("{GATE_PREFIX} {step}");
        if touched.iter().any(|t| crate::recall::glob_match(&glob, t) || crate::recall::glob_match(t, &glob)) && !out.contains(&step) {
            out.push(step);
        }
    }
    out
}

/// Adds the gate steps the item lacks as open steps, a ticked one stays ticked. Returns how many it added.
fn add_gate_steps(n: &mut Note, gated: &[String]) -> usize {
    let have: Vec<String> = match n.field("acceptance") {
        Some(Value::Sequence(s)) => s.iter().filter_map(yaml_scalar_string).map(|c| criterion_text(&c).to_ascii_lowercase()).collect(),
        _ => vec![],
    };
    let missing: Vec<String> = gated.iter().filter(|g| !have.contains(&g.to_ascii_lowercase())).cloned().collect();
    if missing.is_empty() { 0 } else { add_steps(n, &missing) }
}

/// Reads each evidence file, refused when one is missing or empty, as (absolute path, sha256) with the kind each holds.
fn evidence_files(paths: &[String]) -> Result<(Vec<(String, String)>, Vec<Option<&'static str>>)> {
    let mut files = vec![];
    let mut kinds = vec![];
    for p in paths {
        let abs = crate::util::absolutize(std::path::Path::new(p.trim()));
        let shown = crate::util::path_str(&abs);
        let bytes = std::fs::read(&abs).map_err(|e| anyhow::anyhow!("evidence file {shown} cannot be read ({e}), give a file that shows the check"))?;
        if bytes.is_empty() {
            bail!("evidence file {shown} is empty, give a file that shows the check");
        }
        kinds.push(sniff_kind(&bytes));
        files.push((shown, crate::util::sha256_hex(&bytes)));
    }
    Ok((files, kinds))
}

/// Why a session's edit of the acceptance list does not hold where agents review: it ticks a `user:` step, or drops
/// or rewords one that is open on an item in review. The tick is refused on any kind, a kind change is no way around.
pub fn user_steps_hold(v: &Vault, before: &Note, after: &Note, by_user: bool) -> Option<String> {
    if by_user || !crate::config::agent_review(v, after.project.as_deref()) {
        return None;
    }
    let steps = |n: &Note, met: bool| -> Vec<String> {
        match n.field("acceptance") {
            Some(Value::Sequence(s)) => s.iter().filter_map(yaml_scalar_string).filter(|c| is_user_step(c) && is_met(c) == met).map(|c| criterion_text(&c).to_string()).collect(),
            _ => vec![],
        }
    };
    let had = steps(before, true);
    if let Some(t) = steps(after, true).into_iter().find(|t| !had.contains(t)) {
        let how = if is_item(after) { "on the Review page of `breadcrumb serve` or with `breadcrumb check`".to_string() } else { format!("with `breadcrumb update {}`", after.id) };
        return Some(format!("step '{t}' of {} is the user's, only the user ticks it (review_by = agent), {how} in a terminal of their own", after.id));
    }
    if !is_item(before) || state(before) != "review" {
        return None;
    }
    let open = steps(after, false);
    steps(before, false).into_iter().find(|t| !open.contains(t)).map(|t| format!("{} is in review and its step '{t}' waits for the user (review_by = agent), a session cannot drop or reword it, only the user changes their own steps, with `breadcrumb update {}` in a terminal of their own", after.id, after.id))
}

fn criterion_text(c: &str) -> &str {
    let t = c.trim();
    ["[x]", "[X]", "[ ]"].iter().find_map(|p| t.strip_prefix(p)).unwrap_or(t).trim()
}

/// Adds steps as open criteria. A step already listed stays where it is and opens again, the reviewer has to try it again.
fn add_steps(n: &mut Note, steps: &[String]) -> usize {
    let mut items: Vec<Value> = match n.field("acceptance") {
        Some(Value::Sequence(s)) => s.clone(),
        Some(v) => vec![v.clone()],
        None => vec![],
    };
    let mut changed = 0;
    for step in steps.iter().map(|s| crate::util::one_line(s)).filter(|s| !s.trim().is_empty()) {
        let plain = criterion_text(&step).to_string();
        let same = |v: &Value| yaml_scalar_string(v).is_some_and(|c| criterion_text(&c).eq_ignore_ascii_case(&plain));
        match items.iter().position(same) {
            Some(i) if yaml_scalar_string(&items[i]).is_some_and(|c| is_met(&c)) => {
                items[i] = Value::String(plain);
                changed += 1;
            }
            Some(_) => {}
            None => {
                items.push(Value::String(plain));
                changed += 1;
            }
        }
    }
    if changed > 0 {
        n.set_field("acceptance", Value::Sequence(items));
    }
    changed
}

/// A re-review's steps replace the open ones, ticked ones stay, and with `keep_user` (a session where agents review)
/// so do the open `user:` steps. Returns (open steps dropped, steps added or reopened).
fn replace_open_steps(n: &mut Note, steps: &[String], keep_user: bool) -> (usize, usize) {
    let wanted: Vec<String> = steps.iter().map(|s| criterion_text(&crate::util::one_line(s)).to_ascii_lowercase()).collect();
    let mut dropped = 0;
    if let Some(Value::Sequence(items)) = n.field("acceptance").cloned() {
        let kept: Vec<Value> = items
            .into_iter()
            .filter(|v| match yaml_scalar_string(v) {
                Some(c) if !is_met(&c) && !(keep_user && is_user_step(&c)) && !is_gate_step(&c) && !wanted.contains(&criterion_text(&c).to_ascii_lowercase()) => {
                    dropped += 1;
                    false
                }
                _ => true,
            })
            .collect();
        if dropped > 0 {
            n.set_field("acceptance", Value::Sequence(kept));
        }
    }
    (dropped, add_steps(n, steps))
}

const USER_STEP_PREFIXES: [&str; 3] = ["user:", "[user]", "(user)"];

/// A step only the user can do, like installing software on their machine: its text starts with `user:`, `[user]`
/// or `(user)`.
pub fn is_user_step(c: &str) -> bool {
    user_step_rest(c).is_some()
}

/// A user step's text after its prefix.
pub fn user_step_rest(c: &str) -> Option<&str> {
    let t = criterion_text(c);
    USER_STEP_PREFIXES.iter().find_map(|p| t.get(..p.len()).filter(|h| h.eq_ignore_ascii_case(p)).map(|_| t[p.len()..].trim_start_matches([':', ' ']).trim()))
}

/// Steps written `[user] x` or `(user) x` are stored as `user: x`, the prefix older binaries read, with a note each.
fn user_step_forms(steps: &[String]) -> (Vec<String>, Vec<String>) {
    let mut notes = vec![];
    let out = steps
        .iter()
        .map(|s| {
            let t = criterion_text(s);
            match user_step_rest(t) {
                Some(rest) if !t.get(..5).is_some_and(|h| h.eq_ignore_ascii_case("user:")) => {
                    let as_user = format!("user: {rest}");
                    notes.push(format!("step '{}' is the user's, stored as '{as_user}', agents never tick it", crate::util::one_line(t)));
                    as_user
                }
                _ => s.clone(),
            }
        })
        .collect();
    (out, notes)
}

/// Who ticked each step on a pass, kept as `{step, by, on}` rows so `review` can name them.
const CHECKED_BY_KEY: &str = "checked_by";
const SAME_SESSION_KEY: &str = "same_session";

fn record_checks(n: &mut Note, open_before: &[(usize, String)], by: &str, evidence: Option<&str>, files: &[(String, String)], same_session: bool) {
    let still: Vec<usize> = unmet_numbered(n).into_iter().map(|(i, _)| i).collect();
    let ticked: Vec<String> = open_before.iter().filter(|(i, _)| !still.contains(i)).map(|(_, c)| criterion_text(c).to_string()).collect();
    if ticked.is_empty() {
        return;
    }
    let mut rows: Vec<Value> = match n.field(CHECKED_BY_KEY) {
        Some(Value::Sequence(s)) => s.iter().filter(|r| !checked_row_step(r).is_some_and(|s| ticked.iter().any(|t| t.eq_ignore_ascii_case(&s)))).cloned().collect(),
        _ => vec![],
    };
    let on = crate::util::fmt_date(&now());
    for t in ticked {
        let mut m = serde_yaml::Mapping::new();
        m.insert("step".into(), Value::String(t));
        m.insert("by".into(), Value::String(by.to_string()));
        m.insert("on".into(), Value::String(on.clone()));
        if let Some(e) = evidence {
            m.insert("evidence".into(), Value::String(e.to_string()));
        }
        if same_session {
            m.insert(SAME_SESSION_KEY.into(), Value::Bool(true));
        }
        if !files.is_empty() {
            let fs: Vec<Value> = files
                .iter()
                .map(|(p, h)| {
                    let mut f = serde_yaml::Mapping::new();
                    f.insert("path".into(), Value::String(p.clone()));
                    f.insert("sha256".into(), Value::String(h.clone()));
                    Value::Mapping(f)
                })
                .collect();
            m.insert("files".into(), Value::Sequence(fs));
        }
        rows.push(Value::Mapping(m));
    }
    n.set_field(CHECKED_BY_KEY, Value::Sequence(rows));
}

fn checked_row_step(r: &Value) -> Option<String> {
    r.get("step").and_then(yaml_scalar_string)
}

/// The ticked steps a pass recorded, with their position and who ticked them, in acceptance order.
pub fn checked_steps(n: &Note) -> Vec<CheckedStep> {
    let Some(Value::Sequence(rows)) = n.field(CHECKED_BY_KEY) else { return vec![] };
    let Some(Value::Sequence(items)) = n.field("acceptance") else { return vec![] };
    items
        .iter()
        .enumerate()
        .filter_map(|(i, v)| {
            let c = yaml_scalar_string(v)?;
            if !is_met(&c) {
                return None;
            }
            let step = criterion_text(&c).to_string();
            let row = rows.iter().rev().find(|r| checked_row_step(r).is_some_and(|s| s.eq_ignore_ascii_case(&step)))?;
            let files = match row.get("files") {
                Some(Value::Sequence(fs)) => fs.iter().filter_map(|f| f.get("path").and_then(yaml_scalar_string)).collect(),
                _ => vec![],
            };
            let same_session = row.get(SAME_SESSION_KEY).and_then(Value::as_bool).unwrap_or(false);
            Some(CheckedStep { position: i + 1, step, by: row.get("by").and_then(yaml_scalar_string).unwrap_or_default(), evidence: row.get("evidence").and_then(yaml_scalar_string), files, same_session })
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckedStep {
    pub position: usize,
    pub step: String,
    pub by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Ticked from the Claude Code session that moved the item to review.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub same_session: bool,
}

impl CheckedStep {
    /// `2. Rendered at 4k (by rev1: hud fits, files D:/shots/4k.png)`
    pub fn text(&self) -> String {
        let mut said = vec![];
        if let Some(e) = &self.evidence {
            said.push(crate::util::truncate_chars(&crate::util::one_line(e), 120));
        }
        if !self.files.is_empty() {
            said.push(format!("files {}", self.files.join(" ")));
        }
        let said = if said.is_empty() { String::new() } else { format!(": {}", said.join(", ")) };
        let same = if self.same_session { ", same session as builder" } else { "" };
        format!("{}. {} (by {}{same}{said})", self.position, self.step, self.by)
    }
}

pub const REVIEWER_ROLE: &str = "reviewer";

/// `--by reviewer` names a reviewer subagent of this session, `<session>/reviewer`.
fn reviewer_role(by: &str) -> String {
    let by = by.trim();
    match session_name(None) {
        Some(me) if by.eq_ignore_ascii_case(REVIEWER_ROLE) => format!("{me}/{REVIEWER_ROLE}"),
        _ => by.to_string(),
    }
}

pub fn only_user_steps_open(n: &Note) -> bool {
    let open = unmet_acceptance(n);
    !open.is_empty() && open.iter().all(|c| is_user_step(c))
}

/// The open steps an agent reviewer may not run, with their position.
pub fn open_user_steps(n: &Note) -> Vec<(usize, String)> {
    unmet_numbered(n).into_iter().filter(|(_, c)| is_user_step(c)).map(|(i, c)| (i, criterion_text(&c).to_string())).collect()
}

/// What is left for the reviewer to try: the acceptance criteria not yet marked met.
pub fn review_steps(n: &Note) -> Vec<String> {
    unmet_acceptance(n).iter().map(|c| criterion_text(c).to_string()).collect()
}

/// When agents review, the one who built an item cannot pass or fail it: a builder checking its own work finds what it
/// meant to build. A subagent of the same session counts as another reviewer when it names itself with `by`.
/// Refuses the builder, and a reviewer in the builder's own Claude Code session that ticks a gate step under another
/// name, unless BREADCRUMB_SESSION names it as a different agent. Returns whether the reviewer shares the builder's
/// session, which the pass records.
fn check_reviewer(n: &Note, by: Option<&str>, ticks_gate: Option<usize>) -> Result<bool> {
    let Some(me) = session_name(by) else { return Ok(false) };
    let builder = str_field(n, BUILT_BY_KEY).or_else(|| assignee(n));
    if builder.as_deref().is_some_and(|b| crate::session::same_holder(b, &me)) {
        bail!(
            "{} was built by {me}, and agents review here (review_by = agent), so another session checks it, or a reviewer subagent of this session with `breadcrumb review pass {} --by {me}/reviewer --evidence \"what you ran and saw\"` (MCP by \"reviewer\" and evidence)",
            n.id,
            n.id
        );
    }
    let same_session = crate::session::current().is_some_and(|c| str_field(n, BUILT_SESSION_KEY).as_deref() == Some(c.as_str()));
    let own_agent = std::env::var(SESSION_ENV).ok().map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).is_some_and(|a| builder.as_deref().is_none_or(|b| !crate::session::same_holder(b, &a)));
    if same_session
        && !own_agent
        && let Some(g) = ticks_gate
    {
        bail!(
            "step {g} of {} is a review_gate step and this session moved it to review (built by {}), another --by name in the same session is not another reviewer: a different session ticks it, or a workflow agent run with its own BREADCRUMB_SESSION",
            n.id,
            builder.as_deref().unwrap_or("this session")
        );
    }
    Ok(same_session)
}

/// `hint` says whether to name what review still lacks: on the way in, and later only when a call added some of it.
fn move_warnings(n: &Note, from: &str, to: &str, hint: bool) -> Vec<String> {
    let mut w = vec![];
    if from == "queued" && to == "review" && assignee(n).is_none() {
        w.push(format!("{} went from queued to review and was never claimed, `breadcrumb claim {}` when work starts so nobody else picks it up", n.id, n.id));
    }
    if to != "review" || !hint {
        return w;
    }
    let mut missing = vec![];
    if review_steps(n).is_empty() {
        missing.push(("steps for the reviewer (--step \"what to try\", repeatable)", "steps"));
    }
    if !crate::ship::has_commit_pointer(n) {
        missing.push(("a commit: ref or shipped_in for `breadcrumb ship` (--ref commit:<merge sha>)", "refs"));
    }
    if crate::ship::release_note(n).is_none() && !crate::ship::release_note_waived(n) {
        missing.push(("a release note (--release-note \"one line\", or none when a maker sees no change)", "release_note"));
    }
    if !missing.is_empty() {
        let what: Vec<&str> = missing.iter().map(|m| m.0).collect();
        let mcp: Vec<&str> = missing.iter().map(|m| m.1).collect();
        w.push(format!("{} is in review without {}, `breadcrumb move {} review` with those flags adds them (MCP move {})", n.id, and_list(&what), n.id, and_list(&mcp)));
    }
    w
}

fn and_list(xs: &[&str]) -> String {
    match xs {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewItem {
    pub id: String,
    pub slug: Option<String>,
    pub key: String,
    pub kind: String,
    pub title: String,
    pub project: Option<String>,
    pub priority: String,
    pub created: String,
    pub steps: Vec<String>,
    /// Each step's position in the acceptance list, the number `check` takes.
    pub step_positions: Vec<usize>,
    /// Steps a pass ticked, and who.
    pub checked: Vec<CheckedStep>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pieces: Vec<String>,
    /// Who moved it to review.
    pub built_by: Option<String>,
    /// Where the change is: branch, commit, worktree and run refs.
    pub refs: Vec<String>,
    /// This session built it, so another one checks it.
    pub yours: bool,
}

/// Items waiting for the user's check, priority first, then oldest.
pub fn review_items(v: &Vault, scope: &Scope) -> Result<Vec<ReviewItem>> {
    let (all, ids) = scoped_items(v, scope)?;
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut items: Vec<&Note> = all.iter().filter(|n| ids.contains(n.id.as_str()) && state(n) == "review").collect();
    items.sort_by(|a, b| prio_num(a).cmp(&prio_num(b)).then(a.created.cmp(&b.created)).then(a.id.cmp(&b.id)));
    let me = session_name(None);
    Ok(items
        .iter()
        .map(|n| ReviewItem {
            id: n.id.clone(),
            slug: n.slug(),
            key: key(n),
            kind: n.kind.clone(),
            title: n.title.clone(),
            project: n.project.clone(),
            priority: priority(n),
            created: crate::util::fmt_time(&n.created),
            steps: review_steps(n),
            step_positions: unmet_numbered(n).into_iter().map(|(i, _)| i).collect(),
            checked: checked_steps(n),
            pieces: pieces(n),
            built_by: str_field(n, BUILT_BY_KEY),
            refs: n.refs(),
            yours: me.as_deref().is_some_and(|me| str_field(n, BUILT_BY_KEY).or_else(|| assignee(n)).is_some_and(|b| crate::session::same_holder(&b, me))),
        })
        .collect())
}

pub fn pieces(n: &Note) -> Vec<String> {
    match n.field(PIECES_KEY) {
        Some(Value::Sequence(rows)) => rows.iter().filter_map(yaml_scalar_string).collect(),
        _ => vec![],
    }
}

/// What a green land read records on an item it leaves where it is: the commit as a ref, a history line, and for an
/// entry that lands a piece, that piece under `pieces`. Commits only when `v` auto commits.
pub fn land_mark(v: &Vault, id: &str, commit: &str, line: &str, piece: Option<&str>, by: Option<&str>) -> Result<Note> {
    let _g = v.lock()?;
    let mut n = get_item(v, id)?;
    crate::ops::edit_refs(&mut n, &[format!("commit:{commit}")])?;
    if piece.is_none() && state(&n) == "done" && str_field(&n, "shipped_in").is_none() {
        n.set_field("shipped_in", Value::String(commit.to_string()));
    }
    if let Some(p) = piece {
        let mut rows = match n.field(PIECES_KEY) {
            Some(Value::Sequence(rows)) => rows.clone(),
            _ => vec![],
        };
        rows.push(Value::String(p.to_string()));
        n.set_field(PIECES_KEY, Value::Sequence(rows));
    }
    n.body = append_history(&n.body, &event_line(line, &crate::session::attribute(by)));
    save_with(v, &mut n, "land", vec![])?;
    Ok(n)
}

/// `agents` says whether agents review the items of a project (None for global ones).
pub fn review_text(items: &[ReviewItem], scope_label: &str, agents: impl Fn(Option<&str>) -> bool) -> String {
    if items.is_empty() {
        if scope_label == "all projects" {
            return "nothing in review in any project\n".to_string();
        }
        return format!("nothing in review in {scope_label}, --all shows every project\n");
    }
    let by_agent: Vec<bool> = items.iter().map(|it| agents(it.project.as_deref())).collect();
    let agent_projects: BTreeSet<&str> = items.iter().zip(&by_agent).filter(|(_, a)| **a).map(|(it, _)| it.project.as_deref().unwrap_or("global")).collect();
    let mut s = if by_agent.iter().all(|a| *a) {
        format!(
            "{} in review in {scope_label}, agents review here: a session or subagent that did not build an item runs each step, then `breadcrumb review pass <id> --evidence \"what you ran and saw\"` or `breadcrumb review fail <id> --reason \"...\"`\n",
            items.len()
        )
    } else if agent_projects.is_empty() {
        format!("{} in review in {scope_label}, try each, then `breadcrumb review pass <id>` or `breadcrumb review fail <id> --reason \"...\"`\n", items.len())
    } else {
        format!(
            "{} in review in {scope_label}, agents review the items of {}: a session or subagent that did not build one runs each step, then `breadcrumb review pass <id> --evidence \"what you ran and saw\"`, try the others, then `breadcrumb review pass <id>`, a fail is `breadcrumb review fail <id> --reason \"...\"`\n",
            items.len(),
            agent_projects.into_iter().collect::<Vec<_>>().join(", ")
        )
    };
    let user_steps = items.iter().zip(&by_agent).any(|(it, a)| *a && it.steps.iter().any(|c| is_user_step(c)));
    if user_steps {
        s.push_str("Steps marked [user] are the user's, never run them: your pass ticks the others and leaves the item in review for the user\n");
    }
    for (it, agent) in items.iter().zip(&by_agent) {
        let name = it.slug.as_ref().map(|x| format!("{x} ")).unwrap_or_default();
        let yours = if it.yours && *agent { " (yours, another session checks it)" } else { "" };
        let _ = writeln!(s, "\n{} {name}{} {}{yours}", it.priority, it.id, it.title);
        let mut whence = vec![];
        if let Some(b) = &it.built_by {
            whence.push(format!("built by {b}"));
        }
        if !it.refs.is_empty() {
            whence.push(it.refs.join(" "));
        }
        if !whence.is_empty() {
            let _ = writeln!(s, "  {}", whence.join(", "));
        }
        if it.steps.is_empty() {
            let _ = writeln!(s, "  no steps recorded, `breadcrumb get {}` or ask the agent that built it", it.id);
        }
        for (i, step) in it.steps.iter().enumerate() {
            let at = it.step_positions.get(i).copied().unwrap_or(i + 1);
            let _ = match user_step_rest(step).filter(|_| *agent) {
                Some(rest) => writeln!(s, "  {at}. [user] {rest}"),
                None => writeln!(s, "  {at}. {step}"),
            };
        }
        if !it.checked.is_empty() {
            let done: Vec<String> = it.checked.iter().map(CheckedStep::text).collect();
            let _ = writeln!(s, "  checked: {}", done.join("; "));
        }
        if !it.pieces.is_empty() {
            let _ = writeln!(s, "  pieces landed: {}", it.pieces.join("; "));
        }
    }
    s
}

#[derive(Debug, Clone, Default)]
pub struct ReviewBy {
    pub by: Option<String>,
    pub evidence: Option<String>,
    pub by_user: bool,
    pub evidence_files: Vec<String>,
}

/// The check passed: on to done, with the criteria marked met and the evidence in the body.
pub fn review_pass(v: &Vault, id: &str, r: ReviewBy) -> Result<MoveResult> {
    move_item(v, id, verdict_req(Verdict::Pass, r, None))
}

/// The check failed: back to queued, with the reason in the body and the claim gone so the queue can hand it out.
pub fn review_fail(v: &Vault, id: &str, reason: &str, r: ReviewBy) -> Result<MoveResult> {
    move_item(v, id, verdict_req(Verdict::Fail(reason.to_string()), r, None))
}

/// The move a verdict makes. A pass with `check` naming steps passes only those.
pub fn verdict_req(verdict: Verdict, r: ReviewBy, check: Option<Check>) -> MoveReq {
    let state = if verdict == Verdict::Pass { "done" } else { "queued" };
    MoveReq { state: state.into(), by: r.by, evidence: r.evidence, by_user: r.by_user, verdict: Some(verdict), check, evidence_files: r.evidence_files, ..Default::default() }
}

/// Steps by their acceptance position, as `review` numbers them.
pub fn check_text(n: &Note, ticked: &[usize]) -> String {
    let unmet = unmet_numbered(n);
    let mut s = match ticked {
        [] if n.field("acceptance").is_none() => return format!("{}: has no acceptance criteria, nothing to tick", n.id),
        [] => format!("{}: nothing to tick", n.id),
        [one] => format!("{}: ticked step {one}", n.id),
        _ => format!("{}: ticked steps {}", n.id, ticked.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")),
    };
    if unmet.is_empty() {
        s.push_str(", all acceptance criteria met");
    } else {
        let _ = write!(s, ", still open: {}", unmet.iter().map(|(i, c)| format!("{i}. {c}")).collect::<Vec<_>>().join("; "));
    }
    s
}

pub fn unmet_acceptance(n: &Note) -> Vec<String> {
    match n.field("acceptance") {
        Some(Value::Sequence(s)) => s
            .iter()
            .filter_map(yaml_scalar_string)
            .filter(|c| !is_met(c))
            .collect(),
        _ => vec![],
    }
}

pub fn move_item(v: &Vault, id: &str, mut req: MoveReq) -> Result<MoveResult> {
    if req.verdict.is_some() {
        req.by = req.by.map(|b| reviewer_role(&b));
    }
    let (steps, mut notes) = user_step_forms(&req.steps);
    req.steps = steps;
    let to = check_state(&req.state)?;
    if !req.steps.is_empty() && to != "review" {
        bail!("steps are for moving to review, not {to}");
    }
    if matches!(&req.verdict, Some(Verdict::Fail(r)) if r.trim().is_empty()) {
        bail!("a failed review needs a reason");
    }
    let resolution = req.resolution.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let _g = v.lock()?;
    let mut n = get_item(v, id)?;
    let from = state(&n);
    if req.verdict.is_some() && from != "review" {
        bail!("{} is {from}, not in review", n.id);
    }
    if req.verdict.is_none()
        && (to == "done" || to == "shipped")
        && let Some(why) = close_hold(v, &n, req.by_user)
    {
        bail!("{why}");
    }
    let evidence = req.evidence.as_deref().map(str::trim).filter(|e| !e.is_empty()).map(crate::util::normalize_newlines);
    let agent_mode = crate::config::agent_review(v, n.project.as_deref());
    let keep_user = agent_mode && !req.by_user;
    let agents = req.verdict.is_some() && agent_mode;
    if agents && !req.by_user && named_user(req.by.as_deref()) {
        bail!("only the user reviews as user, on the Review page of `breadcrumb serve` or in a terminal of their own (no CLAUDE_CODE_SESSION_ID or BREADCRUMB_SESSION set), a session gives its own name with --by (MCP by) and its evidence");
    }
    let agent_check = agents && !req.by_user;
    let ticks_gate = match &req.check {
        Some(Check::Some(ix)) if req.verdict == Some(Verdict::Pass) => open_gate_steps(&n).into_iter().map(|(g, _)| g).find(|g| ix.contains(g)),
        _ => None,
    };
    let mut same_session = false;
    if agent_check {
        same_session = check_reviewer(&n, req.by.as_deref(), ticks_gate)?;
        if req.verdict == Some(Verdict::Pass) && evidence.is_none() {
            bail!("agents review here (review_by = agent), a pass needs evidence: `breadcrumb review pass {} --by <name> --evidence \"what you ran and what you saw\"` (MCP move with verdict pass, by and evidence)", n.id);
        }
    }
    let (files, kinds) = evidence_files(&req.evidence_files)?;
    let open_gates = if req.by_user { vec![] } else { open_gate_steps(&n) };
    if req.verdict == Some(Verdict::Pass)
        && let Some((at, step)) = open_gates.first()
    {
        match &req.check {
            Some(Check::Some(ix)) => {
                if let Some((g, s)) = open_gates.iter().find(|(g, _)| ix.contains(g)).filter(|_| files.is_empty()) {
                    bail!("step {g} of {} is a review_gate step ({s}) and needs an evidence file, {}", n.id, gate_how(&n.id, *g, s));
                }
                for (g, s) in open_gates.iter().filter(|(g, _)| ix.contains(g)) {
                    let Some(want) = gate_kind(s) else { continue };
                    if !kinds.contains(&Some(want)) {
                        let got: Vec<String> = files.iter().zip(&kinds).map(|((p, _), k)| format!("{p} is {}", k.map_or("none of image, video, text or pdf".to_string(), |k| k.to_string()))).collect();
                        bail!("step {g} of {} asks for {want} evidence ({s}), {}, {}", n.id, got.join(", "), gate_how(&n.id, *g, s));
                    }
                }
            }
            _ => bail!("gate step {at} of {} not ticked ({step}), {}, then pass the rest", n.id, gate_how(&n.id, *at, step)),
        }
    }
    if to == "rejected" && resolution.is_none() && (from != "rejected" || str_field(&n, "resolution").is_none()) {
        bail!("moving to rejected requires a resolution explaining why");
    }
    let unchanged = |key: &str, want: &Option<String>| want.as_ref().is_none_or(|w| str_field(&n, key).as_deref() == Some(w.as_str()));
    let shipped_in = req.shipped_in.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let release_note = req.release_note.as_deref().map(crate::util::one_line).filter(|s| !s.trim().is_empty());
    let release_note_given = release_note.is_some();
    let partial_left: Vec<usize> = match (&req.verdict, &req.check) {
        (Some(Verdict::Pass), Some(Check::Some(ix))) => unmet_numbered(&n).into_iter().filter(|(i, c)| !ix.contains(i) && !(keep_user && is_user_step(c))).map(|(i, _)| i).collect(),
        _ => vec![],
    };
    let waiting_for_user = if agent_check && req.verdict == Some(Verdict::Pass) && partial_left.is_empty() { open_user_steps(&n) } else { vec![] };
    let to = if waiting_for_user.is_empty() && partial_left.is_empty() { to } else { "review".to_string() };
    if req.check == Some(Check::All) && !matches!(n.field("acceptance"), Some(Value::Sequence(s)) if !s.is_empty()) {
        notes.push(format!("{} has no acceptance criteria, check all passed with nothing to tick", n.id));
    }
    let open_before = unmet_numbered(&n);
    let note = req.note.as_deref().map(|t| crate::session::strip_own_stamp(&crate::util::normalize_newlines(t))).filter(|t| !t.trim().is_empty());
    let same = from == to && note.is_none() && req.verdict.is_none() && unchanged("resolution", &resolution) && unchanged("shipped_in", &shipped_in) && unchanged(RELEASE_NOTE_KEY, &release_note);
    let ticked = match &req.check {
        Some(c) => apply_check(&mut n, c, keep_user, !req.by_user && !(req.verdict == Some(Verdict::Pass) && !files.is_empty()))?,
        None => 0,
    };
    let mut kept_for_user = if keep_user && waiting_for_user.is_empty() && req.check == Some(Check::All) { open_user_steps(&n) } else { vec![] };
    let rereview = from == "review" && to == "review" && !req.steps.is_empty() && req.verdict.is_none();
    let (replaced, added) = if rereview { replace_open_steps(&mut n, &req.steps, keep_user) } else { (0, add_steps(&mut n, &req.steps)) };
    let gated = if to == "review" && req.verdict.is_none() { gate_steps(v, &n) } else { vec![] };
    let added = added + add_gate_steps(&mut n, &gated);
    if added > 0 && !gated.is_empty() {
        notes.push(format!("{} touches review_gate paths, gate steps a pass must name with an evidence file: {}", n.id, gated.join("; ")));
    }
    if rereview && keep_user && kept_for_user.is_empty() {
        let named: Vec<String> = req.steps.iter().map(|s| criterion_text(&crate::util::one_line(s)).to_ascii_lowercase()).collect();
        kept_for_user = open_user_steps(&n).into_iter().filter(|(_, c)| !named.contains(&c.to_ascii_lowercase())).collect();
    }
    let mut ref_edits = req.refs.clone();
    if let Some(sha) = shipped_in.as_deref().filter(|s| (to == "done" || to == "shipped") && is_sha(s)) {
        ref_edits.push(format!("commit:{sha}"));
    }
    let refs_before = n.refs();
    crate::ops::edit_refs(&mut n, &ref_edits)?;
    if same && ticked == 0 && added == 0 && replaced == 0 && n.refs() == refs_before {
        let unmet = if to == "done" || to == "shipped" { unmet_acceptance(&n) } else { vec![] };
        let mut warnings = notes;
        warnings.extend(move_warnings(&n, &from, &to, false));
        return Ok(MoveResult { note: n, from, to, unmet, changed: false, warnings, replaced, waiting_for_user, kept_for_user, touched: vec![] });
    }
    match &req.verdict {
        Some(Verdict::Pass) if !partial_left.is_empty() => {
            let still: Vec<usize> = unmet_numbered(&n).into_iter().map(|(i, _)| i).collect();
            let at: Vec<String> = open_before.iter().map(|(i, _)| *i).filter(|i| !still.contains(i)).map(|i| i.to_string()).collect();
            let who = crate::session::attribute(req.by.as_deref());
            let date = crate::util::fmt_date(&now());
            let shown: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
            let with_files = if shown.is_empty() { String::new() } else { format!(" (files: {})", shown.join(" ")) };
            let said = evidence.as_deref().map(|e| format!(": {e}{with_files}")).unwrap_or(with_files);
            n.body = insert_before_history(&n.body, &format!("{date} {who}:\nreview passed steps {}{said}", at.join(", ")));
            n.body = append_history(&n.body, &event_line(&format!("steps {} passed, the others wait", at.join(", ")), &actor(req.by.as_deref())));
        }
        Some(Verdict::Pass) if !waiting_for_user.is_empty() => {
            let agent_steps: Vec<usize> = unmet_numbered(&n).into_iter().filter(|(_, c)| !is_user_step(c)).map(|(i, _)| i).collect();
            if !agent_steps.is_empty() {
                apply_check(&mut n, &Check::Some(agent_steps), false, false)?;
            }
            let who = crate::session::attribute(req.by.as_deref());
            let date = crate::util::fmt_date(&now());
            n.body = insert_before_history(&n.body, &format!("{date} {who}:\nagent steps passed: {}", evidence.as_deref().unwrap_or_default()));
            n.body = append_history(&n.body, &event_line("agent steps passed, waiting for the user", &actor(req.by.as_deref())));
        }
        Some(Verdict::Pass) => {
            if n.field("acceptance").is_some() {
                apply_check(&mut n, &Check::All, false, false)?;
            }
            if let Some(e) = &evidence {
                let who = crate::session::attribute(req.by.as_deref());
                let date = crate::util::fmt_date(&now());
                n.body = insert_before_history(&n.body, &format!("{date} {who}:\nreview passed: {e}"));
            }
        }
        Some(Verdict::Fail(reason)) => {
            let who = crate::session::attribute(req.by.as_deref());
            let date = crate::util::fmt_date(&now());
            let ran = evidence.as_deref().map(|e| format!("\nchecked: {e}")).unwrap_or_default();
            n.body = insert_before_history(&n.body, &format!("{date} {who}:\nreview failed: {}{ran}", crate::util::normalize_newlines(reason.trim())));
            clear_claim(&mut n);
        }
        _ => {}
    }
    if req.verdict == Some(Verdict::Pass) {
        let by = if req.by_user && req.by.is_none() { DEFAULT_ACTOR.to_string() } else { session_name(req.by.as_deref()).unwrap_or_else(|| DEFAULT_ACTOR.to_string()) };
        record_checks(&mut n, &open_before, &by, evidence.as_deref(), &files, same_session);
    }
    if let Some(t) = &note {
        n.body = insert_before_history(&n.body, &format!("{}\n{t}", crate::session::append_head()));
    }
    let unpushed = if to == "review" && from != "review" { crate::land::unpushed(v, &n) } else { vec![] };
    if to == "review" && from != "review" {
        let mover = || session_name(req.by.as_deref()).map(|me| crate::land::builder_for_reader(v, &n, &me).unwrap_or(me));
        match req.built_by.clone().or_else(mover).filter(|b| !b.trim().is_empty()) {
            Some(b) => {
                n.set_field(BUILT_BY_KEY, Value::String(b));
            }
            None => {
                n.unset_field(BUILT_BY_KEY);
            }
        }
        match crate::session::current().filter(|_| req.built_by.is_none()) {
            Some(s) => n.set_field(BUILT_SESSION_KEY, Value::String(s)),
            None => {
                n.unset_field(BUILT_SESSION_KEY);
            }
        }
    }
    n.set_field("state", Value::String(to.clone()));
    if let Some(r) = &resolution {
        n.set_field("resolution", Value::String(r.clone()));
    }
    if let Some(s) = shipped_in {
        n.set_field("shipped_in", Value::String(s));
    }
    if let Some(s) = release_note {
        n.set_field(RELEASE_NOTE_KEY, Value::String(s));
    }
    if to == "queued" && from != "queued" {
        let all = v.load_notes();
        n.set_field("rank", Value::Number(end_rank(&all, &n.project, &n.id).into()));
    }
    let unmet = if to == "done" || to == "shipped" { unmet_acceptance(&n) } else { vec![] };
    record_state_change(&mut n, &from, &to, req.by.as_deref());
    if from != to && crate::question::acts_on_answers(&to) {
        crate::question::ack_in(&mut n, &actor(req.by.as_deref()));
    }
    if to == "queued" {
        let keep = crate::note::normalize_refs(&req.refs.iter().filter(|r| !r.trim().starts_with('-')).map(|r| r.trim().trim_start_matches('+').to_string()).collect::<Vec<_>>())?;
        end_build_refs(&mut n, &from, &keep, req.by.as_deref());
    }
    // Notes with `expires: until:<this item>` stop holding now.
    let mut waiting = if is_closed(&to) { crate::lifecycle::waiting_for(&v.load_notes(), &n.id) } else { vec![] };
    waiting.iter_mut().for_each(crate::lifecycle::mark);
    let mut touched: Vec<PathBuf> = waiting.iter().filter_map(|w| w.path.clone()).collect();
    save_with(v, &mut n, "move", waiting)?;
    touched.extend(n.path.clone());
    let hint = from != "review" || added > 0 || replaced > 0 || n.refs() != refs_before || release_note_given;
    let mut warnings = notes;
    if waiting_for_user.is_empty() {
        warnings.extend(move_warnings(&n, &from, &to, hint));
    }
    if !unpushed.is_empty() {
        let (s, them) = if unpushed.len() > 1 { ("ies", "them") } else { ("y", "it") };
        let first = unpushed[0].split(' ').next().unwrap_or_default();
        warnings.push(format!(
            "{} has land entr{s} {} not pushed yet, the green read of {them} moves it to review with its commit, `crumb land show {first}` shows what is due",
            n.id,
            unpushed.join(", ")
        ));
    }
    Ok(MoveResult { note: n, from, to, unmet, changed: true, warnings, replaced, waiting_for_user, kept_for_user, touched })
}

/// Moves each item on its own, a failure does not stop the rest, and commits what moved as one vault commit.
pub fn move_items(v: &Vault, ids: &[String], req: &MoveReq) -> Result<Vec<(String, Result<MoveResult>)>> {
    move_each(v, &ids.iter().map(|id| (id.clone(), req.clone())).collect::<Vec<_>>())
}

/// Like `move_items` with a request per item, all to one state, in one vault commit.
pub fn move_each(v: &Vault, reqs: &[(String, MoveReq)]) -> Result<Vec<(String, Result<MoveResult>)>> {
    let Some((_, first)) = reqs.first() else { return Ok(vec![]) };
    let to = check_state(&first.state)?;
    let mut quiet = v.clone();
    quiet.config.auto_commit = false;
    let out: Vec<(String, Result<MoveResult>)> = reqs.iter().map(|(id, req)| (id.clone(), move_item(&quiet, id, req.clone()))).collect();
    let touched: Vec<PathBuf> = out.iter().filter_map(|(_, r)| r.as_ref().ok()).flat_map(|r| r.touched.clone()).collect();
    let moved = out.iter().filter(|(_, r)| r.as_ref().is_ok_and(|r| r.changed)).count();
    if moved > 0 {
        let _g = v.lock()?;
        let msg = if reqs.iter().all(|(_, r)| r.state == first.state) { format!("breadcrumb: move {moved} items to {to}") } else { format!("breadcrumb: move {moved} items") };
        v.commit(&touched, &msg)?;
    }
    Ok(out)
}

/// Why `ship` leaves a matched item where it is. A commit ref alone says nothing: a failed review goes back to queued
/// with its ref, an idea's text can name a commit and another session can hold the item.
pub fn ship_blocker(n: &Note, idx: &Index) -> Option<String> {
    let st = state(n);
    if !matches!(st.as_str(), "review" | "done") {
        return Some(match assignee(n) {
            Some(_) if !claim_stale(n) => format!("not in review or done, held by {}", holder_name(n).unwrap_or_default()),
            _ => "not in review or done".to_string(),
        });
    }
    if crate::question::locked(n) {
        return Some("has an open question".to_string());
    }
    let open = idx.children(&n.id).iter().filter(|c| !is_closed(&state(c))).count();
    (n.kind == "epic" && open > 0).then(|| format!("epic with {open} open children"))
}

/// Moves items to shipped in one vault commit and returns the ones it moved. One that stopped qualifying by now stays
/// as it is.
pub fn ship_items(v: &Vault, ids: &[String], shipped_in: Option<&str>, by: Option<&str>, by_user: bool) -> Result<Vec<Note>> {
    let shipped_in = shipped_in.map(str::trim).filter(|s| !s.is_empty());
    let _g = v.lock()?;
    let all = v.load_notes();
    let idx = Index::new(&all);
    let mut items = vec![];
    for id in ids {
        let mut n = get_item(v, id)?;
        let from = state(&n);
        if ship_blocker(&n, &idx).is_some() || close_hold(v, &n, by_user).is_some() {
            continue;
        }
        n.set_field("state", Value::String("shipped".into()));
        if let Some(s) = shipped_in {
            n.set_field("shipped_in", Value::String(s.to_string()));
            if is_sha(s) {
                crate::ops::edit_refs(&mut n, &[format!("commit:{s}")])?;
            }
        }
        record_state_change(&mut n, &from, "shipped", by);
        v.require_kind(&n.kind)?.validate(&mut n.extra)?;
        items.push(n);
    }
    if items.is_empty() {
        return Ok(items);
    }
    // Notes with `expires: until:<item>` stop holding now, one may wait for several items or be shipped itself.
    let mut waiting: HashMap<String, Note> = HashMap::new();
    for n in &items {
        waiting.extend(crate::lifecycle::waiting_for(&all, &n.id).into_iter().map(|w| (w.id.clone(), w)));
    }
    let mut paths = vec![];
    for n in &mut items {
        if waiting.remove(&n.id).is_some() {
            crate::lifecycle::mark(n);
        }
        crate::session::stamp_write(n);
        n.updated = now();
        paths.push(v.write_note(n)?);
    }
    for w in waiting.values_mut() {
        crate::lifecycle::mark(w);
        paths.push(v.write_note(w)?);
    }
    v.commit(&paths, &format!("breadcrumb: ship {} items", items.len()))?;
    Ok(items)
}

fn is_sha(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn move_text(r: &MoveResult) -> String {
    let name = r.note.handle();
    if let Some(w) = user_wait_text(r) {
        return w;
    }
    let mut s = if r.changed {
        format!("{name} {}: {} -> {}\n", r.note.title, r.from, r.to)
    } else {
        format!("{name} {}: already in {}\n", r.note.title, r.to)
    };
    if r.replaced > 0 {
        let _ = writeln!(s, "replaced {} open step{} with the ones given, ticked ones stay", r.replaced, if r.replaced == 1 { "" } else { "s" });
    }
    let rereview = r.from == "review" && r.to == "review";
    s.push_str(&kept_text(if rereview { "kept the user's open steps, a session cannot drop them" } else { "left open for the user" }, &r.note.id, &r.kept_for_user));
    if !r.unmet.is_empty() {
        let open = unmet_numbered(&r.note);
        let mine: Vec<String> = open.iter().filter(|(_, c)| !is_user_step(c)).map(|(i, _)| i.to_string()).collect();
        let hint = if mine.is_empty() {
            "only the user ticks these user: steps".to_string()
        } else if mine.len() == open.len() {
            check_hint(&r.note.id)
        } else {
            format!("tick yours with `breadcrumb check {} {}` or move check, the user: steps only the user ticks", r.note.id, mine.join(","))
        };
        let _ = writeln!(s, "warning: {} acceptance criteria not marked met ([x]), {hint}:", r.unmet.len());
        for (i, c) in unmet_numbered(&r.note) {
            let _ = writeln!(s, "  {i}. {c}");
        }
    }
    for w in &r.warnings {
        let _ = writeln!(s, "warning: {w}");
    }
    s
}

/// An agent's pass that left the item in review for the user's steps.
pub fn user_wait_text(r: &MoveResult) -> Option<String> {
    if r.waiting_for_user.is_empty() {
        return None;
    }
    let steps: Vec<String> = r.waiting_for_user.iter().map(|(i, c)| format!("{i}. {c}")).collect();
    Some(format!(
        "{} {}: the agent steps passed, it stays in review for the user's steps: {}\nonly the user passes it now, on the Review page of `breadcrumb serve` or with `breadcrumb review pass {} --by user` in a terminal of their own, a session's `--by user` is refused\n",
        r.note.handle(),
        r.note.title,
        steps.join("; "),
        r.note.id
    ))
}

pub fn batch_failed_text(failed: usize, total: usize) -> String {
    if failed == total { format!("all {total} moves failed") } else { format!("{failed} of {total} moves failed, the others are done") }
}

pub fn check_hint(id: &str) -> String {
    format!("tick them with `breadcrumb check {id} [all|2,3]` or move check")
}

/// Unmet criteria with their 1 based position, as `check` expects it.
pub fn unmet_numbered(n: &Note) -> Vec<(usize, String)> {
    match n.field("acceptance") {
        Some(Value::Sequence(s)) => s.iter().enumerate().filter_map(|(i, v)| yaml_scalar_string(v).filter(|c| !is_met(c)).map(|c| (i + 1, c))).collect(),
        _ => vec![],
    }
}

pub fn promote(v: &Vault, id: &str, to: &str, by: Option<&str>) -> Result<Note> {
    let to = to.trim().to_ascii_lowercase();
    if !["feature", "epic", "task", "bug"].contains(&to.as_str()) {
        if STATES.contains(&to.as_str()) {
            bail!("{to} is a state, not a kind, promote takes feature, epic, task or bug and puts an idea in backlog, `breadcrumb move {id} {to}` sets the state");
        }
        bail!("promote target must be feature, epic, task or bug");
    }
    let _g = v.lock()?;
    let mut n = v.get(id)?;
    v.require_kind(&to)?;
    let from_kind = n.kind.clone();
    let from_state = state(&n);
    n.kind = to.clone();
    if from_kind != to {
        n.body = append_history(&n.body, &history_line("kind", &from_kind, &to, &actor(by)));
    }
    if from_state == "idea" {
        n.set_field("state", Value::String("backlog".into()));
        record_state_change(&mut n, "idea", "backlog", by);
    }
    save(v, &mut n, "promote")?;
    Ok(n)
}

fn tree_lines(idx: &Index, n: &Note, depth: usize, seen: &mut HashSet<String>, out: &mut String) {
    let item = BoardItem::from_note(n, idx);
    let blocked = if item.blocked { "  [blocked]" } else { "" };
    let _ = writeln!(out, "{}- {} {} [{}] {}{}", "  ".repeat(depth), n.handle(), item.kind, state_label(n), item.title, blocked);
    if !seen.insert(n.id.clone()) {
        let _ = writeln!(out, "{}  (cycle)", "  ".repeat(depth));
        return;
    }
    for c in idx.children(&n.id) {
        if seen.contains(&c.id) {
            let _ = writeln!(out, "{}- {} (cycle)", "  ".repeat(depth + 1), c.id);
            continue;
        }
        tree_lines(idx, c, depth + 1, seen, out);
    }
}

/// `position` on a move: where in the queue, only for state queued.
pub fn queue_position(state: &str, position: Option<&str>) -> Result<Option<QueuePos>> {
    let queued = state.trim().eq_ignore_ascii_case("queued");
    Ok(match (position, queued) {
        (Some(p), true) if p.eq_ignore_ascii_case("top") => Some(QueuePos::Top),
        (Some(p), true) if p.eq_ignore_ascii_case("end") => Some(QueuePos::End),
        (Some(p), true) => Some(QueuePos::After(p.to_string())),
        (Some(_), false) => bail!("position only applies to state queued"),
        (None, _) => None,
    })
}

pub fn tree(v: &Vault, id: &str) -> Result<String> {
    let root = get_item(v, id)?;
    let all = v.load_notes();
    let idx = Index::new(&all);
    let mut out = String::new();
    let mut chain = vec![];
    let mut cur = tree_parent(&root);
    let mut guard = HashSet::from([root.id.clone()]);
    while let Some(p) = cur {
        if !guard.insert(p.clone()) {
            break;
        }
        match idx.by_id.get(p.as_str()) {
            Some(pn) => {
                chain.push(format!("{} {} [{}] {}", pn.handle(), pn.kind, state_label(pn), pn.title));
                cur = tree_parent(pn);
            }
            None => {
                chain.push(format!("{p} (missing)"));
                break;
            }
        }
    }
    if !chain.is_empty() {
        chain.reverse();
        let _ = writeln!(out, "parents: {}", chain.join(" > "));
    }
    let mut seen = HashSet::new();
    tree_lines(&idx, &root, 0, &mut seen, &mut out);
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct DepEntry {
    pub id: String,
    pub depth: usize,
    pub title: String,
    pub state: String,
    pub missing: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Deps {
    pub id: String,
    pub blocks: Vec<DepEntry>,
    pub blocked_by: Vec<DepEntry>,
    pub blocked: bool,
}

fn walk(idx: &Index, start: &Note, forward: bool) -> Vec<DepEntry> {
    let mut seen = HashSet::from([start.id.clone()]);
    let mut q = VecDeque::from([(start.id.clone(), 0usize)]);
    let mut out = vec![];
    while let Some((id, depth)) = q.pop_front() {
        let Some(n) = idx.by_id.get(id.as_str()) else { continue };
        let next = if forward { idx.blocks(n) } else { idx.blocked_by(n) };
        for nid in next {
            if !seen.insert(nid.clone()) {
                continue;
            }
            match idx.by_id.get(nid.as_str()) {
                Some(m) => {
                    out.push(DepEntry { id: nid.clone(), depth: depth + 1, title: m.title.clone(), state: state_label(m), missing: false });
                    q.push_back((nid, depth + 1));
                }
                None => out.push(DepEntry { id: nid, depth: depth + 1, title: String::new(), state: String::new(), missing: true }),
            }
        }
    }
    out
}

/// Transitive blockers and dependents, cycle safe through a visited set.
pub fn deps(v: &Vault, id: &str) -> Result<Deps> {
    let n = get_item(v, id)?;
    let all = v.load_notes();
    let idx = Index::new(&all);
    Ok(Deps { id: n.id.clone(), blocks: walk(&idx, &n, true), blocked_by: walk(&idx, &n, false), blocked: idx.is_blocked(&n) })
}

pub fn deps_text(d: &Deps, title: &str) -> String {
    let mut s = format!("{} {}{}\n", d.id, title, if d.blocked { "  [blocked]" } else { "" });
    let section = |s: &mut String, name: &str, list: &[DepEntry]| {
        let _ = writeln!(s, "\n{name}:");
        if list.is_empty() {
            let _ = writeln!(s, "  (none)");
        }
        for e in list {
            if e.missing {
                let _ = writeln!(s, "{}- {} (missing note)", "  ".repeat(e.depth), e.id);
            } else {
                let _ = writeln!(s, "{}- {} [{}] {}", "  ".repeat(e.depth), e.id, e.state, e.title);
            }
        }
    };
    section(&mut s, "blocked by", &d.blocked_by);
    section(&mut s, "blocks", &d.blocks);
    s
}

/// Items the context digest lists in its backlog section.
pub fn in_digest(n: &Note) -> bool {
    is_item(n) && matches!(state(n).as_str(), "in-progress" | "queued")
}

const CONTEXT_QUEUED: usize = 5;
const CONTEXT_REVIEW: usize = 5;

fn listed_queued(n: &Note) -> bool {
    state(n) == "queued" && !crate::question::locked(n) && being_built(n).is_none()
}

/// A board section's rows, at most `cap`, then its fold line `+N more <what>, `<cmd>``, written even for 0 so the
/// digest can fold the rows it cuts into it (`+0` lines never show).
fn board_rows(s: &mut String, rows: &[String], cap: usize, what: &str, cmd: &str) {
    for r in rows.iter().take(cap) {
        let _ = writeln!(s, "{r}");
    }
    let _ = writeln!(s, "+{} more {what}, `{cmd}`", rows.len().saturating_sub(cap));
}

/// `merged` holds the branches git says are merged, see `git::merged_branches`.
pub fn context_section(scope_notes: &[Note], all: &[Note], merged: &std::collections::HashSet<String>) -> String {
    let items: Vec<&Note> = scope_notes.iter().filter(|n| is_item(n)).collect();
    if items.is_empty() {
        return String::new();
    }
    let idx = Index::new(all);
    let on_branch = items.iter().filter(|n| done_on_unmerged_branch(n, merged)).count();
    let counts: Vec<String> = STATES
        .iter()
        .map(|st| (st, items.iter().filter(|n| state(n) == *st).count()))
        .filter(|(_, c)| *c > 0)
        .map(|(st, c)| if *st == "done" && on_branch > 0 { format!("{st} {c} ({on_branch} on a branch, not merged)") } else { format!("{st} {c}") })
        .collect();
    let mut built: Vec<&Note> = items.iter().copied().filter(|n| being_built(n).is_some() && !crate::question::locked(n)).collect();
    sort_items(&mut built);
    let mut s = format!("Backlog: {}\n", counts.join(", "));
    let mut wip: Vec<&Note> = items.iter().copied().filter(|n| state(n) == "in-progress").collect();
    // Live work first, stale claims of a busy project would otherwise hide it behind higher priorities.
    wip.sort_by(|a, b| last_activity(b).cmp(&last_activity(a)).then(a.id.cmp(&b.id)));
    let short = |n: &Note| BoardItem::from_note(n, &idx).short();
    if !wip.is_empty() {
        s.push_str("In progress:\n");
        board_rows(&mut s, &wip.iter().map(|n| short(n)).collect::<Vec<_>>(), usize::MAX, "in progress", "breadcrumb board --state in-progress");
    }
    let mut review: Vec<&Note> = items.iter().copied().filter(|n| state(n) == "review").collect();
    if !review.is_empty() {
        sort_items(&mut review);
        s.push_str("In review:\n");
        let rows: Vec<String> = review.iter().map(|n| format!("{}{}", short(n), str_field(n, BUILT_BY_KEY).map(|b| format!(", built by {b}")).unwrap_or_default())).collect();
        board_rows(&mut s, &rows, CONTEXT_REVIEW, "in review", "breadcrumb review");
    }
    if !built.is_empty() {
        s.push_str("Being built (stored as queued):\n");
        board_rows(&mut s, &built.iter().map(|n| short(n)).collect::<Vec<_>>(), usize::MAX, "being built", "breadcrumb board --state being-built");
    }
    let mut queued: Vec<&Note> = items.iter().copied().filter(|n| listed_queued(n)).collect();
    sort_items(&mut queued);
    if !queued.is_empty() {
        s.push_str("Queued (next takes the first unblocked):\n");
        board_rows(&mut s, &queued.iter().map(|n| short(n)).collect::<Vec<_>>(), CONTEXT_QUEUED, "queued", "breadcrumb backlog");
    }
    s.push_str(&crate::question::digest_lines(&items));
    s
}

const PROGRESS_CHARS: usize = 110;

/// `by agent-L: payments_new load died at row 2.1M ...`, the newest paragraph appended to the item, cut short.
pub fn last_progress(n: &Note) -> Option<String> {
    let (body, _) = split_history(&n.body);
    let (_, updates) = crate::digest::handoff_updates(&body);
    let last = updates.last()?;
    let mut lines = last.lines();
    let stamp = lines.next()?.trim().trim_end_matches(':');
    let who = stamp.get(10..).map(str::trim).filter(|w| !w.is_empty());
    let text = crate::util::one_line(&lines.collect::<Vec<_>>().join(" "));
    if text.trim().is_empty() {
        return None;
    }
    let cut: String = text.chars().take(PROGRESS_CHARS).collect();
    let cut = if cut.chars().count() < text.chars().count() { format!("{}...", cut.trim_end()) } else { cut };
    Some(match who {
        Some(w) => format!("by {}: {cut}", w.split_whitespace().next().unwrap_or(w)),
        None => format!("note: {cut}"),
    })
}

pub fn item_summary(n: &Note) -> String {
    let mut s = format!("{} {} [{}] {} {}", n.handle(), n.kind, state(n), priority(n), n.title);
    if let Some(a) = assignee(n) {
        let _ = write!(s, " @{a}");
    }
    if let Some(r) = n.field("resolution") {
        let _ = write!(s, " (resolution: {})", yaml_display(r));
    }
    s
}
