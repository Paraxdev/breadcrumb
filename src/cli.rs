use crate::backlog::{self, BoardFilter, MoveReq, QueuePos};
use crate::export;
use crate::format;
use crate::importer;
use crate::note::Note;
use crate::question;
use crate::kind::{self, KindDef};
use crate::ops::{self, AddReq, Filter, Scope, ScopeSel, SortKey, UpdateReq};
use crate::util::{path_str, read_body_arg};
use crate::vault::{Vault, resolve_vault_path};
use crate::workflow;
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value as Json, json};
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(name = "breadcrumb", version, about = "Local-first, git-backed knowledge vault for AI coding agents")]
pub struct Cli {
    /// Vault directory (default: $BREADCRUMB_HOME or ~/breadcrumb)
    #[arg(long, global = true, value_name = "PATH")]
    pub vault: Option<PathBuf>,
    /// Machine readable JSON output
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ScopeArgs {
    /// Project slug, all or global (default: detected from the current directory)
    #[arg(long, short = 'p')]
    pub project: Option<String>,
    /// Only global notes
    #[arg(long, conflicts_with_all = ["project", "all"])]
    pub global: bool,
    /// Every project and global, wins over --project
    #[arg(long)]
    pub all: bool,
}

impl ScopeArgs {
    /// The MCP `project` takes all and global as words, so `-p` does too.
    fn sel(&self) -> ScopeSel {
        let p = self.project.as_deref().map(str::trim);
        let all = self.all || p.is_some_and(|p| p.eq_ignore_ascii_case("all"));
        let global = !all && (self.global || p.is_some_and(|p| p.eq_ignore_ascii_case("global")));
        ScopeSel { project: self.project.clone().filter(|_| !all && !global), global, all }
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct IgnoredProject {
    /// Accepted and ignored, an id or slug names one note in the whole vault
    #[arg(long = "project", short = 'p', hide = true, value_name = "SLUG")]
    pub ignored_project: Option<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct FilterArgs {
    /// Only this kind
    #[arg(long, short = 'k')]
    pub kind: Option<String>,
    /// Require this tag (repeatable)
    #[arg(long = "tag", alias = "tags")]
    pub tags: Vec<String>,
    /// active, archived or all
    #[arg(long, default_value = "active")]
    pub status: String,
    /// Field filter key=value or key!=value (repeatable)
    #[arg(long = "where", value_name = "K=V")]
    pub wheres: Vec<String>,
    /// Only pinned notes
    #[arg(long)]
    pub pinned: bool,
    /// Most notes to return
    #[arg(long, short = 'n')]
    pub limit: Option<usize>,
    /// updated, created or title
    #[arg(long, default_value = "updated")]
    pub sort: String,
    /// Has this ref, type:value or just the value (repeatable)
    #[arg(long = "ref", alias = "refs", value_name = "REF")]
    pub refs: Vec<String>,
    /// Written since a date, an RFC3339 time or 2h, 3d, 30m ago, appends and moves count
    #[arg(long, value_name = "WHEN")]
    pub since: Option<String>,
    /// Hide notes this session wrote last
    #[arg(long)]
    pub others: bool,
    /// Only backlog items stored in this state, like queued or review,in-progress (repeatable)
    #[arg(long = "state", value_name = "STATE")]
    pub states: Vec<String>,
    /// Only handoffs of this track
    #[arg(long, value_name = "WORD")]
    pub track: Option<String>,
}

impl FilterArgs {
    fn filter(&self) -> Result<Filter> {
        let (status, mut states) = ops::status_or_state(&self.status)?;
        if let Some(s) = states.first() {
            eprintln!("note: --status is active, archived or all, {s} is a backlog state, read as --state {s}");
        }
        states.extend(ops::check_states(&self.states)?);
        Ok(Filter {
            kind: self.kind.clone(),
            tags: self.tags.clone(),
            status,
            wheres: self
                .wheres
                .iter()
                .cloned()
                .chain(self.refs.iter().map(|r| format!("ref={r}")))
                .chain(self.track.iter().map(|t| format!("{}={}", crate::lifecycle::TRACK_KEY, t.trim().to_lowercase())))
                .collect(),
            pinned: self.pinned,
            limit: self.limit,
            sort: SortKey::parse(&self.sort)?,
            since: self.since.as_deref().map(ops::parse_since).transpose()?,
            others: self.others,
            states,
        })
    }
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Create a vault, or add missing files to an existing one
    Init {
        /// Git remote URL for the vault
        #[arg(long)]
        remote: Option<String>,
    },
    /// Show vault path, detected project, remote and dirty state
    Where,
    /// Manage projects
    #[command(subcommand)]
    Project(ProjectCmd),
    /// Add a note
    #[command(alias = "new", alias = "create")]
    Add(AddArgs),
    /// Print a full note
    #[command(alias = "show", alias = "view", alias = "cat")]
    Get {
        /// Note id or slug
        id: String,
        /// Show the note as stored: the keys an import left and every update of a long handoff
        #[arg(long)]
        full: bool,
        /// Print the text alone, no frontmatter, History or links, for piping
        #[arg(long, conflicts_with = "full")]
        body: bool,
        /// Keep only the last N lines of the text, History stays whole
        #[arg(long, value_name = "N")]
        tail: Option<usize>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Change a note
    #[command(alias = "edit")]
    Update(UpdateArgs),
    /// Append a paragraph to a note body ("-" reads stdin), the date and session line is added for you
    Append {
        /// Note id or slug
        id: String,
        /// The paragraph, "-" reads stdin
        #[arg(allow_hyphen_values = true, required_unless_present = "body")]
        text: Option<String>,
        /// The paragraph, the same as the positional one
        #[arg(long, alias = "text", hide = true, allow_hyphen_values = true, conflicts_with = "text")]
        body: Option<String>,
        /// Who writes it, the stamp names it as BREADCRUMB_SESSION would
        #[arg(long)]
        by: Option<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Mark notes as still accurate, without changing them otherwise
    Verify {
        /// Note ids or slugs
        #[arg(required = true, num_args = 1..)]
        ids: Vec<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// List short names, --backfill names the notes without one (dry unless --yes)
    Slugs {
        /// Name the notes that have no short name
        #[arg(long)]
        backfill: bool,
        /// Only backlog items that are not closed
        #[arg(long)]
        open_only: bool,
        /// Only this project, or all or global
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Write the names, without it only print them
        #[arg(long)]
        yes: bool,
    },
    /// Remove a link, the same as `link --remove`
    Unlink {
        /// The note holding the link, id or slug
        from: String,
        /// The note it points at, id or slug
        to: String,
        /// Only the link of this type (default: every link between the two)
        #[arg(long)]
        rel: Option<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Link two notes
    Link {
        /// The note that holds the link, id or slug
        from: String,
        /// The note it points at, id or slug
        to: String,
        /// Link type: relates (default), blocks, depends-on, supersedes, or parent and part-of, which `tree` reads as the parent when the item has no parent field
        #[arg(long)]
        rel: Option<String>,
        /// Remove the link instead, every link between the two without --rel, same as `unlink`
        #[arg(long)]
        remove: bool,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Merge a duplicate note into the one that stays, nothing is lost, --undo restores it
    Merge {
        /// The duplicate and the note that stays, like `merge DUP KEEP` or `merge DUP into KEEP`, with --undo only the duplicate
        #[arg(required = true, num_args = 1..=3)]
        notes: Vec<String>,
        /// Take the merge back: both notes return as they were
        #[arg(long)]
        undo: bool,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Archive a note
    Archive {
        /// Note id or slug
        id: String,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Restore an archived note to active
    Unarchive {
        /// Note id or slug
        id: String,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Delete a note file (git history keeps it)
    #[command(alias = "rm", alias = "remove")]
    Delete {
        /// Note id or slug
        id: String,
        /// Really delete, without it the command refuses
        #[arg(long, alias = "confirm")]
        yes: bool,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// List notes
    #[command(alias = "ls")]
    List {
        #[command(flatten)]
        scope: ScopeArgs,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// What other sessions wrote since this one started, list --since <start> --others
    Recent {
        #[command(flatten)]
        scope: ScopeArgs,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Ranked full-text search
    #[command(alias = "find")]
    Search {
        /// Words to search for
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        #[command(flatten)]
        scope: ScopeArgs,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Compact digest for agents to read at session start
    Context {
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Only the global digest
        #[arg(long, conflicts_with = "project")]
        global: bool,
        /// Most recent notes to list (default: the digest_recent setting, else 15)
        #[arg(long, short = 'n')]
        limit: Option<usize>,
    },
    /// Note kinds (schemas), bare it lists them
    #[command(visible_alias = "kinds")]
    Kind {
        #[command(subcommand)]
        cmd: Option<KindCmd>,
    },
    /// Import Claude Code memory or arbitrary files
    #[command(subcommand)]
    Import(ImportCmd),
    /// Export the vault
    #[command(subcommand)]
    Export(ExportCmd),
    /// Clone a bundle into a new vault location
    Restore {
        /// The bundle file
        bundle: PathBuf,
        /// Where to put the vault (default: the vault path)
        #[arg(long)]
        to: Option<PathBuf>,
    },
    /// Configure the git remote
    #[command(subcommand)]
    Remote(RemoteCmd),
    /// Commit, pull --rebase and push
    Sync {
        /// Commit message
        #[arg(short = 'm', long)]
        message: Option<String>,
    },
    /// Run the MCP server on stdio, --tools lists its tools
    ///
    /// It reads newline delimited JSON-RPC 2.0 on stdin, one message per line, and writes
    /// one reply per request to stdout, logs go to stderr. Methods: initialize, ping, tools/list, and tools/call with
    /// params {name, arguments}, a tool error comes back as a result with isError. `breadcrumb mcp-config` prints the
    /// command that registers it with Claude Code.
    Mcp {
        /// Print every tool with its arguments, types and allowed words, from the same definitions tools/list sends, and exit
        #[arg(long)]
        tools: bool,
    },
    /// Print the command that registers the MCP server with Claude Code
    McpConfig,
    /// The vault's settings with what each does, `config set <key> <value>` changes one (review_by, judge_nudge, ...), add `--project <slug>` to override it for one project
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
        /// Effective settings of this project, `set` and `unset` write its overrides (without it the vault's, even inside a project)
        #[arg(long, short = 'p', global = true)]
        project: Option<String>,
    },
    /// Validate notes and report problems, the detected project's plus global ones, --all for every note
    Doctor {
        /// Propose fixes on the whole vault: rewrite moved file paths, drop or mark gone ones, mark expired notes (dry run without --yes)
        #[arg(long)]
        fix: bool,
        /// Apply the --fix changes in one commit
        #[arg(long, requires = "fix", alias = "apply")]
        yes: bool,
        /// Only this level and worse, the summary still counts everything
        #[arg(long, value_parser = ["error", "warning", "info"], conflicts_with = "fix")]
        severity: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Pin notes, the same as `update <id> --pin`, `pins` lists them
    Pin {
        /// Note ids or slugs
        #[arg(required = true, num_args = 1.., value_name = "ID")]
        ids: Vec<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Unpin notes, the same as `update <id> --unpin`
    Unpin {
        /// Note ids or slugs
        #[arg(required = true, num_args = 1.., value_name = "ID")]
        ids: Vec<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Every pin with its age and why it is flagged, flagged first, with the commands to verify, unpin or archive it (changes nothing)
    Pins {
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Print the agent guide (AGENTS.md)
    Guide,
    /// Size in chars and approximate tokens of what breadcrumb injects into an agent's context
    Stats {
        /// Sample first prompt, to measure the prompt recall hook
        #[arg(long)]
        prompt: Option<String>,
        /// Sample file, to measure the file notes hook
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Calls per command, error rates, the commonest misses, commands never used and the digest size, from this machine's usage log
    Usage {
        /// Days back to read
        #[arg(long, default_value_t = crate::usage::DEFAULT_DAYS)]
        days: u64,
        /// Only calls in this project
        #[arg(long, short = 'p')]
        project: Option<String>,
    },
    /// Capture an idea quickly
    Idea {
        /// One line title
        #[arg(allow_hyphen_values = true)]
        title: String,
        /// Body text
        #[arg(long, allow_hyphen_values = true)]
        body: Option<String>,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// A global idea, in no project
        #[arg(long, conflicts_with = "project")]
        global: bool,
        /// Tag (repeatable)
        #[arg(long = "tag", alias = "tags")]
        tags: Vec<String>,
        /// p0 to p3, as add and judge --file take it
        #[arg(long)]
        priority: Option<String>,
    },
    /// Machine facts (kind env) for this computer: where files, folders and tools live
    Env {
        #[command(flatten)]
        scope: ScopeArgs,
        /// Every machine, not only this one
        #[arg(long)]
        all_machines: bool,
    },
    /// Backlog items grouped by state
    #[command(visible_alias = "backlog")]
    Board {
        #[command(flatten)]
        scope: ScopeArgs,
        /// Only this kind
        #[arg(long, short = 'k')]
        kind: Option<String>,
        /// Only items held by this session name
        #[arg(long)]
        assignee: Option<String>,
        /// Also the shipped and rejected columns
        #[arg(long)]
        include_closed: bool,
        /// Only these columns, like queued or review,in-progress (repeatable), being-built and waiting-on-user too. `list --where state=queued` lists every queued item flat, being built or waiting included
        #[arg(long = "state", value_name = "STATE", value_delimiter = ',')]
        states: Vec<String>,
    },
    /// Queue an item (end of queue by default)
    Queue {
        /// Item id or slug
        id: String,
        /// Put it first in the queue
        #[arg(long, conflicts_with = "after")]
        top: bool,
        /// Put it right after this item
        #[arg(long)]
        after: Option<String>,
        /// Who did it, for the history (default: this session)
        #[arg(long)]
        by: Option<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Highest priority unblocked queued item
    Next {
        #[command(flatten)]
        scope: ScopeArgs,
        /// Only items assigned to this session name
        #[arg(long)]
        assignee: Option<String>,
        /// Move it to in-progress and assign it
        #[arg(long)]
        claim: bool,
        /// Session name (default: $BREADCRUMB_SESSION, else the Claude Code session id)
        #[arg(long)]
        by: Option<String>,
    },
    /// Hold a resource that is not an item, like a build dir or a runner, on this machine until released or expired
    Lease {
        /// What is held, an absolute path here also becomes the lease's path
        name: String,
        /// Holder (default: $BREADCRUMB_SESSION, else the Claude Code session id), free text only expires by ttl
        #[arg(long)]
        by: Option<String>,
        /// How long it holds, like 30m, 4h or 2d (default 4h), taking it again renews
        #[arg(long)]
        ttl: Option<String>,
        /// Why, shown to whoever is refused
        #[arg(long)]
        note: Option<String>,
        /// Directory the Bash hook guards for this lease
        #[arg(long, value_name = "DIR")]
        path: Option<PathBuf>,
        /// Take over from another live holder, or with --release release it
        #[arg(long)]
        force: bool,
        /// Release the lease instead
        #[arg(long, conflicts_with_all = ["ttl", "note", "path"])]
        release: bool,
    },
    /// The leases that hold on this machine
    Leases,
    /// The landing queue of merges two sessions push in order: add, replace, approve, verify, pushed, read (green, red), list, show, drop, move
    Land(crate::land::LandArgs),
    /// Claim an item for this session, `next` in other sessions skips it until the claim is a day without activity.
    /// A handoff id or `track:<name>` takes over the work that handoff hands on instead
    Claim {
        /// Item id or slug, a handoff, or track:<name>
        id: String,
        /// Session name (default: $BREADCRUMB_SESSION, else the Claude Code session id)
        #[arg(long)]
        by: Option<String>,
        /// Take over another session's fresh claim, or with --release release it or another session's handoff
        #[arg(long)]
        force: bool,
        /// Release the claim instead, the same as `release`
        #[arg(long)]
        release: bool,
        /// With --release, leave an in-progress item in progress instead of putting it back in the queue
        #[arg(long, requires = "release")]
        keep_state: bool,
        /// Project of a track:<name> (default: detected from the current directory), an id ignores it
        #[arg(long, short = 'p', value_name = "SLUG")]
        project: Option<String>,
    },
    /// Release the claim on an item, an in-progress one goes back to queued so `next` hands it out again
    Release {
        /// Item id or slug, or none with --assignee
        #[arg(required_unless_present = "assignee")]
        id: Option<String>,
        /// Session name (default: $BREADCRUMB_SESSION, else the Claude Code session id)
        #[arg(long)]
        by: Option<String>,
        /// Release another session's fresh claim or handoff
        #[arg(long)]
        force: bool,
        /// Release every open item this name holds, in one vault commit, for an agent that died
        #[arg(long, value_name = "NAME", conflicts_with = "id")]
        assignee: Option<String>,
        /// Leave an in-progress item in progress instead of putting it back in the queue
        #[arg(long)]
        keep_state: bool,
        /// A paragraph appended to the item with the release, like where the work stopped
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        note: Option<String>,
        /// Project of a track:<name> (default: detected from the current directory), an id ignores it
        #[arg(long, short = 'p', value_name = "SLUG")]
        project: Option<String>,
    },
    /// Ask the user a question about an item, an open question locks the item until it is answered (--soft leaves it open). Without an item id the question goes on a new idea. `questions` lists, `answer` and `unask` close
    #[command(visible_alias = "question")]
    Ask {
        /// Item id, or the question itself when no item is given
        id: String,
        /// The question
        #[arg(allow_hyphen_values = true)]
        text: Option<String>,
        /// Answer option as `label: description`, two to six (repeatable)
        #[arg(long = "option", short = 'o')]
        options: Vec<String>,
        /// More than one option may be picked
        #[arg(long)]
        multi: bool,
        /// The user may answer in free text too
        #[arg(long)]
        free: bool,
        /// Leave the item open for claims and `next` while the user answers
        #[arg(long)]
        soft: bool,
        /// Who did it, for the history (default: this session)
        #[arg(long)]
        by: Option<String>,
        /// Project of the idea a question without an item goes on (default: detected from the current directory)
        #[arg(long, short = 'p', value_name = "SLUG")]
        project: Option<String>,
    },
    /// List the open questions (--answered adds answers no agent acknowledged yet)
    Questions {
        #[command(flatten)]
        scope: ScopeArgs,
        /// Also answers no agent acknowledged yet
        #[arg(long)]
        answered: bool,
    },
    /// Answer a question by option numbers (`answer abc123.1 2`, `answer abc123.1 1,3`) or --text. Without an id it walks the open questions
    Answer {
        /// Question id like abc123.1, or an item id with one open question
        qid: Option<String>,
        /// Option numbers
        choices: Vec<String>,
        /// Answer in free text, when the question allows it
        #[arg(long)]
        text: Option<String>,
        /// Correct an answer already given
        #[arg(long)]
        replace: bool,
        #[command(flatten)]
        scope: ScopeArgs,
        /// Who did it, for the history (default: this session)
        #[arg(long)]
        by: Option<String>,
    },
    /// Acknowledge the answers on an item, which clears its unseen flag (claiming it does the same)
    Ack {
        /// Item id or slug
        id: String,
        /// Not yours: take the answer off the digest, it stays unseen for whoever claims the item
        #[arg(long)]
        defer: bool,
        /// Who did it, for the history (default: this session)
        #[arg(long)]
        by: Option<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Withdraw an open question, which unlocks the item
    #[command(visible_alias = "withdraw")]
    Unask {
        /// Question id like abc123.1
        qid: String,
        /// Who did it, for the history (default: this session)
        #[arg(long)]
        by: Option<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Change the state of a backlog item
    #[command(alias = "mv")]
    Move {
        /// Item ids or slugs, several move in one vault commit
        #[arg(required = true, num_args = 1.., value_name = "ID")]
        ids: Vec<String>,
        /// idea, backlog, queued, in-progress, review, done, shipped or rejected
        state: String,
        /// Why it was rejected, required moving to rejected
        #[arg(long)]
        resolution: Option<String>,
        /// Where it landed, a merge sha or version like 1.0.386, read by `ship`
        #[arg(long)]
        shipped_in: Option<String>,
        /// Who did it, for the history (default: this session)
        #[arg(long)]
        by: Option<String>,
        /// Moving to queued, where: top, end or the id to go after
        #[arg(long, value_name = "WHERE")]
        position: Option<String>,
        /// Also mark acceptance criteria met: all, or positions like 2,3
        #[arg(long, value_name = "WHICH")]
        check: Option<String>,
        /// Moving to review, what the reviewer should try (repeatable). A step starting with user: is for the user alone, agents never run it. On an item already in review the steps given replace its open ones
        #[arg(long = "step", alias = "steps", value_name = "TEXT", allow_hyphen_values = true)]
        steps: Vec<String>,
        /// One line for the release notes, `ship` prints it
        #[arg(long, value_name = "LINE", allow_hyphen_values = true)]
        release_note: Option<String>,
        /// Add a ref like commit:abc123, run:wf_1, branch:fix/x, pr:12, a bare sha reads as commit:<sha>, -type:value removes (repeatable)
        #[arg(long = "ref", alias = "refs", value_name = "REF", allow_hyphen_values = true)]
        refs: Vec<String>,
        /// A paragraph appended to the item with the move, stamped like `append`
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        note: Option<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// What a range of commits landed: release note lines, items, merges no item points at, --yes moves those in review or done to shipped
    Ship {
        /// A git range like origin/main..dev
        range: String,
        /// The checkout to read, default the one holding the current directory or the recorded project path
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Set shipped_in on the moved items
        #[arg(long = "in", value_name = "NAME")]
        shipped_in: Option<String>,
        /// Move the matched items in review or done, without it nothing changes
        #[arg(long)]
        yes: bool,
        /// Who did it, for the history (default: this session)
        #[arg(long)]
        by: Option<String>,
    },
    /// Judge breadcrumb itself: one line on what got in your way, confused you, was missing or stood out as helpful, filed in judge_project
    Judge {
        /// What happened, in a sentence or two. With --file, --to or --dismiss, the judgment ids
        #[arg(value_name = "TEXT_OR_IDS")]
        text: Vec<String>,
        /// hindered, confusing, missing or helped, required. A helped with the about of an earlier helped one counts on that note
        #[arg(long, short = 'v')]
        verdict: Option<String>,
        /// The command, tool or part of breadcrumb it is about, like search or the digest
        #[arg(long, short = 'a')]
        about: Option<String>,
        /// List the judgments left to triage instead, grouped by what they are about, helped ones as counts
        #[arg(long)]
        list: bool,
        /// List the helped judgments with their counts
        #[arg(long)]
        helped: bool,
        /// With --list, the triaged and archived ones too
        #[arg(long)]
        all: bool,
        /// With --list, only those filed since a date, an RFC3339 time, or 3d, 2h ago
        #[arg(long)]
        since: Option<String>,
        /// Make one backlog item in the judge project from the named judgments and link each filed-as to it
        #[arg(long, conflicts_with_all = ["to", "dismiss"])]
        file: bool,
        /// With --file, the item's kind: bug (default), idea, feature or task
        #[arg(long = "as", value_name = "KIND", requires = "file")]
        as_kind: Option<String>,
        /// With --file, the item's title (default: the first judgment's)
        #[arg(long, requires = "file")]
        title: Option<String>,
        /// With --file, the item's priority, p0 to p3
        #[arg(long, requires = "file")]
        priority: Option<String>,
        /// Link the named judgments filed-as this existing item and name each on it
        #[arg(long, value_name = "ITEM", conflicts_with = "dismiss")]
        to: Option<String>,
        /// Archive the named judgments with the reason from --why
        #[arg(long, requires = "why")]
        dismiss: bool,
        /// Why the judgments are dismissed, appended to each
        #[arg(long)]
        why: Option<String>,
    },
    /// What waits for a check, and the verdict: pass moves to done, fail back to queued (review_by says who checks)
    Review {
        #[command(flatten)]
        scope: ScopeArgs,
        #[command(subcommand)]
        verdict: Option<ReviewCmd>,
    },
    /// Mark acceptance criteria of an item met ([x])
    Check {
        /// Item id or slug
        id: String,
        /// all (default), or 1 based positions like 2,3
        which: Option<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Epic, feature and task hierarchy
    Tree {
        /// Item id or slug
        id: String,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// What an item blocks and what blocks it, transitively
    Deps {
        /// Item id or slug
        id: String,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Change the kind of an item, keeping id, links and history
    Promote {
        /// Item id or slug
        id: String,
        /// The new kind: idea, epic, feature, task or bug
        #[arg(long)]
        to: String,
        /// Who did it, for the history (default: this session)
        #[arg(long)]
        by: Option<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// Back up and restore Claude Code workflow scripts (.claude/workflows)
    #[command(subcommand)]
    Workflow(WorkflowCmd),
    /// Encrypted secrets an agent can run a command with but never read
    #[command(subcommand, alias = "secrets")]
    Secret(SecretCmd),
    /// Git worktrees with a warm build dir leased from a pool, tracked per project, gc once merged
    #[command(subcommand, alias = "wt")]
    Worktree(WorktreeCmd),
    /// Code maps of a project's areas, lines of `file:line symbol, what it does` checked against the working tree
    #[command(subcommand)]
    Map(MapCmd),
    /// What to read before working on files, directories or map areas: their map lines with stale ones marked,
    /// and the gotchas, decisions and feedback whose path globs match, in about 2k tokens
    Brief {
        /// Files, directories or map areas
        #[arg(required = true, num_args = 1..)]
        targets: Vec<String>,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Git checkout to check freshness against (default: the one holding the cwd, else a recorded project path)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// Most chars to print
        #[arg(long, default_value_t = crate::map::BRIEF_BUDGET)]
        budget: usize,
    },
    /// Local web UI on 127.0.0.1
    Serve {
        /// Port on 127.0.0.1
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// Open it in the browser
        #[arg(long)]
        open: bool,
        /// Accept the --allow-host names behind a TLS proxy such as `tailscale serve`, with a login token, questions and a read only board only
        #[arg(long, requires = "allow_host")]
        remote: bool,
        /// Host name remote mode accepts, for example pc-name.tailnet.ts.net (repeatable)
        #[arg(long, value_name = "NAME", requires = "remote")]
        allow_host: Vec<String>,
    },
    /// Entry points that Claude Code hooks call (reads the hook JSON on stdin, never fails)
    #[command(subcommand)]
    Hook(HookCmd),
    /// Register breadcrumb hooks in Claude Code settings
    #[command(subcommand)]
    Hooks(HooksCmd),
    /// Share the project's notes with everyone on its repo through a committed .breadcrumb folder
    #[command(subcommand)]
    Share(ShareCmd),
    /// Update breadcrumb: pull and rebuild the source checkout, or fetch the latest release, safe while other breadcrumb processes run
    ///
    /// With a source checkout (the one this binary was built from, or --from) it runs git pull --ff-only there and
    /// reinstalls with cargo. Without one it downloads the latest GitHub release, and falls back to cargo install --git.
    Upgrade {
        /// breadcrumb source directory (default: the one this binary was built from)
        #[arg(long, value_name = "DIR", conflicts_with_all = ["release", "git"])]
        from: Option<PathBuf>,
        /// Install the latest GitHub release binaries, even when a source checkout exists
        #[arg(long, conflicts_with = "git")]
        release: bool,
        /// Build the latest main from GitHub with cargo install --git
        #[arg(long)]
        git: bool,
        /// Rebuild the checkout as it is, without git pull
        #[arg(long)]
        no_pull: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ShareCmd {
    /// Create .breadcrumb in the repo root for the project (or keep the one there) and push its shared notes
    Init {
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Repo root (default: the git checkout of the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// sync: pull at session start and push at session end, pull: only pull, off: by hand
        #[arg(long, default_value = "sync", value_parser = ["sync", "pull", "off"])]
        auto: String,
    },
    /// Write the vault's shared notes of the project into .breadcrumb, a newer repo copy is kept
    Push {
        /// Only these notes, any kind
        ids: Vec<String>,
        /// Repo root (default: the git checkout of the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// Show what would change, write nothing
        #[arg(long)]
        dry_run: bool,
        /// Remove repo copies of notes that are no longer shared (share: false, or a kind left out)
        #[arg(long)]
        prune: bool,
    },
    /// Load .breadcrumb notes into the vault, binding the repo to its project on first use
    Pull {
        /// Repo root (default: the git checkout of the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// Show what would change, write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Pull, then push
    Sync {
        /// Repo root (default: the git checkout of the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// Show what would change, write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// What pull and push would change
    Status {
        /// Repo root (default: the git checkout of the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
    },
    /// Push, then commit .breadcrumb alone in this checkout (a worktree commits on its own branch)
    Commit {
        /// Repo root (default: the git checkout of the current directory, a linked worktree is its own)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
    },
    /// Merge the conflicted notes of a stuck git merge or rebase by field and stage them
    Resolve {
        /// Repo root (default: the git checkout of the current directory)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
    },
    /// The git merge driver push sets up for .breadcrumb/notes, git calls it with the base, ours and theirs files
    #[command(hide = true)]
    Merge {
        /// The common ancestor, git's %O
        base: PathBuf,
        /// This side, overwritten with the merge, git's %A
        ours: PathBuf,
        /// The other side, git's %B
        theirs: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Change one setting, saved to breadcrumb.toml and committed, with --project an override in projects/<slug>/settings.toml
    Set {
        /// Setting name, `breadcrumb config` lists them
        key: String,
        /// New value, empty unsets remote, or with --project drops the override
        value: String,
    },
    /// Print one setting's value, with --project the value that holds there
    Get {
        /// Setting name
        key: String,
    },
    /// With --project drop that project's override, without it set the vault value back to its default
    Unset {
        /// Setting name
        key: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ReviewCmd {
    /// It works: move to done and mark its steps met. When agents review, an agent's pass leaves open user: steps for the user
    Pass {
        /// Item ids or slugs, several pass in one vault commit with the same evidence
        #[arg(required = true, num_args = 1.., value_name = "ID")]
        ids: Vec<String>,
        /// Who did it, for the history (default: this session), a reviewer subagent of this session passes reviewer (stored as <session>/reviewer), user is the user's own pass
        #[arg(long)]
        by: Option<String>,
        /// What you ran and what you saw, added to the body, required when review_by is agent
        #[arg(long, allow_hyphen_values = true)]
        evidence: Option<String>,
        /// Only these steps, by the numbers `review` shows like 1,2, for a check split between reviewers: the item stays in review until every agent step is ticked
        #[arg(long, alias = "step", alias = "check", value_name = "WHICH")]
        steps: Option<String>,
        /// A file that shows the check, like a screenshot, recorded with its sha256 on the steps ticked, repeatable, a review_gate step needs one
        #[arg(long = "evidence-file", value_name = "PATH")]
        evidence_files: Vec<PathBuf>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
    /// It does not: back to queued with the reason, keeping its priority
    Fail {
        /// Item ids or slugs, several fail in one vault commit with the same reason
        #[arg(required = true, num_args = 1.., value_name = "ID")]
        ids: Vec<String>,
        /// What did not work, added to the body
        #[arg(long)]
        reason: String,
        /// Who did it, for the history (default: this session), a reviewer subagent names itself here
        #[arg(long)]
        by: Option<String>,
        /// What you ran, kept for the next builder (optional, the reason usually says it)
        #[arg(long, allow_hyphen_values = true)]
        evidence: Option<String>,
        #[command(flatten)]
        _p: IgnoredProject,
    },
}

#[derive(Subcommand, Debug)]
pub enum HookCmd {
    /// Print the vault digest for the session's project as SessionStart additionalContext
    SessionStart,
    /// Start a background Claude memory import and sync when there is something to do
    SessionEnd {
        /// Skip the Claude memory import
        #[arg(long)]
        no_import: bool,
    },
    /// UserPromptSubmit: notes relevant to the first prompt of a session
    Prompt,
    /// PreToolUse on file tools: notes whose path globs match the file
    FileTouch,
    /// Stop: one handoff reminder when the session changed notes and wrote no handoff
    Stop,
    /// PreToolUse on Bash: refuses a command that names a path another live session leases
    BashLease,
    /// The detached work SessionEnd starts
    #[command(hide = true)]
    Background {
        /// Skip the Claude memory import
        #[arg(long)]
        no_import: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum HooksCmd {
    /// Add SessionStart (context) and SessionEnd (sync) hooks
    Install {
        /// Settings file (default: ~/.claude/settings.json)
        #[arg(long, value_name = "PATH")]
        settings: Option<PathBuf>,
        /// Skip the SessionEnd background sync hook
        #[arg(long)]
        no_sync: bool,
        /// Do not import Claude Code auto-memory at session end
        #[arg(long)]
        no_import: bool,
        /// Skip the UserPromptSubmit first prompt recall hook
        #[arg(long)]
        no_recall: bool,
        /// Skip the PreToolUse hook that shows notes scoped to the touched file
        #[arg(long)]
        no_file_notes: bool,
        /// Skip the Stop hook that asks once per session for a handoff note
        #[arg(long)]
        no_handoff: bool,
        /// Add the PreToolUse hook that refuses Bash commands on paths another session leases, it stays when left out
        #[arg(long)]
        bash_leases: bool,
    },
    /// Remove breadcrumb hooks, leaving every other setting alone
    Uninstall {
        /// Settings file (default: ~/.claude/settings.json)
        #[arg(long, value_name = "PATH")]
        settings: Option<PathBuf>,
    },
    /// Show which breadcrumb hooks are registered
    Status {
        /// Settings file (default: ~/.claude/settings.json)
        #[arg(long, value_name = "PATH")]
        settings: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectCmd {
    /// List the projects
    List,
    /// Show one project with its paths and remotes
    Show {
        /// Project slug
        slug: String,
    },
    /// Create a project
    Add {
        /// Project slug
        slug: String,
        /// Display name
        #[arg(long)]
        name: Option<String>,
        /// One line description
        #[arg(long)]
        description: Option<String>,
        /// Directory the project lives in (repeatable)
        #[arg(long = "path")]
        paths: Vec<String>,
    },
    /// Bind a directory and its git remotes to a project, creating it if needed
    Link {
        /// Project slug
        slug: String,
        /// One line description
        #[arg(long)]
        description: Option<String>,
        /// Directory to bind (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,
        /// Take the directory and its git remotes from the project that holds them
        #[arg(long = "move")]
        r#move: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum MapCmd {
    /// The same as the top level `brief`: what to read before working on these targets
    Brief {
        /// Files, directories or map areas
        #[arg(required = true, num_args = 1..)]
        targets: Vec<String>,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Git checkout to read (default: the one holding the current directory, else a recorded project path)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
        /// Most chars to print
        #[arg(long, default_value_t = crate::map::BRIEF_BUDGET)]
        budget: usize,
    },
    /// Create the area's map or merge lines into it, a line for the same file and symbol replaces the old one
    Put {
        /// Map area name
        area: String,
        /// `file:line symbol, what it does` (repeatable), a line naming no file is kept as a note of the area
        #[arg(long = "line", alias = "lines", value_name = "LINE")]
        lines: Vec<String>,
        /// File with one map line per line, `-` reads stdin
        #[arg(long, value_name = "FILE")]
        lines_file: Option<PathBuf>,
        /// Path glob the area covers (repeatable), default the files its lines name
        #[arg(long = "path-glob", alias = "paths", value_name = "GLOB")]
        paths: Vec<String>,
        /// Remove the lines of a file, one line by `file symbol`, or a note by its text (repeatable)
        #[arg(long, value_name = "KEY")]
        drop: Vec<String>,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Git checkout to read (default: the one holding the current directory, else a recorded project path)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
    },
    /// Show an area's map with stale lines marked
    Get {
        /// Map area name
        area: String,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Git checkout to read (default: the one holding the current directory, else a recorded project path)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
    },
    /// One header line per map of the project
    List {
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Git checkout to read (default: the one holding the current directory, else a recorded project path)
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum WorktreeCmd {
    /// Make a worktree and branch under the worktree root and lease a warm build dir, printing its CARGO_TARGET_DIR
    New {
        /// Worktree folder name under the worktree root
        name: String,
        /// Branch to start from (default: the worktree_base setting, else the main checkout's branch)
        #[arg(long)]
        base: Option<String>,
        /// Branch name (default: the worktree name), an existing branch is checked out
        #[arg(long)]
        branch: Option<String>,
        /// Backlog item the work is for
        #[arg(long)]
        item: Option<String>,
        /// A fresh build dir <build_root><name> instead of a pool slot
        #[arg(long)]
        fresh: bool,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
    },
    /// Print a worktree's CARGO_TARGET_DIR, as the bare path or a line for sh, ps or cmd
    Env {
        /// Worktree name or path
        name: String,
        /// sh, ps or cmd (default: the bare path)
        #[arg(long)]
        shell: Option<String>,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
    },
    /// Free a worktree's build slot, the dir stays warm for the next worktree
    Release {
        /// Worktree name or path
        name: String,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
    },
    /// The project's worktrees with their state: merged, unmerged, pushed, stale, new or missing
    List {
        /// Days without a commit before a branch is stale
        #[arg(long, default_value_t = crate::worktree::STALE_DAYS)]
        stale: u64,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
    },
    /// Worktrees whose branch is merged into the base, with their build dirs and sizes, a dry run without --yes
    Gc {
        /// Only those whose last commit is at least this many days old
        #[arg(long)]
        older: Option<u64>,
        /// Remove them: git worktree remove (a dirty one is refused), git branch -d, slot released, fresh build dir deleted
        #[arg(long)]
        yes: bool,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum SecretCmd {
    /// Create the store, in your own terminal
    Init {
        /// user: the key is wrapped by your OS account (Windows DPAPI, elsewhere a 0600 key file), password: it comes from a password you type
        #[arg(long, value_enum, default_value = "user")]
        mode: SecretMode,
    },
    /// Store a value read from your terminal, typed twice without echo, or from stdin with --stdin
    Set {
        /// Name, lowercase letters, digits, hyphen, underscore, dot and slash like blitz/panel-key
        name: String,
        /// What it is for, shown by list
        #[arg(long)]
        note: Option<String>,
        /// Read the value from stdin instead of the terminal
        #[arg(long)]
        stdin: bool,
    },
    /// Names, notes and times, never values
    List,
    /// Delete a secret
    Rm {
        /// Secret name
        name: String,
    },
    /// Run a command with secrets in its environment, its output with them replaced by ***
    Run {
        /// VAR=name, puts the value in the variable
        #[arg(long, value_name = "VAR=NAME")]
        env: Vec<String>,
        /// VAR=name, writes the value to a private temp file deleted after the command and puts its path in the variable
        #[arg(long, value_name = "VAR=NAME")]
        file: Vec<String>,
        /// The command and its arguments
        #[arg(last = true, required = true, num_args = 1..)]
        cmd: Vec<String>,
    },
    /// Password mode: type the password once and cache the key for a while, so runs without a terminal work
    Unlock {
        /// How long the unlock lasts, like 30m, 8h or 2d
        #[arg(long = "for", value_name = "DURATION", default_value = "8h")]
        duration: String,
    },
    /// Forget the unlock cache
    Lock,
    /// Password mode: change the password, the entries stay as they are
    Passwd,
    /// Print a value, only when stdin and stdout are a terminal and no agent runs the session
    Reveal {
        /// Secret name
        name: String,
    },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum SecretMode {
    User,
    Password,
}

#[derive(Subcommand, Debug)]
pub enum WorkflowCmd {
    /// Copy scripts into the vault and record a workflow note for each
    Save {
        /// Script files
        #[arg(required = true, num_args = 1..)]
        files: Vec<PathBuf>,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Store them as global, in no project
        #[arg(long, conflicts_with = "project")]
        global: bool,
    },
    /// Copy the project's stored workflows into <DIR>/.claude/workflows
    Install {
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// The global workflows (saved with --global) instead of the project's, into the checkout of the cwd or --to
        #[arg(long, conflicts_with = "project")]
        global: bool,
        /// Project directory (default: the project containing the cwd, else its first recorded path)
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
        /// Overwrite local copies that differ from the vault
        #[arg(long)]
        force: bool,
    },
    /// Compare stored workflows with the local .claude/workflows
    Status {
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// The global workflows (saved with --global) instead of the project's, into the checkout of the cwd or --to
        #[arg(long, conflicts_with = "project")]
        global: bool,
        /// Project directory (default: the project containing the cwd, else its first recorded path)
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
    },
    /// Two-way sync of stored workflows with the local .claude/workflows, the side changed since the last sync wins
    Sync {
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// The global workflows (saved with --global) instead of the project's, into the checkout of the cwd or --to
        #[arg(long, conflicts_with = "project")]
        global: bool,
        /// Project directory (default: the project containing the cwd, else its first recorded path)
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
        /// Settle conflicts (changed on both sides) by copying the newer side
        #[arg(long)]
        force: bool,
        /// Commit the local files it changed in the project repo (only those paths, never pushes)
        #[arg(long)]
        commit: bool,
    },
    /// Stored workflows of the current project and global
    List {
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Every project, wins over --project
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum KindCmd {
    /// List the kinds, also what a bare `kind` does
    List,
    /// Show one kind with its fields
    Show {
        /// Kind name
        name: String,
    },
    /// Create or update a kind from flags or a toml file
    Define {
        /// Kind name
        #[arg(long, required_unless_present = "file")]
        name: Option<String>,
        /// One line description
        #[arg(long)]
        description: Option<String>,
        /// name:type[:required][:a|b|c][:default=x], repeatable
        #[arg(long = "field")]
        fields: Vec<String>,
        /// Body template for new notes of this kind
        #[arg(long)]
        template: Option<String>,
        /// A toml file holding the definition
        #[arg(long)]
        file: Option<PathBuf>,
        /// Replace the whole definition instead of merging fields by name
        #[arg(long)]
        replace: bool,
        /// Field to drop from the definition (repeatable)
        #[arg(long = "remove-field")]
        remove_fields: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ImportCmd {
    /// Claude Code auto-memory and plans
    Claude {
        /// Claude directory (default: ~/.claude)
        #[arg(long)]
        claude_dir: Option<PathBuf>,
        /// Print what would change, write nothing
        #[arg(long)]
        dry_run: bool,
        /// dirname=slug, repeatable ("global" as slug maps to global)
        #[arg(long = "project-map")]
        project_map: Vec<String>,
        /// Print nothing when nothing changed, one line otherwise
        #[arg(long)]
        quiet: bool,
        /// Replace each imported MEMORY.md with a one line pointer to breadcrumb, keeping MEMORY.md.breadcrumb.bak
        #[arg(long)]
        retire_index: bool,
    },
    /// Markdown or text files from a file or directory
    Files {
        /// A file or directory
        path: PathBuf,
        /// Project slug (default: detected from the current directory)
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Kind for the new notes
        #[arg(long, short = 'k')]
        kind: Option<String>,
        /// Tag for the new notes (repeatable)
        #[arg(long = "tag", alias = "tags")]
        tags: Vec<String>,
        /// Print what would change, write nothing
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ExportCmd {
    /// git bundle with full history, for moving PCs
    Bundle {
        /// The bundle file to write
        file: PathBuf,
    },
    /// One JSON object per note, kind and project
    Jsonl {
        /// The file to write
        file: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
pub enum RemoteCmd {
    /// Set the git remote of the vault
    Set {
        /// Git remote URL
        url: String,
    },
    /// Create a GitHub repo with gh (private by default) and push
    Github {
        /// Repository name
        name: String,
        /// Make the repository public
        #[arg(long)]
        public: bool,
    },
}

#[derive(Args, Debug)]
pub struct AddArgs {
    /// Short specific title, or give it with --title
    #[arg(value_name = "TITLE", required_unless_present = "title_flag", conflicts_with = "title_flag", allow_hyphen_values = true)]
    pub title: Option<String>,
    /// Words after the title become the body
    #[arg(value_name = "BODY")]
    pub rest: Vec<String>,
    /// Short specific title, the same as the positional one
    #[arg(long = "title", short = 't', value_name = "TITLE")]
    pub title_flag: Option<String>,
    /// A handoff's line of work, a new handoff replaces the live one of its track, or without one its own session's
    #[arg(long, value_name = "WORD")]
    pub track: Option<String>,
    /// Id or slug this note replaces (repeatable), needed for another session's handoff
    #[arg(long, value_name = "ID")]
    pub supersedes: Vec<String>,
    /// The user's exact words behind this note
    #[arg(long, allow_hyphen_values = true, value_name = "QUOTE")]
    pub said: Option<String>,
    /// The day they said it, default today
    #[arg(long, value_name = "DATE")]
    pub said_on: Option<String>,
    /// Kind of note (default: note, see `kind`)
    #[arg(long, short = 'k')]
    pub kind: Option<String>,
    /// Project slug (default: detected from the current directory)
    #[arg(long, short = 'p')]
    pub project: Option<String>,
    /// A global note, in no project
    #[arg(long, conflicts_with = "project")]
    pub global: bool,
    /// Tag (repeatable)
    #[arg(long = "tag", alias = "tags")]
    pub tags: Vec<String>,
    /// key=value, parsed per the kind's field type (repeatable)
    #[arg(long = "field", alias = "fields", value_name = "K=V")]
    pub fields: Vec<String>,
    /// Show it in the digest of every session
    #[arg(long, alias = "pinned")]
    pub pin: bool,
    /// Body text, "-" reads stdin
    #[arg(long, short = 'b', alias = "text", allow_hyphen_values = true)]
    pub body: Option<String>,
    /// File holding the body text
    #[arg(long, conflicts_with = "body")]
    pub body_file: Option<PathBuf>,
    /// Where the fact came from, a path or URL
    #[arg(long)]
    pub source: Option<String>,
    /// File glob relative to the project root the note applies to, like src/engine/** (repeatable)
    #[arg(long = "path-glob", alias = "paths", value_name = "GLOB")]
    pub paths: Vec<String>,
    /// One line the session digest shows for a pinned note, instead of the title's first sentence
    #[arg(long)]
    pub summary: Option<String>,
    /// When it stops holding: a date (the last day), an RFC3339 time, 3d or 12h from now, or until:<id> is closed
    #[arg(long, value_name = "WHEN")]
    pub expires: Option<String>,
    /// Short name, two to four words with hyphens, generated from the title when left out, a name that breaks the rule is repaired
    #[arg(long)]
    pub slug: Option<String>,
    /// Priority p0 to p3, the same as --field priority=P
    #[arg(long)]
    pub priority: Option<String>,
    /// Backlog state, the same as --field state=S
    #[arg(long)]
    pub state: Option<String>,
    /// Put the new item straight on the queue, the same as --state queued
    #[arg(long, conflicts_with = "state")]
    pub queue: bool,
    /// Who writes it, recorded as BREADCRUMB_SESSION would be, for an agent that shares its session with others
    #[arg(long)]
    pub by: Option<String>,
}

#[derive(Args, Debug)]
pub struct UpdateArgs {
    /// Note id or slug
    pub id: String,
    /// New title
    #[arg(long)]
    pub title: Option<String>,
    /// Rename the short name, a retitle never does and messages that used the old one stop resolving
    #[arg(long)]
    pub slug: Option<String>,
    /// New kind
    #[arg(long)]
    pub kind: Option<String>,
    /// +tag adds, -tag removes (repeatable)
    #[arg(long = "tag", alias = "tags", allow_hyphen_values = true)]
    pub tags: Vec<String>,
    /// key=value, parsed per the kind's field type (repeatable)
    #[arg(long = "field", alias = "fields", value_name = "K=V")]
    pub fields: Vec<String>,
    /// Field to remove (repeatable)
    #[arg(long)]
    pub unset: Vec<String>,
    /// New body text, replaces the old one, "-" reads stdin
    #[arg(long, allow_hyphen_values = true)]
    pub body: Option<String>,
    /// File holding the new body text
    #[arg(long, conflicts_with = "body")]
    pub body_file: Option<PathBuf>,
    /// Change one exact string in the body, refused when it occurs zero or several times
    #[arg(long, num_args = 2, value_names = ["OLD", "NEW"], allow_hyphen_values = true, conflicts_with_all = ["body", "body_file"])]
    pub replace: Vec<String>,
    /// Show it in the digest of every session
    #[arg(long, alias = "pinned", conflicts_with = "unpin")]
    pub pin: bool,
    /// Stop showing it in the digest
    #[arg(long)]
    pub unpin: bool,
    /// active or archived
    #[arg(long)]
    pub status: Option<String>,
    /// Actor recorded in backlog history
    #[arg(long)]
    pub by: Option<String>,
    /// +glob or glob adds a file glob, -glob removes it (repeatable)
    #[arg(long = "path-glob", alias = "paths", value_name = "GLOB", allow_hyphen_values = true)]
    pub paths: Vec<String>,
    /// Add a ref like commit:abc123, run:wf_1, branch:fix/x, pr:12, a bare sha reads as commit:<sha>, -type:value removes (repeatable)
    #[arg(long = "ref", alias = "refs", value_name = "REF", allow_hyphen_values = true)]
    pub refs: Vec<String>,
    /// One line the session digest shows for a pinned note
    #[arg(long)]
    pub summary: Option<String>,
    /// A date, an RFC3339 time, 3d or 12h from now, or until:<id>, `--unset expires` drops it
    #[arg(long, value_name = "WHEN")]
    pub expires: Option<String>,
    /// The user's exact words behind this note
    #[arg(long, allow_hyphen_values = true, value_name = "QUOTE")]
    pub said: Option<String>,
    /// The day they said it, default today
    #[arg(long, value_name = "DATE")]
    pub said_on: Option<String>,
    /// One line for the release notes, `ship` prints it
    #[arg(long, value_name = "LINE", allow_hyphen_values = true)]
    pub release_note: Option<String>,
    /// Id or slug this note replaces (repeatable), a handoff also unpins it and the digest stops showing it
    #[arg(long, value_name = "ID")]
    pub supersedes: Vec<String>,
    /// The same as --field priority=P
    #[arg(long, hide = true)]
    pub priority: Option<String>,
    /// The same as --field state=S
    #[arg(long, hide = true)]
    pub state: Option<String>,
    /// Move the note to this project, keeping its id
    #[arg(long, short = 'p', value_name = "SLUG")]
    pub project: Option<String>,
    /// Move the note to global, keeping its id
    #[arg(long, conflicts_with = "project")]
    pub global: bool,
}

struct Out {
    json: bool,
}

impl Out {
    fn emit(&self, text: impl AsRef<str>, data: Json) {
        if self.json {
            let t = serde_json::to_string_pretty(&data).unwrap_or_default();
            crate::usage::printed(&t);
            println!("{t}");
        } else {
            let t = text.as_ref();
            crate::usage::printed(t);
            if t.ends_with('\n') {
                print!("{t}");
            } else {
                println!("{t}");
            }
        }
    }
}

/// A parsed command line with its command path, like `land.read`, and the project it names, for the usage log.
struct Parsed {
    cli: Cli,
    path: String,
    project: Option<String>,
}

fn parse_from(args: impl IntoIterator<Item = String>) -> std::result::Result<Parsed, clap::Error> {
    use clap::{CommandFactory, FromArgMatches};
    let mut m = Cli::command().try_get_matches_from(std::iter::once("breadcrumb".to_string()).chain(args))?;
    let mut path = vec![];
    let mut project = None;
    let mut at = Some(&m);
    while let Some((name, sub)) = at.and_then(|x| x.subcommand()) {
        path.push(name.to_string());
        if let Ok(Some(p)) = sub.try_get_one::<String>("project") {
            project = Some(p.clone());
        }
        at = Some(sub);
    }
    let cli = Cli::from_arg_matches_mut(&mut m)?;
    Ok(Parsed { cli, path: path.join("."), project })
}

fn raw_args() -> Vec<String> {
    std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect()
}

/// The vault a command line names with --vault, else the one it would use.
fn vault_of(args: &[String]) -> Option<PathBuf> {
    let i = args.iter().take_while(|a| *a != "--").position(|a| a == "--vault" || a.starts_with("--vault="))?;
    let given = match args[i].split_once('=') {
        Some((_, v)) => Some(v.to_string()),
        None => args.get(i + 1).cloned(),
    };
    resolve_vault_path(given.as_deref().map(Path::new)).ok()
}

pub fn main_entry() -> i32 {
    use clap::CommandFactory;
    crate::upgrade::cleanup_old_exes();
    let args = raw_args();
    // Note: a mistyped secret command can have a pasted value as the refused word, and the usage log lives in the git synced vault, so these commands are never logged.
    let quiet = crate::forgive::path(&Cli::command(), &args).starts_with("secret");
    let eager = crate::forgive::eager(&Cli::command(), &args);
    if let Some(r) = &eager {
        eprintln!("note: read as `{}`", crate::forgive::line(r));
    }
    let parsed = parse_from(eager.clone().unwrap_or_else(|| args.clone()));
    let (p, miss) = match parsed {
        Ok(p) => {
            let miss = eager.as_ref().map(|_| ("question".to_string(), format!("read as {}", p.path.replace('.', " "))));
            (p, miss)
        }
        Err(e) => match forgiven(e, &args) {
            Ok(x) => x,
            Err((code, line)) => {
                if let Some(root) = vault_of(&args).or_else(|| resolve_vault_path(None).ok()).filter(|_| !quiet) {
                    crate::usage::record(&root, (*line).clone(), Some(&cwd()));
                    crate::usage::adapt(&root, &line);
                }
                return code;
            }
        },
    };
    let root = resolve_vault_path(p.cli.vault.as_deref()).ok().filter(|_| !quiet);
    let log = |outcome: &str, refused: Option<(String, Option<String>)>| {
        if let Some(root) = &root {
            let mut line = crate::usage::Line::new(p.path.clone(), outcome).with_project(p.project.as_deref());
            if let Some((w, h)) = &refused {
                line = line.missed(w, h.as_deref());
            } else if let Some((w, h)) = &miss {
                line = line.missed(w, Some(h));
            }
            crate::usage::record(root, line.clone(), Some(&cwd()));
            crate::usage::adapt(root, &line);
        }
    };
    if let Cmd::Hook(h) = &p.cli.cmd {
        run_hook(p.cli.vault.as_deref(), h);
        log("ok", None);
        return 0;
    }
    let json = p.cli.json;
    match run(p.cli) {
        Ok(code) => {
            log(&if code == 0 { "ok".to_string() } else { format!("exit{code}") }, None);
            code
        }
        Err(e) => {
            let msg = format!("{e:#}");
            if json {
                println!("{}", json!({ "error": msg }));
            } else {
                eprintln!("error: {msg}");
            }
            crate::usage::printed(&msg);
            let refused = crate::usage::value_miss(&e);
            log(if refused.is_some() { "bad_value" } else { crate::usage::kind_of(&msg) }, refused);
            if e.downcast_ref::<UsageError>().is_some() { 2 } else { 1 }
        }
    }
}

/// Hooks run inside every Claude Code session, so failures stay silent and the exit code is always 0.
fn run_hook(vault: Option<&Path>, h: &HookCmd) {
    let Ok(root) = resolve_vault_path(vault) else { return };
    let input = || {
        let mut stdin = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut stdin);
        crate::hooks::parse_input(&stdin)
    };
    let print = |r: Result<Option<String>>| {
        if let Ok(Some(out)) = r {
            crate::usage::printed(&out);
            println!("{out}");
        }
    };
    match h {
        HookCmd::SessionStart => print(crate::hooks::session_start(&root, &input(), &cwd()).map(Some)),
        HookCmd::Prompt => print(crate::hooks::prompt(&root, &input(), &cwd())),
        HookCmd::FileTouch => print(crate::hooks::file_touch(&root, &input(), &cwd())),
        HookCmd::Stop => print(crate::hooks::stop(&root, &input(), &cwd())),
        HookCmd::BashLease => {
            if let Some(reason) = crate::lease::check_bash(&root, &input()) {
                println!("{}", crate::lease::deny_json(&reason));
            }
        }
        HookCmd::SessionEnd { no_import } => {
            let cwd = input().cwd.unwrap_or_else(cwd);
            let _ = crate::share::auto_push(&root, &cwd);
            if let Ok(v) = Vault::open(&root)
                && (crate::hooks::needs_sync(&v) || (!no_import && crate::hooks::needs_import(&v.root)) || !crate::lifecycle::sweep_plan(&v).is_empty())
            {
                let _ = crate::hooks::spawn_background(&v.root, !no_import);
            }
        }
        HookCmd::Background { no_import } => {
            if let Err(e) = crate::hooks::background(&root, !no_import) {
                eprintln!("background: {e:#}");
            }
        }
    }
}

fn settings_path(p: Option<PathBuf>) -> Result<PathBuf> {
    match p {
        Some(p) => Ok(crate::util::absolutize(&p)),
        None => crate::hooks::default_settings_path(),
    }
}

fn hooks_text(r: &crate::hooks::HookChange) -> String {
    let line = |name: &str, c: &Option<String>| format!("  {name:<16} {}", c.as_deref().unwrap_or("(not installed)"));
    [
        r.settings.clone(),
        line("SessionStart", &r.session_start),
        line("SessionEnd", &r.session_end),
        line(crate::hooks::PROMPT_EVENT, &r.prompt),
        line(crate::hooks::FILE_EVENT, &r.file_touch),
        line(crate::hooks::STOP_EVENT, &r.stop),
        line("PreToolUse Bash", &r.bash_lease),
    ]
    .join("\n")
}

fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn scope_label(s: &Scope) -> String {
    s.label()
}

/// From the session file Claude Code keeps, else from the first SessionStart hook the vault saw.
fn session_start(root: &Path) -> Option<chrono::DateTime<chrono::Utc>> {
    crate::session::started().or_else(|| {
        let st = crate::recall::load_session(root, &crate::session::current()?);
        chrono::DateTime::from_timestamp(st.started, 0).filter(|_| st.started > 0)
    })
}

fn notes_json(notes: &[crate::note::Note]) -> Json {
    Json::Array(notes.iter().map(|n| n.to_json()).collect())
}

pub fn run(cli: Cli) -> Result<i32> {
    let writer = match &cli.cmd {
        Cmd::Add(a) => a.by.clone(),
        Cmd::Update(u) => u.by.clone(),
        _ => None,
    };
    crate::session::as_writer(writer.as_deref(), || run_cmd(cli))
}

fn run_cmd(cli: Cli) -> Result<i32> {
    let out = Out { json: cli.json };
    let root = resolve_vault_path(cli.vault.as_deref())?;
    let open = || Vault::open(&root);
    let cwd = cwd();
    match cli.cmd {
        Cmd::Init { remote } => {
            let (v, rep) = Vault::init(&root, remote.as_deref())?;
            let text = if rep.created_files.is_empty() {
                format!("vault at {} is already complete", path_str(&v.root))
            } else {
                format!("initialized vault at {} ({} files added{})", path_str(&v.root), rep.created_files.len(), if rep.committed { ", committed" } else { "" })
            };
            out.emit(text, json!({"vault": path_str(&v.root), "created_files": rep.created_files, "git_initialized": rep.git_initialized, "committed": rep.committed}));
        }
        Cmd::Where => {
            let w = export::where_info(&root, &cwd);
            let text = if w.exists {
                format!(
                    "vault:   {}\nproject: {}\ngit:     {}\nremote:  {}\ndirty:   {}\nnotes:   {}\ncommits: {}",
                    w.vault,
                    w.project.clone().unwrap_or_else(|| "(none, global)".into()),
                    w.git,
                    w.remote.clone().unwrap_or_else(|| "(none)".into()),
                    w.dirty,
                    w.notes,
                    w.commits
                )
            } else {
                format!("vault:   {} (does not exist, run `breadcrumb init`)", w.vault)
            };
            out.emit(text, serde_json::to_value(&w)?);
        }
        Cmd::Project(pc) => project_cmd(&out, &open()?, pc, &cwd)?,
        Cmd::Add(a) => {
            if let Some(t) = &a.title {
                if t.starts_with('-')
                    && !a.rest.is_empty()
                    && let Some((m, _)) = mistyped_flag()
                {
                    return Err(UsageError(m).into());
                }
                not_a_flag(t, "add <flags>")?;
            }
            if !a.rest.is_empty() && (a.body.is_some() || a.body_file.is_some()) {
                return Err(UsageError(format!("words after the title and --body both give the body, put \"{}\" in --body or quote it into the title", a.rest.join(" "))).into());
            }
            let v = open()?;
            let project = ops::target_project(&v, a.project.as_deref(), a.global, &cwd)?;
            let new_project = match &project {
                Some(p) => v.load_project(p)?.is_none(),
                None => false,
            };
            let links = a.supersedes.into_iter().map(|to| crate::note::Link { to, rel: ops::SUPERSEDES.into() }).collect();
            let judgment = a.kind.as_deref().is_some_and(|k| k.trim() == crate::judge::JUDGMENT);
            let req = AddReq {
                title: a.title.or(a.title_flag).unwrap_or_default(),
                kind: a.kind,
                project,
                tags: a.tags,
                fields: ops::with_field(ops::with_field(ops::with_said(ops::with_field(ops::with_field(ops::parse_field_args(&a.fields)?, crate::digest::SUMMARY_KEY, a.summary), crate::note::EXPIRES_KEY, a.expires), a.said, a.said_on), "priority", a.priority), "state", a.state.or(a.queue.then(|| "queued".to_string()))),
                pinned: a.pin,
                body: if a.rest.is_empty() { read_body_arg(a.body, a.body_file)? } else { Some(a.rest.join(" ")) },
                source: a.source,
                links,
                paths: a.paths,
                slug: a.slug,
                track: a.track,
                require_existing_project: false,
            };
            let (n, slug_note) = if judgment {
                let j = crate::judge::add(&v, req)?;
                if j.counted {
                    let mut text = j.text();
                    if let Some(m) = &j.slug_note {
                        text.push_str(&format!("\n{m}"));
                    }
                    out.emit(text, j.json());
                    return Ok(0);
                }
                (j.note, j.slug_note)
            } else {
                ops::add_noted(&v, req)?
            };
            let mut created = if new_project { format!("\n(created new project {})", n.scope_label()) } else { String::new() };
            if let Some(m) = slug_note {
                created.push_str(&format!("\n{m}"));
            }
            if ops::is_pref(&n) && !n.pinned {
                created.push_str(&format!("\n{}, `breadcrumb update {} --pin`", ops::PIN_HINT, n.id));
            }
            if ops::lacks_quote(&n) {
                created.push_str(&format!("\n{}", ops::SAID_HINT));
            }
            for h in [crate::kind::kind_hint(&n).map(String::from), ops::paths_hint(&n)].into_iter().flatten() {
                created.push_str(&format!("\n{h}"));
            }
            let alike = ops::similar(&v, &n);
            if let Some(h) = ops::similar_hint(&alike) {
                created.push_str(&format!("\n{h}"));
            }
            if let Some(h) = ops::pref_hint(&n, &ops::pref_overlap(&v, &n, &alike.iter().map(|x| x.note.id.clone()).collect::<Vec<_>>())) {
                created.push_str(&format!("\n{h}"));
            }
            if n.kind == ops::HANDOFF {
                created.push_str(&format!("\n{}", crate::lifecycle::handoff_report(&v, &n, false)));
            }
            if let Some(h) = crate::judge::unrated_hint(&n, false) {
                created.push_str(&format!("\n{h}"));
            }
            let name = n.slug().map(|s| format!("  [{s}]")).unwrap_or_default();
            let landed = ops::landed(&n).map(|l| format!("  {l}")).unwrap_or_default();
            let mut data = n.to_json();
            if let Json::Object(o) = &mut data {
                o.entry("notices").or_insert(json!(created.lines().filter(|l| !l.is_empty()).collect::<Vec<_>>()));
                if judgment {
                    o.insert("counted".into(), false.into());
                }
            }
            out.emit(format!("added {}  {}  {}  {}{name}{landed}{created}", n.id, n.kind, n.scope_label(), n.title), data);
        }
        Cmd::Get { id, full, body, tail, .. } => {
            let v = open()?;
            let n = v.get(&id)?;
            let all = v.load_notes();
            let mut data = n.to_json();
            if let Json::Object(o) = &mut data {
                o.entry("inbound").or_insert(format::inbound_json(&n, &all));
            }
            let merged = crate::merge::notice(&n, &all);
            let drift = if body { None } else { crate::drift::get_line(&v, &n, &cwd) };
            if let (Json::Object(o), Some(d)) = (&mut data, &drift) {
                o.insert("paths_changed".into(), json!(d));
            }
            let text = if body {
                if let Some(m) = merged.as_ref().filter(|_| !out.json) {
                    eprintln!("{m}");
                }
                let (text, cut) = format::body_only(&n, tail);
                if let Some(c) = cut.filter(|_| !out.json) {
                    eprintln!("{c}");
                }
                text
            } else {
                let shown = tail.map(|t| format::tailed(&n, t)).or_else(|| if full { None } else { format::handoff_short(&n) });
                let shown = shown.as_ref().unwrap_or(&n);
                let notice = question::notice(&n);
                let written = crate::session::written_line(&n).map(|w| format!("\n{w}\n")).unwrap_or_default();
                let note = if full { format::note_full(shown) } else { format::note_reading(shown) };
                let lead = merged.map(|m| format!("{m}\n\n")).unwrap_or_default();
                let drift = drift.map(|d| format!("\n{d}\n")).unwrap_or_default();
                format!("{lead}{note}{written}{}{}{notice}{drift}", format::inbound_text(&n, &all), if notice.is_empty() { "" } else { "\n" })
            };
            out.emit(text, data);
        }
        Cmd::Update(u) => {
            let v = open()?;
            let pinned = if u.pin { Some(true) } else if u.unpin { Some(false) } else { None };
            let source = if u.body_file.is_some() { Some("the body file") } else if u.body.as_deref() == Some("-") { Some("stdin") } else { None };
            let body = read_body_arg(u.body, u.body_file)?;
            if let Some(src) = source
                && body.as_deref().is_some_and(|b| b.trim().is_empty())
            {
                bail!("{src} was empty, the body stays as it is, --body \"\" empties it");
            }
            let (n, notes) = ops::update_noted(
                &v,
                &u.id,
                UpdateReq {
                    title: u.title,
                    kind: u.kind,
                    tags: u.tags,
                    fields: ops::with_field(ops::with_said(ops::with_field(ops::with_field(ops::parse_field_args(&u.fields)?, crate::digest::SUMMARY_KEY, u.summary), crate::note::EXPIRES_KEY, u.expires), u.said, u.said_on), backlog::RELEASE_NOTE_KEY, u.release_note).into_iter().chain(ops::with_field(ops::with_field(vec![], "priority", u.priority), "state", u.state)).collect(),
                    unset: u.unset,
                    body,
                    replace: u.replace.first().cloned().zip(u.replace.get(1).cloned()),
                    pinned,
                    status: u.status,
                    links: None,
                    by: u.by,
                    paths: u.paths,
                    refs: u.refs,
                    slug: u.slug,
                    supersedes: u.supersedes.clone(),
                    by_user: !backlog::in_session(),
                    ..Default::default()
                },
            )?;
            let target = if u.global { Some(None) } else { u.project.as_deref().map(Some) };
            let (n, ignored) = match target {
                Some(t) => match ops::rehome(&v, &n.id, t)? {
                    Some(m) => {
                        let line = format!("\nmoved to {}", m.project.as_deref().unwrap_or("global"));
                        (m, line)
                    }
                    None => (n, String::new()),
                },
                None => (n, String::new()),
            };
            let notes: String = notes.iter().map(|m| format!("\n{m}")).collect();
            out.emit(format!("updated {}  {}{notes}{}{ignored}", n.id, n.title, crate::lifecycle::superseded_text(&v, &u.supersedes)), n.to_json());
        }
        Cmd::Append { id, text, body, by, .. } => {
            let text = text.or(body).unwrap_or_default();
            not_a_flag(&text, &format!("append {id}"))?;
            let text = read_body_arg(Some(text), None)?.unwrap_or_default();
            let (n, who) = crate::session::as_writer(by.as_deref(), || -> Result<_> {
                let n = ops::append(&open()?, &id, &text)?;
                Ok((n, crate::session::writer_signature().map(|w| format!(" as {w}")).unwrap_or_default()))
            })?;
            out.emit(format!("appended to {}{who}  {}", n.id, n.title), n.to_json());
        }
        Cmd::Slugs { backfill, open_only, project, yes } => {
            let v = open()?;
            let sel = ScopeArgs { project, ..Default::default() }.sel();
            let opts = crate::slug::Backfill { open_only, project: sel.project.map(|p| p.trim().to_string()), global: sel.global, write: yes };
            if backfill {
                let named = crate::slug::backfill(&v, &opts)?;
                out.emit(crate::slug::backfill_text(&named, yes), Json::Array(named.iter().map(|n| json!({"slug": n.slug(), "id": n.id, "title": n.title})).collect()));
            } else {
                let named: Vec<_> = v.load_notes().into_iter().filter(|n| n.slug().is_some() && opts.covers(n)).collect();
                let text: Vec<String> = named.iter().map(|n| format!("{}  {}", n.handle(), crate::format::short_title(&n.title))).collect();
                out.emit(text.join("\n"), Json::Array(named.iter().map(|n| json!({"slug": n.slug(), "id": n.id, "title": n.title})).collect()));
            }
        }
        Cmd::Verify { ids, .. } => {
            let ns = ops::verify(&open()?, &ids)?;
            let text: Vec<String> = ns.iter().map(|n| format::ack("verified", n)).collect();
            out.emit(text.join("\n"), Json::Array(ns.iter().map(|n| n.to_json()).collect()));
        }
        Cmd::Link { from, to, rel, remove, .. } => link_cmd(&out, &open()?, &from, &to, rel.as_deref(), remove)?,
        Cmd::Merge { notes, undo, .. } => {
            let v = open()?;
            let ids: Vec<&String> = notes.iter().filter(|n| !n.eq_ignore_ascii_case("into")).collect();
            match (undo, ids.as_slice()) {
                (true, [dup]) => {
                    let u = crate::merge::unmerge(&v, dup)?;
                    out.emit(crate::merge::unmerged_text(&u), json!({"restored": u.dup.id, "from": u.keep.as_ref().map(|k| k.id.clone()), "left": u.left}));
                }
                (false, [dup, keep]) => {
                    let m = crate::merge::merge(&v, dup, keep)?;
                    out.emit(crate::merge::merged_text(&m), json!({"merged": m.dup.id, "into": m.keep.id, "body_skipped": m.skipped}));
                }
                (true, _) => bail!("merge --undo takes the merged note only, like `breadcrumb merge --undo DUP`"),
                (false, _) => bail!("merge takes the duplicate and the note that stays, like `breadcrumb merge DUP KEEP`, or --undo DUP"),
            }
        }
        Cmd::Unlink { from, to, rel, .. } => link_cmd(&out, &open()?, &from, &to, rel.as_deref(), true)?,
        Cmd::Archive { id, .. } => {
            let n = ops::set_status(&open()?, &id, "archived")?;
            out.emit(format!("archived {}  {}", n.id, n.title), n.to_json());
        }
        Cmd::Unarchive { id, .. } => {
            let n = ops::set_status(&open()?, &id, "active")?;
            out.emit(format!("unarchived {}  {}", n.id, n.title), n.to_json());
        }
        Cmd::Delete { id, yes, .. } => {
            let v = open()?;
            if !yes {
                let n = v.get(&id)?;
                bail!("refusing to delete {} '{}' without --yes", n.id, n.title);
            }
            let n = ops::delete(&v, &id)?;
            out.emit(format!("deleted {}  {} (still in git history)", n.id, n.title), json!({"deleted": n.id, "title": n.title}));
        }
        Cmd::List { scope, filter } => {
            let v = open()?;
            let sc = ops::resolve_scope(&v, &scope.sel(), &cwd)?;
            let f = filter.filter()?;
            let notes = ops::list(&v, &sc, &f)?;
            let me = crate::session::current();
            let text = if f.since.is_some() || f.others { format::recent_text(&notes, f.since.as_ref(), me.as_deref()) } else { format::notes_text(&notes) };
            out.emit(text, notes_json(&notes));
        }
        Cmd::Recent { scope, mut filter } => {
            let v = open()?;
            let sc = ops::resolve_scope(&v, &scope.sel(), &cwd)?;
            if filter.since.is_none() {
                let start = session_start(&root).ok_or_else(|| anyhow::anyhow!("this session's start time is unknown, use `list --since 2h` instead"))?;
                filter.since = Some(crate::util::fmt_time(&start));
            }
            filter.others = true;
            let f = filter.filter()?;
            let notes = ops::list(&v, &sc, &f)?;
            let me = crate::session::current();
            out.emit(format::recent_text(&notes, f.since.as_ref(), me.as_deref()), notes_json(&notes));
        }
        Cmd::Search { query, scope, filter } => {
            let v = open()?;
            let sc = ops::resolve_scope(&v, &scope.sel(), &cwd)?;
            let q = query.join(" ");
            let r = ops::search(&v, &q, &sc, &filter.filter()?)?;
            let hits: Vec<Json> = r
                .hits
                .iter()
                .map(|h| json!({"id": h.note.id, "kind": h.note.kind, "project": h.note.project, "title": h.note.title, "score": h.score, "snippet": h.snippet, "matched_terms": h.matched_terms, "exact": h.exact_whole || (r.terms <= 1 && h.exact > 0)}))
                .collect();
            out.emit(format::search_text(&r, &scope_label(&sc)), json!({"query": q, "scope": sc.label(), "fell_back_to_or": r.fell_back_to_or, "total": r.total, "hits": hits, "projects": r.projects.iter().map(format::project_json).collect::<Vec<_>>()}));
        }
        Cmd::Context { project, global, limit } => {
            let v = open()?;
            let p = ops::digest_project(&v, project.as_deref(), global, &cwd)?;
            let text = ops::context(&v, p.as_deref(), limit.unwrap_or_else(|| crate::digest::recent_rows(&v, p.as_deref(), crate::digest::CONTEXT_RECENT)))?;
            out.emit(&text, json!({"project": p, "markdown": text}));
        }
        Cmd::Kind { cmd } => kind_cmd(&out, &open()?, cmd.unwrap_or(KindCmd::List))?,
        Cmd::Import(ic) => {
            let v = open()?;
            let mut quiet = false;
            let mut tail = String::new();
            let rep = match ic {
                ImportCmd::Claude { claude_dir, dry_run, project_map, quiet: q, retire_index } => {
                    quiet = q;
                    let claude_dir = match claude_dir {
                        Some(d) => crate::util::absolutize(&d),
                        None => importer::default_claude_dir().context("cannot determine home directory, pass --claude-dir")?,
                    };
                    let rep = importer::import_claude(&v, &importer::ClaudeOpts { claude_dir: claude_dir.clone(), dry_run, project_map: importer::parse_project_map(&project_map)? })?;
                    let dirs = importer::memory_dirs(rep.items.iter().map(|i| i.source.as_str()));
                    if retire_index {
                        for p in importer::retire_indexes(&claude_dir, &dirs, dry_run)? {
                            tail.push_str(&format!("{} {}\n", if dry_run { "would retire" } else { "retired" }, path_str(&p)));
                        }
                    } else if !importer::live_indexes(&claude_dir, &dirs).is_empty() {
                        tail.push_str(importer::RETIRE_HINT);
                        tail.push('\n');
                    }
                    rep
                }
                ImportCmd::Files { path, project, kind, tags, dry_run } => importer::import_files(&v, &importer::FilesOpts { path, project, kind, tags, dry_run })?,
            };
            match (quiet, rep.quiet_line()) {
                (true, None) => {}
                (true, Some(line)) => out.emit(line, rep.to_json()),
                (false, _) => out.emit(format!("{}{tail}", rep.table()), rep.to_json()),
            }
        }
        Cmd::Export(ec) => {
            let v = open()?;
            match ec {
                ExportCmd::Bundle { file } => {
                    let f = export::bundle(&v, &file)?;
                    out.emit(format!("wrote bundle {}\nrestore on another PC with: breadcrumb restore {}", path_str(&f), path_str(&f)), json!({"bundle": path_str(&f)}));
                }
                ExportCmd::Jsonl { file } => {
                    let (f, n) = export::jsonl(&v, &file)?;
                    out.emit(format!("wrote {n} notes to {}", path_str(&f)), json!({"file": path_str(&f), "notes": n}));
                }
            }
        }
        Cmd::Restore { bundle, to } => {
            let target = match to {
                Some(t) => t,
                None => root.clone(),
            };
            let (dir, remote) = export::restore(&bundle, &target)?;
            let mut text = format!("restored vault to {}", path_str(&dir));
            match &remote {
                Some(r) => text.push_str(&format!("\norigin set to {r}")),
                None => text.push_str("\nno remote recorded, set one with `breadcrumb remote set <url>`"),
            }
            text.push_str("\nnext: run `breadcrumb project link <slug>` in each project directory on this PC");
            out.emit(text, json!({"vault": path_str(&dir), "remote": remote}));
        }
        Cmd::Remote(rc) => {
            let mut v = open()?;
            match rc {
                RemoteCmd::Set { url } => {
                    export::remote_set(&mut v, &url)?;
                    out.emit(format!("origin set to {url}"), json!({"remote": url}));
                }
                RemoteCmd::Github { name, public } => {
                    let url = export::remote_github(&mut v, &name, public)?;
                    out.emit(format!("created GitHub repo and pushed, origin {url}"), json!({"remote": url}));
                }
            }
        }
        Cmd::Sync { message } => {
            let r = export::sync(&open()?, message.as_deref())?;
            let text = format!("{}{}", if r.committed { "committed pending changes\n" } else { "" }, r.message);
            out.emit(text, serde_json::to_value(&r)?);
        }
        Cmd::Mcp { tools: true } => out.emit(crate::mcp::tools_text(), json!({"tools": crate::mcp::tool_defs()})),
        Cmd::Mcp { tools: false } => {
            crate::mcp::run_stdio(root, cwd)?;
        }
        Cmd::McpConfig => {
            let exe = std::env::current_exe().context("cannot determine the breadcrumb executable path")?;
            let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
            let exe = path_str(&exe);
            let quoted = if exe.contains(' ') { format!("\"{exe}\"") } else { exe.clone() };
            let cmd = format!("claude mcp add --scope user breadcrumb -- {quoted} mcp");
            out.emit(&cmd, json!({"command": cmd, "exe": exe}));
        }
        Cmd::Doctor { fix: true, yes, .. } => {
            let v = open()?;
            let changes = crate::fix::plan(&v);
            let applied = if yes { Some(crate::fix::apply(&v, &changes)?) } else { None };
            let expired = if yes { crate::lifecycle::sweep(&v)? } else { crate::lifecycle::sweep_plan(&v) };
            let driver = crate::share::driver_fix(&cwd, yes);
            let text = format!("{}{}{}", crate::fix::text(&changes, applied), crate::lifecycle::sweep_text(&expired, yes), driver.as_deref().unwrap_or_default());
            out.emit(text, json!({"applied": applied, "changes": changes, "expired": expired, "merge_driver": driver}));
        }
        Cmd::Doctor { severity, scope, .. } => {
            let v = open()?;
            let min = severity.as_deref().map(crate::doctor::parse_severity).transpose()?;
            let sel = scope.sel();
            let sc = crate::doctor::scope_of(&v, sel.project.as_deref(), sel.global, sel.all, &cwd)?;
            let run = crate::doctor::run_at(&v, &sc, crate::importer::default_claude_dir().as_deref(), &cwd);
            let errors = run.errors();
            out.emit(run.text(min, "`--all`"), json!({"notes": run.checked, "scope": sc.label(), "errors": errors, "problems": run.shown(min)}));
            return Ok(if errors > 0 { 1 } else { 0 });
        }
        Cmd::Usage { days, project } => {
            let v = open()?;
            let r = crate::usage::report(&v.root, days, project.as_deref());
            out.emit(r.text(), serde_json::to_value(&r)?);
        }
        Cmd::Stats { prompt, file } => {
            let st = crate::stats::collect(&open()?.root, &cwd, prompt.as_deref(), file.as_deref())?;
            out.emit(crate::stats::text(&st), crate::stats::json(&st));
        }
        Cmd::Guide => out.emit(crate::guide::AGENTS_MD, json!({"guide": crate::guide::AGENTS_MD})),
        Cmd::Idea { title, body, project, global, tags, priority } => {
            not_a_flag(&title, "idea <flags>")?;
            let v = open()?;
            let project = ops::target_project(&v, project.as_deref(), global, &cwd)?;
            let body = read_body_arg(body, None)?;
            let n = backlog::capture_idea(&v, &title, body, project, tags, priority, false)?;
            out.emit(format!("captured idea {}  {}", n.handle(), n.title), n.to_json());
        }
        Cmd::Env { scope, all_machines } => {
            let v = open()?;
            let sc = ops::resolve_scope(&v, &scope.sel(), &cwd)?;
            let machine = (!all_machines).then(crate::util::machine_name);
            let notes = ops::env_facts(&v, &sc, machine.as_deref())?;
            out.emit(format::env_table(&notes, machine.as_deref()), notes_json(&notes));
        }
        Cmd::Board { scope, kind, assignee, include_closed, states } => {
            let v = open()?;
            let sc = ops::resolve_scope(&v, &scope.sel(), &cwd)?;
            let states = states.iter().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).map(|s| if s == backlog::BUILDING || s == backlog::WAITING { Ok(s) } else { backlog::check_state(&s).map_err(|e| anyhow::anyhow!("{e}, {} or {}", backlog::BUILDING, backlog::WAITING)) }).collect::<Result<Vec<_>>>()?;
            let include_closed = include_closed || states.iter().any(|s| backlog::is_closed(s));
            let f = BoardFilter { kind, assignee, include_closed };
            let mut cols = backlog::board(&v, &sc, &f)?;
            let unmatched = backlog::filtered_empty(&v, &sc, &f, &cols)?;
            let shown = |c: &backlog::Column| states.contains(&c.state);
            let elsewhere: Vec<String> = cols.iter().filter(|c| !shown(c)).filter_map(|c| Some(c.items.iter().filter(|i| states.contains(&i.state)).count()).filter(|k| *k > 0).map(|k| format!("{} ({k})", c.state))).collect();
            if !states.is_empty() {
                cols.retain(shown);
            }
            let text = if !states.is_empty() && cols.iter().all(|c| c.items.is_empty()) {
                let named = match states.split_last() {
                    Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
                    _ => states.join(""),
                };
                let tail = if elsewhere.is_empty() {
                    "without --state the board shows every column".to_string()
                } else {
                    let cols: Vec<&str> = elsewhere.iter().map(|e| e.split(' ').next().unwrap_or_default()).collect();
                    format!("its {named} items sit in the {} column{}, add {} to --state", elsewhere.join(" and "), if elsewhere.len() == 1 { "" } else { "s" }, cols.join(","))
                };
                format!("# Board: {}\n\nNo items in {named}, {tail}\n", sc.label())
            } else if let Some(why) = unmatched {
                format!("# Board: {}

{why}", sc.label())
            } else {
                backlog::board_text(&cols, &sc.label())
            };
            out.emit(text, json!({"scope": sc.label(), "columns": cols}));
        }
        Cmd::Queue { id, top, after, by, .. } => {
            let pos = match (top, after) {
                (true, _) => QueuePos::Top,
                (_, Some(a)) => QueuePos::After(a),
                _ => QueuePos::End,
            };
            let n = backlog::queue(&open()?, &id, pos, by.as_deref())?;
            out.emit(format!("queued {}", backlog::item_summary(&n)), n.to_json());
        }
        Cmd::Next { scope, assignee, claim, by } => {
            let v = open()?;
            let sc = ops::resolve_scope(&v, &scope.sel(), &cwd)?;
            let me = backlog::session_name(by.as_deref());
            let claim_by = if claim { Some(me.clone().unwrap_or_else(|| backlog::DEFAULT_ACTOR.to_string())) } else { None };
            let pick = backlog::claim_scope(&sc, claim);
            match backlog::next_notice(&v, &pick, assignee.as_deref(), claim_by.as_deref(), me.as_deref())? {
                Some((n, notice)) => {
                    let head = if claim_by.is_some() { "claimed" } else { "next" };
                    let mut text = format!("{head}: {}{}\n{notice}", backlog::item_summary(&n), backlog::outside_mark(&sc, &n));
                    if !n.body.trim().is_empty() {
                        text.push('\n');
                        text.push_str(n.body.trim());
                        text.push('\n');
                    }
                    out.emit(text, n.to_json());
                }
                None => out.emit(backlog::nothing_next_text(&v, &pick, &sc, assignee.as_deref(), me.as_deref())?, Json::Null),
            }
        }
        Cmd::Lease { name, by, force, release: true, .. } => {
            let was_held = crate::lease::release(&root, &name, by.as_deref(), force)?;
            let text = if was_held { format!("released {name}") } else { format!("no lease holds {name}") };
            out.emit(text, json!({"name": name, "released": was_held}));
        }
        Cmd::Lease { name, by, ttl, note, path, force, release: false } => {
            let t = crate::lease::take(&root, crate::lease::TakeReq { name: &name, by: by.as_deref(), ttl: ttl.as_deref(), note: note.as_deref(), path: path.as_deref(), force })?;
            let verb = if t.renewed { "renewed" } else { "leased" };
            let from = t.took_from.as_deref().map(|w| format!(", taken over from {w}")).unwrap_or_default();
            out.emit(format!("{verb} {}{from}", crate::lease::line(&t.lease)), json!({"lease": t.lease, "renewed": t.renewed, "took_from": t.took_from}));
        }
        Cmd::Land(args) => {
            let v = open()?;
            let project = ops::target_project(&v, args.project.as_deref(), false, &cwd)?;
            let o = crate::land::run(&v, project.as_deref(), args.into_req()?)?;
            out.emit(o.text, o.data);
        }
        Cmd::Leases => {
            let all = crate::lease::active(&root)?;
            let text = if all.is_empty() { "no leases on this machine".to_string() } else { all.iter().map(crate::lease::line).collect::<Vec<_>>().join("\n") };
            out.emit(text, serde_json::to_value(&all)?);
        }
        Cmd::Claim { id, by, force, release: true, project, keep_state } => {
            let opts = backlog::ReleaseOpts { force, keep_state, note: None };
            release_cmd(&out, &open()?, &cwd, &id, by.as_deref(), &opts, project.as_deref())?
        }
        Cmd::Claim { id, by, force, release: false, project, .. } => {
            let v = open()?;
            if let Some(h) = crate::lifecycle::claim_handoff(&v, &id, track_project(&v, &id, project.as_deref(), &cwd)?.as_deref(), by.as_deref(), false, force)? {
                out.emit(crate::lifecycle::take_text(&h, false), h.to_json());
            } else {
                let by = backlog::session_name(by.as_deref()).unwrap_or_else(|| backlog::DEFAULT_ACTOR.to_string());
                let notice = question::notice(&v.get(&id)?);
                let n = backlog::claim(&v, &id, &by, force)?;
                out.emit(format!("claimed {}\n{notice}", backlog::item_summary(&n)), n.to_json());
            }
        }
        Cmd::Ask { id, text, options, multi, free, soft, by, project } => {
            let v = open()?;
            let (id, text) = match text {
                Some(t) => (Some(id), t),
                None if v.get(&id).is_ok_and(|n| backlog::is_item(&n)) => bail!("{id} is an item, give the question after it: `breadcrumb ask {id} \"...\"`"),
                None => (None, id),
            };
            let project = if id.is_none() { ops::target_project(&v, project.as_deref(), false, &cwd)? } else { None };
            let req = question::AskReq { id, text, options: question::parse_options(&options), multi, free, soft, by, project };
            let (n, q) = question::ask(&v, req)?;
            out.emit(question::asked_line(&n, &q), n.to_json());
        }
        Cmd::Questions { scope, answered } => {
            let v = open()?;
            let notes = question_scope(&v, &scope, &cwd)?;
            let open_qs = question::open_in(&notes);
            let mut text = String::new();
            for (n, q) in &open_qs {
                text.push_str(&question::render(n, q));
            }
            let elsewhere = question::elsewhere_line(&v.load_notes(), &notes);
            if text.is_empty() && !elsewhere.is_empty() {
                text.push_str("no open questions here, ");
            }
            text.push_str(&elsewhere);
            let unseen: Vec<&Note> = notes.iter().filter(|n| question::answered_unseen(n)).collect();
            if answered {
                for n in &unseen {
                    text.push_str(&question::notice(n));
                }
            }
            if text.is_empty() {
                text = "no open questions\n".to_string();
            }
            let data = json!({"open": open_qs.iter().map(|(n, q)| json!({"qid": question::qid(n, q), "item": n.id, "question": q})).collect::<Vec<_>>(), "unseen_answers": unseen.iter().map(|n| n.id.clone()).collect::<Vec<_>>()});
            out.emit(text, data);
        }
        Cmd::Answer { qid, choices, text, replace, scope, by } => {
            let v = open()?;
            let by = by.unwrap_or_else(|| backlog::DEFAULT_ACTOR.to_string());
            match qid {
                Some(qid) => {
                    let picks = question::parse_choices(&choices)?;
                    let (n, q) = question::answer(&v, &qid, &picks, text.as_deref(), &by, replace)?;
                    out.emit(format!("answered {}: {}", question::qid(&n, &q), q.answer_text()), n.to_json());
                }
                None => return answer_walk(&out, &v, &scope, &cwd, &by),
            }
        }
        Cmd::Ack { id, defer: true, by, .. } => {
            let by = backlog::session_name(by.as_deref()).unwrap_or_else(|| backlog::DEFAULT_ACTOR.to_string());
            match question::defer(&open()?, &id, &by)? {
                Some(n) => out.emit(format!("deferred the answers on {}, off the digest until a session claims it", backlog::item_summary(&n)), n.to_json()),
                None => out.emit(format!("{id} has no answer to defer"), Json::Null),
            }
        }
        Cmd::Ack { id, by, .. } => {
            let by = backlog::session_name(by.as_deref()).unwrap_or_else(|| backlog::DEFAULT_ACTOR.to_string());
            match question::ack(&open()?, &id, &by)? {
                Some(n) => out.emit(format!("acknowledged the answers on {}", backlog::item_summary(&n)), n.to_json()),
                None => out.emit(format!("{id} has no unacknowledged answer"), Json::Null),
            }
        }
        Cmd::Unask { qid, by, .. } => {
            let by = backlog::session_name(by.as_deref()).unwrap_or_else(|| backlog::DEFAULT_ACTOR.to_string());
            let n = question::withdraw(&open()?, &qid, &by)?;
            out.emit(format!("withdrew the question on {}", backlog::item_summary(&n)), n.to_json());
        }
        Cmd::Release { id, by, force, project, assignee, keep_state, note } => {
            let opts = backlog::ReleaseOpts { force, keep_state, note };
            let v = open()?;
            match (id, assignee) {
                (_, Some(who)) => {
                    let by = backlog::session_name(by.as_deref()).unwrap_or_else(|| backlog::DEFAULT_ACTOR.to_string());
                    let done = backlog::release_held_by(&v, &who, &by, &opts)?;
                    let text = if done.is_empty() { format!("{who} holds no open items") } else { done.iter().map(backlog::Released::text).collect::<Vec<_>>().join("\n") };
                    out.emit(text, Json::Array(done.iter().map(|r| json!({"note": r.note.to_json(), "requeued": r.requeued})).collect()));
                }
                (Some(id), None) => release_cmd(&out, &v, &cwd, &id, by.as_deref(), &opts, project.as_deref())?,
                (None, None) => bail!("release takes an item id, or --assignee <name> for every item a name holds"),
            }
        }
        Cmd::Move { ids, state, position, resolution, shipped_in, by, check, steps, release_note, refs, note, .. } => {
            if let Some(pos) = backlog::queue_position(&state, position.as_deref())? {
                let [id] = ids.as_slice() else {
                    bail!("position takes one id, it would put each of them in the same place");
                };
                let n = backlog::queue(&open()?, id, pos, by.as_deref())?;
                out.emit(backlog::item_summary(&n), n.to_json());
                return Ok(0);
            }
            let check = check.as_deref().map(backlog::Check::parse).transpose()?;
            let req = MoveReq { state, resolution, shipped_in, by, check, refs, steps, release_note, note, by_user: !backlog::in_session(), ..Default::default() };
            let moved_json = |r: &backlog::MoveResult| json!({"from": r.from, "to": r.to, "changed": r.changed, "unmet_acceptance": r.unmet, "warnings": r.warnings, "replaced_steps": r.replaced, "waiting_for_user": waiting_json(r), "left_for_user": steps_json(&r.kept_for_user), "note": r.note.to_json()});
            if let [id] = ids.as_slice() {
                let r = backlog::move_item(&open()?, id, req)?;
                out.emit(backlog::move_text(&r), moved_json(&r));
                return Ok(0);
            }
            let code = emit_moves(&out, &backlog::move_items(&open()?, &ids, &req)?, moved_json);
            if code != 0 {
                return Ok(code);
            }
        }
        Cmd::Pin { ids, .. } => pin_cmd(&out, &open()?, &ids, true)?,
        Cmd::Unpin { ids, .. } => pin_cmd(&out, &open()?, &ids, false)?,
        Cmd::Pins { scope } => {
            let v = open()?;
            let sc = ops::resolve_scope(&v, &scope.sel(), &cwd)?;
            let notes = ops::list(&v, &sc, &Filter { pinned: true, ..Default::default() })?;
            let eff = crate::config::Effective::load(&v);
            let pins = crate::pins::review(&notes, |n| eff.of(n.project.as_deref()).pin_review_days);
            let days = eff.of(sc.project()).pin_review_days;
            out.emit(crate::pins::text(&pins, &sc.label(), days), json!({"scope": sc.label(), "review_days": days, "pins": pins}));
        }
        Cmd::Ship { range, repo, project, shipped_in, yes, by } => {
            if !range.contains("..") {
                bail!("'{range}' is one ref and would read its whole history, give a range like origin/main..dev");
            }
            let v = open()?;
            let slug = workflow::resolve_project(&v, project.as_deref(), &cwd)?;
            let repo = crate::map::repo_for(&v, &slug, repo.as_deref(), &cwd)?;
            let commits = crate::ship::commits(&repo, &range).map_err(|e| {
                let line = e.lines().next().unwrap_or_default().to_string();
                anyhow::anyhow!("could not read {range} in {}, nothing moved: {line}", repo.display())
            })?;
            let by_user = !backlog::in_session();
            let report = crate::ship::report(&v, &slug, &commits, by_user)?;
            let mut text = crate::ship::text(&report, &range, &repo);
            let mut data = crate::ship::json(&report, &range, &repo);
            if yes {
                let ids: Vec<String> = report.open.iter().map(|n| n.id.clone()).collect();
                let moved = backlog::ship_items(&v, &ids, shipped_in.as_deref(), by.as_deref(), by_user)?;
                text.push_str(&crate::ship::unchecked_text(&report));
                text.push_str(&format!("\nMoved {} items to shipped in one vault commit\n", moved.len()));
                data["moved"] = json!(moved.len());
            } else {
                text.push_str(&crate::ship::unchecked_text(&report));
                text.push_str(&crate::ship::unrecorded_text(&report));
                text.push_str(&format!("\nDry run, --yes moves {} items to shipped\n", report.open.len()));
                data["moved"] = json!(0);
            }
            out.emit(text, data);
        }
        Cmd::Judge { text, verdict, about, list, helped, all, since, file, as_kind, title, priority, to, dismiss, why } => {
            let v = open()?;
            let ids_of = |what: &str| -> Result<Vec<String>> {
                if text.is_empty() {
                    bail!("name the judgments to {what} by id, `breadcrumb judge --list` shows them");
                }
                Ok(text.clone())
            };
            if file {
                let (item, js) = crate::judge::file(&v, &ids_of("file")?, as_kind.as_deref(), title.as_deref(), priority.as_deref())?;
                out.emit(format!("{} from {}, each linked filed-as\n", format::ack(&format!("filed {}", item.kind), &item), crate::judge::plural(js.len(), "judgment")), item.to_json());
                return Ok(0);
            }
            if let Some(item) = to {
                let (item, js) = crate::judge::file_to(&v, &item, &ids_of("file")?)?;
                let ids: Vec<&str> = js.iter().map(|j| j.id.as_str()).collect();
                out.emit(format!("linked {} filed-as {}, a line for each on it\n", ids.join(", "), item.handle()), item.to_json());
                return Ok(0);
            }
            if dismiss {
                let js = crate::judge::dismiss(&v, &ids_of("dismiss")?, why.as_deref().unwrap_or_default())?;
                let ids: Vec<&str> = js.iter().map(|j| j.id.as_str()).collect();
                out.emit(format!("dismissed and archived {}\n", ids.join(", ")), json!({"dismissed": ids}));
                return Ok(0);
            }
            if list || helped || text.is_empty() {
                let since = since.as_deref().map(ops::parse_since).transpose()?;
                let rows = crate::judge::list(&v, since, all);
                out.emit(crate::judge::list_text(&rows, helped), json!({"judgments": rows}));
                return Ok(0);
            }
            let Some(verdict) = verdict else {
                bail!("say the verdict, --verdict {}", crate::judge::VERDICTS.join("|"));
            };
            let text = read_body_arg(Some(text.join(" ")), None)?.unwrap_or_default();
            let j = crate::judge::judge(&v, &text, &verdict, about.as_deref(), v.detect_project(&cwd).as_deref())?;
            let mut text = j.text();
            if let Some(m) = &j.slug_note {
                text.push_str(&format!("\n{m}"));
            }
            out.emit(format!("{text}\n"), j.json());
        }
        Cmd::Config { action, project } => {
            let mut v = open()?;
            let p = project.as_deref();
            if let Some(w) = p.map(str::trim).filter(|p| ops::RESERVED_SLUGS.iter().any(|r| p.eq_ignore_ascii_case(r))) {
                bail!("config has no {w} scope, drop -p for the vault's settings or name one project with -p <slug>");
            }
            match action {
                None => {
                    let list = crate::config::settings(&v, p)?;
                    let mut text = crate::config::text(&list, p, false);
                    let detected = if p.is_none() { v.detect_project(&cwd) } else { None };
                    if let Some(l) = detected.as_deref().and_then(|d| crate::config::overrides_line(&v, d, false)) {
                        text.push_str(&l);
                    }
                    out.emit(text, json!({"project": p, "settings": list}));
                }
                Some(ConfigCmd::Get { key }) => {
                    let list = crate::config::settings(&v, p)?;
                    let it = list.iter().find(|s| s.key == key.trim()).ok_or_else(|| anyhow::anyhow!("unknown setting '{key}', `breadcrumb config` lists them"))?;
                    out.emit(format!("{}\n", if it.value.is_empty() { "unset" } else { &it.value }), json!({"key": it.key, "value": it.value, "source": it.source}));
                }
                Some(ConfigCmd::Set { key, value }) => {
                    let (before, after) = match p {
                        Some(p) => crate::config::set_in(&v, p, &key, &value)?,
                        None => {
                            let before = crate::config::set(&mut v, &key, &value)?;
                            (before, crate::config::settings(&v, None)?.into_iter().find(|s| s.key == key.trim()).map(|s| s.value).unwrap_or_default())
                        }
                    };
                    out.emit(crate::config::change_text(key.trim(), p, &before, &after), json!({"key": key.trim(), "project": p, "before": before, "value": after}));
                }
                Some(ConfigCmd::Unset { key }) => {
                    let (before, after) = crate::config::unset(&mut v, &key, p)?;
                    out.emit(crate::config::change_text(key.trim(), p, &before, &after), json!({"key": key.trim(), "project": p, "before": before, "value": after}));
                }
            }
        }
        Cmd::Review { scope, verdict } => {
            let v = open()?;
            let (ids, req) = match verdict {
                None => {
                    let sc = ops::resolve_scope(&v, &scope.sel(), &cwd)?;
                    let items = backlog::review_items(&v, &sc)?;
                    let review_by = crate::config::effective(&v, sc.project()).review_by;
                    let rows: Vec<serde_json::Value> = items
                        .iter()
                        .map(|i| {
                            let mut j = json!(i);
                            j["review_by"] = json!(crate::config::effective(&v, sc.project().or(i.project.as_deref())).review_by);
                            j
                        })
                        .collect();
                    out.emit(backlog::review_text(&items, &sc.label(), |p| crate::config::agent_review(&v, sc.project().or(p))), json!({"scope": sc.label(), "review_by": review_by, "items": rows}));
                    return Ok(0);
                }
                Some(ReviewCmd::Pass { ids, by, evidence, steps, evidence_files, .. }) => {
                    let check = steps.as_deref().map(backlog::Check::parse).transpose()?;
                    let evidence_files = evidence_files.iter().map(|p| path_str(&cwd.join(p))).collect();
                    (ids, backlog::verdict_req(backlog::Verdict::Pass, backlog::ReviewBy { by_user: backlog::typed_by_user(by.as_deref()), by, evidence, evidence_files }, check))
                }
                Some(ReviewCmd::Fail { ids, reason, by, evidence, .. }) => {
                    (ids, backlog::verdict_req(backlog::Verdict::Fail(reason), backlog::ReviewBy { by_user: backlog::typed_by_user(by.as_deref()), by, evidence, evidence_files: vec![] }, None))
                }
            };
            let review_json = |r: &backlog::MoveResult| json!({"from": r.from, "to": r.to, "waiting_for_user": waiting_json(r), "warnings": r.warnings, "note": r.note.to_json()});
            if let [id] = ids.as_slice() {
                let r = backlog::move_item(&v, id, req)?;
                out.emit(backlog::move_text(&r), review_json(&r));
                return Ok(0);
            }
            return Ok(emit_moves(&out, &backlog::move_items(&v, &ids, &req)?, review_json));
        }
        Cmd::Check { id, which, .. } => {
            let backlog::Checked { note: n, ticked, kept_for_user: kept } = backlog::check_as(&open()?, &id, &backlog::Check::parse(which.as_deref().unwrap_or("all"))?, !backlog::in_session())?;
            let text = format!("{}\n{}", backlog::check_text(&n, &ticked), backlog::kept_for_user_text(&n.id, &kept));
            out.emit(text.trim_end(), json!({"ticked": ticked.len(), "ticked_steps": ticked, "unmet_acceptance": backlog::unmet_acceptance(&n), "left_for_user": steps_json(&kept), "note": n.to_json()}));
        }
        Cmd::Tree { id, .. } => {
            let text = backlog::tree(&open()?, &id)?;
            out.emit(&text, json!({"tree": text}));
        }
        Cmd::Deps { id, .. } => {
            let v = open()?;
            let d = backlog::deps(&v, &id)?;
            let title = v.get(&d.id)?.title;
            out.emit(backlog::deps_text(&d, &title), serde_json::to_value(&d)?);
        }
        Cmd::Promote { id, to, by, .. } => {
            let n = backlog::promote(&open()?, &id, &to, by.as_deref())?;
            out.emit(format!("promoted {}", backlog::item_summary(&n)), n.to_json());
        }
        Cmd::Secret(sc) => return secret_cmd(&out, sc),
        Cmd::Workflow(wc) => return workflow_cmd(&out, &open()?, wc, &cwd),
        Cmd::Worktree(wc) => worktree_cmd(&out, &open()?, wc, &cwd)?,
        Cmd::Map(mc) => map_cmd(&out, &open()?, mc, &cwd)?,
        Cmd::Brief { targets, project, repo, budget } => brief_cmd(&out, &open()?, &targets, project.as_deref(), repo.as_deref(), budget, &cwd)?,
        Cmd::Serve { port, open: open_browser, remote, allow_host } => {
            open()?;
            let hosts = if remote { Some(allow_host.iter().map(String::as_str).map(crate::serve::normalize_host).collect::<Result<Vec<_>>>()?) } else { None };
            crate::serve::run(&root, port, open_browser, hosts)?;
        }
        Cmd::Hook(_) => {}
        Cmd::Hooks(hc) => {
            let explicit_vault = cli.vault.as_deref().map(crate::util::absolutize);
            let (r, verb) = match hc {
                HooksCmd::Install { settings, no_sync, no_import, no_recall, no_file_notes, no_handoff, bash_leases } => {
                    let o = crate::hooks::InstallOpts { sync: !no_sync, import: !no_import, recall: !no_recall, file_notes: !no_file_notes, handoff: !no_handoff, bash_leases };
                    (crate::hooks::install(&settings_path(settings)?, explicit_vault.as_deref(), o)?, "installed")
                }
                HooksCmd::Uninstall { settings } => (crate::hooks::uninstall(&settings_path(settings)?)?, "removed"),
                HooksCmd::Status { settings } => (crate::hooks::status(&settings_path(settings)?)?, ""),
            };
            let head = match (verb, r.changed) {
                ("", _) => String::new(),
                (v, true) => format!("{v} breadcrumb hooks in "),
                (_, false) => "no change needed in ".into(),
            };
            out.emit(format!("{head}{}", hooks_text(&r)), serde_json::to_value(&r)?);
        }
        Cmd::Share(ShareCmd::Merge { base, ours, theirs }) => {
            // git runs this mid merge, maybe for a collaborator without a vault, so it opens none and prints nothing.
            crate::share::merge_files(&base, &ours, &theirs)?;
        }
        Cmd::Share(sc) => {
            let v = open()?;
            let push_line = "commit the .breadcrumb changes with your change, collaborators get them on pull";
            let repo = match &sc {
                ShareCmd::Init { repo, .. } | ShareCmd::Push { repo, .. } | ShareCmd::Pull { repo, .. } | ShareCmd::Sync { repo, .. } => repo.clone(),
                ShareCmd::Status { repo } | ShareCmd::Commit { repo } | ShareCmd::Resolve { repo } => repo.clone(),
                ShareCmd::Merge { .. } => None,
            };
            if let Some(line) = crate::share::driver_line(repo.as_deref(), &cwd) {
                eprint!("{line}");
            }
            match sc {
                ShareCmd::Init { project, repo, auto } => {
                    let r = crate::share::init(&v, project.as_deref(), repo.as_deref(), &auto, &cwd)?;
                    let head = if r.created { format!("created {}/.breadcrumb for project {} (auto = {})", r.repo, r.manifest.slug, r.manifest.auto) } else { format!("{}/.breadcrumb already exists, pushed into it", r.repo) };
                    out.emit(format!("{head}\n{}{push_line}", r.push.text()), serde_json::to_value(&r)?);
                }
                ShareCmd::Push { ids, repo, dry_run, prune } => {
                    let r = crate::share::push_at(&v, repo.as_deref(), &cwd, &crate::share::PushOpts { ids, dry_run, prune })?;
                    let tail = if r.changed() > 0 && !dry_run { push_line } else { "" };
                    out.emit(format!("{}{tail}", r.text()), serde_json::to_value(&r)?);
                }
                ShareCmd::Pull { repo, dry_run } => {
                    let r = crate::share::pull_at(&v, repo.as_deref(), &cwd, dry_run)?;
                    out.emit(r.text(), serde_json::to_value(&r)?);
                }
                ShareCmd::Sync { repo, dry_run } => {
                    let (a, b) = crate::share::sync_at(&v, repo.as_deref(), &cwd, dry_run)?;
                    out.emit(crate::share::status_text(&a, &b), json!({"pull": a, "push": b}));
                }
                ShareCmd::Status { repo } => {
                    let (a, b) = crate::share::sync_at(&v, repo.as_deref(), &cwd, true)?;
                    let pending = crate::share::pending(Path::new(&a.repo));
                    let text = format!("{}{}", crate::share::status_text(&a, &b), crate::share::pending_text(Path::new(&a.repo)));
                    out.emit(text, json!({"pull": a, "push": b, "uncommitted": pending.iter().map(|(t, f)| json!({"checkout": path_str(t), "files": f})).collect::<Vec<_>>()}));
                }
                ShareCmd::Commit { repo } => {
                    let r = crate::share::commit_at(&v, repo.as_deref(), &cwd)?;
                    out.emit(r.text(), serde_json::to_value(&r)?);
                }
                ShareCmd::Resolve { repo } => {
                    let r = crate::share::resolve_at(repo.as_deref(), &cwd)?;
                    out.emit(r.text(), serde_json::to_value(&r)?);
                }
                ShareCmd::Merge { .. } => unreachable!("handled before the vault opens"),
            }
        }
        Cmd::Upgrade { from, release, git, no_pull } => {
            let how = if release {
                crate::upgrade::How::Release
            } else if git {
                crate::upgrade::How::Git
            } else {
                crate::upgrade::How::Auto { from, pull: !no_pull }
            };
            let r = crate::upgrade::run(how)?;
            out.emit(
                format!(
                    "{}installed breadcrumb {} from {} to {}\nrunning MCP and serve processes keep the old version until their client restarts them",
                    r.steps.iter().map(|s| format!("{s}\n")).collect::<String>(),
                    r.version,
                    r.source,
                    r.exe
                ),
                serde_json::to_value(&r)?,
            );
        }
    }
    Ok(0)
}

/// Prints each move of a batch, a failure names its id. Exit 1 when any failed, the others are done.
fn emit_moves(out: &Out, results: &[(String, Result<backlog::MoveResult>)], js: impl Fn(&backlog::MoveResult) -> Json) -> i32 {
    let mut text = String::new();
    let mut data = vec![];
    let mut failed = 0;
    for (id, r) in results {
        match r {
            Ok(r) => {
                text.push_str(&backlog::move_text(r));
                data.push(js(r));
            }
            Err(e) => {
                failed += 1;
                text.push_str(&format!("failed {id}: {}\n", crate::util::one_line(&format!("{e:#}"))));
                data.push(json!({"id": id, "error": format!("{e:#}")}));
            }
        }
    }
    out.emit(text, Json::Array(data));
    if failed == 0 {
        return 0;
    }
    eprintln!("error: {}", backlog::batch_failed_text(failed, results.len()));
    1
}

fn waiting_json(r: &backlog::MoveResult) -> Json {
    steps_json(&r.waiting_for_user)
}

fn steps_json(steps: &[(usize, String)]) -> Json {
    Json::Array(steps.iter().map(|(i, c)| json!({"step": i, "text": c})).collect())
}

/// Text args take a leading hyphen, so one that reads like a long flag is taken for a mistyped flag unless a lone `--` came first.
fn not_a_flag(text: &str, usage: &str) -> Result<()> {
    let flag = text.split([' ', '=', '\n']).next().unwrap_or_default();
    let looks = flag.strip_prefix("--").is_some_and(|r| r.starts_with(|c: char| c.is_ascii_alphabetic()));
    if looks && !std::env::args().any(|a| a == "--") {
        return Err(UsageError(format!("unknown flag {flag}, text that starts with -- goes last, after a lone --: `breadcrumb {usage} -- \"{flag} ...\"`")).into());
    }
    Ok(())
}

/// A refusal of the command line itself, which exits 2 as clap's own do.
#[derive(Debug)]
struct UsageError(String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

/// A parsed command line and, when it was read another way, the refused word and the command it was read as.
type Reading = (Parsed, Option<(String, String)>);

/// The word clap refused, for the usage log.
fn refused_word(b: &crate::forgive::Bad) -> String {
    match b {
        crate::forgive::Bad::Subcommand(w) | crate::forgive::Bad::Value(w, _) => w.clone(),
        crate::forgive::Bad::Flag(f) => f.split('=').next().unwrap_or(f).to_string(),
    }
}

/// A command line clap refused, read the way an agent meant it (a note on stderr says how) with the refused word and
/// the command it was read as, or the error with the nearest valid line and the usage line for the miss.
fn forgiven(mut e: clap::Error, args: &[String]) -> std::result::Result<Reading, (i32, Box<crate::usage::Line>)> {
    use clap::CommandFactory;
    use clap::error::{ContextKind, ErrorKind};
    use crate::forgive;
    if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand) {
        e.exit()
    }
    let root = Cli::command();
    let rewritten = forgive::rewrite(&root, args);
    if let Some(r) = &rewritten
        && let Ok(p) = parse_from(r.iter().cloned())
    {
        eprintln!("note: read as `{}`", forgive::line(r));
        let miss = forgive::Bad::from_error(&e).map(|b| (refused_word(&b), format!("read as {}", p.path.replace('.', " "))));
        return Ok((p, miss));
    }
    let retried = rewritten.and_then(|r| Cli::try_parse_from(std::iter::once("breadcrumb".to_string()).chain(r.iter().cloned())).err().map(|e2| (r, e2)));
    let hint = |bad: Option<forgive::Bad>, r: &[String]| bad.and_then(|b| forgive::suggestion(&root, r, &b).map(|s| (s, refused_word(&b))));
    let refused = forgive::Bad::from_error(&e).map(|b| refused_word(&b));
    let line = |kind: &str, s: Option<&((String, String), String)>| {
        let l = crate::usage::Line::new(forgive::path(&root, args), kind);
        let word = s.map(|(_, w)| w.clone()).or_else(|| refused.clone());
        match word {
            Some(w) => l.missed(&w, s.map(|((_, fix), _)| fix.as_str())),
            None => l,
        }
    };
    if matches!(e.kind(), ErrorKind::UnknownArgument | ErrorKind::ArgumentConflict)
        && let Some((m, flag)) = mistyped_flag()
    {
        eprintln!("error: {m}");
        let s = retried.as_ref().and_then(|(r, _)| hint(Some(forgive::Bad::Flag(flag.clone())), r)).or_else(|| hint(Some(forgive::Bad::Flag(flag.clone())), args));
        if let Some(((s, _), _)) = &s {
            eprintln!("did you mean: {s}");
        }
        let l = line("unknown_flag", s.as_ref());
        return Err((2, Box::new(if s.is_none() { l.missed(&refused_word(&forgive::Bad::Flag(flag)), None) } else { l })));
    }
    let s = retried.as_ref().and_then(|(r, e2)| hint(forgive::Bad::from_error(e2), r)).or_else(|| hint(forgive::Bad::from_error(&e), args));
    if s.is_some() {
        // Note: clap's tip goes by spelling alone (gren gets get and recent), so it would contradict the line below.
        for k in [ContextKind::SuggestedSubcommand, ContextKind::SuggestedArg, ContextKind::SuggestedValue] {
            e.remove(k);
        }
    }
    crate::usage::printed(&e.to_string());
    let _ = e.print();
    if let Some(((s, _), _)) = &s {
        eprintln!("did you mean: {s}");
    }
    Err((e.exit_code(), Box::new(line(crate::usage::clap_kind(e.kind()), s.as_ref()))))
}

/// add and idea take a title with a leading hyphen, so clap reads a mistyped flag before it as the title and blames
/// the next word. This names the flag instead.
fn mistyped_flag() -> Option<(String, String)> {
    use clap::CommandFactory;
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let root = Cli::command();
    let mut at = 0;
    while args.get(at).is_some_and(|a| a.starts_with('-')) {
        at += if value_follows(&[&root], &args[at]) == Some(true) { 2 } else { 1 };
    }
    let sub = root.find_subcommand(args.get(at)?)?;
    if !["add", "idea"].contains(&sub.get_name()) {
        return None;
    }
    let mut rest = args[at + 1..].iter();
    while let Some(t) = rest.next() {
        if t == "--" {
            return None;
        }
        match value_follows(&[&root, sub], t) {
            Some(true) => {
                rest.next();
            }
            Some(false) => {}
            None => {
                let flag = t.split('=').next().unwrap_or_default();
                let short = flag.len() == 2 && flag.starts_with('-') && flag.chars().nth(1).is_some_and(|c| c.is_ascii_alphabetic());
                if flag != "--help" && (short || flag.strip_prefix("--").is_some_and(|r| r.starts_with(|c: char| c.is_ascii_alphabetic()) && !r.contains(char::is_whitespace))) {
                    return Some((format!("unknown flag {flag}, `breadcrumb {} --help` lists the flags, and text that starts with -- goes last, after a lone --", sub.get_name()), t.clone()));
                }
            }
        }
    }
    None
}

/// None when `token` is no flag of `cmds`, else whether its value is the token after it.
pub(crate) fn value_follows(cmds: &[&clap::Command], token: &str) -> Option<bool> {
    let (long, short, inline) = match token.strip_prefix("--") {
        Some(l) => (Some(l.split('=').next().unwrap_or_default()), None, l.contains('=')),
        None => {
            let mut cs = token.strip_prefix('-')?.chars();
            (None, Some(cs.next()?), !cs.as_str().is_empty())
        }
    };
    let arg = cmds.iter().flat_map(|c| c.get_arguments()).find(|a| match long {
        Some(l) => a.get_long() == Some(l) || a.get_all_aliases().is_some_and(|al| al.contains(&l)),
        None => a.get_short() == short,
    })?;
    Some(arg.get_action().takes_values() && !inline)
}

fn pin_cmd(out: &Out, v: &Vault, ids: &[String], pin: bool) -> Result<()> {
    let mut text = String::new();
    let mut data = vec![];
    for id in ids {
        let n = ops::update(v, id, UpdateReq { pinned: Some(pin), by_user: !backlog::in_session(), ..Default::default() })?;
        text.push_str(&format!("{} {}  {}\n", if pin { "pinned" } else { "unpinned" }, n.id, n.title));
        data.push(n.to_json());
    }
    out.emit(text, Json::Array(data));
    Ok(())
}

fn track_project(v: &Vault, id: &str, project: Option<&str>, cwd: &Path) -> Result<Option<String>> {
    ops::track_project(v, id, project, false, cwd)
}

fn release_cmd(out: &Out, v: &Vault, cwd: &Path, id: &str, by: Option<&str>, opts: &backlog::ReleaseOpts, project: Option<&str>) -> Result<()> {
    if let Some(h) = crate::lifecycle::claim_handoff(v, id, track_project(v, id, project, cwd)?.as_deref(), by, true, opts.force)? {
        out.emit(crate::lifecycle::take_text(&h, true), h.to_json());
        return Ok(());
    }
    let by = backlog::session_name(by).unwrap_or_else(|| backlog::DEFAULT_ACTOR.to_string());
    match backlog::release(v, id, &by, opts)? {
        Some(r) => out.emit(r.text(), r.note.to_json()),
        None => out.emit(format!("{id} has no claim to release"), Json::Null),
    }
    Ok(())
}

fn link_cmd(out: &Out, v: &Vault, from: &str, to: &str, rel: Option<&str>, remove: bool) -> Result<()> {
    let n = ops::link(v, from, to, rel, remove)?;
    let links: Vec<String> = n.links.iter().map(|l| format!("{} {}", l.rel, l.to)).collect();
    let mut text = format!("{} links: {}", n.id, if links.is_empty() { "(none)".into() } else { links.join(", ") });
    if !remove && rel.is_some_and(backlog::is_parent_rel) {
        let to_id = v.resolve_id(to)?;
        text.push('\n');
        text.push_str(&match backlog::tree_parent(&n) {
            Some(p) if p == to_id => format!("linked {} as a child of {to_id}, `tree {to_id}` shows it there", n.id),
            Some(p) if backlog::parent(&n).is_some() => format!("linked, but the parent field {p} wins, `tree` keeps {} under {p}", n.id),
            Some(p) => format!("linked, but an earlier link wins, `tree` keeps {} under {p}", n.id),
            None => format!("linked, but {} is a '{}' note and `tree` only places backlog items", n.id, n.kind),
        });
    }
    out.emit(text, n.to_json());
    Ok(())
}

fn project_cmd(out: &Out, v: &Vault, pc: ProjectCmd, cwd: &Path) -> Result<()> {
    match pc {
        ProjectCmd::List => {
            let ps = v.load_projects();
            let detected = v.detect_project(cwd);
            let text = if ps.is_empty() {
                "no projects yet, run `breadcrumb project link <slug>` inside a project directory".to_string()
            } else {
                ps.iter()
                    .map(|p| {
                        let mark = if detected.as_deref() == Some(p.slug.as_str()) { "* " } else { "  " };
                        format!("{mark}{:<24} {}", p.slug, if p.description.is_empty() { &p.name } else { &p.description })
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            out.emit(text, json!({"detected": detected, "projects": ps.iter().map(format::project_json).collect::<Vec<_>>()}));
        }
        ProjectCmd::Show { slug } => {
            let p = v.load_project(&slug)?.with_context(|| format!("unknown project '{slug}'"))?;
            let count = v.load_notes().iter().filter(|n| n.project.as_deref() == Some(slug.as_str())).count();
            out.emit(format!("{}  notes: {count}", format::project_text(&p).trim_end()), format::project_json(&p));
        }
        ProjectCmd::Add { slug, name, description, paths } => {
            let (p, created) = ops::project_add(v, &slug, name.as_deref(), description.as_deref(), &paths)?;
            let mut text = format!("{} project {}", if created { "created" } else { "updated" }, p.slug);
            for missing in paths.iter().filter(|x| !Path::new(x).is_dir()) {
                text.push_str(&format!("\nnote: {missing} is no directory on this machine, kept for a checkout elsewhere, `breadcrumb project link {} --path <dir>` binds the right one", p.slug));
            }
            out.emit(text, format::project_json(&p));
        }
        ProjectCmd::Link { slug, description, path, r#move } => {
            let dir = path.unwrap_or_else(|| cwd.to_path_buf());
            let r = ops::project_link_with(v, &slug, &dir, description.as_deref(), r#move)?;
            let mut text = format!("{} project {}", if r.created { "created" } else { "linked" }, r.project.slug);
            if let Some(p) = &r.added_path {
                text.push_str(&format!("\n  added path {p}"));
            }
            for rm in &r.added_remotes {
                text.push_str(&format!("\n  added remote {rm}"));
            }
            for m in &r.moved {
                if m.path {
                    text.push_str(&format!("\n  moved the path from project {}", m.from));
                }
                for rm in &m.remotes {
                    text.push_str(&format!("\n  moved remote {rm} from project {}, every clone of that repo now detects as {}", m.from, r.project.slug));
                }
            }
            if r.added_path.is_none() && r.added_remotes.is_empty() && r.moved_from.is_empty() {
                text.push_str("\n  (path and remotes were already linked)");
            }
            out.emit(text, json!({"project": format::project_json(&r.project), "created": r.created, "added_path": r.added_path, "added_remotes": r.added_remotes, "moved_from": r.moved_from, "moved": r.moved}));
        }
    }
    Ok(())
}

fn brief_cmd(out: &Out, v: &Vault, targets: &[String], project: Option<&str>, repo: Option<&Path>, budget: usize, cwd: &Path) -> Result<()> {
    let slug = workflow::resolve_project(v, project, cwd)?;
    let repo = crate::map::repo_for(v, &slug, repo, cwd).ok();
    let text = crate::map::brief(v, &slug, targets, repo.as_deref(), budget)?;
    out.emit(&text, json!({"project": slug, "brief": text}));
    Ok(())
}

fn map_cmd(out: &Out, v: &Vault, mc: MapCmd, cwd: &Path) -> Result<()> {
    use crate::map;
    match mc {
        MapCmd::Brief { targets, project, repo, budget } => brief_cmd(out, v, &targets, project.as_deref(), repo.as_deref(), budget, cwd)?,
        MapCmd::Put { area, mut lines, lines_file, paths, drop, project, repo } => {
            let slug = workflow::resolve_project(v, project.as_deref(), cwd)?;
            let repo = map::repo_for(v, &slug, repo.as_deref(), cwd)?;
            match lines_file {
                Some(f) if f.as_os_str() == "-" => lines.extend(read_body_arg(Some("-".into()), None)?),
                Some(f) => lines.extend(read_body_arg(None, Some(f))?),
                None => {}
            }
            let r = map::put(v, map::PutReq { area, project: slug, lines, paths, drop }, &repo)?;
            let mut data = r.map.note.to_json();
            if let Json::Object(o) = &mut data {
                o.entry("warnings").or_insert(json!(r.warnings));
                o.entry("taken").or_insert(json!(r.taken));
            }
            out.emit(r.text(), data);
        }
        MapCmd::Get { area, project, repo } => {
            let slug = workflow::resolve_project(v, project.as_deref(), cwd)?;
            let repo = map::repo_for(v, &slug, repo.as_deref(), cwd).ok();
            let text = map::get_text(v, &slug, &area, repo.as_deref())?;
            out.emit(&text, json!({"project": slug, "map": text}));
        }
        MapCmd::List { project, repo } => {
            let slug = workflow::resolve_project(v, project.as_deref(), cwd)?;
            let repo = map::repo_for(v, &slug, repo.as_deref(), cwd).ok();
            let text = map::list_text(v, &slug, repo.as_deref());
            out.emit(&text, json!({"project": slug, "maps": text}));
        }
    }
    Ok(())
}

/// Notes of the chosen scope, every project and global unless a scope flag says otherwise.
/// The detected project with global notes, every project when none is detected or `-p all` is given.
fn question_scope(v: &Vault, scope: &ScopeArgs, cwd: &Path) -> Result<Vec<Note>> {
    let mut sel = scope.sel();
    sel.all = sel.all || (sel.project.is_none() && !sel.global && v.detect_project(cwd).is_none());
    let sc = ops::resolve_scope(v, &sel, cwd)?;
    ops::filter_notes(v.load_notes(), &sc, &ops::Filter::default())
}

/// Walks the open questions one by one. Needs a terminal on stdin, otherwise lists them with the non interactive forms.
fn answer_walk(out: &Out, v: &Vault, scope: &ScopeArgs, cwd: &Path, by: &str) -> Result<i32> {
    use std::io::{BufRead, IsTerminal, Write};
    let open_qs = question::open_in(&question_scope(v, scope, cwd)?);
    if open_qs.is_empty() {
        out.emit("no open questions", Json::Null);
        return Ok(0);
    }
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let list: String = open_qs.iter().map(|(n, q)| question::render(n, q)).collect();
        bail!("no terminal to ask on, answer with `breadcrumb answer <qid> <numbers>` or `--text \"...\"`:\n{list}");
    }
    let total = open_qs.len();
    let mut done = 0;
    for (i, (n, q)) in open_qs.iter().enumerate() {
        println!("\n[{}/{total}] {}", i + 1, question::render(n, q));
        loop {
            print!("answer (enter skips, q quits): ");
            std::io::stdout().flush().ok();
            let mut line = String::new();
            if stdin.lock().read_line(&mut line)? == 0 {
                return Ok(0);
            }
            let line = line.trim();
            if line.is_empty() {
                break;
            }
            if line.eq_ignore_ascii_case("q") {
                println!("{done} answered");
                return Ok(0);
            }
            let (picks, text) = match question::parse_choices(&[line.to_string()]) {
                Ok(p) => (p, None),
                Err(_) => (vec![], Some(line)),
            };
            match question::answer(v, &question::qid(n, q), &picks, text, by, false) {
                Ok((_, a)) => {
                    println!("recorded: {}", a.answer_text());
                    done += 1;
                    break;
                }
                Err(e) => println!("{e:#}"),
            }
        }
    }
    println!("{done} answered");
    Ok(0)
}

fn secret_cmd(out: &Out, sc: SecretCmd) -> Result<i32> {
    use crate::secrets::{self, Backend, Io as _, RunSpec, Store};
    let store = Store::open_default()?;
    match sc {
        SecretCmd::Init { mode: SecretMode::User } => {
            store.init(Backend::Native)?;
            let how = if cfg!(windows) { "wrapped by your Windows account (DPAPI)" } else { "kept in a 0600 key file, which only file permissions protect" };
            out.emit(format!("secret store at {}, master key {how}", store.path().display()), json!({"store": path_str(&store.path())}));
        }
        SecretCmd::Init { mode: SecretMode::Password } => {
            let pw = Store::read_new_password(&secrets::TermIo)?;
            store.init_password(&pw, secrets::Kdf::default())?;
            out.emit(format!("secret store at {}, master key behind your password, `crumb secret unlock` lets commands without a terminal use it", store.path().display()), json!({"store": path_str(&store.path())}));
        }
        SecretCmd::Unlock { duration } => {
            let secs = secrets::parse_duration(&duration)?;
            if !store.is_password()? {
                bail!("this store is in user mode, there is nothing to unlock");
            }
            if !secrets::TermIo.stdin_is_tty() {
                bail!("unlock asks for the password, run it in your own terminal");
            }
            let pw = secrets::TermIo.hidden_line("password: ")?;
            store.unlock(&pw, secs, Backend::Native)?;
            out.emit(format!("unlocked for {duration}"), json!({"unlocked_for_secs": secs}));
        }
        SecretCmd::Lock => {
            let had = store.lock_session();
            out.emit(if had { "locked" } else { "was not unlocked" }, json!({"was_unlocked": had}));
        }
        SecretCmd::Passwd => {
            if !store.is_password()? {
                bail!("this store is in user mode, it has no password");
            }
            let old = secrets::TermIo.hidden_line("current password: ")?;
            let new = Store::read_new_password(&secrets::TermIo)?;
            store.passwd(&old, &new, secrets::Kdf::default())?;
            out.emit("password changed", json!({"changed": true}));
        }
        SecretCmd::Set { name, note, stdin } => {
            secrets::valid_name(&name)?;
            store.prime(&secrets::TermIo)?;
            let value = Store::read_value(&secrets::TermIo, stdin)?;
            let created = store.set(&name, &value, note.as_deref())?;
            out.emit(format!("{} {name}", if created { "stored" } else { "updated" }), json!({"name": name, "created": created}));
        }
        SecretCmd::List => {
            let metas = store.list()?;
            let rows: Vec<String> = metas.iter().map(|m| format!("{}  updated {}{}", m.name, m.updated, m.note.as_deref().map(|n| format!("  {n}")).unwrap_or_default())).collect();
            let text = if rows.is_empty() { "no secrets".to_string() } else { rows.join("\n") };
            out.emit(text, json!(metas));
        }
        SecretCmd::Rm { name } => {
            store.remove(&name)?;
            out.emit(format!("removed {name}"), json!({"removed": name}));
        }
        SecretCmd::Run { env, file, cmd } => {
            store.prime(&secrets::TermIo)?;
            let spec = RunSpec { env: env.iter().map(|s| RunSpec::parse_pair(s)).collect::<Result<_>>()?, files: file.iter().map(|s| RunSpec::parse_pair(s)).collect::<Result<_>>()? };
            return secrets::run(&store, &spec, &cmd, Box::new(std::io::stdout()), Box::new(std::io::stderr()));
        }
        SecretCmd::Reveal { name } => store.reveal(&name, &secrets::TermIo, &mut std::io::stdout())?,
    }
    Ok(0)
}

fn workflow_cmd(out: &Out, v: &Vault, wc: WorkflowCmd, cwd: &Path) -> Result<i32> {
    match wc {
        WorkflowCmd::Save { files, project, global } => {
            let saved = workflow::save(v, &files, project.as_deref(), global, cwd)?;
            out.emit(workflow::save_text(&saved), json!(saved));
        }
        WorkflowCmd::Install { project, global, to, force } => {
            let (slug, dir) = workflow::resolve_target(v, project.as_deref(), global, to.as_deref(), cwd)?;
            let r = workflow::install(v, slug.as_deref(), &dir, force)?;
            out.emit(workflow::install_text(&r), json!({"project": slug, "report": r}));
            if !r.differ.is_empty() {
                return Ok(1);
            }
        }
        WorkflowCmd::Status { project, global, to } => {
            let (slug, dir) = workflow::resolve_target(v, project.as_deref(), global, to.as_deref(), cwd)?;
            let st = workflow::status(v, slug.as_deref(), &dir)?;
            out.emit(workflow::status_text(v, slug.as_deref(), &dir, &st), json!({"project": slug, "dir": path_str(&dir), "workflows": st}));
        }
        WorkflowCmd::Sync { project, global, to, force, commit } => {
            let (slug, dir) = workflow::resolve_target(v, project.as_deref(), global, to.as_deref(), cwd)?;
            let r = workflow::sync(v, slug.as_deref(), &dir, force, commit, cwd)?;
            out.emit(workflow::sync_text(&r), json!({"project": slug, "report": r}));
            if !r.conflicts().is_empty() {
                return Ok(1);
            }
        }
        WorkflowCmd::List { project, all } => {
            let sc = ops::resolve_scope(v, &ScopeArgs { project, global: false, all }.sel(), cwd)?;
            let ws = workflow::list(v, &sc);
            out.emit(workflow::list_text(&ws, &sc.label()), json!({"scope": sc.label(), "workflows": ws}));
        }
    }
    Ok(0)
}

fn worktree_cmd(out: &Out, v: &Vault, wc: WorktreeCmd, cwd: &Path) -> Result<()> {
    use crate::worktree as wt;
    let lay = |p: Option<String>| -> Result<wt::Layout> { wt::layout(v, &workflow::resolve_project(v, p.as_deref(), cwd)?, cwd) };
    match wc {
        WorktreeCmd::New { name, base, branch, item, fresh, project } => {
            let l = lay(project)?;
            let m = wt::new(v, &l, wt::NewReq { name: &name, base: base.as_deref(), branch: branch.as_deref(), item: item.as_deref(), fresh })?;
            out.emit(wt::new_text(&m, &l), json!(m));
        }
        WorktreeCmd::Env { name, shell, project } => {
            let slug = workflow::resolve_project(v, project.as_deref(), cwd)?;
            let r = wt::find(v, &slug, &name)?;
            out.emit(wt::env_text(&r, shell.as_deref())?, json!({"name": r.name, "CARGO_TARGET_DIR": r.build_dir}));
        }
        WorktreeCmd::Release { name, project } => {
            let slug = workflow::resolve_project(v, project.as_deref(), cwd)?;
            let d = wt::release(v, &slug, &name)?;
            out.emit(format!("released {d} from {name}, the dir stays for the next worktree"), json!({"name": name, "released": d}));
        }
        WorktreeCmd::List { stale, project } => {
            let l = lay(project)?;
            let es = wt::entries(v, &l, stale)?;
            out.emit(wt::list_text(&es, &l), json!({"project": l.project, "base": l.base, "worktrees": es}));
        }
        WorktreeCmd::Gc { older, yes, project } => {
            let l = lay(project)?;
            let g = wt::gc(v, &l, older, yes)?;
            out.emit(wt::gc_text(&g, &l), json!(g));
        }
    }
    Ok(())
}

fn kind_cmd(out: &Out, v: &Vault, kc: KindCmd) -> Result<()> {
    match kc {
        KindCmd::List => {
            let ks = v.load_kinds();
            let mut text = ks.iter().map(|k| format!("{:<14} {}", k.name, k.description)).collect::<Vec<_>>().join("\n");
            text.push_str(&format!("\n\n{}", crate::kind::WHICH_KIND));
            out.emit(text, Json::Array(ks.iter().map(format::kind_json).collect()));
        }
        KindCmd::Show { name } => {
            let k = v.require_kind(&name)?;
            out.emit(format::kind_text(&k), format::kind_json(&k));
        }
        KindCmd::Define { name, description, fields, template, file, replace, remove_fields } => {
            let mut def = match &file {
                Some(f) => KindDef::from_toml(&crate::util::read_text(f)?).with_context(|| format!("parsing {}", f.display()))?,
                None => KindDef::new(name.as_deref().unwrap_or_default(), description.as_deref().unwrap_or_default()),
            };
            if let Some(n) = &name {
                def.name = n.trim().to_string();
            }
            if let Some(d) = &description {
                def.description = d.clone();
            }
            if let Some(t) = template {
                def.template = Some(crate::util::normalize_newlines(&t.replace("\\n", "\n")));
            }
            for spec in &fields {
                let f = kind::parse_field_spec(spec)?;
                def.fields.retain(|x| x.name != f.name);
                def.fields.push(f);
            }
            let (k, created) = ops::define_kind(v, def, replace, &remove_fields)?;
            out.emit(format!("{} kind {}\n{}", if created { "defined" } else { "updated" }, k.name, format::kind_text(&k)), format::kind_json(&k));
        }
    }
    Ok(())
}
