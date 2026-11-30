//! Magit-style git status porcelain (slice 1).
//!
//! A full-screen overlay [`Component`] that lists the repo's changes in
//! sections — **Untracked files**, **Unstaged changes**, **Staged changes** and
//! **Merge conflicts** — with a highlighted cursor row and inline actions to
//! stage, unstage, discard, refresh and commit. It is the hub other Magit
//! features will hang off of; opened with the `:magit` typable command (aliases
//! `:git`, `:gst`).
//!
//! The status is read by shelling out to `git status --porcelain` and parsed by
//! the pure, unit-tested [`parse_status`]; mutations (`git add`, `git reset`,
//! `git checkout`, `git commit`) also shell out, after which the buffer
//! re-reads the status so it stays live.
//!
//! Keys: `j`/`k`/arrows move the selection, `g`/`G` jump to top/bottom, `s`
//! stage, `u` unstage, `J`/`K` pick the next / previous changed line of the
//! selected hunk so that `s`/`u` stage or unstage only that line (`w` the
//! whole run of changed lines around it), `X` discard (press twice to confirm), `S` stage-all, `U`
//! unstage-all, `I` show or hide ignored files, `D` group the files by directory, `c` commit (multi-line message buffer), `C` commit every tracked change when
//! nothing is staged, `a` amend the last commit, `Enter` visit the file (a conflict row opens the `:merge` resolver),
//! `P` push, `f` force push (press twice; `--force-with-lease`), `F` fetch, `p` pull, `R` pick the remote those three target, `!`
//! (Emacs `vc-edit-next-command`) open the next git command for editing before
//! it runs, `l` open the commit log, `g` refresh, `q`/`Esc` close.
//!
//! Slice 2 adds remote operations, a proper multi-line commit-message editor
//! ([`MagitCommit`], committed via `git commit -F <tempfile>` so multi-line
//! messages and quoting are handled safely, with Emacs's Log Edit comment ring on
//! `M-p`/`M-n`/`M-r`/`M-s`), and a scrollable commit log
//! ([`MagitLog`]) with a per-commit diff viewer ([`MagitShow`]). The ahead/behind
//! counts vs the upstream are shown in the header when an upstream is configured.
//!
//! A forge surface ([`MagitForge`], opened with `N`) lists GitHub/GitLab issues
//! and pull requests via the `gh` CLI and ports the Spacemacs `SPC m` topic
//! commands — edit labels, edit a local personal note, copy the topic URL as a
//! kill, toggle a PR's draft state — with a per-topic post list ([`MagitForgeTopic`])
//! where `D` deletes a reply comment.

use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};

/// JetBrains "Commit All when Nothing Is Staged" (`Git.Stage.ToggleCommitAll`,
/// `C` in the status buffer): with nothing staged, `c` commits every changed
/// tracked file (`git commit -a`) instead of refusing.
static COMMIT_ALL: AtomicBool = AtomicBool::new(false);

use tui::buffer::Buffer as Surface;
use zmax_view::input::KeyEvent;
use zmax_view::keyboard::{KeyCode, KeyModifiers};
use zmax_view::{editor::Action, graphics::Rect};

use crate::{
    alt,
    compositor::{Callback, Component, Compositor, Context, Event, EventResult},
    ctrl, key,
};

/// Which section a change belongs to. Ordered as it is rendered.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Section {
    Untracked,
    Unstaged,
    Staged,
    Conflict,
    /// Ignored files, listed only while JetBrains "Show Ignored Files"
    /// (`Git.Stage.ToggleIgnored`, `I`) is on.
    Ignored,
}

impl Section {
    /// Render order (lower = drawn first).
    fn order(self) -> u8 {
        match self {
            Section::Untracked => 0,
            Section::Unstaged => 1,
            Section::Staged => 2,
            Section::Conflict => 3,
            Section::Ignored => 4,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Section::Untracked => "Untracked files",
            Section::Unstaged => "Unstaged changes",
            Section::Staged => "Staged changes",
            Section::Conflict => "Merge conflicts",
            Section::Ignored => "Ignored files",
        }
    }
}

/// One selectable change row: a path (relative to the repo root) classified into
/// exactly one [`Section`], with the two porcelain status chars for display.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StatusEntry {
    pub section: Section,
    pub path: String,
    /// Index (staged) status char.
    pub x: char,
    /// Worktree (unstaged) status char.
    pub y: char,
}

impl StatusEntry {
    /// A short two-char status code shown before the path (e.g. `M `, ` M`,
    /// `??`, `UU`).
    fn code(&self) -> String {
        format!("{}{}", self.x, self.y)
    }
}

/// Classify `git status --porcelain` (v1) output into per-section
/// [`StatusEntry`]s. Pure and unit-tested.
///
/// A single porcelain line can yield two entries: e.g. `MM file` is both a
/// staged and an unstaged change. Untracked (`??`) and unmerged/conflict
/// (`DD`/`AA`/`UU`/`AU`/`UA`/`DU`/`UD`) lines yield exactly one entry. Rename
/// lines (`R  old -> new`) are recorded under their new path.
pub fn parse_status(porcelain: &str) -> Vec<StatusEntry> {
    let mut out = Vec::new();
    for line in porcelain.lines() {
        // Each record is `XY <path>` (path begins at byte 3). Skip anything
        // shorter (blank lines, stray output).
        if line.len() < 4 {
            continue;
        }
        let mut chars = line.chars();
        let x = chars.next().unwrap();
        let y = chars.next().unwrap();
        let rest = &line[3..];
        // For renames/copies porcelain prints `old -> new`; act on the new path.
        let path = match rest.find(" -> ") {
            Some(idx) => rest[idx + 4..].to_string(),
            None => rest.to_string(),
        };

        if x == '?' && y == '?' {
            out.push(StatusEntry {
                section: Section::Untracked,
                path,
                x,
                y,
            });
            continue;
        }
        if x == '!' && y == '!' {
            out.push(StatusEntry {
                section: Section::Ignored,
                path,
                x,
                y,
            });
            continue;
        }

        // Unmerged states (git's definition of an unmerged/conflicted entry).
        let conflict = matches!(
            (x, y),
            ('D', 'D')
                | ('A', 'A')
                | ('U', 'U')
                | ('A', 'U')
                | ('U', 'A')
                | ('D', 'U')
                | ('U', 'D')
        );
        if conflict {
            out.push(StatusEntry {
                section: Section::Conflict,
                path,
                x,
                y,
            });
            continue;
        }

        // Index status (X) ⇒ staged; worktree status (Y) ⇒ unstaged. A file can
        // be both (e.g. `MM`).
        if x != ' ' && x != '?' {
            out.push(StatusEntry {
                section: Section::Staged,
                path: path.clone(),
                x,
                y,
            });
        }
        if y != ' ' && y != '?' {
            out.push(StatusEntry {
                section: Section::Unstaged,
                path,
                x,
                y,
            });
        }
    }
    out
}

/// One hunk of a unified diff: the `@@ -a,b +c,d @@` header line plus the body
/// lines that follow it (context, `+` additions and `-` removals), up to but not
/// including the next hunk header.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Hunk {
    /// The `@@ … @@` line (possibly with a trailing section-heading hint).
    pub header: String,
    /// The hunk body lines (verbatim, including their leading ` `/`+`/`-`).
    pub body: Vec<String>,
}

/// A file's parsed diff: the file-level header (`diff --git`, `index`, `---`,
/// `+++`, mode lines …) and the list of [`Hunk`]s. Used both for rendering the
/// expanded view and for reconstructing single-hunk patches to feed `git apply`.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct FileDiff {
    pub header: Vec<String>,
    pub hunks: Vec<Hunk>,
}

/// Split a unified diff (one file's worth, as produced by `git diff [--cached]
/// -- <path>`) into the file header lines and the list of hunks. Pure and
/// unit-tested.
///
/// Everything before the first `@@` line is the file header; each `@@` line
/// starts a new hunk whose body runs until the next `@@` or end of input. An
/// empty or hunk-less diff yields the header (possibly empty) and no hunks.
pub fn parse_diff_hunks(diff: &str) -> (Vec<String>, Vec<Hunk>) {
    let mut header = Vec::new();
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut seen_hunk = false;
    for line in diff.lines() {
        if line.starts_with("@@") {
            seen_hunk = true;
            hunks.push(Hunk {
                header: line.to_string(),
                body: Vec::new(),
            });
        } else if seen_hunk {
            // Safe: `seen_hunk` is only set after pushing at least one hunk.
            hunks
                .last_mut()
                .expect("hunk exists once seen_hunk is set")
                .body
                .push(line.to_string());
        } else {
            header.push(line.to_string());
        }
    }
    (header, hunks)
}

/// Reassemble a single-hunk patch from a file `header` and one [`Hunk`], in the
/// exact shape `git apply` expects: the header lines, the `@@` line, then the
/// hunk body, each terminated by a newline. Pure and unit-tested.
pub fn hunk_patch(header: &[String], hunk: &Hunk) -> String {
    let mut out = String::new();
    for line in header {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&hunk.header);
    out.push('\n');
    for line in &hunk.body {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A one-hunk patch that applies only the changes among the body lines `pick`
/// of `hunk` (JetBrains Include / Exclude Changed Lines), or `None` when `pick`
/// holds no `+`/`-` line. The other changes are taken out the way `git add -p`
/// edits a hunk: an unpicked `+` line is dropped and an unpicked `-` line
/// becomes context. A patch applied in `reverse` swaps the two, since then its
/// new side is what must match the index.
pub fn line_patch(
    header: &[String],
    hunk: &Hunk,
    pick: RangeInclusive<usize>,
    reverse: bool,
) -> Option<String> {
    let changed = |line: &String| matches!(line.chars().next(), Some('+' | '-'));
    if !hunk.body.get(pick.clone())?.iter().any(changed) {
        return None;
    }
    let (old_start, new_start, tail) = hunk_starts(&hunk.header)?;
    let (drop, keep_as_context) = if reverse { ('-', '+') } else { ('+', '-') };
    let mut body = Vec::new();
    let mut dropped = false;
    for (i, line) in hunk.body.iter().enumerate() {
        let kind = line.chars().next().unwrap_or(' ');
        if kind == '\\' {
            // "\ No newline at end of file" belongs to the line before it.
            if !dropped {
                body.push(line.clone());
            }
            continue;
        }
        let picked = pick.contains(&i);
        dropped = !picked && kind == drop;
        if dropped {
            continue;
        }
        if !picked && kind == keep_as_context {
            body.push(format!(" {}", &line[1..]));
        } else {
            body.push(line.clone());
        }
    }
    let count = |side: char| {
        body.iter()
            .filter(|l| l.starts_with(' ') || l.starts_with(side))
            .count()
    };
    let narrowed = Hunk {
        header: format!(
            "@@ -{old_start},{} +{new_start},{} @@{tail}",
            count('-'),
            count('+')
        ),
        body,
    };
    Some(hunk_patch(header, &narrowed))
}

/// The body lines of the run of consecutive changes (`+`/`-` lines and their
/// `\ No newline` notes) that body line `line` belongs to: JetBrains' "whole
/// changed lines" around the caret. A context line is a run of its own.
pub fn change_block(body: &[String], line: usize) -> RangeInclusive<usize> {
    let in_block = |i: usize| matches!(body[i].chars().next(), Some('+' | '-' | '\\'));
    if !in_block(line) {
        return line..=line;
    }
    let mut start = line;
    while start > 0 && in_block(start - 1) {
        start -= 1;
    }
    let mut end = line;
    while end + 1 < body.len() && in_block(end + 1) {
        end += 1;
    }
    start..=end
}

/// The old and new start lines of a `@@ -a[,b] +c[,d] @@tail` hunk header,
/// and the text after its closing `@@`.
fn hunk_starts(header: &str) -> Option<(usize, usize, &str)> {
    let rest = header.strip_prefix("@@ -")?;
    let (ranges, tail) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let start = |range: &str| range.split(',').next()?.parse().ok();
    Some((start(old)?, start(new)?, tail))
}

/// A configured remote as listed by `git remote -v`: its name and its fetch URL.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RemoteEntry {
    pub name: String,
    pub url: String,
}

/// Parse `git remote -v` (`<name>\t<url> (fetch|push)`) into [`RemoteEntry`]s,
/// one per remote. Pure and unit-tested. Only the `(fetch)` lines are kept, so a
/// remote with different fetch and push URLs still appears once.
pub fn parse_remotes(out: &str) -> Vec<RemoteEntry> {
    let mut entries = Vec::new();
    for line in out.lines() {
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        if !rest.ends_with("(fetch)") {
            continue;
        }
        let url = rest.trim_end_matches("(fetch)").trim();
        entries.push(RemoteEntry {
            name: name.trim().to_string(),
            url: url.to_string(),
        });
    }
    entries
}

/// A local branch as listed by `git branch`: its name and whether it is the
/// currently checked-out branch (the `*`-marked line).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BranchEntry {
    pub name: String,
    pub current: bool,
}

/// Parse `git branch` (plain, one branch per line) into [`BranchEntry`]s. Pure
/// and unit-tested. The current branch is the `* `-prefixed line; detached-HEAD
/// lines (`* (HEAD detached at …)`) are skipped.
pub fn parse_branches(out: &str) -> Vec<BranchEntry> {
    let mut entries = Vec::new();
    for line in out.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let current = line.starts_with('*');
        let name = line.trim_start_matches('*').trim();
        if name.is_empty() || name.starts_with('(') {
            continue;
        }
        entries.push(BranchEntry {
            name: name.to_string(),
            current,
        });
    }
    entries
}

/// A `/`-separated name split into its directory part and its last component.
/// An untracked directory is listed as `dir/`: that trailing slash belongs to
/// the last component, which stays `dir/`.
fn split_dirs(name: &str) -> (&str, &str) {
    match name.trim_end_matches('/').rfind('/') {
        Some(cut) => (&name[..cut], &name[cut + 1..]),
        None => ("", name),
    }
}

/// JetBrains "Group by Directory": `names`, sorted so that the names under a
/// directory are adjacent, as a tree. Each row is a directory heading
/// `(None, depth, dir)` or the `i`th name's last component
/// `(Some(i), depth, leaf)`, `depth` being the number of directories above it.
fn group_by_directory<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Vec<(Option<usize>, usize, &'a str)> {
    let mut rows = Vec::new();
    let mut open: Vec<&str> = Vec::new();
    for (i, name) in names.into_iter().enumerate() {
        let (dirs, leaf) = split_dirs(name);
        let parts: Vec<&str> = dirs.split('/').filter(|d| !d.is_empty()).collect();
        let shared = open.iter().zip(&parts).take_while(|(a, b)| a == b).count();
        open.truncate(shared);
        for dir in parts[shared..].iter().copied() {
            rows.push((None, open.len(), dir));
            open.push(dir);
        }
        rows.push((Some(i), open.len(), leaf));
    }
    rows
}

/// One stash entry as listed by `git stash list`: its ref (`stash@{N}`) and the
/// descriptive remainder.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StashEntry {
    pub reff: String,
    pub summary: String,
}

/// Parse `git stash list` output into [`StashEntry`]s. Pure and unit-tested.
/// Each line is `stash@{N}: <summary>`; the ref is everything up to the first
/// colon, the summary the trimmed remainder.
pub fn parse_stash(out: &str) -> Vec<StashEntry> {
    let mut entries = Vec::new();
    for line in out.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let (reff, summary) = match line.split_once(':') {
            Some((a, b)) => (a.trim().to_string(), b.trim().to_string()),
            None => (line.to_string(), String::new()),
        };
        entries.push(StashEntry { reff, summary });
    }
    entries
}

/// One commit row in the log view: its abbreviated SHA and the rest of the
/// `--oneline` text (summary plus any `--decorate` ref names).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LogEntry {
    pub sha: String,
    pub summary: String,
}

/// The commit subject with a leading `git log --decorate` decoration removed:
/// `(HEAD -> main, origin/main) fix the thing` -> `fix the thing`. An unclosed
/// parenthesis is left alone, since then it is part of the subject. Pure —
/// unit tested.
fn strip_decoration(summary: &str) -> String {
    let t = summary.trim();
    if let Some(rest) = t.strip_prefix('(') {
        if let Some(end) = rest.find(')') {
            return rest[end + 1..].trim().to_string();
        }
    }
    t.to_string()
}

/// A `git log --decorate` summary with its reference list reshaped: JetBrains
/// "Show Tag Names" (`show_tags` off drops `tag: …` references) and "Compact
/// References View" (`compact` keeps only the first reference) and
/// "References on the Left" (`left` off moves the list after the subject).
/// Pure — unit tested.
fn shape_decoration(summary: &str, show_tags: bool, compact: bool, left: bool) -> String {
    let Some(rest) = summary.trim_start().strip_prefix('(') else {
        return summary.to_string();
    };
    let Some(end) = rest.find(')') else {
        return summary.to_string();
    };
    let subject = rest[end + 1..].trim_start();
    let mut refs: Vec<&str> = rest[..end].split(", ").collect();
    if !show_tags {
        refs.retain(|r| !r.starts_with("tag: "));
    }
    if compact {
        refs.truncate(1);
    }
    if refs.is_empty() {
        subject.to_string()
    } else if left {
        format!("({}) {subject}", refs.join(", "))
    } else {
        format!("{subject} ({})", refs.join(", "))
    }
}

/// The `git log` format [`parse_columns`] reads: abbreviated sha, author,
/// committer, author date, committer date.
const COLUMNS_FORMAT: &str = "--format=%h%x00%an%x00%cn%x00%ad%x00%cd";
/// The date and time the log's date column shows, as JetBrains does.
const COLUMNS_DATE: &str = "--date=format:%Y-%m-%d %H:%M";

/// One listed commit's JetBrains log columns.
#[derive(Debug, PartialEq)]
struct LogColumns {
    author: String,
    /// The author and the committer differ: JetBrains marks the author `*`.
    other_committer: bool,
    authored: String,
    committed: String,
}

/// Parse [`COLUMNS_FORMAT`] output into abbreviated sha -> columns. Pure —
/// unit tested.
fn parse_columns(out: &str) -> std::collections::HashMap<String, LogColumns> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let sha = fields.next()?.to_string();
            let author = fields.next()?.to_string();
            let committer = fields.next()?;
            let columns = LogColumns {
                other_committer: author != committer,
                author,
                authored: fields.next()?.to_string(),
                committed: fields.next()?.to_string(),
            };
            Some((sha, columns))
        })
        .collect()
}

/// The `git log` arguments for the log's text filter: `--grep` with a fixed
/// string (`-F`) or an extended regex (`-E`), case-insensitive (`-i`) unless
/// `match_case`. An empty filter adds nothing.
fn grep_args(filter: &str, match_case: bool, regex: bool) -> Vec<String> {
    if filter.is_empty() {
        return Vec::new();
    }
    let mut args = vec![
        format!("--grep={filter}"),
        if regex { "-E" } else { "-F" }.to_string(),
    ];
    if !match_case {
        args.push("-i".to_string());
    }
    args
}

/// Parse `git log --format="%h %p"` output into abbreviated sha -> parent shas.
/// Pure — unit tested.
fn parse_parents(out: &str) -> std::collections::HashMap<String, Vec<String>> {
    out.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let sha = words.next()?.to_string();
            Some((sha, words.map(String::from).collect()))
        })
        .collect()
}

/// Parse `git log --oneline [--decorate]` output into [`LogEntry`]s. Pure and
/// unit-tested.
///
/// Each non-empty line is `\<sha\> \<summary…\>`; the SHA is the first
/// whitespace-delimited token, the summary is the remainder (which may itself
/// begin with `(HEAD -> main, origin/main)` decorations). Blank lines are
/// skipped; a line with only a SHA yields an empty summary.
pub fn parse_log(out: &str) -> Vec<LogEntry> {
    let mut entries = Vec::new();
    for line in out.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let (sha, summary) = match line.split_once(char::is_whitespace) {
            Some((sha, rest)) => (sha.to_string(), rest.trim_start().to_string()),
            None => (line.to_string(), String::new()),
        };
        entries.push(LogEntry { sha, summary });
    }
    entries
}

/// Parse `git rev-list --left-right --count @{u}...HEAD` output into
/// `(behind, ahead)`: the two whitespace-separated counts are the number of
/// upstream commits missing locally (behind) and the number of local commits
/// missing upstream (ahead). Returns `None` if the two integers can't be read
/// (e.g. no upstream configured). Pure and unit-tested.
/// The commits `git cherry <upstream> <head>` lists with `+`: on `<head>` with
/// no equivalent change on `<upstream>`. `-` lines have one and are left out.
fn parse_cherry(out: &str) -> HashSet<String> {
    out.lines()
        .filter_map(|line| line.strip_prefix("+ "))
        .map(|sha| sha.trim().to_string())
        .collect()
}

pub fn parse_ahead_behind(out: &str) -> Option<(usize, usize)> {
    let mut it = out.split_whitespace();
    let behind = it.next()?.parse().ok()?;
    let ahead = it.next()?.parse().ok()?;
    Some((behind, ahead))
}

/// The action applied to a single commit in an interactive-rebase todo list.
///
/// Maps onto git's todo verbs (see [`RebaseAction::verb`]). The driver never
/// blocks on an editor, so a reword takes its message beforehand
/// ([`RebaseRow::message`]) and [`render_todo`] writes it as `pick` plus an
/// `exec` that amends the message; an edit stops the rebase for amending.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RebaseAction {
    /// Keep the commit as-is.
    Pick,
    /// Keep the commit with the message in [`RebaseRow::message`].
    Reword,
    /// Keep the commit and stop the rebase there for amending it.
    Edit,
    /// Meld into the previous commit, combining both messages.
    Squash,
    /// Meld into the previous commit, discarding this commit's message.
    Fixup,
    /// Remove the commit entirely.
    Drop,
}

impl RebaseAction {
    /// The git todo verb for this action.
    pub fn verb(self) -> &'static str {
        match self {
            RebaseAction::Pick => "pick",
            RebaseAction::Reword => "reword",
            RebaseAction::Edit => "edit",
            RebaseAction::Squash => "squash",
            RebaseAction::Fixup => "fixup",
            RebaseAction::Drop => "drop",
        }
    }
}

/// One row of an interactive-rebase todo list: the action to apply, the commit's
/// abbreviated SHA and its subject line.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RebaseRow {
    pub action: RebaseAction,
    pub sha: String,
    pub subject: String,
    /// The new full message of a [`RebaseAction::Reword`] row.
    pub message: Option<String>,
}

/// Parse `git log --reverse --format=%h %s <base>..HEAD` output into todo rows,
/// each defaulting to [`RebaseAction::Pick`]. Pure and unit-tested.
///
/// Each non-empty line is `<sha> <subject…>`; the SHA is the first
/// whitespace-delimited token and the subject the remainder (which may be empty
/// for an empty-message commit). Blank lines are skipped. The rows come back in
/// git's todo order (oldest first), matching the `--reverse` flag.
pub fn parse_rebase_todo(out: &str) -> Vec<RebaseRow> {
    let mut rows = Vec::new();
    for line in out.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let (sha, subject) = match line.split_once(char::is_whitespace) {
            Some((sha, rest)) => (sha.to_string(), rest.trim_start().to_string()),
            None => (line.to_string(), String::new()),
        };
        rows.push(RebaseRow {
            action: RebaseAction::Pick,
            sha,
            subject,
            message: None,
        });
    }
    rows
}

/// Serialize todo rows to a git rebase-todo file body, one `<verb> <sha>
/// <subject>` line per row in display order (including `drop` rows). A reword
/// is `pick` followed by an `exec` that amends the commit's message to
/// [`RebaseRow::message`] (piped through `printf %b`, so the one-line `exec`
/// carries every line of it). Pure and unit-tested; the result is fed to
/// `git rebase -i` via `GIT_SEQUENCE_EDITOR`.
pub fn render_todo(rows: &[RebaseRow]) -> String {
    let mut out = String::new();
    for row in rows {
        let reword = match (row.action, &row.message) {
            (RebaseAction::Reword, Some(message)) => Some(message),
            _ => None,
        };
        out.push_str(if reword.is_some() {
            "pick"
        } else {
            row.action.verb()
        });
        out.push(' ');
        out.push_str(&row.sha);
        out.push(' ');
        out.push_str(&row.subject);
        out.push('\n');
        if let Some(message) = reword {
            let escaped = message.replace('\\', "\\\\").replace('\n', "\\n");
            out.push_str(&format!(
                "exec printf '%b' {} | git commit --amend --only --allow-empty -F -\n",
                shell_quote(&escaped)
            ));
        }
    }
    out
}

/// Run `git rebase -i <base>` with `todo` as its todo list and no editor:
/// `GIT_SEQUENCE_EDITOR=cp <tmp>` makes git overwrite its generated todo with
/// ours (git appends the todo path, so it runs `cp <tmp> <todo>`), and
/// `GIT_EDITOR=true` accepts any squash/fixup combined message.
fn rebase_with_todo(repo: &Path, base: &str, todo: &str) -> std::io::Result<Output> {
    let tmp =
        std::env::temp_dir().join(format!("zmax-rebase-todo-{}-{}", std::process::id(), base));
    std::fs::write(&tmp, todo)?;
    let seq_editor = format!("cp {}", shell_quote(&tmp.to_string_lossy()));
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "rebase.autosquash=false", "rebase", "-i", base])
        .env("GIT_SEQUENCE_EDITOR", seq_editor)
        .env("GIT_EDITOR", "true")
        .output();
    let _ = std::fs::remove_file(&tmp);
    out
}

/// In-progress rebase state, surfaced in the [`MagitStatus`] header and gating
/// the continue/abort keys.
#[derive(Clone, PartialEq, Eq, Debug)]
struct RebaseProgress {
    /// Short description of the commit being rebased onto (from the state dir).
    onto: String,
    /// Number of todo steps completed so far.
    done: usize,
    /// Total number of todo steps.
    total: usize,
}

/// A single rendered line of the buffer, used for layout, scrolling and mapping
/// the selection cursor to a screen row.
enum Row {
    /// The `On branch …` / summary lines at the top.
    Info(String),
    /// A blank spacer line.
    Blank,
    /// A section header (`Untracked files (3)`).
    Header(String),
    /// A file row; carries the index into [`MagitStatus::entries`].
    File(usize),
    /// A directory heading over its files while they are grouped by directory.
    Dir(String),
    /// A hunk's `@@ … @@` header row (selectable). Identifies the owning entry
    /// and the hunk index within that entry's [`FileDiff`].
    HunkHeader {
        entry: usize,
        hunk: usize,
        text: String,
    },
    /// A hunk body line (not directly selectable, but highlighted when its hunk
    /// is selected). Carries the same `entry`/`hunk` identity for highlighting.
    HunkLine {
        entry: usize,
        hunk: usize,
        /// The index of this line in the hunk's body.
        line: usize,
        text: String,
    },
    /// An indented note shown under an expanded file that has no hunks (e.g. an
    /// untracked file).
    Note(String),
}

/// A selectable item in the status buffer: either a whole file row or a single
/// hunk within an expanded file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    File(usize),
    Hunk { entry: usize, hunk: usize },
}

impl Target {
    /// The index into [`MagitStatus::entries`] this target belongs to.
    fn entry_index(self) -> usize {
        match self {
            Target::File(i) => i,
            Target::Hunk { entry, .. } => entry,
        }
    }
}

/// The full-screen interactive magit-status overlay.
pub struct MagitStatus {
    /// Absolute path of the repository root (`git rev-parse --show-toplevel`).
    repo_dir: PathBuf,
    /// Current branch (or a short detached-HEAD description).
    head: String,
    /// All change rows, grouped/ordered by section.
    entries: Vec<StatusEntry>,
    /// Index into the current [`targets`](MagitStatus::targets) list of the
    /// highlighted item (a file row or a hunk row).
    selected: usize,
    /// Top visible rendered row.
    scroll: usize,
    /// Body rows visible in the last render (for scroll clamping).
    viewport: usize,
    /// Set after one `X` press; a second `X` confirms the destructive discard.
    pending_discard: bool,
    /// Set after one `f` press; a second `f` confirms the force push. Rewriting
    /// a published branch is the other move in here you cannot undo, so it
    /// confirms exactly the way `X` does.
    pending_force_push: bool,
    /// `(behind, ahead)` vs the configured upstream, or `None` when there is no
    /// upstream (shown in the header).
    upstream: Option<(usize, usize)>,
    /// Entries whose diff is expanded inline, keyed by `(section, path)` so the
    /// expansion survives a [`refresh`](MagitStatus::refresh).
    expanded: HashSet<(Section, String)>,
    /// Cached parsed diffs for the currently expanded entries, keyed the same
    /// way; rebuilt by [`refresh`](MagitStatus::refresh).
    diffs: HashMap<(Section, String), FileDiff>,
    /// `Some(..)` while an interactive rebase is in progress (detected from the
    /// git state dir); enables the continue/abort keys and the header notice.
    rebase: Option<RebaseProgress>,
    /// Marked files, by repo-relative path (Emacs `vc-dir-mark` and friends).
    /// When this is non-empty, `s` / `u` / `X` act on the whole marked set
    /// instead of the row under the cursor — the VC-directory contract.
    marked: HashSet<String>,
    /// `Some(typed-so-far)` while `%` (`vc-dir-mark-by-regexp`) is reading its
    /// regexp on the title line.
    mark_regexp: Option<String>,
    /// Armed by `!` (Emacs `vc-edit-next-command`, `C-x v !`): the *next* git
    /// command this buffer would run is presented for editing instead of being
    /// run. One-shot — any other command drops it, exactly as the Emacs prefix
    /// removes itself from `post-command-hook`.
    edit_next: bool,
    /// `Some(command-line)` while the armed `!` is reading the edited command on
    /// the title line. Pre-filled with the command git was about to run.
    edit_command: Option<String>,
    /// The remote push/fetch/pull target, chosen with `R`; `None` leaves the
    /// argv bare so git picks its configured default.
    remote: Option<String>,
    /// JetBrains "Show Ignored Files" (`Git.Stage.ToggleIgnored`): list the
    /// ignored files too (`git status --ignored`).
    show_ignored: bool,
    /// JetBrains "Group by Directory" (`ChangesView.GroupBy.Directory`, `D`):
    /// each section lists its files under directory headings.
    group_dirs: bool,
    /// JetBrains Include / Exclude Changed Lines
    /// (`Vcs.Diff.IncludeChangedLinesIntoCommit`, `J`/`K`): a changed line of
    /// the selected hunk, by body index, that `s`/`u` stage or unstage alone.
    /// Only meaningful while that hunk is still the selection.
    line_cursor: Option<(Target, usize)>,
}

impl MagitStatus {
    /// Build a status buffer for the repository containing `start`, reading the
    /// initial status immediately. Returns `None` when `start` isn't inside a
    /// git work tree.
    pub fn new(start: &Path) -> Option<Self> {
        let repo_dir = git_repo_root(start)?;
        let mut view = MagitStatus {
            repo_dir,
            head: String::new(),
            entries: Vec::new(),
            selected: 0,
            scroll: 0,
            viewport: 1,
            pending_discard: false,
            pending_force_push: false,
            upstream: None,
            expanded: HashSet::new(),
            diffs: HashMap::new(),
            rebase: None,
            marked: HashSet::new(),
            mark_regexp: None,
            edit_next: false,
            edit_command: None,
            remote: None,
            show_ignored: false,
            group_dirs: false,
            line_cursor: None,
        };
        view.refresh();
        Some(view)
    }

    /// Re-read `git status` + the current branch and rebuild the section list,
    /// clamping the selection to the new entry count.
    fn refresh(&mut self) {
        // Hunks are renumbered by a re-read, so a picked line no longer holds.
        self.line_cursor = None;
        self.head = git_head(&self.repo_dir);
        self.rebase = detect_rebase(&self.repo_dir);
        self.upstream = git_output(
            &self.repo_dir,
            &["rev-list", "--left-right", "--count", "@{u}...HEAD"],
        )
        .and_then(|s| parse_ahead_behind(&s));
        let mut args = vec!["status", "--porcelain"];
        if self.show_ignored {
            args.push("--ignored");
        }
        let porcelain = git_output(&self.repo_dir, &args).unwrap_or_default();
        let mut entries = parse_status(&porcelain);
        entries.sort_by(|a, b| {
            a.section
                .order()
                .cmp(&b.section.order())
                .then_with(|| a.path.cmp(&b.path))
        });
        self.entries = entries;
        // A file that no longer has a change cannot stay marked (it has left the
        // buffer); Emacs's vc-dir drops such marks on refresh too.
        let live: HashSet<String> = self.entries.iter().map(|e| e.path.clone()).collect();
        self.marked.retain(|p| live.contains(p));
        self.rebuild_diffs();
        let target_count = self.targets().len();
        if self.selected >= target_count {
            self.selected = target_count.saturating_sub(1);
        }
    }

    /// Recompute the cached [`FileDiff`]s for every currently expanded entry by
    /// shelling out to `git diff` (worktree) or `git diff --cached` (index).
    /// Untracked/conflict entries have no plain diff, so they get no cache entry
    /// (the expanded view shows a note instead).
    fn rebuild_diffs(&mut self) {
        let keys: Vec<(Section, String)> = self
            .entries
            .iter()
            .map(|e| (e.section, e.path.clone()))
            .filter(|k| self.expanded.contains(k))
            .collect();
        let mut diffs = HashMap::new();
        for (section, path) in keys {
            let args: Vec<&str> = match section {
                Section::Unstaged => vec!["diff", "--", &path],
                Section::Staged => vec!["diff", "--cached", "--", &path],
                // Untracked has no tracked diff; conflicts show a combined diff
                // that isn't separately stageable, so we skip the cache.
                Section::Untracked | Section::Conflict | Section::Ignored => continue,
            };
            if let Some(out) = git_output(&self.repo_dir, &args) {
                let (header, hunks) = parse_diff_hunks(&out);
                diffs.insert((section, path), FileDiff { header, hunks });
            }
        }
        self.diffs = diffs;
    }

    /// Run a mutating `git -C <repo> …` command, returning the trimmed stderr on
    /// failure.
    fn run_git(&self, args: &[&str]) -> Result<(), String> {
        git_run(&self.repo_dir, args)
    }

    /// The currently selected target (file row or hunk row), if any.
    fn selected_target(&self) -> Option<Target> {
        self.targets().get(self.selected).copied()
    }

    /// The [`StatusEntry`] the selection belongs to (the file itself for a file
    /// row, or the owning file for a hunk row).
    fn selected_entry(&self) -> Option<&StatusEntry> {
        self.selected_target()
            .and_then(|t| self.entries.get(t.entry_index()))
    }

    /// The list of selectable targets in render order, derived from the rendered
    /// rows so it always matches what's on screen.
    /// JetBrains "Select Opened File in Changes View" (`ChangesView.SelectFile`):
    /// put the cursor on `file`'s row. False when the file has no changes listed.
    pub fn select_file(&mut self, file: &Path) -> bool {
        let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let Ok(rel) = canonical(file)
            .strip_prefix(canonical(&self.repo_dir))
            .map(|rel| rel.to_string_lossy().into_owned())
        else {
            return false;
        };
        let found = self
            .targets()
            .iter()
            .position(|t| matches!(t, Target::File(i) if self.entries[*i].path == rel));
        if let Some(found) = found {
            self.selected = found;
        }
        found.is_some()
    }

    fn targets(&self) -> Vec<Target> {
        self.rows()
            .iter()
            .filter_map(|r| match r {
                Row::File(i) => Some(Target::File(*i)),
                Row::HunkHeader { entry, hunk, .. } => Some(Target::Hunk {
                    entry: *entry,
                    hunk: *hunk,
                }),
                _ => None,
            })
            .collect()
    }

    // --- vc-dir marks (Emacs vc-dir-mark and friends) -----------------------
    //
    // A mark is a repo-relative path. Every file operation below acts on the
    // marked set when it is non-empty, and on the row under the cursor when it
    // is not — exactly the rule `vc-next-action` follows in a `vc-dir` buffer.

    /// The paths the next file operation acts on: the marked files, or the file
    /// under the cursor when nothing is marked.
    fn acted_on(&self) -> Vec<String> {
        if !self.marked.is_empty() {
            // Report them in buffer order, not hash order, so messages are stable.
            return self
                .entries
                .iter()
                .filter(|e| self.marked.contains(&e.path))
                .map(|e| e.path.clone())
                .collect::<Vec<_>>()
                .into_iter()
                .fold(Vec::new(), |mut acc, p| {
                    // One entry per path: a `MM` file appears in two sections.
                    if !acc.contains(&p) {
                        acc.push(p);
                    }
                    acc
                });
        }
        self.selected_entry()
            .map(|e| vec![e.path.clone()])
            .unwrap_or_default()
    }

    /// Is the file at row `i` marked?
    fn is_marked(&self, i: usize) -> bool {
        self.entries
            .get(i)
            .is_some_and(|e| self.marked.contains(&e.path))
    }

    /// Emacs `vc-dir-mark` (`m`): mark the file under the cursor and advance to
    /// the next one, so a run of files can be marked by holding `m`.
    pub(crate) fn mark_file(&mut self, cx: &mut Context) {
        let Some(path) = self.selected_entry().map(|e| e.path.clone()) else {
            cx.editor.set_status("nothing to mark");
            return;
        };
        self.marked.insert(path.clone());
        self.move_selection(1);
        cx.editor
            .set_status(format!("marked {path} ({} marked)", self.marked.len()));
    }

    /// Emacs `vc-dir-unmark` (`DEL`): drop the mark on the file under the cursor.
    fn unmark_file(&mut self, cx: &mut Context) {
        let Some(path) = self.selected_entry().map(|e| e.path.clone()) else {
            return;
        };
        if self.marked.remove(&path) {
            cx.editor
                .set_status(format!("unmarked {path} ({} marked)", self.marked.len()));
        } else if !self.marked.is_empty() {
            // Emacs's `M` on a buffer that has marks clears them; `DEL` on an
            // unmarked file is a no-op, so say what is still marked.
            cx.editor
                .set_status(format!("{} file(s) still marked", self.marked.len()));
        }
    }

    /// Emacs `vc-dir-mark-all-files` (`M`): mark every file that has the same VC
    /// state as the one under the cursor (its section — unstaged, staged,
    /// untracked or conflicted). With nothing under the cursor, mark everything.
    /// Pressing it when marks already exist clears them, as Emacs's `M` does.
    pub(crate) fn mark_all_files(&mut self, cx: &mut Context) {
        if !self.marked.is_empty() {
            self.marked.clear();
            cx.editor.set_status("unmarked all files");
            return;
        }
        let section = self.selected_entry().map(|e| e.section);
        let paths: Vec<String> = self
            .entries
            .iter()
            .filter(|e| section.is_none_or(|s| e.section == s))
            .map(|e| e.path.clone())
            .collect();
        let what = match section {
            Some(s) => s.title(),
            None => "files",
        };
        self.marked.extend(paths);
        cx.editor
            .set_status(format!("marked {} {what}", self.marked.len()));
    }

    /// Emacs `vc-dir-mark-registered-files` (`* r`): mark every *registered*
    /// (git-tracked) file with a change — everything except the untracked ones.
    pub(crate) fn mark_registered_files(&mut self, cx: &mut Context) {
        let paths: Vec<String> = self
            .entries
            .iter()
            .filter(|e| !matches!(e.section, Section::Untracked | Section::Ignored))
            .map(|e| e.path.clone())
            .collect();
        if paths.is_empty() {
            cx.editor.set_status("no registered files with changes");
            return;
        }
        self.marked.extend(paths);
        cx.editor
            .set_status(format!("marked {} registered file(s)", self.marked.len()));
    }

    /// Open the `%` (`vc-dir-mark-by-regexp`) prompt: the next keys typed are the
    /// regexp, and Enter marks every file matching it.
    pub(crate) fn begin_mark_by_regexp(&mut self, cx: &mut Context) {
        self.mark_regexp = Some(String::new());
        cx.editor
            .set_status("mark files matching regexp (Enter to apply, Esc to cancel)");
    }

    /// Emacs `vc-dir-mark-by-regexp` (`% m`): mark every file whose path matches
    /// `re`. An unparsable regexp is reported, not swallowed.
    fn mark_by_regexp(&mut self, re: &str, cx: &mut Context) {
        let re = match regex::Regex::new(re) {
            Ok(re) => re,
            Err(e) => {
                cx.editor.set_error(format!("bad regexp: {e}"));
                return;
            }
        };
        let paths: Vec<String> = self
            .entries
            .iter()
            .filter(|e| re.is_match(&e.path))
            .map(|e| e.path.clone())
            .collect();
        if paths.is_empty() {
            cx.editor.set_status("no file matches that regexp");
            return;
        }
        let n = paths.len();
        self.marked.extend(paths);
        cx.editor
            .set_status(format!("marked {n} file(s) ({} marked)", self.marked.len()));
    }

    /// Stage the acted-on files (`git add -- <path>…`), then refresh. An ignored
    /// file among them needs `-f`, which changes nothing for the others.
    fn stage_selected(&mut self, cx: &mut Context) {
        let paths = self.acted_on();
        if paths.is_empty() {
            return;
        }
        let ignored = self
            .entries
            .iter()
            .any(|e| e.section == Section::Ignored && paths.contains(&e.path));
        let mut args = vec!["add"];
        if ignored {
            args.push("-f");
        }
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
        match self.run_git(&args) {
            Ok(()) => cx.editor.set_status(format!("staged {}", listing(&paths))),
            Err(e) => cx.editor.set_error(format!("git add: {e}")),
        }
        self.marked.clear();
        self.refresh();
    }

    /// Unstage the acted-on files (`git reset -q HEAD -- <path>…`), then refresh.
    fn unstage_selected(&mut self, cx: &mut Context) {
        let paths = self.acted_on();
        if paths.is_empty() {
            return;
        }
        let mut args = vec!["reset", "-q", "HEAD", "--"];
        args.extend(paths.iter().map(String::as_str));
        match self.run_git(&args) {
            Ok(()) => cx
                .editor
                .set_status(format!("unstaged {}", listing(&paths))),
            Err(e) => cx.editor.set_error(format!("git reset: {e}")),
        }
        self.marked.clear();
        self.refresh();
    }

    /// Discard the acted-on files' worktree changes: `git checkout -- <path>`
    /// for a tracked file, or delete it outright for an untracked one. Caller
    /// gates this behind a confirmation.
    fn discard_selected(&mut self, cx: &mut Context) {
        let paths = self.acted_on();
        if paths.is_empty() {
            return;
        }
        let mut failed = Vec::new();
        for path in &paths {
            let untracked = self.entries.iter().any(|e| {
                e.path == *path && matches!(e.section, Section::Untracked | Section::Ignored)
            });
            let result = if untracked {
                std::fs::remove_file(self.repo_dir.join(path)).map_err(|e| e.to_string())
            } else {
                self.run_git(&["checkout", "--", path])
            };
            if let Err(e) = result {
                failed.push(format!("{path}: {e}"));
            }
        }
        if failed.is_empty() {
            // Working-tree bytes reverted to HEAD: reload so the buffers and
            // their gutters drop the discarded changes.
            crate::commands::reload_all_open_docs(cx.editor);
            cx.editor
                .set_status(format!("discarded {}", listing(&paths)));
        } else {
            cx.editor
                .set_error(format!("discard failed: {}", failed.join("; ")));
        }
        self.marked.clear();
        self.refresh();
    }

    fn stage_all(&mut self, cx: &mut Context) {
        match self.run_git(&["add", "-A"]) {
            Ok(()) => cx.editor.set_status("staged all changes"),
            Err(e) => cx.editor.set_error(format!("git add -A: {e}")),
        }
        self.refresh();
    }

    fn unstage_all(&mut self, cx: &mut Context) {
        match self.run_git(&["reset", "-q"]) {
            Ok(()) => cx.editor.set_status("unstaged all changes"),
            Err(e) => cx.editor.set_error(format!("git reset: {e}")),
        }
        self.refresh();
    }

    /// Run a `git -C <repo> …` and return `(success, message)` where `message`
    /// is the trimmed stdout + stderr joined into one line (git's remote
    /// commands write their progress/result to stderr).
    fn run_git_message(&self, args: &[&str]) -> (bool, String) {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.repo_dir);
        for a in args {
            cmd.arg(a);
        }
        match cmd.output() {
            Ok(out) => {
                crate::git_console::record(&self.repo_dir, args, out.status.success());
                let mut parts = Vec::new();
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                if !stdout.trim().is_empty() {
                    parts.push(stdout.trim().to_string());
                }
                if !stderr.trim().is_empty() {
                    parts.push(stderr.trim().to_string());
                }
                (out.status.success(), condense(&parts.join("\n")))
            }
            Err(e) => (false, e.to_string()),
        }
    }

    /// Run a remote operation (push/fetch/pull), surface its output in the
    /// status line and refresh the buffer.
    fn remote_op(&mut self, cx: &mut Context, label: &str, args: &[&str]) {
        cx.editor.set_status(format!("{label}…"));
        let (ok, msg) = self.run_git_message(args);
        let msg = if msg.is_empty() {
            if ok {
                "done".to_string()
            } else {
                "failed".to_string()
            }
        } else {
            msg
        };
        if ok {
            // A pull can fast-forward HEAD and rewrite tracked files; push/fetch
            // leave the working tree. Reload buffers only when the tree moved.
            if args.first() == Some(&"pull") {
                crate::commands::reload_all_open_docs(cx.editor);
            }
            cx.editor.set_status(format!("{label}: {msg}"));
        } else {
            cx.editor.set_error(format!("{label}: {msg}"));
        }
        self.refresh();
    }

    /// The argv for a remote operation, aimed at the remote picked with `R` when
    /// there is one (`git push origin`) and otherwise left bare so git uses the
    /// branch's configured default (`git push`).
    fn remote_args(&self, op: &str) -> Vec<String> {
        match &self.remote {
            Some(r) => vec![op.to_string(), r.clone()],
            None => vec![op.to_string()],
        }
    }

    /// Run push/fetch/pull against the selected remote.
    fn remote_op_named(&mut self, cx: &mut Context, op: &str) {
        let args = self.remote_args(op);
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        self.remote_op(cx, op, &argv);
    }

    /// JetBrains "Force Push" (`Vcs.Push.Force`): push over a rewritten branch.
    ///
    /// `--force-with-lease`, never a bare `--force`: the lease makes git refuse
    /// when the remote moved since the last fetch, so a rebase of your own work
    /// goes through and someone else's push is not overwritten. The IDE's own
    /// Force Push sends the same flag.
    fn force_push(&mut self, cx: &mut Context) {
        let mut args = self.remote_args("push");
        args.insert(1, "--force-with-lease".to_string());
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        self.remote_op(cx, "force push", &argv);
    }

    /// Record the remote chosen in the [`MagitRemote`] picker; subsequent
    /// push/fetch/pull name it explicitly.
    pub(crate) fn set_remote(&mut self, name: String) {
        self.remote = Some(name);
    }

    /// Build the remote callback: open the [`MagitRemote`] picker.
    fn remote_callback(&self) -> Callback {
        let repo_dir = self.repo_dir.clone();
        let current = self.remote.clone();
        Box::new(move |compositor: &mut Compositor, _cx: &mut Context| {
            compositor.push(Box::new(MagitRemote::new(
                repo_dir.clone(),
                current.clone(),
            )));
        })
    }

    /// Emacs `vc-edit-next-command` (`C-x v !`), reached by name rather than by
    /// the status buffer's `!`: arm the one-shot "edit the next VC command"
    /// filter. The next key that would run git opens its argv for editing.
    pub(crate) fn arm_edit_next(&mut self) {
        self.edit_next = true;
    }

    // --- vc-edit-next-command ----------------------------------------------
    //
    // Emacs's `C-x v !` is a prefix that installs a one-shot filter on the shell
    // command VC is about to run: the next VC command is read back in the
    // minibuffer for editing, then run as edited. Anything else drops the
    // prefix. The same shape here: `!` arms `edit_next`, the next key that maps
    // to a git command fills the title-line prompt instead of running, and any
    // other key disarms.

    /// The git argv the key `key` would run, for the `!` prefix to present for
    /// editing. `None` for keys that run no git command (movement, sub-views,
    /// quit) — those drop the prefix, as Emacs's does when the following command
    /// isn't a VC command.
    fn pending_git_argv(&self, key: KeyEvent) -> Option<Vec<String>> {
        let owned = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<String>>();
        // The file operations act on the marked set (or the cursor row); a hunk
        // row stages through a patch on stdin instead and has no editable argv.
        let with_paths = |args: &[&str]| {
            if !matches!(self.selected_target(), Some(Target::File(_))) {
                return None;
            }
            let paths = self.acted_on();
            if paths.is_empty() {
                return None;
            }
            let mut v = owned(args);
            v.extend(paths);
            Some(v)
        };
        match key {
            key!('s') => with_paths(&["add", "--"]),
            key!('u') => with_paths(&["reset", "-q", "HEAD", "--"]),
            key!('X') => with_paths(&["checkout", "--"]),
            key!('S') => Some(owned(&["add", "-A"])),
            key!('U') => Some(owned(&["reset", "-q"])),
            key!('P') => Some(self.remote_args("push")),
            key!('F') => Some(self.remote_args("fetch")),
            key!('p') => Some(self.remote_args("pull")),
            key!('r') if self.rebase.is_some() => Some(owned(&["rebase", "--continue"])),
            key!('A') if self.rebase.is_some() => Some(owned(&["rebase", "--abort"])),
            _ => None,
        }
    }

    /// Run the command line the user edited at the `!` prompt. The line is split
    /// into words like a shell would (Emacs re-splits the edited minibuffer text
    /// with `split-string-and-unquote`) and a leading `git` is dropped, since we
    /// always exec git inside the repo.
    fn run_edited_command(&mut self, line: &str, cx: &mut Context) {
        let mut argv = split_argv(line);
        if argv.first().map(String::as_str) == Some("git") {
            argv.remove(0);
        }
        if argv.is_empty() {
            cx.editor.set_status("cancelled");
            return;
        }
        let args: Vec<&str> = argv.iter().map(String::as_str).collect();
        let (ok, msg) = self.run_git_noninteractive(&args);
        let msg = if msg.is_empty() {
            if ok {
                "done".to_string()
            } else {
                "failed".to_string()
            }
        } else {
            msg
        };
        let label = argv.join(" ");
        if ok {
            // An arbitrary edited command can rewrite the working tree, so the
            // open buffers have to follow it.
            crate::commands::reload_all_open_docs(cx.editor);
            cx.editor.set_status(format!("git {label}: {msg}"));
        } else {
            cx.editor.set_error(format!("git {label}: {msg}"));
        }
        self.marked.clear();
        self.refresh();
    }

    /// Run a `git -C <repo> …` with `GIT_EDITOR=true` (so any commit-message
    /// prompt auto-accepts and never blocks), returning `(success, message)`
    /// with stdout+stderr condensed into one status-line-friendly string.
    fn run_git_noninteractive(&self, args: &[&str]) -> (bool, String) {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.repo_dir);
        for a in args {
            cmd.arg(a);
        }
        cmd.env("GIT_EDITOR", "true");
        match cmd.output() {
            Ok(out) => {
                let mut parts = Vec::new();
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                if !stdout.trim().is_empty() {
                    parts.push(stdout.trim().to_string());
                }
                if !stderr.trim().is_empty() {
                    parts.push(stderr.trim().to_string());
                }
                (out.status.success(), condense(&parts.join("\n")))
            }
            Err(e) => (false, e.to_string()),
        }
    }

    /// `r` (when a rebase is in progress): `git rebase --continue`. Surfaces the
    /// outcome and refreshes — if it stops at the next conflict the buffer's
    /// conflict section and in-progress notice reflect that, so the
    /// resolve→continue loop keeps working.
    fn rebase_continue(&mut self, cx: &mut Context) {
        let (ok, msg) = self.run_git_noninteractive(&["rebase", "--continue"]);
        let msg = if msg.is_empty() {
            if ok {
                "continued".to_string()
            } else {
                "stopped".to_string()
            }
        } else {
            msg
        };
        if ok {
            // Rebase advanced HEAD and rewrote the working tree: reload buffers.
            crate::commands::reload_all_open_docs(cx.editor);
            cx.editor.set_status(format!("rebase: {msg}"));
        } else {
            cx.editor.set_error(format!("rebase: {msg}"));
        }
        self.refresh();
    }

    /// `A` (when a rebase is in progress): `git rebase --abort`, restoring the
    /// pre-rebase HEAD, then refresh.
    fn rebase_abort(&mut self, cx: &mut Context) {
        let (ok, msg) = self.run_git_noninteractive(&["rebase", "--abort"]);
        let msg = if msg.is_empty() {
            if ok {
                "aborted".to_string()
            } else {
                "abort failed".to_string()
            }
        } else {
            msg
        };
        if ok {
            // Abort restored the pre-rebase HEAD and working tree: reload buffers.
            crate::commands::reload_all_open_docs(cx.editor);
            cx.editor.set_status(format!("rebase: {msg}"));
        } else {
            cx.editor.set_error(format!("rebase: {msg}"));
        }
        self.refresh();
    }

    /// Build the linear list of rendered rows from the current entries.
    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut head_line = format!("On branch {}", self.head);
        if let Some((behind, ahead)) = self.upstream {
            if ahead > 0 || behind > 0 {
                head_line.push_str(&format!(" (ahead {ahead}, behind {behind})"));
            } else {
                head_line.push_str(" (up to date)");
            }
        }
        rows.push(Row::Info(head_line));
        // Only shown once a remote has been picked with `R`; without one git
        // resolves push/fetch/pull against its own default.
        if let Some(remote) = &self.remote {
            rows.push(Row::Info(format!("Remote {remote}")));
        }
        if let Some(rb) = &self.rebase {
            rows.push(Row::Header(format!(
                "Rebasing onto {} ({}/{}) — r continue, A abort",
                rb.onto, rb.done, rb.total
            )));
        }
        if self.entries.is_empty() {
            rows.push(Row::Blank);
            rows.push(Row::Info("nothing to commit, working tree clean".into()));
            return rows;
        }
        for section in [
            Section::Untracked,
            Section::Unstaged,
            Section::Staged,
            Section::Conflict,
            Section::Ignored,
        ] {
            let idxs: Vec<usize> = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.section == section)
                .map(|(i, _)| i)
                .collect();
            if idxs.is_empty() {
                continue;
            }
            rows.push(Row::Blank);
            rows.push(Row::Header(format!("{} ({})", section.title(), idxs.len())));
            let listed: Vec<(Option<usize>, usize, &str)> = if self.group_dirs {
                group_by_directory(idxs.iter().map(|&i| self.entries[i].path.as_str()))
                    .into_iter()
                    .map(|(k, depth, name)| (k.map(|k| idxs[k]), depth, name))
                    .collect()
            } else {
                idxs.iter().map(|&i| (Some(i), 0, "")).collect()
            };
            for (idx, depth, name) in listed {
                let Some(i) = idx else {
                    // Aligned with the path column of the file rows.
                    rows.push(Row::Dir(format!("      {}{name}/", "  ".repeat(depth))));
                    continue;
                };
                rows.push(Row::File(i));
                let entry = &self.entries[i];
                let key = (entry.section, entry.path.clone());
                if !self.expanded.contains(&key) {
                    continue;
                }
                match self.diffs.get(&key) {
                    Some(fd) if !fd.hunks.is_empty() => {
                        for (h, hunk) in fd.hunks.iter().enumerate() {
                            rows.push(Row::HunkHeader {
                                entry: i,
                                hunk: h,
                                text: hunk.header.clone(),
                            });
                            for (l, line) in hunk.body.iter().enumerate() {
                                rows.push(Row::HunkLine {
                                    entry: i,
                                    hunk: h,
                                    line: l,
                                    text: line.clone(),
                                });
                            }
                        }
                    }
                    _ => {
                        let note = match entry.section {
                            Section::Untracked => "(untracked — s stages the whole file)",
                            Section::Conflict => "(conflict — resolve via Enter)",
                            Section::Ignored => "(ignored — s stages it with git add -f)",
                            _ => "(no changes to show)",
                        };
                        rows.push(Row::Note(note.to_string()));
                    }
                }
            }
        }
        rows
    }

    /// Move the selection by `delta`, clamped to the target range.
    fn move_selection(&mut self, delta: isize) {
        let count = self.targets().len();
        if count == 0 {
            return;
        }
        let max = count as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }

    /// Visit the selected file: open it in the editor and close this overlay.
    /// A conflict row additionally launches the `:merge` resolver.
    fn visit_callback(&self) -> Option<Callback> {
        let entry = self.selected_entry()?.clone();
        let abs = self.repo_dir.join(&entry.path);
        Some(Box::new(
            move |compositor: &mut Compositor, cx: &mut Context| {
                compositor.pop();
                if let Err(err) = cx.editor.open(&abs, Action::Replace) {
                    cx.editor
                        .set_error(format!("failed to open {}: {err}", abs.display()));
                    return;
                }
                if entry.section == Section::Conflict {
                    crate::commands::typed::open_merge(cx.editor, cx.jobs);
                }
            },
        ))
    }

    /// Build the commit callback: open the multi-line [`MagitCommit`] message
    /// editor. A plain commit refuses when nothing is staged, unless
    /// [`COMMIT_ALL`] is on and tracked files changed; an amend opens the
    /// editor pre-filled with the last commit message (`git log -1 --format=%B`)
    /// and is allowed even with nothing staged (a reword).
    fn commit_callback(&self, amend: bool) -> Callback {
        let has_staged = self.entries.iter().any(|e| e.section == Section::Staged);
        let has_unstaged = self.entries.iter().any(|e| e.section == Section::Unstaged);
        let all = !amend && !has_staged && has_unstaged && COMMIT_ALL.load(Ordering::Relaxed);
        let repo_dir = self.repo_dir.clone();
        Box::new(move |compositor: &mut Compositor, cx: &mut Context| {
            if !amend && !has_staged && !all {
                cx.editor.set_status("nothing staged to commit");
                return;
            }
            let initial = if amend {
                git_output(&repo_dir, &["log", "-1", "--format=%B"]).unwrap_or_default()
            } else {
                String::new()
            };
            let mut editor = MagitCommit::new(repo_dir.clone(), amend, initial.trim_end());
            editor.all = all;
            compositor.push(Box::new(editor));
        })
    }

    /// Build the log callback: open the [`MagitLog`] commit-log sub-view.
    fn log_callback(&self) -> Callback {
        let repo_dir = self.repo_dir.clone();
        Box::new(move |compositor: &mut Compositor, _cx: &mut Context| {
            compositor.push(Box::new(MagitLog::new(repo_dir.clone())));
        })
    }

    /// Build the branch callback: open the [`MagitBranch`] menu.
    fn branch_callback(&self) -> Callback {
        let repo_dir = self.repo_dir.clone();
        Box::new(move |compositor: &mut Compositor, _cx: &mut Context| {
            compositor.push(Box::new(MagitBranch::new(repo_dir.clone())));
        })
    }

    /// Build the stash callback: open the [`MagitStash`] menu.
    fn stash_callback(&self) -> Callback {
        let repo_dir = self.repo_dir.clone();
        Box::new(move |compositor: &mut Compositor, _cx: &mut Context| {
            compositor.push(Box::new(MagitStash::new(repo_dir.clone())));
        })
    }

    /// Build the forge callback: open the [`MagitForge`] topic list (issues and
    /// pull requests). The Magit forge dispatch is bound to `N`.
    fn forge_callback(&self) -> Callback {
        let repo_dir = self.repo_dir.clone();
        Box::new(move |compositor: &mut Compositor, _cx: &mut Context| {
            compositor.push(Box::new(MagitForge::new(repo_dir.clone())));
        })
    }

    /// The body index of the line the line cursor is on, while its hunk is
    /// still the selection.
    fn picked_line(&self) -> Option<usize> {
        let (target, line) = self.line_cursor?;
        (self.selected_target() == Some(target)).then_some(line)
    }

    /// `J`/`K`: move the line cursor to the next / previous changed (`+`/`-`)
    /// line of the selected hunk. Returns the line picked, or `None` when the
    /// selection is not a hunk or no changed line lies that way.
    fn step_line(&mut self, forward: bool) -> Option<String> {
        let target @ Target::Hunk { entry, hunk } = self.selected_target()? else {
            return None;
        };
        let e = &self.entries[entry];
        let body = &self
            .diffs
            .get(&(e.section, e.path.clone()))?
            .hunks
            .get(hunk)?
            .body;
        let changed = |i: &usize| matches!(body[*i].chars().next(), Some('+' | '-'));
        let from = self.picked_line();
        let next = if forward {
            (from.map_or(0, |l| l + 1)..body.len()).find(changed)
        } else {
            (0..from.unwrap_or(body.len())).rev().find(changed)
        }?;
        let text = body[next].clone();
        self.line_cursor = Some((target, next));
        Some(text)
    }

    /// `s`: stage the selection. On a file row this stages the whole file
    /// (slice-1 behaviour); on a hunk row it stages just that hunk via
    /// `git apply --cached`.
    fn stage(&mut self, cx: &mut Context) {
        match self.selected_target() {
            Some(Target::File(_)) => self.stage_selected(cx),
            Some(Target::Hunk { entry, hunk }) => {
                if self.entries[entry].section == Section::Unstaged {
                    let line = self.picked_line().map(|l| l..=l);
                    self.apply_hunk(cx, entry, hunk, line, false);
                } else {
                    cx.editor
                        .set_status("hunk is already staged (press u to unstage)");
                }
            }
            None => {}
        }
    }

    /// `u`: unstage the selection. On a file row this unstages the whole file;
    /// on a hunk row it unstages just that hunk via `git apply --cached
    /// --reverse`.
    fn unstage(&mut self, cx: &mut Context) {
        match self.selected_target() {
            Some(Target::File(_)) => self.unstage_selected(cx),
            Some(Target::Hunk { entry, hunk }) => {
                if self.entries[entry].section == Section::Staged {
                    let line = self.picked_line().map(|l| l..=l);
                    self.apply_hunk(cx, entry, hunk, line, true);
                } else {
                    cx.editor
                        .set_status("hunk is not staged (press s to stage)");
                }
            }
            None => {}
        }
    }

    /// `w`: stage (in the unstaged section) or unstage (in the staged one) the
    /// whole run of changed lines around the picked line ([`change_block`]),
    /// JetBrains Include Whole Changed Lines.
    fn apply_change_block(&mut self, cx: &mut Context) {
        let (Some(Target::Hunk { entry, hunk }), Some(line)) =
            (self.selected_target(), self.picked_line())
        else {
            cx.editor
                .set_status("pick a changed line of a hunk first (J/K)");
            return;
        };
        let e = &self.entries[entry];
        let reverse = match e.section {
            Section::Unstaged => false,
            Section::Staged => true,
            _ => return,
        };
        let Some(block) = self
            .diffs
            .get(&(e.section, e.path.clone()))
            .and_then(|fd| fd.hunks.get(hunk))
            .map(|h| change_block(&h.body, line))
        else {
            return;
        };
        self.apply_hunk(cx, entry, hunk, Some(block), reverse);
    }

    /// Apply (stage) or reverse-apply (unstage) a single hunk by building a
    /// minimal one-hunk patch from the cached [`FileDiff`] and feeding it to
    /// `git apply --cached [--reverse]` via a temp file. With `lines`, only
    /// the changes among those body lines of the hunk ([`line_patch`]). Surfaces any
    /// `git apply` error in the status line and never panics.
    fn apply_hunk(
        &mut self,
        cx: &mut Context,
        entry: usize,
        hunk: usize,
        lines: Option<RangeInclusive<usize>>,
        reverse: bool,
    ) {
        let Some(e) = self.entries.get(entry).cloned() else {
            return;
        };
        let key = (e.section, e.path.clone());
        // Clone the patch pieces so we drop the borrow on `self.diffs` before
        // shelling out / refreshing.
        let patch = match self.diffs.get(&key).and_then(|fd| {
            let h = fd.hunks.get(hunk)?;
            match lines.clone() {
                Some(l) => line_patch(&fd.header, h, l, reverse),
                None => Some(hunk_patch(&fd.header, h)),
            }
        }) {
            Some(p) => p,
            None => {
                cx.editor.set_error("no hunk to apply (try g to refresh)");
                return;
            }
        };

        let tmp = std::env::temp_dir().join(format!(
            "zmax-magit-hunk-{}-{}.patch",
            std::process::id(),
            hunk
        ));
        if let Err(err) = std::fs::write(&tmp, &patch) {
            cx.editor
                .set_error(format!("hunk apply: temp write failed: {err}"));
            return;
        }
        let tmp_str = tmp.to_string_lossy().into_owned();
        let mut args = vec!["apply", "--cached"];
        if reverse {
            args.push("--reverse");
        }
        args.push(&tmp_str);
        let result = self.run_git(&args);
        let _ = std::fs::remove_file(&tmp);
        match result {
            Ok(()) => {
                let verb = if reverse { "unstaged" } else { "staged" };
                let what = match &lines {
                    None => "hunk",
                    Some(l) if l.start() == l.end() => "line",
                    Some(_) => "lines",
                };
                cx.editor.set_status(format!("{verb} {what} in {}", e.path));
            }
            Err(err) => cx.editor.set_error(format!("git apply: {err}")),
        }
        self.refresh();
    }

    /// `Tab`: toggle inline expansion of the selection's file. Untracked and
    /// conflict files have no separable hunks, so the expanded view just shows a
    /// note.
    fn toggle_expand(&mut self, cx: &mut Context) {
        let Some(e) = self.selected_entry().cloned() else {
            return;
        };
        let key = (e.section, e.path.clone());
        // `remove` returns false when it wasn't expanded → expand it now.
        if !self.expanded.remove(&key) {
            if e.section == Section::Untracked {
                cx.editor
                    .set_status("untracked file — press s to stage the whole file");
            }
            self.expanded.insert(key);
        }
        self.refresh();
    }
}

/// Schedule a refresh of the (possibly buried) [`MagitStatus`] overlay once the
/// current job settles — used after a commit pops its editor.
fn schedule_status_refresh(cx: &mut Context) {
    cx.jobs.callback(async move {
        let call = crate::job::Callback::EditorCompositor(Box::new(
            move |_editor, compositor: &mut Compositor| {
                if let Some(m) = compositor.find::<MagitStatus>() {
                    m.refresh();
                }
            },
        ));
        Ok(call)
    });
}

/// Name the files an operation touched: the path itself for one file, a count
/// plus the first few names for several (what the status line has room for).
fn listing(paths: &[String]) -> String {
    match paths {
        [] => "nothing".to_string(),
        [one] => one.clone(),
        _ => {
            let shown: Vec<&str> = paths.iter().take(3).map(String::as_str).collect();
            let rest = paths.len() - shown.len();
            if rest == 0 {
                format!("{} files ({})", paths.len(), shown.join(", "))
            } else {
                format!("{} files ({}, …)", paths.len(), shown.join(", "))
            }
        }
    }
}

/// Collapse a multi-line git message into a single status-line-friendly string:
/// non-empty lines joined with `" · "`, truncated so the status bar stays sane.
fn condense(msg: &str) -> String {
    let joined = msg
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if joined.chars().count() > 160 {
        let truncated: String = joined.chars().take(157).collect();
        format!("{truncated}…")
    } else {
        joined
    }
}

impl Component for MagitStatus {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };

        // `%` (vc-dir-mark-by-regexp) reads its regexp on the title line; while it
        // is open every key belongs to it.
        if self.mark_regexp.is_some() {
            match key {
                key!(Esc) | ctrl!('g') => {
                    self.mark_regexp = None;
                    cx.editor.set_status("cancelled");
                }
                key!(Enter) => {
                    let re = self.mark_regexp.take().unwrap_or_default();
                    if re.is_empty() {
                        cx.editor.set_status("cancelled");
                    } else {
                        self.mark_by_regexp(&re, cx);
                    }
                }
                key!(Backspace) => {
                    if let Some(buf) = &mut self.mark_regexp {
                        buf.pop();
                    }
                }
                KeyEvent {
                    code: KeyCode::Char(c),
                    modifiers,
                } if modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT => {
                    if let Some(buf) = &mut self.mark_regexp {
                        buf.push(c);
                    }
                }
                _ => {}
            }
            return EventResult::Consumed(None);
        }

        // The `!` prompt owns every key while the edited command line is open.
        if self.edit_command.is_some() {
            match key {
                key!(Esc) | ctrl!('g') => {
                    self.edit_command = None;
                    cx.editor.set_status("cancelled");
                }
                key!(Enter) => {
                    let line = self.edit_command.take().unwrap_or_default();
                    self.run_edited_command(&line, cx);
                }
                key!(Backspace) => {
                    if let Some(buf) = &mut self.edit_command {
                        buf.pop();
                    }
                }
                KeyEvent {
                    code: KeyCode::Char(c),
                    modifiers,
                } if modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT => {
                    if let Some(buf) = &mut self.edit_command {
                        buf.push(c);
                    }
                }
                _ => {}
            }
            return EventResult::Consumed(None);
        }

        // `!` (vc-edit-next-command) is armed: the next key that would run git
        // opens the command for editing instead, and any other key disarms.
        if self.edit_next {
            self.edit_next = false;
            if let Some(argv) = self.pending_git_argv(key) {
                self.edit_command = Some(format!("git {}", argv.join(" ")));
                cx.editor
                    .set_status("edit the git command (Enter to run, Esc to cancel)");
                return EventResult::Consumed(None);
            }
        }

        // Any key other than a confirming `X` cancels a pending discard.
        if key != key!('X') && self.pending_discard {
            self.pending_discard = false;
        }

        // Same for the force push: anything but a second `f` calls it off.
        if key != key!('f') && self.pending_force_push {
            self.pending_force_push = false;
        }

        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });

        match key {
            // ---- vc-dir marks ----
            key!('m') => self.mark_file(cx),
            key!('M') => self.mark_all_files(cx),
            key!(Backspace) => self.unmark_file(cx),
            key!('*') => self.mark_registered_files(cx),
            key!('I') => {
                self.show_ignored = !self.show_ignored;
                self.refresh();
                cx.editor.set_status(if self.show_ignored {
                    "ignored files shown"
                } else {
                    "ignored files hidden"
                });
            }
            key!('D') => {
                self.group_dirs = !self.group_dirs;
                cx.editor.set_status(if self.group_dirs {
                    "changes: grouped by directory"
                } else {
                    "changes: flat"
                });
            }
            key!('%') => {
                self.mark_regexp = Some(String::new());
                cx.editor
                    .set_status("mark files matching regexp (Enter to apply, Esc to cancel)");
            }
            key!('q') | key!(Esc) | ctrl!('c') => return EventResult::Consumed(Some(close)),
            key!('j') | key!(Down) | ctrl!('n') => self.move_selection(1),
            key!('k') | key!(Up) | ctrl!('p') => self.move_selection(-1),
            key!('g') => self.refresh(),
            key!('G') | key!(End) => self.selected = self.targets().len().saturating_sub(1),
            key!(Home) => self.selected = 0,
            key!(Tab) => self.toggle_expand(cx),
            key!('s') => self.stage(cx),
            key!('u') => self.unstage(cx),
            key!('w') => self.apply_change_block(cx),
            key!('J') | key!('K') => match self.step_line(key == key!('J')) {
                Some(text) => cx.editor.set_status(format!("line: {text}")),
                None => cx
                    .editor
                    .set_status("no changed line that way in the selected hunk"),
            },
            key!('S') => self.stage_all(cx),
            key!('U') => self.unstage_all(cx),
            key!('b') => return EventResult::Consumed(Some(self.branch_callback())),
            key!('z') => return EventResult::Consumed(Some(self.stash_callback())),
            key!('N') => return EventResult::Consumed(Some(self.forge_callback())),
            key!('X') => {
                if self.entries.is_empty() {
                    // nothing to discard
                } else if self.pending_discard {
                    self.pending_discard = false;
                    self.discard_selected(cx);
                } else {
                    self.pending_discard = true;
                    let name = self
                        .selected_entry()
                        .map(|e| e.path.as_str())
                        .unwrap_or("file");
                    cx.editor
                        .set_status(format!("press X again to discard {name}"));
                }
            }
            key!('c') => return EventResult::Consumed(Some(self.commit_callback(false))),
            key!('a') => return EventResult::Consumed(Some(self.commit_callback(true))),
            key!('C') => {
                let all = !COMMIT_ALL.fetch_xor(true, Ordering::Relaxed);
                cx.editor.set_status(if all {
                    "nothing staged: c commits all tracked changes"
                } else {
                    "nothing staged: c refuses"
                });
            }
            key!('l') => return EventResult::Consumed(Some(self.log_callback())),
            key!('P') => self.remote_op_named(cx, "push"),
            key!('f') => {
                if self.pending_force_push {
                    self.pending_force_push = false;
                    self.force_push(cx);
                } else {
                    self.pending_force_push = true;
                    cx.editor
                        .set_status("press f again to force push (--force-with-lease)");
                }
            }
            key!('F') => self.remote_op_named(cx, "fetch"),
            key!('p') => self.remote_op_named(cx, "pull"),
            key!('R') => return EventResult::Consumed(Some(self.remote_callback())),
            key!('!') => {
                self.edit_next = true;
                cx.editor
                    .set_status("! : the next git command will be opened for editing");
            }
            key!('r') if self.rebase.is_some() => self.rebase_continue(cx),
            key!('A') if self.rebase.is_some() => self.rebase_abort(cx),
            key!(Enter) => {
                if let Some(cb) = self.visit_callback() {
                    return EventResult::Consumed(Some(cb));
                }
            }
            _ => {}
        }
        // Stay modal: never leak keys to the editor behind us.
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        // `transparent-background`: drop the panel fill so the terminal shows
        // through, matching the editor surface and the rest of the IDE.
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let plus_style = theme.get("diff.plus");
        let minus_style = theme.get("diff.minus");
        let conflict_style = theme.get("diff.delta.conflict");
        let sel_style = theme.get("ui.selection");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 3 {
            return;
        }

        // Title + key hint. While `%` is reading a regexp, the title line shows
        // the prompt instead (the mark applies on Enter).
        let title = " Magit status";
        surface.set_stringn(area.x, area.y, title, area.width as usize, header_style);
        if let Some(buf) = &self.mark_regexp {
            let line = format!("Mark files matching regexp: {buf}_");
            surface.set_stringn(
                area.x + title.len() as u16 + 2,
                area.y,
                &line,
                area.width as usize,
                info_style,
            );
        } else if let Some(buf) = &self.edit_command {
            // `!` (vc-edit-next-command): the command git is about to run, open
            // for editing on the title line.
            let line = format!("Edit command: {buf}_");
            surface.set_stringn(
                area.x + title.len() as u16 + 2,
                area.y,
                &line,
                area.width as usize,
                info_style,
            );
        } else {
            let hint =
                "Tab expand  s stage  u unstage  J/K line  w block  X discard  m mark  M mark-all  % regexp  * registered  I ignored  D dirs  c commit  C commit-all  a amend  f force-push  b branch  z stash  N forge  R remote  ! edit-cmd  l log  g refresh  q quit";
            if (title.len() + hint.len() + 3) < area.width as usize {
                surface.set_stringn(
                    area.x + area.width - hint.len() as u16 - 1,
                    area.y,
                    hint,
                    hint.len(),
                    info_style,
                );
            }
        }

        let body_y = area.y + 2;
        let body_h = area.height.saturating_sub(2);
        self.viewport = body_h as usize;

        let text_style = theme.get("ui.text");
        let sel_target = self.selected_target();
        let picked_line = self.picked_line();
        let cursor_style = theme.get("ui.cursor");
        let rows = self.rows();
        // Keep the selected target's row inside the viewport.
        let is_selected_row = |row: &Row| -> bool {
            match (row, sel_target) {
                (Row::File(i), Some(Target::File(j))) => *i == j,
                (
                    Row::HunkHeader { entry, hunk, .. },
                    Some(Target::Hunk {
                        entry: se,
                        hunk: sh,
                    }),
                ) => *entry == se && *hunk == sh,
                _ => false,
            }
        };
        // A row belongs to the selected hunk (header or body) — highlighted as a
        // block when that hunk is the selection.
        let in_selected_hunk = |row: &Row| -> bool {
            match (row, sel_target) {
                (
                    Row::HunkHeader { entry, hunk, .. } | Row::HunkLine { entry, hunk, .. },
                    Some(Target::Hunk {
                        entry: se,
                        hunk: sh,
                    }),
                ) => *entry == se && *hunk == sh,
                _ => false,
            }
        };
        if let Some(sel_row) = rows.iter().position(is_selected_row) {
            if sel_row < self.scroll {
                self.scroll = sel_row;
            } else if sel_row >= self.scroll + self.viewport {
                self.scroll = sel_row - self.viewport + 1;
            }
        }

        for (offset, row) in rows
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            let selected_block = is_selected_row(row) || in_selected_hunk(row);
            match row {
                Row::Blank => {}
                Row::Info(text) | Row::Dir(text) => {
                    surface.set_stringn(area.x, y, text, area.width as usize, info_style);
                }
                Row::Header(text) => {
                    surface.set_stringn(area.x, y, text, area.width as usize, header_style);
                }
                Row::Note(text) => {
                    surface.set_stringn(
                        area.x,
                        y,
                        &format!("    {text}"),
                        area.width as usize,
                        info_style,
                    );
                }
                Row::File(i) => {
                    let entry = &self.entries[*i];
                    let base = match entry.section {
                        Section::Untracked => plus_style,
                        Section::Unstaged => minus_style,
                        Section::Staged => plus_style,
                        Section::Conflict => conflict_style,
                        Section::Ignored => info_style,
                    };
                    if selected_block {
                        surface.set_style(Rect::new(area.x, y, area.width, 1), sel_style);
                    }
                    let marker = if self.expanded.contains(&(entry.section, entry.path.clone())) {
                        '▾'
                    } else {
                        '▸'
                    };
                    // The vc-dir mark column: `*` on a marked file.
                    let mark = if self.is_marked(*i) { '*' } else { ' ' };
                    // Grouped by directory: the file name, indented under its
                    // directory headings.
                    let path = if self.group_dirs {
                        let (dirs, leaf) = split_dirs(&entry.path);
                        let depth = dirs.split('/').filter(|d| !d.is_empty()).count();
                        format!("{}{leaf}", "  ".repeat(depth))
                    } else {
                        entry.path.clone()
                    };
                    let line = format!("{mark}{marker} {} {path}", entry.code());
                    let style = if selected_block { sel_style } else { base };
                    surface.set_stringn(area.x, y, &line, area.width as usize, style);
                }
                Row::HunkHeader { text, .. } => {
                    if selected_block {
                        surface.set_style(Rect::new(area.x, y, area.width, 1), sel_style);
                    }
                    let style = if selected_block {
                        sel_style
                    } else {
                        info_style
                    };
                    surface.set_stringn(
                        area.x,
                        y,
                        &format!("    {text}"),
                        area.width as usize,
                        style,
                    );
                }
                Row::HunkLine { line, text, .. } => {
                    // The line `J`/`K` picked in the selected hunk.
                    let picked = selected_block && picked_line == Some(*line);
                    if selected_block {
                        surface.set_style(Rect::new(area.x, y, area.width, 1), sel_style);
                    }
                    let base = if text.starts_with('+') {
                        plus_style
                    } else if text.starts_with('-') {
                        minus_style
                    } else {
                        text_style
                    };
                    let style = if picked {
                        cursor_style
                    } else if selected_block {
                        sel_style
                    } else {
                        base
                    };
                    surface.set_stringn(
                        area.x,
                        y,
                        &format!("  {} {text}", if picked { '▶' } else { ' ' }),
                        area.width as usize,
                        style,
                    );
                }
            }
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit")
    }
}

/// Split an edited command line into argv the way a shell splits simple input:
/// whitespace separates words, single or double quotes group one, and a
/// backslash escapes the next character. Used by the `!`
/// (`vc-edit-next-command`) prompt, where Emacs re-splits the edited minibuffer
/// text with `split-string-and-unquote`. Pure and unit-tested.
fn split_argv(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    // A word can be empty and still be a word (`''`), so track "started"
    // separately from the buffer's contents.
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                    started = true;
                }
            }
            '\'' | '"' if quote == Some(c) => quote = None,
            '\'' | '"' if quote.is_none() => {
                quote = Some(c);
                started = true;
            }
            c if c.is_whitespace() && quote.is_none() => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(cur);
    }
    out
}

/// Byte offset of the `char_idx`-th character in `s` (or `s.len()` if past the
/// end), for editing a `String` by character position.
fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// `log-edit-maximum-comment-ring-size` — Emacs's cap on the comment ring.
const COMMENT_RING_SIZE: usize = 32;

/// `log-edit-comment-ring`: the commit messages entered so far, newest first, so
/// index `n` is Emacs's `(ring-ref log-edit-comment-ring n)`. Emacs keeps this for
/// the life of the Emacs session and never writes it to disk; this keeps it for
/// the life of the process, shared by every commit editor opened in it.
static COMMENT_RING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// `log-edit-last-comment-match`: the substring `M-r`/`M-s` fall back to when the
/// prompt is answered with an empty string.
static LAST_COMMENT_MATCH: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Snapshot of [`COMMENT_RING`] (newest first).
fn comment_ring() -> Vec<String> {
    COMMENT_RING.lock().map(|r| r.clone()).unwrap_or_default()
}

/// `log-edit-remember-comment`: push `comment` onto the front of the ring unless
/// it already *is* the newest entry, then drop anything past the ring size.
fn remember_comment(comment: &str) {
    let Ok(mut ring) = COMMENT_RING.lock() else {
        return;
    };
    if ring.first().map(String::as_str) == Some(comment) {
        return;
    }
    ring.insert(0, comment.to_string());
    ring.truncate(COMMENT_RING_SIZE);
}

/// A multi-line commit-message editor overlay.
///
/// Opened from the status buffer with `c` (fresh) or `a` (amend, pre-filled with
/// the last message). The user types a normal multi-line message; `Ctrl-c
/// Ctrl-c` (two presses) confirms and `Esc` cancels. On confirm the message is
/// written to a temp file and committed with `git commit -F <tempfile>` (plus
/// `--amend` when amending), so multi-line text and shell-special characters are
/// handled safely; the buried [`MagitStatus`] is then refreshed.
///
/// Emacs's Log Edit comment ring is here too: `M-p`/`M-n` cycle backward/forward
/// through the messages committed earlier in this session and `M-r`/`M-s` search
/// that ring backward/forward for a substring.
pub struct MagitCommit {
    repo_dir: PathBuf,
    /// True when amending the previous commit (`git commit --amend`).
    amend: bool,
    /// Commit every changed tracked file (`git commit --all`); set from
    /// [`COMMIT_ALL`] when nothing is staged.
    all: bool,
    /// Message body, one entry per line (never empty: at least `[""]`).
    lines: Vec<String>,
    /// Cursor line index into `lines`.
    row: usize,
    /// Cursor column as a character index within `lines[row]`.
    col: usize,
    /// Top visible body row.
    scroll: usize,
    /// Body rows visible in the last render.
    viewport: usize,
    /// Set after one `Ctrl-c`; a second `Ctrl-c` confirms the commit.
    pending_confirm: bool,
    /// The `*vc-diff*` / `*vc-log-files*` pane `C-c C-d` and `C-c C-f` pop up,
    /// shown under the message and scrolled with PageUp/PageDown. Emacs uses a
    /// separate window; this overlay has one, so it shows it inline.
    pane: Option<Pane>,
    /// `log-edit-comment-ring-index`: where the comment ring commands last landed,
    /// or `None` (Emacs's nil) before any of them ran.
    ring_index: Option<usize>,
    /// The open `M-r`/`M-s` prompt: `true` when searching backward (`M-r`), plus
    /// the substring typed so far.
    searching: Option<(bool, String)>,
    /// Whether the buffer is in evil *normal* state. Spacemacs opens
    /// `git-commit-mode` in insert state and `ESC` leaves for normal state, where
    /// the `SPC m` major-mode leader is live; `ESC` is not an abort there, which
    /// is why leaving the commit is `SPC m a` / `SPC m k` or `C-c C-k`.
    normal: bool,
    /// How far into the `SPC m` leader the user has typed: `None` for nothing,
    /// `Some(' ')` after `SPC`, `Some('m')` after `SPC m`.
    leader: Option<char>,
}

/// The read-only pane `log-edit-show-diff` / `log-edit-show-files` displays.
struct Pane {
    title: String,
    lines: Vec<String>,
    scroll: usize,
}

impl MagitCommit {
    fn new(repo_dir: PathBuf, amend: bool, initial: &str) -> Self {
        let mut lines: Vec<String> = initial.split('\n').map(str::to_string).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        let row = lines.len() - 1;
        let col = lines[row].chars().count();
        MagitCommit {
            repo_dir,
            amend,
            all: false,
            lines,
            row,
            col,
            scroll: 0,
            viewport: 1,
            pending_confirm: false,
            pane: None,
            ring_index: None,
            searching: None,
            // `git-commit-mode` starts in insert state, as it does in Spacemacs.
            normal: false,
            leader: None,
        }
    }

    /// The diff this commit will record: the staged changes, or `HEAD~..` when
    /// amending (the previous commit plus what is staged now) — what
    /// `log-edit-diff-function` shows.
    fn commit_diff(&self) -> String {
        let args: &[&str] = if self.amend {
            &["diff", "--cached", "HEAD~"]
        } else if self.all {
            &["diff", "HEAD"]
        } else {
            &["diff", "--cached"]
        };
        git_output(&self.repo_dir, args).unwrap_or_default()
    }

    /// The files this commit will record (`log-edit-files`).
    fn commit_files(&self) -> Vec<String> {
        let args: &[&str] = if self.amend {
            &["diff", "--cached", "--name-only", "HEAD~"]
        } else if self.all {
            &["diff", "--name-only", "HEAD"]
        } else {
            &["diff", "--cached", "--name-only"]
        };
        git_output(&self.repo_dir, args)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Emacs `log-edit-show-diff` (`C-c C-d`): show the diff of what is about to
    /// be committed.
    pub(crate) fn show_diff(&mut self, cx: &mut Context) {
        let diff = self.commit_diff();
        if diff.trim().is_empty() {
            cx.editor.set_status("nothing staged: no diff to show");
            return;
        }
        self.pane = Some(Pane {
            title: "*vc-diff*".to_string(),
            lines: diff.lines().map(str::to_string).collect(),
            scroll: 0,
        });
    }

    /// Emacs `log-edit-show-files` (`C-c C-f`): list the files to be committed.
    pub(crate) fn show_files(&mut self, cx: &mut Context) {
        let files = self.commit_files();
        if files.is_empty() {
            cx.editor.set_status("nothing staged: no files to commit");
            return;
        }
        self.pane = Some(Pane {
            title: format!("*vc-log-files* ({})", files.len()),
            lines: files,
            scroll: 0,
        });
    }

    /// Insert `text` (a block of lines) at the cursor, leaving point after it.
    fn insert_lines(&mut self, text: &[String]) {
        for (i, line) in text.iter().enumerate() {
            if i > 0 {
                self.newline();
            }
            for c in line.chars() {
                self.insert_char(c);
            }
        }
    }

    /// Emacs `log-edit-generate-changelog-from-diff` (`C-c C-w`): write the
    /// commit message from the diff itself — a ChangeLog-style line per changed
    /// file, naming the functions its hunks touched.
    pub(crate) fn generate_changelog_from_diff(&mut self, cx: &mut Context) {
        let diff = self.commit_diff();
        let entries = zmax_core::changelog::entries_from_diff(&diff);
        if entries.is_empty() {
            cx.editor
                .set_status("nothing staged: no changes to describe");
            return;
        }
        // The ChangeLog file lines are tab-indented; a commit message is not.
        let lines: Vec<String> = entries
            .iter()
            .map(|l| l.trim_start_matches('\t').trim_end().to_string())
            .collect();
        let n = lines.len();
        self.insert_lines(&lines);
        cx.editor
            .set_status(format!("inserted {n} ChangeLog entr(ies) from the diff"));
    }

    /// Emacs `log-edit-insert-changelog` (`C-c C-a`): write the commit message
    /// from the repository's ChangeLog — the newest entry for each file being
    /// committed. (Write the ChangeLog first, then commit with it.)
    pub(crate) fn insert_changelog(&mut self, cx: &mut Context) {
        let path = self.repo_dir.join("ChangeLog");
        let Ok(text) = std::fs::read_to_string(&path) else {
            cx.editor
                .set_error(format!("no ChangeLog in {}", self.repo_dir.display()));
            return;
        };
        let files = self.commit_files();
        let entries = zmax_core::changelog::entries_for_files(&text, &files);
        if entries.is_empty() {
            cx.editor
                .set_status("ChangeLog has no entry for the files being committed");
            return;
        }
        let n = entries.len();
        self.insert_lines(&entries);
        cx.editor
            .set_status(format!("inserted {n} ChangeLog entr(ies)"));
    }

    /// Replace the whole message with `text`, leaving point at its end — what
    /// `log-edit-previous-comment`'s `delete-region` + `insert` pair does.
    fn set_message(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].chars().count();
        self.scroll = 0;
    }

    /// `log-edit-new-comment-index`: the ring index `stride` entries from the
    /// current one, wrapped into `0..len`. With no current index a positive
    /// stride counts up from the newest entry and a negative one wraps to the
    /// oldest, so a first `M-p` shows entry 1 and a first `M-n` the last.
    fn new_comment_index(&self, stride: isize, len: usize) -> usize {
        let raw = match self.ring_index {
            Some(i) => i as isize + stride,
            None if stride > 0 => stride - 1,
            None => stride,
        };
        raw.rem_euclid(len as isize) as usize
    }

    /// Emacs `log-edit-previous-comment` (`M-p`): cycle `arg` entries backward
    /// through the comment ring, replacing the message with the entry found.
    pub(crate) fn previous_comment(&mut self, arg: isize, cx: &mut Context) {
        let ring = comment_ring();
        if ring.is_empty() {
            cx.editor.set_error("Empty comment ring");
            return;
        }
        let idx = self.new_comment_index(arg, ring.len());
        self.ring_index = Some(idx);
        self.set_message(&ring[idx]);
        cx.editor.set_status(format!("Comment {}", idx + 1));
    }

    /// Emacs `log-edit-next-comment` (`M-n`): the forward twin of
    /// [`Self::previous_comment`], which it defers to with a negated count.
    pub(crate) fn next_comment(&mut self, arg: isize, cx: &mut Context) {
        self.previous_comment(-arg, cx);
    }

    /// Emacs `log-edit-comment-search-backward` (`M-r`, `stride` 1) and
    /// `log-edit-comment-search-forward` (`M-s`, `stride` -1): step through the
    /// ring `stride` entries at a time until one contains `needle`, then show it.
    /// Emacs `regexp-quote`s the answer, so the match is a plain substring; an
    /// empty answer reuses `log-edit-last-comment-match`. Unlike `M-p`/`M-n` the
    /// search does not wrap — running off either end is "Not found".
    pub(crate) fn comment_search(&mut self, needle: &str, stride: isize, cx: &mut Context) {
        let needle = if needle.is_empty() {
            LAST_COMMENT_MATCH
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default()
        } else {
            if let Ok(mut last) = LAST_COMMENT_MATCH.lock() {
                *last = needle.to_string();
            }
            needle.to_string()
        };
        let ring = comment_ring();
        if ring.is_empty() {
            cx.editor.set_error("Empty comment ring");
            return;
        }
        let len = ring.len() as isize;
        let mut n = self.new_comment_index(stride, ring.len()) as isize;
        while n < len && n >= 0 && !ring[n as usize].contains(&needle) {
            n += stride;
        }
        if n >= len || n < 0 {
            cx.editor.set_error("Not found");
            return;
        }
        self.ring_index = Some(n as usize);
        // Emacs re-enters `log-edit-previous-comment` with a zero count purely to
        // pull the entry it just settled on into the buffer.
        self.previous_comment(0, cx);
    }

    /// Character length of the current line.
    fn cur_len(&self) -> usize {
        self.lines[self.row].chars().count()
    }

    fn insert_char(&mut self, c: char) {
        let b = char_to_byte(&self.lines[self.row], self.col);
        self.lines[self.row].insert(b, c);
        self.col += 1;
    }

    fn newline(&mut self) {
        let b = char_to_byte(&self.lines[self.row], self.col);
        let tail = self.lines[self.row].split_off(b);
        self.lines.insert(self.row + 1, tail);
        self.row += 1;
        self.col = 0;
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            let start = char_to_byte(&self.lines[self.row], self.col - 1);
            let end = char_to_byte(&self.lines[self.row], self.col);
            self.lines[self.row].replace_range(start..end, "");
            self.col -= 1;
        } else if self.row > 0 {
            let cur = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.cur_len();
            self.lines[self.row].push_str(&cur);
        }
    }

    fn move_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.cur_len();
        }
    }

    fn move_right(&mut self) {
        if self.col < self.cur_len() {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    fn move_up(&mut self) {
        if self.row > 0 {
            self.row -= 1;
            self.col = self.col.min(self.cur_len());
        }
    }

    fn move_down(&mut self) {
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = self.col.min(self.cur_len());
        }
    }

    /// The assembled message with trailing blank lines trimmed.
    fn message(&self) -> String {
        self.lines.join("\n").trim_end().to_string()
    }

    /// Run the commit. Returns a close callback on success (so the editor pops),
    /// or `None` to stay open (empty message / write error).
    pub(crate) fn confirm(&self, cx: &mut Context) -> Option<Callback> {
        let msg = self.message();
        if msg.trim().is_empty() {
            cx.editor.set_status("aborted: empty commit message");
            return None;
        }
        // `log-edit-done` remembers the comment before handing off to the commit,
        // so a message that git then rejects is still reachable with `M-p`.
        remember_comment(&msg);
        let tmp = std::env::temp_dir().join(format!("zmax-COMMIT_EDITMSG-{}", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, &msg) {
            cx.editor
                .set_error(format!("commit: temp write failed: {e}"));
            return None;
        }
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.repo_dir).arg("commit");
        if self.amend {
            cmd.arg("--amend");
        }
        if self.all {
            cmd.arg("--all");
        }
        cmd.arg("-F").arg(&tmp);
        let out = cmd.output();
        let _ = std::fs::remove_file(&tmp);
        match out {
            Ok(o) if o.status.success() => {
                // HEAD moved: re-fetch every open buffer's diff base so gutter
                // hunks reflect the just-committed tree (worktree bytes unchanged,
                // so base-only — never clobbers unsaved edits).
                crate::commands::refresh_all_diff_bases(cx.editor);
                let summary = String::from_utf8_lossy(&o.stdout);
                let first = summary.lines().next().unwrap_or("committed");
                cx.editor.set_status(format!("commit: {}", first.trim()));
            }
            Ok(o) => {
                cx.editor.set_error(format!(
                    "git commit: {}",
                    condense(&String::from_utf8_lossy(&o.stderr))
                ));
                return None;
            }
            Err(e) => {
                cx.editor.set_error(format!("git commit: {e}"));
                return None;
            }
        }
        schedule_status_refresh(cx);
        Some(Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        }))
    }

    /// Leave insert state for normal state, the way `ESC` does under evil: point
    /// steps back one character unless it is already at the start of the line.
    fn enter_normal(&mut self, cx: &mut Context) {
        self.normal = true;
        self.col = self.col.saturating_sub(1);
        cx.editor
            .set_status("-- NORMAL -- (SPC m c commit, SPC m a abort, i insert)");
    }

    /// One key of the `SPC m` major-mode leader. Spacemacs's git-commit bindings
    /// are `SPC m c` / `SPC m ,` (`with-editor-finish`) and `SPC m a` / `SPC m k`
    /// (`with-editor-cancel`); anything else drops the chord, as which-key does.
    fn leader_key(&mut self, key: KeyEvent, cx: &mut Context) -> EventResult {
        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        let KeyCode::Char(c) = key.code else {
            self.leader = None;
            cx.editor.clear_status();
            return EventResult::Consumed(None);
        };
        match (self.leader, c) {
            (Some(' '), 'm') => {
                self.leader = Some('m');
                cx.editor
                    .set_status("SPC m- (c commit, `,` commit, a abort, k abort)");
            }
            (Some('m'), 'c') | (Some('m'), ',') => {
                self.leader = None;
                if let Some(cb) = self.confirm(cx) {
                    return EventResult::Consumed(Some(cb));
                }
            }
            (Some('m'), 'a') | (Some('m'), 'k') => {
                self.leader = None;
                cx.editor.set_status("commit aborted");
                return EventResult::Consumed(Some(close));
            }
            _ => {
                let typed = self.leader.map(|k| k.to_string()).unwrap_or_default();
                self.leader = None;
                cx.editor
                    .set_status(format!("SPC {typed} is not a prefix for that key"));
            }
        }
        EventResult::Consumed(None)
    }

    /// Evil normal state over the message: motions, the insert-state entries, and
    /// the `SPC` leader. Deliberately the subset git-commit-mode is used with —
    /// this is a commit message, not a buffer to refactor in.
    fn normal_key(&mut self, key: KeyEvent, cx: &mut Context) -> EventResult {
        if self.leader.is_some() {
            return self.leader_key(key, cx);
        }
        match key {
            key!(Esc) => cx.editor.clear_status(),
            key!(Left) => self.move_left(),
            key!(Right) => self.move_right(),
            key!(Up) => self.move_up(),
            key!(Down) => self.move_down(),
            KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
            } if modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT => match c {
                ' ' => {
                    self.leader = Some(' ');
                    cx.editor.set_status("SPC- (m major mode)");
                }
                'h' => self.move_left(),
                'j' => self.move_down(),
                'k' => self.move_up(),
                'l' => self.move_right(),
                '0' => self.col = 0,
                '$' => self.col = self.cur_len().saturating_sub(1),
                'x' => {
                    if self.col < self.cur_len() {
                        let start = char_to_byte(&self.lines[self.row], self.col);
                        let end = char_to_byte(&self.lines[self.row], self.col + 1);
                        self.lines[self.row].replace_range(start..end, "");
                        self.col = self.col.min(self.cur_len().saturating_sub(1));
                    }
                }
                'i' => self.normal = false,
                'a' => {
                    if self.col < self.cur_len() {
                        self.col += 1;
                    }
                    self.normal = false;
                }
                'I' => {
                    self.col = 0;
                    self.normal = false;
                }
                'A' => {
                    self.col = self.cur_len();
                    self.normal = false;
                }
                'o' => {
                    self.col = self.cur_len();
                    self.newline();
                    self.normal = false;
                }
                'O' => {
                    self.lines.insert(self.row, String::new());
                    self.col = 0;
                    self.normal = false;
                }
                _ => {}
            },
            _ => {}
        }
        EventResult::Consumed(None)
    }
}

impl Component for MagitCommit {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };

        // `C-c` opens the `log-edit-mode-map` prefix: `C-c C-c` commits
        // (log-edit-done), `C-c C-d` shows the diff, `C-c C-f` the file list,
        // `C-c C-a` inserts the ChangeLog, `C-c C-w` generates one from the diff,
        // and `C-c C-k` kills the buffer. Any other key drops the chord.
        if self.pending_confirm {
            self.pending_confirm = false;
            match key {
                ctrl!('c') => {
                    if let Some(cb) = self.confirm(cx) {
                        return EventResult::Consumed(Some(cb));
                    }
                }
                ctrl!('d') => self.show_diff(cx),
                ctrl!('f') => self.show_files(cx),
                ctrl!('a') => self.insert_changelog(cx),
                ctrl!('w') => self.generate_changelog_from_diff(cx),
                ctrl!('k') => {
                    return EventResult::Consumed(Some(Box::new(
                        |compositor: &mut Compositor, _cx| {
                            compositor.pop();
                        },
                    )))
                }
                _ => cx.editor.set_status("C-c is not a prefix for that key"),
            }
            return EventResult::Consumed(None);
        }
        if let ctrl!('c') = key {
            self.pending_confirm = true;
            cx.editor.set_status(
                "C-c- (C-c commit · C-d diff · C-f files · C-a ChangeLog · C-w from diff · C-k cancel)",
            );
            return EventResult::Consumed(None);
        }

        // The `M-r` / `M-s` comment-substring prompt owns every key while open;
        // `Esc` / `C-g` abandons it without touching the message.
        if let Some((backward, mut buf)) = self.searching.take() {
            match key {
                key!(Esc) | ctrl!('g') => {}
                key!(Enter) => self.comment_search(&buf, if backward { 1 } else { -1 }, cx),
                key!(Backspace) => {
                    buf.pop();
                    self.searching = Some((backward, buf));
                }
                _ => {
                    if let KeyCode::Char(c) = key.code {
                        if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT {
                            buf.push(c);
                        }
                    }
                    self.searching = Some((backward, buf));
                }
            }
            return EventResult::Consumed(None);
        }

        // The `*vc-diff*` / `*vc-log-files*` pane scrolls with PageUp/PageDown and
        // closes with Esc; typing keeps editing the message underneath.
        if let Some(pane) = &mut self.pane {
            match key {
                key!(PageDown) => {
                    pane.scroll = (pane.scroll + 5).min(pane.lines.len().saturating_sub(1));
                    return EventResult::Consumed(None);
                }
                key!(PageUp) => {
                    pane.scroll = pane.scroll.saturating_sub(5);
                    return EventResult::Consumed(None);
                }
                key!(Esc) => {
                    self.pane = None;
                    return EventResult::Consumed(None);
                }
                _ => {}
            }
        }

        if self.normal {
            return self.normal_key(key, cx);
        }

        match key {
            key!(Esc) => self.enter_normal(cx),
            key!(Enter) => self.newline(),
            key!(Backspace) => self.backspace(),
            key!(Left) | ctrl!('b') => self.move_left(),
            key!(Right) | ctrl!('f') => self.move_right(),
            key!(Up) | ctrl!('p') => self.move_up(),
            key!(Down) | ctrl!('n') => self.move_down(),
            key!(Home) | ctrl!('a') => self.col = 0,
            key!(End) | ctrl!('e') => self.col = self.cur_len(),
            // The Log Edit comment ring. Emacs takes a numeric prefix for how far
            // to step; this overlay has no prefix argument, so each press is one.
            alt!('p') => self.previous_comment(1, cx),
            alt!('n') => self.next_comment(1, cx),
            alt!('r') => self.searching = Some((true, String::new())),
            alt!('s') => self.searching = Some((false, String::new())),
            KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
            } if modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT => {
                self.insert_char(c)
            }
            _ => {}
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        // `transparent-background`: drop the panel fill so the terminal shows
        // through, matching the editor surface and the rest of the IDE.
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let text_style = theme.get("ui.text");
        let cursor_style = theme.get("ui.cursor");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 4 {
            return;
        }

        let title = if self.amend {
            " Amend commit"
        } else if self.all {
            " Commit all tracked changes"
        } else {
            " Commit message"
        };
        surface.set_stringn(area.x, area.y, title, area.width as usize, header_style);
        let hint = if self.normal {
            "NORMAL  SPC m c commit  SPC m a abort  i insert  C-c C-c commit  C-c C-k cancel"
        } else {
            "C-c C-c commit  C-c C-d diff  C-c C-f files  C-c C-a ChangeLog  C-c C-k cancel  Esc normal"
        };
        if (title.len() + hint.len() + 3) < area.width as usize {
            surface.set_stringn(
                area.x + area.width - hint.len() as u16 - 1,
                area.y,
                hint,
                hint.len(),
                info_style,
            );
        }

        // The `M-r` / `M-s` prompt sits on the blank row between title and body.
        if let Some((_, buf)) = &self.searching {
            let line = format!(" Comment substring: {buf}");
            surface.set_stringn(area.x, area.y + 1, &line, area.width as usize, header_style);
            let caret = area.x + line.chars().count() as u16;
            if caret < area.x + area.width {
                surface.set_style(Rect::new(caret, area.y + 1, 1, 1), cursor_style);
            }
        }

        let body_y = area.y + 2;
        let mut body_h = area.height.saturating_sub(2);

        // The diff / file-list pane takes the bottom half when open.
        if let Some(pane) = &self.pane {
            let pane_h = (area.height / 2).max(3).min(body_h.saturating_sub(2));
            if pane_h >= 3 {
                body_h = body_h.saturating_sub(pane_h);
                let pane_y = body_y + body_h;
                surface.set_stringn(
                    area.x,
                    pane_y,
                    &format!(" {} — PageUp/PageDown scroll, Esc close", pane.title),
                    area.width as usize,
                    header_style,
                );
                for (i, line) in pane
                    .lines
                    .iter()
                    .skip(pane.scroll)
                    .take(pane_h.saturating_sub(1) as usize)
                    .enumerate()
                {
                    let style = if line.starts_with('+') {
                        theme.get("diff.plus")
                    } else if line.starts_with('-') {
                        theme.get("diff.minus")
                    } else {
                        info_style
                    };
                    surface.set_stringn(
                        area.x,
                        pane_y + 1 + i as u16,
                        line,
                        area.width as usize,
                        style,
                    );
                }
            }
        }
        self.viewport = body_h as usize;

        // Keep the cursor row inside the viewport.
        if self.row < self.scroll {
            self.scroll = self.row;
        } else if self.row >= self.scroll + self.viewport {
            self.scroll = self.row - self.viewport + 1;
        }

        for (offset, line) in self
            .lines
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            surface.set_stringn(area.x, y, line, area.width as usize, text_style);
            if offset == self.row {
                // Draw a block cursor over the character at the cursor column.
                let cx_col = area.x + self.col as u16;
                if cx_col < area.x + area.width {
                    surface.set_style(Rect::new(cx_col, y, 1, 1), cursor_style);
                }
            }
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-commit")
    }
}

/// A scrollable commit-log sub-view (`git log --oneline --decorate`).
///
/// Opened from the status buffer with `l`. `j`/`k`/arrows move the selection,
/// `g`/`G` jump to top/bottom, `Enter`/`d` open the selected commit's diff
/// ([`MagitShow`]), `/` selects the commit a typed hash, branch or tag names,
/// `T` shows each commit's author and date, `L` moves references between
/// before and after the subject,
/// `D` switches dates between author and committer date, `s` filters
/// by message (`i` match case, `e` regex), `F` filters by paths (`a` limits
/// diffs and file lists to them), `m` shows merges
/// against each parent, `v` shows the selected commit's diff beside the list
/// (`V` moves it between the bottom and the right), `P` marks with `+` the
/// commits not cherry-picked to `HEAD`, `X` splits
/// some of the selected commit's files out into a commit after it, `B`
/// cherry-picks it onto a fetched remote branch and offers to push it, `q`/`Esc` return to the status buffer.
pub struct MagitLog {
    repo_dir: PathBuf,
    entries: Vec<LogEntry>,
    selected: usize,
    scroll: usize,
    viewport: usize,
    /// `log-view-toggle-entry-display`: the SHAs currently shown in long form.
    expanded: Vec<String>,
    /// The long form of each expanded commit, fetched once per SHA.
    bodies: std::collections::HashMap<String, Vec<String>>,
    /// Each listed commit's parents, for JetBrains Go to Parent/Child Row.
    parents: std::collections::HashMap<String, Vec<String>>,
    /// JetBrains "Show Tag Names": whether `tag: …` references are listed.
    show_tags: bool,
    /// JetBrains "Compact References View": only a commit's first reference.
    compact_refs: bool,
    /// JetBrains "References on the Left" (`Vcs.Log.AlignLabels`, `L`): a
    /// commit's references sit before its subject; off puts them after it.
    refs_left: bool,
    /// JetBrains log "Columns" (`T`): each listed commit's author and date,
    /// fetched while shown.
    columns: Option<std::collections::HashMap<String, LogColumns>>,
    /// JetBrains "Prefer Commit Date" (`Vcs.Log.PreferCommitDate`): the long
    /// form and the date column show the committer date instead of the
    /// author date.
    commit_date: bool,
    /// JetBrains log text filter: commits whose message matches, via
    /// `git log --grep`. Empty lists every commit.
    filter: String,
    /// JetBrains "Match Case" (`Vcs.Log.MatchCaseAction`) for [`Self::filter`].
    match_case: bool,
    /// JetBrains "Regex" (`Vcs.Log.EnableFilterByRegexAction`): the filter is an
    /// extended regex (`-E`) instead of a fixed string (`-F`).
    regex: bool,
    /// JetBrains log "Paths" filter: only commits that touch one of these
    /// paths (`git log -- <paths>`), relative to the repository root. Empty
    /// lists every commit.
    paths: Vec<String>,
    /// JetBrains "Show Only Changes from Filtered Paths"
    /// (`Vcs.Log.ShowOnlyAffectedChanges`, `a`): a commit's diff and files
    /// leave out what it changed outside [`Self::paths`].
    only_affected: bool,
    /// JetBrains "Show Changes to Parents" (`Vcs.Log.ShowChangesFromParents`):
    /// a merge commit's diff and files are shown against each parent in turn
    /// (`git show -m`).
    per_parent: bool,
    /// JetBrains "Update Branch Filter" (`Git.Log.Branches.Change.Branch.Filter`):
    /// list this branch's history instead of `HEAD`'s.
    branch: Option<String>,
    /// JetBrains "Show Diff Preview" (`Vcs.Log.ShowDiffPreview`, `v`): the
    /// selected commit's diff is shown beside the list.
    preview: bool,
    /// JetBrains "Diff Preview on the Right" (`Vcs.Log.MoveDiffPreviewToRight`,
    /// `V`); false puts it under the list (`Vcs.Log.MoveDiffPreviewToBottom`).
    preview_right: bool,
    /// The previewed commit and its `git show` lines.
    preview_lines: Option<(String, Vec<String>)>,
    /// JetBrains "Show Details" (`Vcs.Log.ShowDetailsAction`, `I`): the
    /// selected commit's details pane beside the list, above the diff preview
    /// when that is shown too.
    details: bool,
    /// The commit [`Self::details`] shows and its lines.
    details_lines: Option<(String, Vec<String>)>,
    /// JetBrains "Not Cherry-Picked Commits"
    /// (`Git.Log.HighlightCherryPickedCommits`, `P`): the listed commits with
    /// no equivalent on `HEAD` (`git cherry HEAD <tip>`), marked `+`.
    unpicked: Option<HashSet<String>>,
}

impl MagitLog {
    fn new(repo_dir: PathBuf) -> Self {
        Self::for_branch(repo_dir, None)
    }

    /// The log of `branch`, or of `HEAD` when it is `None`.
    fn for_branch(repo_dir: PathBuf, branch: Option<String>) -> Self {
        let mut log = MagitLog {
            repo_dir,
            entries: Vec::new(),
            selected: 0,
            scroll: 0,
            viewport: 1,
            expanded: Vec::new(),
            bodies: std::collections::HashMap::new(),
            parents: std::collections::HashMap::new(),
            show_tags: true,
            compact_refs: false,
            refs_left: true,
            columns: None,
            commit_date: false,
            filter: String::new(),
            match_case: false,
            regex: false,
            paths: Vec::new(),
            only_affected: false,
            per_parent: false,
            branch,
            preview: false,
            preview_right: false,
            preview_lines: None,
            details: false,
            details_lines: None,
            unpicked: None,
        };
        log.reload();
        log
    }

    /// List the commits again under the current text filter, keeping the
    /// selected commit selected when it is still listed.
    fn reload(&mut self) {
        let keep = self.entries.get(self.selected).map(|e| e.sha.clone());
        let grep = grep_args(&self.filter, self.match_case, self.regex);
        let log = |format: &[&str]| {
            let mut args = vec!["log", "-n", "200"];
            args.extend(format);
            args.extend(self.branch.as_deref());
            args.extend(grep.iter().map(String::as_str));
            // A branch named like a file would otherwise be ambiguous.
            args.push("--");
            args.extend(self.paths.iter().map(String::as_str));
            git_output(&self.repo_dir, &args).unwrap_or_default()
        };
        self.entries = parse_log(&log(&["--oneline", "--decorate"]));
        self.parents = parse_parents(&log(&["--format=%h %p"]));
        if self.columns.is_some() {
            self.columns = Some(parse_columns(&log(&[COLUMNS_FORMAT, COLUMNS_DATE])));
        }
        self.selected = keep
            .and_then(|sha| self.entries.iter().position(|e| e.sha == sha))
            .unwrap_or(0);
    }

    /// Fetch the selected commit's diff for the preview, once per commit.
    fn load_preview(&mut self) {
        let Some(sha) = self.entries.get(self.selected).map(|e| e.sha.clone()) else {
            self.preview_lines = None;
            return;
        };
        if self.preview_lines.as_ref().is_some_and(|(s, _)| *s == sha) {
            return;
        }
        let lines = show_lines(&self.repo_dir, &sha, self.per_parent, self.diff_paths());
        self.preview_lines = Some((sha, lines));
    }

    /// Fetch the selected commit's details for the details pane, once per
    /// commit.
    fn load_details(&mut self) {
        let Some(sha) = self.entries.get(self.selected).map(|e| e.sha.clone()) else {
            self.details_lines = None;
            return;
        };
        if self.details_lines.as_ref().is_some_and(|(s, _)| *s == sha) {
            return;
        }
        let lines = commit_details(&self.repo_dir, &sha);
        self.details_lines = Some((sha, lines));
    }

    /// The paths a commit's diff and file list are limited to: the Paths
    /// filter while "Show Only Changes from Filtered Paths" is on, else none.
    fn diff_paths(&self) -> &[String] {
        if self.only_affected {
            &self.paths
        } else {
            &[]
        }
    }

    /// Prompt for the log's Paths filter, space-separated; an empty answer
    /// clears it.
    fn paths_prompt(current: String) -> Callback {
        Box::new(move |compositor: &mut Compositor, cx| {
            let mut prompt = crate::ui::prompt::Prompt::new(
                "filter log by paths: ".into(),
                None,
                crate::ui::completers::filename,
                |cx: &mut Context, input: &str, event: crate::ui::PromptEvent| {
                    if event != crate::ui::PromptEvent::Validate {
                        return;
                    }
                    let paths: Vec<String> = input.split_whitespace().map(str::to_string).collect();
                    cx.jobs.callback(async move {
                        let call: crate::job::Callback =
                            crate::job::Callback::EditorCompositor(Box::new(
                                move |editor, compositor| match compositor.find::<MagitLog>() {
                                    Some(log) => {
                                        log.paths = paths;
                                        log.preview_lines = None;
                                        log.reload();
                                        editor.set_status(log.paths_status());
                                    }
                                    None => editor.set_error("no git log open"),
                                },
                            ));
                        Ok(call)
                    });
                },
            );
            prompt.set_line(current.clone(), cx.editor);
            compositor.push(Box::new(prompt));
        })
    }

    /// A prompt for which of the selected commit's files to `verb`,
    /// completing over them (last word), handing the picked files to `then`.
    fn commit_files_prompt(
        &self,
        verb: &'static str,
        then: impl Fn(&mut Context, PathBuf, String, Vec<String>) + 'static,
    ) -> Option<Callback> {
        let sha = self.entries.get(self.selected)?.sha.clone();
        let repo = self.repo_dir.clone();
        let files = commit_files(&repo, &sha);
        Some(Box::new(move |compositor: &mut Compositor, _cx| {
            let choices = files.clone();
            let complete = move |_: &zmax_view::Editor, input: &str| {
                let start = input.rfind(' ').map_or(0, |i| i + 1);
                choices
                    .iter()
                    .filter(|f| f.starts_with(&input[start..]))
                    .map(|f| (start.., f.clone().into()))
                    .collect()
            };
            let (sha, repo) = (sha.clone(), repo.clone());
            let prompt = crate::ui::prompt::Prompt::new(
                format!("{verb} files from {sha}: ").into(),
                None,
                complete,
                move |cx: &mut Context, input: &str, event: crate::ui::PromptEvent| {
                    if event != crate::ui::PromptEvent::Validate {
                        return;
                    }
                    let picked = input.split_whitespace().map(str::to_string).collect();
                    then(cx, repo.clone(), sha.clone(), picked);
                },
            );
            compositor.push(Box::new(prompt));
        }))
    }

    /// JetBrains "Extract Selected Changes to Separate Commit" (`X`): prompt
    /// for which of the selected commit's files to extract, then for the new
    /// commit's message, which starts as the original's subject.
    fn extract_prompt(&self) -> Option<Callback> {
        let subject = strip_decoration(&self.entries.get(self.selected)?.summary);
        self.commit_files_prompt("extract", move |cx, repo, sha, picked| {
            let subject = subject.clone();
            cx.jobs.callback(async move {
                let call: crate::job::Callback =
                    crate::job::Callback::EditorCompositor(Box::new(move |editor, compositor| {
                        let mut prompt = Self::extract_message_prompt(repo, sha, picked);
                        prompt.set_line(subject, editor);
                        compositor.push(Box::new(prompt));
                    }));
                Ok(call)
            });
        })
    }

    /// JetBrains "Drop Selected Changes" (`K`): prompt for which of the
    /// selected commit's files to take the changes of out of it, then rewrite
    /// the branch with [`drop_changes`] and refresh the log.
    fn drop_prompt(&self) -> Option<Callback> {
        self.commit_files_prompt("drop changes to", |cx, repo, sha, picked| {
            if let Err(e) = drop_changes(&repo, &sha, &picked) {
                cx.editor.set_error(e);
                return;
            }
            let status = format!("dropped the changes to {} from {sha}", picked.join(" "));
            Self::refresh_after(cx, status);
        })
    }

    /// JetBrains "Apply Selected Changes" (`M-a`) and, with `revert`, "Revert
    /// Selected Changes" (`M-r`): prompt for which of the selected commit's
    /// files, then apply their changes in it, or the reverse, to the working
    /// tree with [`apply_commit_changes`].
    fn apply_changes_prompt(&self, revert: bool) -> Option<Callback> {
        let verb = if revert { "revert" } else { "apply" };
        self.commit_files_prompt(
            verb,
            move |cx, repo, sha, picked| match apply_commit_changes(&repo, &sha, &picked, revert) {
                Ok(()) => cx.editor.set_status(format!(
                    "{} the changes of {sha} to {} in the working tree",
                    if revert { "reverted" } else { "applied" },
                    picked.join(" ")
                )),
                Err(e) => cx.editor.set_error(e),
            },
        )
    }

    /// Refresh the log once the compositor is reachable and show `status`.
    fn refresh_after(cx: &mut Context, status: String) {
        cx.jobs.callback(async move {
            let call: crate::job::Callback =
                crate::job::Callback::EditorCompositor(Box::new(move |editor, compositor| {
                    if let Some(log) = compositor.find::<MagitLog>() {
                        log.refresh();
                    }
                    editor.set_status(status);
                }));
            Ok(call)
        });
    }

    /// JetBrains "Add Commit to Remote Branch" (`B`): prompt for a remote
    /// branch, completing over them, then cherry-pick the selected commit
    /// onto its fetched tip off the main thread and ask whether to push it
    /// there, as the IDE opens its Push dialog.
    fn add_to_remote_prompt(&self) -> Option<Callback> {
        let sha = self.entries.get(self.selected)?.sha.clone();
        let repo = self.repo_dir.clone();
        let branches: Vec<String> =
            git_output(&repo, &["branch", "-r", "--format=%(refname:short)"])
                .unwrap_or_default()
                .lines()
                .filter(|b| b.contains('/') && !b.ends_with("/HEAD"))
                .map(String::from)
                .collect();
        Some(Box::new(move |compositor: &mut Compositor, _cx| {
            let choices = branches.clone();
            let complete = move |_: &zmax_view::Editor, input: &str| {
                choices
                    .iter()
                    .filter(|b| b.starts_with(input))
                    .map(|b| (0.., b.clone().into()))
                    .collect()
            };
            let prompt = crate::ui::prompt::Prompt::new(
                format!("add {sha} to remote branch: ").into(),
                None,
                complete,
                move |cx: &mut Context, input: &str, event: crate::ui::PromptEvent| {
                    if event != crate::ui::PromptEvent::Validate || input.trim().is_empty() {
                        return;
                    }
                    let (sha, repo, target) = (sha.clone(), repo.clone(), input.trim().to_string());
                    cx.editor.set_status(format!("adding {sha} to {target}…"));
                    cx.jobs.callback(async move {
                        let built = tokio::task::spawn_blocking({
                            let (repo, sha, target) = (repo.clone(), sha.clone(), target.clone());
                            move || add_commit_to_remote_branch(&repo, &sha, &target)
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!("git task: {e}"))?;
                        let call: crate::job::Callback = crate::job::Callback::EditorCompositor(
                            Box::new(move |editor, compositor| match built {
                                Ok((remote, branch, new)) => compositor.push(Box::new(
                                    Self::push_confirm_prompt(repo, remote, branch, new),
                                )),
                                Err(e) => editor.set_error(e),
                            }),
                        );
                        Ok(call)
                    });
                },
            );
            compositor.push(Box::new(prompt));
        }))
    }

    /// The last step of [`Self::add_to_remote_prompt`]: `y` pushes the new
    /// commit to the remote branch, anything else leaves it unpushed.
    fn push_confirm_prompt(
        repo: PathBuf,
        remote: String,
        branch: String,
        new: String,
    ) -> crate::ui::prompt::Prompt {
        let short = new[..new.len().min(10)].to_string();
        crate::ui::prompt::Prompt::new(
            format!("push {short} to {remote}/{branch}? (y/n) ").into(),
            None,
            crate::ui::completers::none,
            move |cx: &mut Context, input: &str, event: crate::ui::PromptEvent| {
                if event != crate::ui::PromptEvent::Validate {
                    return;
                }
                if input.trim() != "y" {
                    cx.editor.set_status(format!("{short} not pushed"));
                    return;
                }
                let refspec = format!("{new}:refs/heads/{branch}");
                let (repo, remote, label) =
                    (repo.clone(), remote.clone(), format!("{remote}/{branch}"));
                cx.editor.set_status(format!("pushing {short} to {label}…"));
                cx.jobs.callback(async move {
                    let pushed = tokio::task::spawn_blocking(move || {
                        git_env(
                            &repo,
                            &["push", &remote, &refspec],
                            &[("GIT_TERMINAL_PROMPT", "0")],
                        )
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("git task: {e}"))?;
                    let call: crate::job::Callback =
                        crate::job::Callback::Editor(Box::new(move |editor| match pushed {
                            Ok(_) => editor.set_status(format!("added to {label}")),
                            Err(e) => editor.set_error(e),
                        }));
                    Ok(call)
                });
            },
        )
    }

    /// The second step of [`Self::extract_prompt`]: the new commit's message,
    /// after which the split is made and the log refreshed.
    fn extract_message_prompt(
        repo: PathBuf,
        sha: String,
        files: Vec<String>,
    ) -> crate::ui::prompt::Prompt {
        crate::ui::prompt::Prompt::new(
            "message of the extracted commit: ".into(),
            None,
            crate::ui::completers::none,
            move |cx: &mut Context, input: &str, event: crate::ui::PromptEvent| {
                if event != crate::ui::PromptEvent::Validate {
                    return;
                }
                if input.trim().is_empty() {
                    cx.editor.set_error("the extracted commit needs a message");
                    return;
                }
                if let Err(e) = extract_changes(&repo, &sha, &files, input.trim()) {
                    cx.editor.set_error(e);
                    return;
                }
                let status = format!(
                    "extracted {} from {sha} into a commit after it",
                    files.join(" ")
                );
                Self::refresh_after(cx, status);
            },
        )
    }

    /// The status line after the Paths filter or its diff option changed.
    fn paths_status(&self) -> String {
        if self.paths.is_empty() {
            return format!("log: {} commits, no paths filter", self.entries.len());
        }
        format!(
            "log: {} commits touching {} ({})",
            self.entries.len(),
            self.paths.join(" "),
            if self.only_affected {
                "their changes only"
            } else {
                "whole commits"
            },
        )
    }

    /// Prompt for the log's text filter; an empty answer clears it.
    fn filter_prompt(current: String) -> Callback {
        Box::new(move |compositor: &mut Compositor, cx| {
            let mut prompt = crate::ui::prompt::Prompt::new(
                "filter log messages: ".into(),
                None,
                crate::ui::completers::none,
                |cx: &mut Context, input: &str, event: crate::ui::PromptEvent| {
                    if event != crate::ui::PromptEvent::Validate {
                        return;
                    }
                    let filter = input.to_string();
                    cx.jobs.callback(async move {
                        let call: crate::job::Callback =
                            crate::job::Callback::EditorCompositor(Box::new(
                                move |editor, compositor| match compositor.find::<MagitLog>() {
                                    Some(log) => {
                                        log.filter = filter;
                                        log.reload();
                                        editor.set_status(log.filter_status());
                                    }
                                    None => editor.set_error("no git log open"),
                                },
                            ));
                        Ok(call)
                    });
                },
            );
            prompt.set_line(current.clone(), cx.editor);
            compositor.push(Box::new(prompt));
        })
    }

    /// The status line after the filter or one of its options changed.
    fn filter_status(&self) -> String {
        if self.filter.is_empty() {
            return format!("log: {} commits, no filter", self.entries.len());
        }
        format!(
            "log: {} commits matching {:?} ({}, {})",
            self.entries.len(),
            self.filter,
            if self.match_case {
                "match case"
            } else {
                "any case"
            },
            if self.regex { "regex" } else { "plain text" },
        )
    }

    /// The log with the commit `rev` names selected (JetBrains "Select in Git
    /// Log", `Vcs.Log.SelectInLog`). Fails when `rev` does not resolve or its
    /// commit is not among the commits listed.
    pub(crate) fn open_at(repo_dir: PathBuf, rev: &str) -> Result<Self, String> {
        let mut log = MagitLog::new(repo_dir);
        log.select_ref(rev).map(|_| log)
    }

    /// JetBrains "Go to Hash/Branch/Tag" (`Vcs.Log.GoToRef`): select the
    /// commit a hash, branch or tag names. Returns the status line.
    fn select_ref(&mut self, rev: &str) -> Result<String, String> {
        let rev = rev.trim();
        let full = git_output(
            &self.repo_dir,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{rev}^{{commit}}"),
            ],
        )
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{rev}: no such commit"))?;
        let full = full.trim();
        match self
            .entries
            .iter()
            .position(|e| full.starts_with(e.sha.as_str()))
        {
            Some(i) => {
                self.selected = i;
                Ok(format!("{rev} -> {}", self.entries[i].sha))
            }
            None => Err(format!("{rev} is not among the listed commits")),
        }
    }

    /// Prompt for a hash, branch or tag and select its commit in the open log.
    fn go_to_ref_prompt() -> Callback {
        Box::new(|compositor: &mut Compositor, _cx| {
            let prompt = crate::ui::prompt::Prompt::new(
                "go to hash/branch/tag: ".into(),
                None,
                crate::ui::completers::none,
                |cx: &mut Context, input: &str, event: crate::ui::PromptEvent| {
                    if event != crate::ui::PromptEvent::Validate {
                        return;
                    }
                    let rev = input.to_string();
                    cx.jobs.callback(async move {
                        let call: crate::job::Callback =
                            crate::job::Callback::EditorCompositor(Box::new(
                                move |editor, compositor| match compositor.find::<MagitLog>() {
                                    Some(log) => match log.select_ref(&rev) {
                                        Ok(status) => editor.set_status(status),
                                        Err(e) => editor.set_error(e),
                                    },
                                    None => editor.set_error("no git log open"),
                                },
                            ));
                        Ok(call)
                    });
                },
            );
            compositor.push(Box::new(prompt));
        })
    }

    /// JetBrains "Go to Parent Row" (`Vcs.Log.GoToParent`): select the selected
    /// commit's first parent. Returns a status line.
    fn go_to_parent(&mut self) -> String {
        let Some(sha) = self.entries.get(self.selected).map(|e| e.sha.clone()) else {
            return String::new();
        };
        let parent = self.parents.get(&sha).and_then(|p| p.first());
        match parent.and_then(|p| self.entries.iter().position(|e| e.sha == *p)) {
            Some(i) => {
                self.selected = i;
                format!("parent of {sha}")
            }
            None if parent.is_none() => format!("{sha} has no parent"),
            None => format!("parent of {sha} is not among the listed commits"),
        }
    }

    /// JetBrains "Go to Child Row" (`Vcs.Log.GoToChild`): select the nearest
    /// listed commit above the selected one that has it as a parent.
    fn go_to_child(&mut self) -> String {
        let Some(sha) = self.entries.get(self.selected).map(|e| e.sha.clone()) else {
            return String::new();
        };
        let child = self.entries[..self.selected]
            .iter()
            .rposition(|e| self.parents.get(&e.sha).is_some_and(|p| p.contains(&sha)));
        match child {
            Some(i) => {
                self.selected = i;
                format!("child of {sha}")
            }
            None => format!("{sha} has no listed child"),
        }
    }

    /// Emacs `log-view-toggle-entry-display` (`RET` in `log-view-mode`, `Tab`
    /// here — `RET` already opens the commit's diff): switch the commit at point
    /// between the one-line summary this buffer lists and its full entry
    /// (author, date and the whole commit message). Returns a status line.
    pub(crate) fn toggle_entry_display(&mut self) -> Option<String> {
        let sha = self.entries.get(self.selected)?.sha.clone();
        if let Some(pos) = self.expanded.iter().position(|s| *s == sha) {
            self.expanded.remove(pos);
            return Some(format!("log-view: {sha} shown in short form"));
        }
        if !self.bodies.contains_key(&sha) {
            let format = if self.commit_date {
                "--format=Author: %an <%ae>%nCommitDate: %cd%n%n%B"
            } else {
                "--format=Author: %an <%ae>%nDate:   %ad%n%n%B"
            };
            let out = git_output(&self.repo_dir, &["show", "-s", format, &sha]).unwrap_or_default();
            let lines: Vec<String> = out
                .lines()
                .map(|l| l.trim_end().to_string())
                .skip_while(|l| l.is_empty())
                .collect();
            self.bodies.insert(sha.clone(), lines);
        }
        self.expanded.push(sha.clone());
        Some(format!("log-view: {sha} shown in long form"))
    }

    /// The rows to draw: `(entry index, text, is the entry's header line)`. An
    /// expanded entry contributes its header plus one row per body line.
    fn display_lines(&self) -> Vec<(usize, String, bool)> {
        let mut out = Vec::new();
        // Authors are padded to the longest listed one, `*` included.
        let author_width = self.columns.as_ref().map_or(0, |columns| {
            columns
                .values()
                .map(|c| c.author.chars().count() + usize::from(c.other_committer))
                .max()
                .unwrap_or(0)
        });
        for (i, entry) in self.entries.iter().enumerate() {
            let summary = shape_decoration(
                &entry.summary,
                self.show_tags,
                self.compact_refs,
                self.refs_left,
            );
            let marker = if self.is_unpicked(&entry.sha) {
                "+ "
            } else {
                "  "
            };
            let columns = match self.columns.as_ref().and_then(|c| c.get(&entry.sha)) {
                Some(c) => {
                    let date = if self.commit_date {
                        &c.committed
                    } else {
                        &c.authored
                    };
                    let star = if c.other_committer { "*" } else { "" };
                    format!("{date} {:author_width$} ", format!("{}{star}", c.author))
                }
                None => String::new(),
            };
            out.push((i, format!("{marker}{} {columns}{summary}", entry.sha), true));
            if self.expanded.contains(&entry.sha) {
                for line in self.bodies.get(&entry.sha).into_iter().flatten() {
                    out.push((i, format!("      {line}"), false));
                }
            }
        }
        out
    }

    /// Whether the abbreviated `sha` is one of [`Self::unpicked`].
    fn is_unpicked(&self, sha: &str) -> bool {
        self.unpicked
            .as_ref()
            .is_some_and(|set| set.iter().any(|full| full.starts_with(sha)))
    }

    /// JetBrains "Refresh" (`Vcs.Log.Refresh`, `C-r`): read the history
    /// again, so commits made, fetched or rewritten since the log opened are
    /// listed, keeping the selected commit selected while it still is. The
    /// not-cherry-picked marks are worked out again too. Returns the status
    /// line.
    fn refresh(&mut self) -> String {
        self.reload();
        self.preview_lines = None;
        self.details_lines = None;
        if self.unpicked.take().is_some() {
            self.toggle_unpicked();
        }
        format!("log refreshed: {} commits", self.entries.len())
    }

    /// Toggle the author and date columns. Returns the status line.
    fn toggle_columns(&mut self) -> &'static str {
        if self.columns.take().is_some() {
            return "log columns: hash only";
        }
        self.columns = Some(Default::default());
        self.reload();
        "log columns: author and date"
    }

    /// Toggle the not-cherry-picked marks. Returns the status line.
    fn toggle_unpicked(&mut self) -> String {
        if self.unpicked.take().is_some() {
            return "not cherry-picked commits: unmarked".into();
        }
        let tip = self.branch.as_deref().unwrap_or("HEAD");
        let out = git_output(&self.repo_dir, &["cherry", "HEAD", tip]).unwrap_or_default();
        let set = parse_cherry(&out);
        let shown = self
            .entries
            .iter()
            .filter(|e| set.iter().any(|full| full.starts_with(&e.sha)))
            .count();
        self.unpicked = Some(set);
        format!("{shown} listed commits not cherry-picked to HEAD")
    }

    fn move_selection(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let max = self.entries.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }

    /// Open the selected commit's diff in a [`MagitShow`] viewer.
    fn show_callback(&self) -> Option<Callback> {
        let sha = self.entries.get(self.selected)?.sha.clone();
        let repo_dir = self.repo_dir.clone();
        let per_parent = self.per_parent;
        let paths = self.diff_paths().to_vec();
        Some(Box::new(move |compositor: &mut Compositor, _cx| {
            compositor.push(Box::new(MagitShow::new(
                repo_dir.clone(),
                &sha,
                per_parent,
                &paths,
            )));
        }))
    }

    /// Open the interactive-rebase todo editor for the commits *after* the
    /// selected one (i.e. `<selected_sha>..HEAD`). The selected commit is the
    /// rebase base and stays untouched.
    fn rebase_callback(&self) -> Option<Callback> {
        let base = self.entries.get(self.selected)?.sha.clone();
        let repo_dir = self.repo_dir.clone();
        Some(Box::new(
            move |compositor: &mut Compositor, cx: &mut Context| match MagitRebase::new(
                repo_dir.clone(),
                &base,
            ) {
                Some(editor) => compositor.push(Box::new(editor)),
                None => cx.editor.set_status("no commits after this one to rebase"),
            },
        ))
    }
}

impl MagitLog {
    /// JetBrains "Copy Commit Subject" (`Vcs.CopyCommitSubjectAction`): the
    /// selected commit's subject line into the clipboard register.
    ///
    /// The subject only — not the sha, which `SPC g Y r` already copies — so
    /// it can go straight into a changelog or a cherry-pick note.
    fn copy_commit_subject(&self, cx: &mut Context) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        // `git log --oneline --decorate` puts `(HEAD -> main, …)` in front of
        // the subject; the IDE copies the message, so the decoration goes.
        let subject = strip_decoration(&entry.summary);
        let _ = cx.editor.registers.write('+', vec![subject.clone()]);
        cx.editor.set_status(format!("copied: {subject}"));
    }

    /// JetBrains "Show All Affected Files" (`VcsHistory.ShowAllAffected`): the
    /// files the selected commit touched, with their add/delete counts.
    fn show_affected_files(&self, cx: &mut Context) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        let sha = entry.sha.clone();
        let out = self.affected_files(&sha);
        if out.trim().is_empty() {
            cx.editor.set_error(format!("no files for {sha}"));
            return;
        }
        crate::commands::show_text_in_scratch(cx.editor, &out);
        cx.editor.set_status(format!("files affected by {sha}"));
    }

    /// `git show --numstat` for `sha`: its subject, then each file it changed
    /// (within [`Self::diff_paths`]) with the lines added and deleted.
    fn affected_files(&self, sha: &str) -> String {
        let mut args = vec!["show", "--numstat", "--format=%h %s%n"];
        if self.per_parent {
            args.push("-m");
        }
        args.push(sha);
        let paths = self.diff_paths();
        if !paths.is_empty() {
            args.push("--");
            args.extend(paths.iter().map(String::as_str));
        }
        git_output(&self.repo_dir, &args).unwrap_or_default()
    }

    /// JetBrains "History Up to Here" (`Vcs.ShowHistoryForRevision`): the log
    /// of the repository up to and including the selected commit.
    fn history_up_to_here(&self, cx: &mut Context) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        let sha = entry.sha.clone();
        let out = git_output(
            &self.repo_dir,
            &["log", "--oneline", "--decorate", "-n", "200", &sha],
        )
        .unwrap_or_default();
        if out.trim().is_empty() {
            cx.editor.set_error(format!("no history up to {sha}"));
            return;
        }
        crate::commands::show_text_in_scratch(cx.editor, &out);
        cx.editor.set_status(format!("history up to {sha}"));
    }

    /// JetBrains "Revert Selected Changes" (`Vcs.RevertSelectedChanges`):
    /// commit the inverse of the selected commit.
    ///
    /// `--no-edit` keeps git's generated message, so the revert lands without
    /// opening an editor over this one; a conflict leaves the revert in
    /// progress for the usual conflict keys, as a cherry-pick does.
    fn revert_commit(&mut self, cx: &mut Context) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        let sha = entry.sha.clone();
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo_dir)
            .args(["revert", "--no-edit", &sha])
            .output();
        match out {
            Ok(out) if out.status.success() => {
                crate::commands::reload_all_open_docs(cx.editor);
                cx.editor.set_status(format!("reverted {sha}"));
            }
            Ok(out) => {
                let msg = String::from_utf8_lossy(&out.stderr);
                cx.editor
                    .set_error(format!("revert {sha}: {}", condense(msg.trim())));
            }
            Err(e) => cx.editor.set_error(format!("revert: {e}")),
        }
    }

    /// JetBrains "Compare with Local" (`Vcs.ShowDiffWithLocal`): what the
    /// working tree has that the selected commit did not — the diff from that
    /// commit to now, which is the question you ask when a bug appeared
    /// somewhere after it.
    fn compare_with_local(&self, cx: &mut Context) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        let sha = entry.sha.clone();
        let out = git_output(&self.repo_dir, &["diff", &sha]).unwrap_or_default();
        if out.trim().is_empty() {
            cx.editor
                .set_status(format!("the working tree matches {sha}"));
            return;
        }
        crate::commands::show_text_in_scratch(cx.editor, &out);
        cx.editor.set_status(format!("{sha} vs the working tree"));
    }

    /// JetBrains "Cherry-Pick" (`Vcs.ApplySelectedChanges`): replay the
    /// selected commit onto the current branch.
    ///
    /// `-x` records the origin in the message, the way `git cherry-pick -x`
    /// documents a backport; a conflict leaves the pick in progress so the
    /// usual conflict keys (`SPC g c …`) resolve it and `git cherry-pick
    /// --continue` finishes.
    fn cherry_pick(&mut self, cx: &mut Context) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        let sha = entry.sha.clone();
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo_dir)
            .args(["cherry-pick", "-x", &sha])
            .output();
        match out {
            Ok(out) if out.status.success() => {
                crate::commands::reload_all_open_docs(cx.editor);
                cx.editor.set_status(format!("cherry-picked {sha}"));
            }
            Ok(out) => {
                let msg = String::from_utf8_lossy(&out.stderr);
                cx.editor
                    .set_error(format!("cherry-pick {sha}: {}", condense(msg.trim())));
            }
            Err(e) => cx.editor.set_error(format!("cherry-pick: {e}")),
        }
    }
}

impl Component for MagitLog {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };
        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        match key {
            key!('q') | key!(Esc) | ctrl!('c') => return EventResult::Consumed(Some(close)),
            key!('j') | key!(Down) | ctrl!('n') => self.move_selection(1),
            key!('k') | key!(Up) | ctrl!('p') => self.move_selection(-1),
            key!('g') | key!(Home) => self.selected = 0,
            key!('G') | key!(End) => self.selected = self.entries.len().saturating_sub(1),
            key!(Enter) | key!('d') => {
                if let Some(cb) = self.show_callback() {
                    return EventResult::Consumed(Some(cb));
                }
            }
            key!('r') => {
                if let Some(cb) = self.rebase_callback() {
                    return EventResult::Consumed(Some(cb));
                }
            }
            // `A` is magit's own apply/cherry-pick key.
            key!('A') => self.cherry_pick(cx),
            key!('y') => self.copy_commit_subject(cx),
            key!('R') => self.revert_commit(cx),
            key!('c') => self.compare_with_local(cx),
            key!('f') => self.show_affected_files(cx),
            key!('h') => self.history_up_to_here(cx),
            key!('p') => {
                let status = self.go_to_parent();
                cx.editor.set_status(status);
            }
            key!('n') => {
                let status = self.go_to_child();
                cx.editor.set_status(status);
            }
            key!('t') => {
                self.show_tags = !self.show_tags;
                cx.editor.set_status(format!(
                    "log tag names: {}",
                    if self.show_tags { "shown" } else { "hidden" }
                ));
            }
            key!('/') => return EventResult::Consumed(Some(Self::go_to_ref_prompt())),
            key!('s') => {
                return EventResult::Consumed(Some(Self::filter_prompt(self.filter.clone())));
            }
            key!('i') => {
                self.match_case = !self.match_case;
                self.reload();
                cx.editor.set_status(self.filter_status());
            }
            key!('e') => {
                self.regex = !self.regex;
                self.reload();
                cx.editor.set_status(self.filter_status());
            }
            key!('F') => {
                let current = self.paths.join(" ");
                return EventResult::Consumed(Some(Self::paths_prompt(current)));
            }
            key!('X') => return EventResult::Consumed(self.extract_prompt()),
            key!('B') => return EventResult::Consumed(self.add_to_remote_prompt()),
            key!('K') => return EventResult::Consumed(self.drop_prompt()),
            alt!('a') => return EventResult::Consumed(self.apply_changes_prompt(false)),
            alt!('r') => return EventResult::Consumed(self.apply_changes_prompt(true)),
            key!('a') => {
                self.only_affected = !self.only_affected;
                self.preview_lines = None;
                cx.editor.set_status(self.paths_status());
            }
            key!('m') => {
                self.per_parent = !self.per_parent;
                self.preview_lines = None;
                cx.editor.set_status(if self.per_parent {
                    "merges: changes to each parent"
                } else {
                    "merges: git's default diff"
                });
            }
            key!('D') => {
                // Long forms already fetched carry the other date: drop them.
                self.commit_date = !self.commit_date;
                self.bodies.clear();
                let selected = self.selected;
                let expanded = std::mem::take(&mut self.expanded);
                for sha in expanded {
                    if let Some(i) = self.entries.iter().position(|e| e.sha == sha) {
                        self.selected = i;
                        self.toggle_entry_display();
                    }
                }
                self.selected = selected;
                cx.editor.set_status(if self.commit_date {
                    "log dates: committed"
                } else {
                    "log dates: authored"
                });
            }
            key!('x') => {
                self.compact_refs = !self.compact_refs;
                cx.editor.set_status(format!(
                    "log references: {}",
                    if self.compact_refs {
                        "first only"
                    } else {
                        "all"
                    }
                ));
            }
            key!('L') => {
                self.refs_left = !self.refs_left;
                cx.editor.set_status(if self.refs_left {
                    "log references: left of the subject"
                } else {
                    "log references: right of the subject"
                });
            }
            key!('T') => cx.editor.set_status(self.toggle_columns()),
            // `log-view-toggle-entry-display`: short form <-> full entry.
            key!(Tab) => {
                if let Some(status) = self.toggle_entry_display() {
                    cx.editor.set_status(status);
                }
            }
            key!('P') => {
                let status = self.toggle_unpicked();
                cx.editor.set_status(status);
            }
            ctrl!('r') => {
                let status = self.refresh();
                cx.editor.set_status(status);
            }
            key!('v') => self.preview = !self.preview,
            key!('V') => {
                self.preview_right = !self.preview_right;
                self.preview = true;
                cx.editor.set_status(if self.preview_right {
                    "diff preview: right"
                } else {
                    "diff preview: bottom"
                });
            }
            key!('I') => {
                self.details = !self.details;
                cx.editor.set_status(if self.details {
                    "commit details: shown"
                } else {
                    "commit details: hidden"
                });
            }
            _ => {}
        }
        if self.preview {
            self.load_preview();
        }
        if self.details {
            self.load_details();
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        // `transparent-background`: drop the panel fill so the terminal shows
        // through, matching the editor surface and the rest of the IDE.
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let text_style = theme.get("ui.text");
        let sha_style = theme.get("constant.numeric");
        let sel_style = theme.get("ui.selection");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 3 {
            return;
        }

        let title = match &self.branch {
            Some(branch) => format!(" Magit log {branch}"),
            None => " Magit log".to_string(),
        };
        let title = title.as_str();
        surface.set_stringn(area.x, area.y, title, area.width as usize, header_style);
        let hint = "j/k move  Enter/d diff  / go to  s filter  i case  e regex  F paths  a paths only  m merge parents  Tab long  v preview  V preview side  I details  P not picked  p parent  n child  t tags  x refs  L refs left  T author/date  y subject  f files  h history  c vs local  A cherry-pick  R revert  r rebase  X extract files  K drop file changes  M-a/M-r apply/revert file changes  B add to remote branch  C-r refresh  q back";
        if (title.len() + hint.len() + 3) < area.width as usize {
            surface.set_stringn(
                area.x + area.width - hint.len() as u16 - 1,
                area.y,
                hint,
                hint.len(),
                info_style,
            );
        }

        let body_y = area.y + 2;
        let full_h = area.height.saturating_sub(2);
        // The details pane and the diff preview take the right or the lower
        // half of the body; together, the details sit above the diff.
        let (list_w, body_h, side) = match (self.preview || self.details, self.preview_right) {
            (false, _) => (area.width, full_h, None),
            (true, true) => {
                let w = area.width / 2;
                let right = Rect::new(area.x + w + 1, body_y, area.width - w - 1, full_h);
                (w, full_h, Some(right))
            }
            (true, false) => {
                let h = (full_h / 2).max(1);
                let below = Rect::new(area.x, body_y + h, area.width, full_h - h);
                (area.width, h, Some(below))
            }
        };
        self.viewport = body_h as usize;
        let mut preview = side;
        if let (Some(side), true) = (side, self.details) {
            let lines = self.details_lines.as_ref().map_or(&[][..], |(_, l)| l);
            let h = if self.preview {
                (lines.len() as u16 + 1).min(side.height / 2)
            } else {
                side.height
            };
            let pane = Rect::new(side.x, side.y, side.width, h);
            surface.set_stringn(
                pane.x,
                pane.y,
                " Details",
                pane.width as usize,
                header_style,
            );
            for (i, line) in lines.iter().take(h.saturating_sub(1) as usize).enumerate() {
                surface.set_stringn(
                    pane.x,
                    pane.y + 1 + i as u16,
                    line,
                    pane.width as usize,
                    text_style,
                );
            }
            preview = Some(Rect::new(side.x, side.y + h, side.width, side.height - h));
        }
        if let (Some(preview), true, Some((sha, lines))) =
            (preview, self.preview, &self.preview_lines)
        {
            render_diff_preview(surface, preview, theme, sha, lines);
        }

        if self.entries.is_empty() {
            surface.set_stringn(
                area.x,
                body_y,
                "no commits",
                area.width as usize,
                info_style,
            );
            return;
        }

        // Rows, not entries: an expanded commit occupies several. Scroll follows
        // the selected commit's header row.
        let lines = self.display_lines();
        let sel_row = lines
            .iter()
            .position(|(idx, _, header)| *idx == self.selected && *header)
            .unwrap_or(0);
        if sel_row < self.scroll {
            self.scroll = sel_row;
        } else if self.viewport > 0 && sel_row >= self.scroll + self.viewport {
            self.scroll = sel_row + 1 - self.viewport;
        }

        for (offset, (idx, text, header)) in lines
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            let selected = *idx == self.selected;
            if selected {
                surface.set_style(Rect::new(area.x, y, list_w, 1), sel_style);
            }
            let style = if selected {
                sel_style
            } else if *header {
                sha_style
            } else {
                text_style
            };
            surface.set_stringn(area.x, y, text, list_w as usize, style);
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-log")
    }
}

/// An interactive-rebase todo editor (magit/lazygit style), opened from
/// [`MagitLog`] with `r` on a commit.
///
/// It rebases the commits *after* the selected one — `git rebase -i <base>`
/// editing `<base>..HEAD` — where `<base>` is the selected commit's SHA. The
/// todo is that commit's descendants up to HEAD in git's order (oldest first).
///
/// Keys: `j`/`k`/arrows move; `g`/`G` top/bottom; `K`/`J` reorder the selected
/// row up/down; `p`/`e`/`s`/`f`/`d` set the row's action
/// (pick/edit/squash/fixup/drop); `r` prompts for a new subject and makes the
/// row a reword (the body is kept); `Enter` or `Ctrl-c Ctrl-c` execute;
/// `q`/`Esc` abort without rebasing.
///
/// Execution runs git non-interactively ([`rebase_with_todo`]), a reword
/// carrying its message in the todo ([`render_todo`]). An `edit` row stops
/// the rebase there for amending, continued from the status buffer. On a
/// conflict the editor closes and the rebase is left in progress for the user to
/// resolve from the status buffer (resolve → `r` continue / `A` abort).
pub struct MagitRebase {
    repo_dir: PathBuf,
    /// The rebase base (selected commit SHA); `git rebase -i <base_sha>`.
    base_sha: String,
    rows: Vec<RebaseRow>,
    selected: usize,
    scroll: usize,
    viewport: usize,
    /// Set after one `Ctrl-c`; a second `Ctrl-c` runs the rebase.
    pending_exec: bool,
}

impl MagitRebase {
    /// Build the editor for `<base_sha>..HEAD`. Returns `None` (with no overlay)
    /// when there are no commits after the base to rebase.
    fn new(repo_dir: PathBuf, base_sha: &str) -> Option<Self> {
        let range = format!("{base_sha}..HEAD");
        let out = git_output(&repo_dir, &["log", "--reverse", "--format=%h %s", &range])?;
        let rows = parse_rebase_todo(&out);
        if rows.is_empty() {
            return None;
        }
        Some(MagitRebase {
            repo_dir,
            base_sha: base_sha.to_string(),
            rows,
            selected: 0,
            scroll: 0,
            viewport: 1,
            pending_exec: false,
        })
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let max = self.rows.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }

    /// Move the selected row up (`delta = -1`) or down (`delta = 1`), carrying
    /// the selection with it. No-op at the ends.
    fn move_row(&mut self, delta: isize) {
        let target = self.selected as isize + delta;
        if target < 0 || target >= self.rows.len() as isize {
            return;
        }
        let target = target as usize;
        self.rows.swap(self.selected, target);
        self.selected = target;
    }

    fn set_action(&mut self, action: RebaseAction) {
        if let Some(row) = self.rows.get_mut(self.selected) {
            row.action = action;
        }
    }

    /// Prompt for the selected commit's new subject, starting from the
    /// current one; its body is kept. Validating marks the row a reword.
    fn reword_prompt(&self) -> Option<Callback> {
        let row = self.rows.get(self.selected)?;
        let (sha, subject) = (row.sha.clone(), row.subject.clone());
        let body = git_output(&self.repo_dir, &["log", "-1", "--format=%b", &sha])
            .unwrap_or_default()
            .trim_end()
            .to_string();
        Some(Box::new(move |compositor: &mut Compositor, cx| {
            let (sha, body) = (sha.clone(), body.clone());
            let mut prompt = crate::ui::prompt::Prompt::new(
                format!("reword {sha}: ").into(),
                None,
                crate::ui::completers::none,
                move |cx: &mut Context, input: &str, event: crate::ui::PromptEvent| {
                    if event != crate::ui::PromptEvent::Validate {
                        return;
                    }
                    let input = input.trim().to_string();
                    if input.is_empty() {
                        cx.editor.set_error("a reworded commit needs a message");
                        return;
                    }
                    let message = if body.is_empty() {
                        input.clone()
                    } else {
                        format!("{input}\n\n{body}")
                    };
                    let sha = sha.clone();
                    cx.jobs.callback(async move {
                        let call: crate::job::Callback = crate::job::Callback::EditorCompositor(
                            Box::new(move |_editor, compositor| {
                                let Some(rebase) = compositor.find::<MagitRebase>() else {
                                    return;
                                };
                                if let Some(row) = rebase.rows.iter_mut().find(|r| r.sha == sha) {
                                    row.action = RebaseAction::Reword;
                                    row.subject = input;
                                    row.message = Some(message);
                                }
                            }),
                        );
                        Ok(call)
                    });
                },
            );
            prompt.set_line(subject.clone(), cx.editor);
            compositor.push(Box::new(prompt));
        }))
    }

    /// Serialize the todo and run the rebase non-interactively. Returns a pop
    /// callback both on success and on a conflict/failure (leaving the rebase in
    /// progress in the latter case); returns `None` only when git can't be
    /// spawned, so the editor stays open.
    fn execute(&self, cx: &mut Context) -> Option<Callback> {
        let out = rebase_with_todo(&self.repo_dir, &self.base_sha, &render_todo(&self.rows));
        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        match out {
            // An `edit` row stops the rebase with a zero exit.
            Ok(o) if o.status.success() && detect_rebase(&self.repo_dir).is_some() => {
                cx.editor.set_status(
                    "rebase stopped for editing: amend the commit, then continue (r in :magit)",
                );
                schedule_status_refresh(cx);
                Some(close)
            }
            Ok(o) if o.status.success() => {
                cx.editor
                    .set_status(format!("rebased onto {}", self.base_sha));
                schedule_status_refresh(cx);
                Some(close)
            }
            Ok(o) => {
                // Nonzero exit, typically a merge conflict. Don't hang: close the
                // editor, surface git's message and leave the rebase in progress.
                let stdout = String::from_utf8_lossy(&o.stdout);
                let stderr = String::from_utf8_lossy(&o.stderr);
                let mut parts = Vec::new();
                if !stdout.trim().is_empty() {
                    parts.push(stdout.trim().to_string());
                }
                if !stderr.trim().is_empty() {
                    parts.push(stderr.trim().to_string());
                }
                let msg = condense(&parts.join("\n"));
                let msg = if msg.is_empty() {
                    "resolve conflicts, then continue".to_string()
                } else {
                    msg
                };
                cx.editor.set_error(format!("rebase stopped: {msg}"));
                schedule_status_refresh(cx);
                Some(close)
            }
            Err(e) => {
                cx.editor.set_error(format!("git rebase: {e}"));
                None
            }
        }
    }
}

impl Component for MagitRebase {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };

        // `Ctrl-c Ctrl-c` runs the rebase (two presses); any other key resets it.
        if let ctrl!('c') = key {
            if self.pending_exec {
                self.pending_exec = false;
                if let Some(cb) = self.execute(cx) {
                    return EventResult::Consumed(Some(cb));
                }
            } else {
                self.pending_exec = true;
                cx.editor
                    .set_status("press Ctrl-c again to run the rebase (Esc to cancel)");
            }
            return EventResult::Consumed(None);
        }
        self.pending_exec = false;

        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        match key {
            key!('q') | key!(Esc) => return EventResult::Consumed(Some(close)),
            key!('j') | key!(Down) | ctrl!('n') => self.move_selection(1),
            key!('k') | key!(Up) | ctrl!('p') => self.move_selection(-1),
            key!('g') | key!(Home) => self.selected = 0,
            key!('G') | key!(End) => self.selected = self.rows.len().saturating_sub(1),
            key!('K') => self.move_row(-1),
            key!('J') => self.move_row(1),
            key!('p') => self.set_action(RebaseAction::Pick),
            key!('r') => return EventResult::Consumed(self.reword_prompt()),
            key!('e') => self.set_action(RebaseAction::Edit),
            key!('s') => self.set_action(RebaseAction::Squash),
            key!('f') => self.set_action(RebaseAction::Fixup),
            key!('d') => self.set_action(RebaseAction::Drop),
            key!(Enter) => {
                if let Some(cb) = self.execute(cx) {
                    return EventResult::Consumed(Some(cb));
                }
            }
            _ => {}
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        // `transparent-background`: drop the panel fill so the terminal shows
        // through, matching the editor surface and the rest of the IDE.
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let text_style = theme.get("ui.text");
        let sha_style = theme.get("constant.numeric");
        let accent_style = to_bold(theme.get("ui.text.focus"));
        let drop_style = theme
            .get("ui.linenr")
            .add_modifier(zmax_view::graphics::Modifier::CROSSED_OUT);
        let sel_style = theme.get("ui.selection");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 3 {
            return;
        }

        let title = " Rebase todo";
        surface.set_stringn(area.x, area.y, title, area.width as usize, header_style);
        let hint =
            "j/k move  K/J reorder  p pick  r reword  e edit  s squash  f fixup  d drop  Enter run  q abort";
        if (title.len() + hint.len() + 3) < area.width as usize {
            surface.set_stringn(
                area.x + area.width - hint.len() as u16 - 1,
                area.y,
                hint,
                hint.len(),
                info_style,
            );
        }
        let base_line = format!(" onto {} ({} commits)", self.base_sha, self.rows.len());
        surface.set_stringn(
            area.x,
            area.y + 1,
            &base_line,
            area.width as usize,
            info_style,
        );

        let body_y = area.y + 3;
        let body_h = area.height.saturating_sub(3);
        self.viewport = body_h as usize;

        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.viewport {
            self.scroll = self.selected - self.viewport + 1;
        }

        for (offset, row) in self
            .rows
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            let selected = offset == self.selected;
            if selected {
                surface.set_style(Rect::new(area.x, y, area.width, 1), sel_style);
            }
            // `pick   abc1234 subject` — verb padded so the SHA/subject align.
            let verb = row.action.verb();
            let verb_style = if selected {
                sel_style
            } else {
                match row.action {
                    RebaseAction::Pick => text_style,
                    RebaseAction::Reword
                    | RebaseAction::Edit
                    | RebaseAction::Squash
                    | RebaseAction::Fixup => accent_style,
                    RebaseAction::Drop => drop_style,
                }
            };
            surface.set_stringn(
                area.x,
                y,
                &format!("  {verb:<7}"),
                area.width as usize,
                verb_style,
            );
            let sha_x = area.x + 2 + 7;
            if sha_x < area.x + area.width {
                let style = if selected { sel_style } else { sha_style };
                surface.set_stringn(
                    sha_x,
                    y,
                    &row.sha,
                    (area.x + area.width - sha_x) as usize,
                    style,
                );
            }
            let subj_x = sha_x + row.sha.chars().count() as u16 + 1;
            if subj_x < area.x + area.width {
                let style = if selected {
                    sel_style
                } else if row.action == RebaseAction::Drop {
                    drop_style
                } else {
                    text_style
                };
                surface.set_stringn(
                    subj_x,
                    y,
                    &row.subject,
                    (area.x + area.width - subj_x) as usize,
                    style,
                );
            }
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-rebase")
    }
}

/// A scrollable viewer for a single commit's diff (`git show <sha>`).
///
/// Pushed on top of [`MagitLog`]. `j`/`k`/arrows scroll a line, PageUp/PageDown
/// (`Ctrl-u`/`Ctrl-d`) a screenful, `g`/`G` jump to top/bottom, `Tab` folds the
/// file at the top of the screen to its header and `C` folds or unfolds every
/// file, `q`/`Esc` return to the log.
pub struct MagitShow {
    title: String,
    lines: Vec<String>,
    /// Top visible row, counted in [`Self::visible`] rows.
    scroll: usize,
    viewport: usize,
    /// JetBrains Combined Diff "Collapse File" (`Vcs.CombinedDiff.ToggleCollapseBlock`):
    /// the `diff --git` header lines whose file body is hidden.
    collapsed: HashSet<usize>,
}

/// `git show --stat -p <sha>` as lines; `per_parent` shows a merge against each
/// parent (`git show -m`) instead of git's default for merges, and a non-empty
/// `paths` leaves out the changes outside them.
fn show_lines(repo_dir: &Path, sha: &str, per_parent: bool, paths: &[String]) -> Vec<String> {
    let mut args = vec!["show", "--stat", "-p"];
    if per_parent {
        args.push("-m");
    }
    args.push(sha);
    if !paths.is_empty() {
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
    }
    let out = git_output(repo_dir, &args).unwrap_or_default();
    out.lines().map(str::to_string).collect()
}

/// The line index where each file's section of a diff starts.
fn file_starts(lines: &[String]) -> Vec<usize> {
    (0..lines.len())
        .filter(|&i| lines[i].starts_with("diff --"))
        .collect()
}

impl MagitShow {
    fn new(repo_dir: PathBuf, sha: &str, per_parent: bool, paths: &[String]) -> Self {
        MagitShow {
            title: format!(" {sha}"),
            lines: show_lines(&repo_dir, sha, per_parent, paths),
            scroll: 0,
            viewport: 1,
            collapsed: HashSet::new(),
        }
    }

    /// The indices of the lines shown: a collapsed file keeps only its header.
    fn visible(&self) -> Vec<usize> {
        let starts = file_starts(&self.lines);
        let mut rows = Vec::with_capacity(self.lines.len());
        let mut hidden_until = 0;
        for i in 0..self.lines.len() {
            if i < hidden_until {
                continue;
            }
            rows.push(i);
            if self.collapsed.contains(&i) {
                hidden_until = starts
                    .iter()
                    .copied()
                    .find(|&s| s > i)
                    .unwrap_or(self.lines.len());
            }
        }
        rows
    }

    /// "Collapse File": fold or unfold the file the top row belongs to (the
    /// first file when the top row is still in the commit header), keeping its
    /// header at the top.
    fn toggle_file(&mut self) -> Option<String> {
        let rows = self.visible();
        let top = rows.get(self.scroll).copied().unwrap_or(0);
        let starts = file_starts(&self.lines);
        let file = starts
            .iter()
            .copied()
            .rev()
            .find(|&s| s <= top)
            .or_else(|| starts.first().copied())?;
        if !self.collapsed.remove(&file) {
            self.collapsed.insert(file);
        }
        self.scroll = self.visible().iter().position(|&i| i == file).unwrap_or(0);
        Some(self.lines[file].clone())
    }

    /// "Collapse All Files" (`Vcs.CombinedDiff.ToggleCollapseAllBlock`): fold
    /// every file, or unfold them all when every one is folded already.
    fn toggle_all_files(&mut self) -> bool {
        let starts = file_starts(&self.lines);
        let fold = starts.iter().any(|s| !self.collapsed.contains(s));
        self.collapsed = if fold {
            starts.into_iter().collect()
        } else {
            HashSet::new()
        };
        self.scroll = self.scroll.min(self.max_scroll());
        fold
    }

    fn max_scroll(&self) -> usize {
        self.visible().len().saturating_sub(self.viewport)
    }

    fn scroll_by(&mut self, delta: isize) {
        let next = self.scroll as isize + delta;
        self.scroll = next.clamp(0, self.max_scroll() as isize) as usize;
    }
}

impl Component for MagitShow {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };
        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        let page = self.viewport.max(1) as isize;
        match key {
            key!('q') | key!(Esc) | ctrl!('c') => return EventResult::Consumed(Some(close)),
            key!('j') | key!(Down) | ctrl!('n') => self.scroll_by(1),
            key!('k') | key!(Up) | ctrl!('p') => self.scroll_by(-1),
            key!(PageDown) | ctrl!('d') | ctrl!('f') => self.scroll_by(page),
            key!(PageUp) | ctrl!('u') | ctrl!('b') => self.scroll_by(-page),
            key!('g') | key!(Home) => self.scroll = 0,
            key!('G') | key!(End) => self.scroll = self.max_scroll(),
            key!(Tab) => match self.toggle_file() {
                Some(header) => cx.editor.set_status(header),
                None => cx.editor.set_status("no files in this diff"),
            },
            key!('C') => {
                let folded = self.toggle_all_files();
                cx.editor.set_status(if folded {
                    "all files collapsed"
                } else {
                    "all files expanded"
                });
            }
            _ => {}
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        // `transparent-background`: drop the panel fill so the terminal shows
        // through, matching the editor surface and the rest of the IDE.
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 3 {
            return;
        }

        surface.set_stringn(
            area.x,
            area.y,
            &self.title,
            area.width as usize,
            header_style,
        );
        let hint = "j/k scroll  Tab fold file  C fold all  q back";
        if (self.title.len() + hint.len() + 3) < area.width as usize {
            surface.set_stringn(
                area.x + area.width - hint.len() as u16 - 1,
                area.y,
                hint,
                hint.len(),
                info_style,
            );
        }

        let body_y = area.y + 2;
        let body_h = area.height.saturating_sub(2);
        self.viewport = body_h as usize;
        self.scroll = self.scroll.min(self.max_scroll());

        for (row, &i) in self
            .visible()
            .iter()
            .skip(self.scroll)
            .take(body_h as usize)
            .enumerate()
        {
            let line = &self.lines[i];
            let style = diff_line_style(theme, line);
            let shown = if self.collapsed.contains(&i) {
                format!("{line} …")
            } else {
                line.clone()
            };
            surface.set_stringn(
                area.x,
                body_y + row as u16,
                &shown,
                area.width as usize,
                style,
            );
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-show")
    }
}

/// A branch menu sub-view, opened from the status buffer with `b`.
///
/// Lists local branches (`git branch`), the current one marked. `j`/`k`/arrows
/// move, `Enter` checks out the selected branch (`git checkout <b>`), `n` starts
/// creating a new branch — type a name then `Enter` runs `git checkout -b
/// <name>` — `D` groups `a/b/c` names under their directories, and `q`/`Esc`
/// go back. After a successful checkout/create the menu pops and the buried
/// [`MagitStatus`] is refreshed.
pub struct MagitBranch {
    repo_dir: PathBuf,
    entries: Vec<BranchEntry>,
    selected: usize,
    scroll: usize,
    viewport: usize,
    /// `Some(name)` while typing a new branch name; `None` in list mode.
    creating: Option<String>,
    /// JetBrains "Group by Directory" (`git.branches.group.by.directory`):
    /// list `feature/x` as `x` under a `feature/` heading.
    group_dirs: bool,
}

impl MagitBranch {
    fn new(repo_dir: PathBuf) -> Self {
        let out = git_output(&repo_dir, &["branch", "--no-color"]).unwrap_or_default();
        let entries = parse_branches(&out);
        let selected = entries.iter().position(|b| b.current).unwrap_or(0);
        MagitBranch {
            repo_dir,
            entries,
            selected,
            scroll: 0,
            viewport: 1,
            creating: None,
            group_dirs: false,
        }
    }

    /// The displayed rows: each branch with its index, or a directory heading
    /// (`None`) when [`Self::group_dirs`] is on. `git branch` sorts by name, so
    /// branches sharing a directory are adjacent.
    fn rows(&self) -> Vec<(Option<usize>, String)> {
        let marker = |i: usize| if self.entries[i].current { "* " } else { "  " };
        if !self.group_dirs {
            return (0..self.entries.len())
                .map(|i| (Some(i), format!("{}{}", marker(i), self.entries[i].name)))
                .collect();
        }
        group_by_directory(self.entries.iter().map(|b| b.name.as_str()))
            .into_iter()
            .map(|(idx, depth, name)| {
                let indent = "  ".repeat(depth);
                match idx {
                    None => (None, format!("  {indent}{name}/")),
                    Some(i) => (Some(i), format!("{}{indent}{name}", marker(i))),
                }
            })
            .collect()
    }

    fn move_selection(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let max = self.entries.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }

    /// Run `git checkout …`; on success refresh the buried status and return a
    /// pop callback, otherwise surface the error and stay.
    fn run_checkout(&self, cx: &mut Context, args: &[&str], label: String) -> Option<Callback> {
        match git_run(&self.repo_dir, args) {
            Ok(()) => {
                // Branch/tag checkout rewrites the working tree and moves HEAD:
                // reload open buffers so their content and gutters follow.
                crate::commands::reload_all_open_docs(cx.editor);
                cx.editor.set_status(label);
                schedule_status_refresh(cx);
                Some(Box::new(|compositor: &mut Compositor, _cx| {
                    compositor.pop();
                }))
            }
            Err(e) => {
                cx.editor.set_error(format!("git checkout: {e}"));
                None
            }
        }
    }
}

impl Component for MagitBranch {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };

        // Branch-name input mode.
        if let Some(name) = self.creating.as_mut() {
            match key {
                key!(Esc) => self.creating = None,
                key!(Enter) => {
                    let name = name.trim().to_string();
                    if name.is_empty() {
                        cx.editor.set_status("branch name is empty");
                    } else if let Some(cb) =
                        self.run_checkout(cx, &["checkout", "-b", &name], format!("created {name}"))
                    {
                        return EventResult::Consumed(Some(cb));
                    } else {
                        self.creating = None;
                    }
                }
                key!(Backspace) => {
                    name.pop();
                }
                KeyEvent {
                    code: KeyCode::Char(c),
                    modifiers,
                } if modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT => {
                    name.push(c);
                }
                _ => {}
            }
            return EventResult::Consumed(None);
        }

        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        match key {
            key!('q') | key!(Esc) | ctrl!('c') => return EventResult::Consumed(Some(close)),
            key!('j') | key!(Down) | ctrl!('n') => self.move_selection(1),
            key!('k') | key!(Up) | ctrl!('p') => self.move_selection(-1),
            key!('g') | key!(Home) => self.selected = 0,
            key!('G') | key!(End) => self.selected = self.entries.len().saturating_sub(1),
            key!('D') => {
                self.group_dirs = !self.group_dirs;
                cx.editor.set_status(if self.group_dirs {
                    "branches: grouped by directory"
                } else {
                    "branches: flat"
                });
            }
            key!('n') | key!('c') => {
                self.creating = Some(String::new());
                cx.editor
                    .set_status("new branch name (Enter to create, Esc to cancel)");
            }
            // JetBrains "Update Branch Filter in Log": the branch's own history.
            key!('l') => {
                if let Some(b) = self.entries.get(self.selected) {
                    let log = MagitLog::for_branch(self.repo_dir.clone(), Some(b.name.clone()));
                    return EventResult::Consumed(Some(Box::new(move |compositor, _cx| {
                        compositor.push(Box::new(log));
                    })));
                }
            }
            // JetBrains "Navigate Log to Selected Branch Head": the current
            // branch's log with the branch head selected.
            key!('L') => {
                if let Some(b) = self.entries.get(self.selected) {
                    match MagitLog::open_at(self.repo_dir.clone(), &b.name) {
                        Ok(log) => {
                            return EventResult::Consumed(Some(Box::new(
                                move |compositor, _cx| {
                                    compositor.push(Box::new(log));
                                },
                            )));
                        }
                        Err(e) => cx.editor.set_error(e),
                    }
                }
            }
            key!(Enter) => {
                if let Some(b) = self.entries.get(self.selected) {
                    if b.current {
                        cx.editor.set_status(format!("already on {}", b.name));
                    } else {
                        let name = b.name.clone();
                        if let Some(cb) = self.run_checkout(
                            cx,
                            &["checkout", &name],
                            format!("checked out {name}"),
                        ) {
                            return EventResult::Consumed(Some(cb));
                        }
                    }
                }
            }
            _ => {}
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        // `transparent-background`: drop the panel fill so the terminal shows
        // through, matching the editor surface and the rest of the IDE.
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let text_style = theme.get("ui.text");
        let cur_style = theme.get("diff.plus");
        let sel_style = theme.get("ui.selection");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 3 {
            return;
        }

        let title = " Branches";
        surface.set_stringn(area.x, area.y, title, area.width as usize, header_style);
        let hint = "j/k move  Enter checkout  n new  l branch log  L find in log  D group  q back";
        if (title.len() + hint.len() + 3) < area.width as usize {
            surface.set_stringn(
                area.x + area.width - hint.len() as u16 - 1,
                area.y,
                hint,
                hint.len(),
                info_style,
            );
        }

        let body_y = area.y + 2;
        let body_h = area.height.saturating_sub(2);
        self.viewport = body_h as usize;

        if let Some(name) = &self.creating {
            surface.set_stringn(
                area.x,
                body_y,
                &format!("new branch: {name}_"),
                area.width as usize,
                text_style,
            );
            return;
        }

        if self.entries.is_empty() {
            surface.set_stringn(
                area.x,
                body_y,
                "no branches",
                area.width as usize,
                info_style,
            );
            return;
        }

        // Scroll by rows: directory headings occupy rows of their own.
        let rows = self.rows();
        let sel_row = rows
            .iter()
            .position(|(i, _)| *i == Some(self.selected))
            .unwrap_or(0);
        if sel_row < self.scroll {
            self.scroll = sel_row;
        } else if sel_row >= self.scroll + self.viewport {
            self.scroll = sel_row - self.viewport + 1;
        }

        for (offset, (idx, text)) in rows
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            let style = match idx {
                None => info_style,
                Some(i) if *i == self.selected => {
                    surface.set_style(Rect::new(area.x, y, area.width, 1), sel_style);
                    sel_style
                }
                Some(i) if self.entries[*i].current => cur_style,
                Some(_) => text_style,
            };
            surface.set_stringn(area.x, y, text, area.width as usize, style);
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-branch")
    }
}

/// Record `name` as the buried status buffer's remote, once the compositor is
/// reachable again (the picker itself only holds the repo path).
fn schedule_remote_select(cx: &mut Context, name: String) {
    cx.jobs.callback(async move {
        let call = crate::job::Callback::EditorCompositor(Box::new(
            move |_editor, compositor: &mut Compositor| {
                if let Some(m) = compositor.find::<MagitStatus>() {
                    m.set_remote(name.clone());
                }
            },
        ));
        Ok(call)
    });
}

/// A remote picker sub-view, opened from the status buffer with `R`.
///
/// Lists the configured remotes (`git remote -v`) with their fetch URLs, the
/// selected one marked. `j`/`k`/arrows move, `Enter` makes it the target of the
/// buffer's push/fetch/pull (`git push <remote>` rather than git's default) and
/// `q`/`Esc` go back.
pub struct MagitRemote {
    entries: Vec<RemoteEntry>,
    selected: usize,
    scroll: usize,
    viewport: usize,
    /// The remote already in effect, so the list can mark it.
    current: Option<String>,
}

impl MagitRemote {
    fn new(repo_dir: PathBuf, current: Option<String>) -> Self {
        let out = git_output(&repo_dir, &["remote", "-v"]).unwrap_or_default();
        let entries = parse_remotes(&out);
        // Open on the remote in effect so Enter is a confirm, not a change.
        let selected = current
            .as_ref()
            .and_then(|c| entries.iter().position(|r| &r.name == c))
            .unwrap_or(0);
        MagitRemote {
            entries,
            selected,
            scroll: 0,
            viewport: 1,
            current,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let max = self.entries.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }
}

impl Component for MagitRemote {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };

        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        match key {
            key!('q') | key!(Esc) | ctrl!('c') => return EventResult::Consumed(Some(close)),
            key!('j') | key!(Down) | ctrl!('n') => self.move_selection(1),
            key!('k') | key!(Up) | ctrl!('p') => self.move_selection(-1),
            key!('g') | key!(Home) => self.selected = 0,
            key!('G') | key!(End) => self.selected = self.entries.len().saturating_sub(1),
            key!(Enter) => {
                if let Some(r) = self.entries.get(self.selected) {
                    let name = r.name.clone();
                    schedule_remote_select(cx, name.clone());
                    cx.editor
                        .set_status(format!("remote operations target {name}"));
                    return EventResult::Consumed(Some(close));
                }
            }
            _ => {}
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        // `transparent-background`: drop the panel fill so the terminal shows
        // through, matching the editor surface and the rest of the IDE.
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let text_style = theme.get("ui.text");
        let cur_style = theme.get("diff.plus");
        let sel_style = theme.get("ui.selection");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 3 {
            return;
        }

        let title = " Remotes";
        surface.set_stringn(area.x, area.y, title, area.width as usize, header_style);
        let hint = "j/k move  Enter select  q back";
        if (title.len() + hint.len() + 3) < area.width as usize {
            surface.set_stringn(
                area.x + area.width - hint.len() as u16 - 1,
                area.y,
                hint,
                hint.len(),
                info_style,
            );
        }

        let body_y = area.y + 2;
        let body_h = area.height.saturating_sub(2);
        self.viewport = body_h as usize;

        if self.entries.is_empty() {
            surface.set_stringn(
                area.x,
                body_y,
                "no remotes",
                area.width as usize,
                info_style,
            );
            return;
        }

        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.viewport {
            self.scroll = self.selected - self.viewport + 1;
        }

        for (offset, r) in self
            .entries
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            if offset == self.selected {
                surface.set_style(Rect::new(area.x, y, area.width, 1), sel_style);
            }
            let current = self.current.as_deref() == Some(r.name.as_str());
            let marker = if current { "* " } else { "  " };
            let style = if offset == self.selected {
                sel_style
            } else if current {
                cur_style
            } else {
                text_style
            };
            surface.set_stringn(
                area.x,
                y,
                &format!("{marker}{}  {}", r.name, r.url),
                area.width as usize,
                style,
            );
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-remote")
    }
}

/// A stash menu sub-view, opened from the status buffer with `z`.
///
/// Lists stash entries (`git stash list`). `s` pushes a new stash (type an
/// optional message then `Enter`), `p` pops the latest, `a` applies the selected
/// entry, `D` drops it; `j`/`k`/arrows move and `q`/`Esc` go back. After every
/// mutation the list reloads in place and the buried [`MagitStatus`] is
/// refreshed.
pub struct MagitStash {
    repo_dir: PathBuf,
    entries: Vec<StashEntry>,
    selected: usize,
    scroll: usize,
    viewport: usize,
    /// `Some(msg)` while typing a stash-push message; `None` in list mode.
    pushing: Option<String>,
    /// JetBrains "Preview Diff" (`Git.Stash.Toggle.Split.Preview`, `v`): the
    /// selected stash's patch is shown under the list.
    preview: bool,
    /// The previewed stash ref and its `git stash show -p` lines.
    preview_lines: Option<(String, Vec<String>)>,
}

impl MagitStash {
    fn new(repo_dir: PathBuf) -> Self {
        let mut view = MagitStash {
            repo_dir,
            entries: Vec::new(),
            selected: 0,
            scroll: 0,
            viewport: 1,
            pushing: None,
            preview: false,
            preview_lines: None,
        };
        view.reload();
        view
    }

    /// Fetch the selected stash's patch for the preview, once per stash.
    fn load_preview(&mut self) {
        let Some(reff) = self.entries.get(self.selected).map(|e| e.reff.clone()) else {
            self.preview_lines = None;
            return;
        };
        if self.preview_lines.as_ref().is_some_and(|(r, _)| *r == reff) {
            return;
        }
        let patch = git_output(&self.repo_dir, &["stash", "show", "-p", &reff]).unwrap_or_default();
        self.preview_lines = Some((reff, patch.lines().map(str::to_string).collect()));
    }

    fn reload(&mut self) {
        let out = git_output(&self.repo_dir, &["stash", "list"]).unwrap_or_default();
        self.entries = parse_stash(&out);
        if self.selected >= self.entries.len() {
            self.selected = self.entries.len().saturating_sub(1);
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let max = self.entries.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }

    /// Run a stash mutation, reload the list, refresh the buried status and
    /// report the outcome. Stays open.
    fn run_stash(&mut self, cx: &mut Context, args: &[&str], label: &str) {
        match git_run(&self.repo_dir, args) {
            Ok(()) => {
                // push/pop/apply rewrite the working tree; drop doesn't, but
                // reloading is a cheap no-op then (disk == buffer). Reload so
                // buffer content and gutters follow the stash operation.
                crate::commands::reload_all_open_docs(cx.editor);
                cx.editor.set_status(format!("stash: {label}"));
            }
            Err(e) => cx.editor.set_error(format!("git stash: {e}")),
        }
        // `stash@{N}` names shift after a push, pop or drop.
        self.preview_lines = None;
        self.reload();
        schedule_status_refresh(cx);
    }
}

impl Component for MagitStash {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };

        // Stash-message input mode.
        if let Some(msg) = self.pushing.as_mut() {
            match key {
                key!(Esc) => self.pushing = None,
                key!(Enter) => {
                    let msg = msg.trim().to_string();
                    self.pushing = None;
                    if msg.is_empty() {
                        self.run_stash(cx, &["stash", "push"], "pushed");
                    } else {
                        self.run_stash(cx, &["stash", "push", "-m", &msg], "pushed");
                    }
                }
                key!(Backspace) => {
                    msg.pop();
                }
                KeyEvent {
                    code: KeyCode::Char(c),
                    modifiers,
                } if modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT => {
                    msg.push(c);
                }
                _ => {}
            }
            return EventResult::Consumed(None);
        }

        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        match key {
            key!('q') | key!(Esc) | ctrl!('c') => return EventResult::Consumed(Some(close)),
            key!('j') | key!(Down) | ctrl!('n') => self.move_selection(1),
            key!('k') | key!(Up) | ctrl!('p') => self.move_selection(-1),
            key!('g') | key!(Home) => self.selected = 0,
            key!('G') | key!(End) => self.selected = self.entries.len().saturating_sub(1),
            key!('s') => {
                self.pushing = Some(String::new());
                cx.editor
                    .set_status("stash message (Enter to push, empty for none, Esc cancel)");
            }
            key!('p') => self.run_stash(cx, &["stash", "pop"], "popped"),
            key!('a') | key!(Enter) => {
                if let Some(e) = self.entries.get(self.selected) {
                    let reff = e.reff.clone();
                    self.run_stash(cx, &["stash", "apply", &reff], "applied");
                }
            }
            key!('D') => {
                if let Some(e) = self.entries.get(self.selected) {
                    let reff = e.reff.clone();
                    self.run_stash(cx, &["stash", "drop", &reff], "dropped");
                }
            }
            key!('v') => self.preview = !self.preview,
            _ => {}
        }
        if self.preview {
            self.load_preview();
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        // `transparent-background`: drop the panel fill so the terminal shows
        // through, matching the editor surface and the rest of the IDE.
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let text_style = theme.get("ui.text");
        let ref_style = theme.get("constant.numeric");
        let sel_style = theme.get("ui.selection");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 3 {
            return;
        }

        let title = " Stashes";
        surface.set_stringn(area.x, area.y, title, area.width as usize, header_style);
        let hint = "s push  p pop  a apply  D drop  v preview  q back";
        if (title.len() + hint.len() + 3) < area.width as usize {
            surface.set_stringn(
                area.x + area.width - hint.len() as u16 - 1,
                area.y,
                hint,
                hint.len(),
                info_style,
            );
        }

        let body_y = area.y + 2;
        let body_h = area.height.saturating_sub(2);
        // The preview takes the lower half, under a title row.
        let list_h = if self.preview {
            (body_h / 2).max(1)
        } else {
            body_h
        };
        self.viewport = list_h as usize;

        if let Some(msg) = &self.pushing {
            surface.set_stringn(
                area.x,
                body_y,
                &format!("stash message: {msg}_"),
                area.width as usize,
                text_style,
            );
            return;
        }

        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.viewport {
            self.scroll = self.selected - self.viewport + 1;
        }

        if self.entries.is_empty() {
            surface.set_stringn(
                area.x,
                body_y,
                "no stashes",
                area.width as usize,
                info_style,
            );
            return;
        }

        for (offset, e) in self
            .entries
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(list_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            if offset == self.selected {
                surface.set_style(Rect::new(area.x, y, area.width, 1), sel_style);
            }
            let style = if offset == self.selected {
                sel_style
            } else {
                ref_style
            };
            surface.set_stringn(
                area.x,
                y,
                &format!("  {}", e.reff),
                area.width as usize,
                style,
            );
            let body_x = area.x + 2 + e.reff.chars().count() as u16 + 1;
            if body_x < area.x + area.width {
                let style = if offset == self.selected {
                    sel_style
                } else {
                    text_style
                };
                surface.set_stringn(
                    body_x,
                    y,
                    &e.summary,
                    (area.x + area.width - body_x) as usize,
                    style,
                );
            }
        }

        let Some((reff, lines)) = self.preview_lines.as_ref().filter(|_| self.preview) else {
            return;
        };
        let preview = Rect::new(area.x, body_y + list_h, area.width, body_h - list_h);
        render_diff_preview(surface, preview, theme, reff, lines);
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-stash")
    }
}

/// The style of one line of `git show` / `git diff` output: file and hunk
/// headers, added and removed lines, and context.
fn diff_line_style(theme: &zmax_view::Theme, line: &str) -> zmax_view::graphics::Style {
    if line.starts_with("+++") || line.starts_with("---") {
        theme.get("ui.text.focus")
    } else if line.starts_with('+') {
        theme.get("diff.plus")
    } else if line.starts_with('-') {
        theme.get("diff.minus")
    } else if line.starts_with("commit ") || line.starts_with("diff ") || line.starts_with("@@") {
        theme.get("ui.text.focus")
    } else {
        theme.get("ui.text")
    }
}

/// A diff preview pane: `name` on its first row, then as many of `lines` as fit.
/// Shared by the stash list and the commit log (JetBrains "Preview Diff").
fn render_diff_preview(
    surface: &mut Surface,
    area: Rect,
    theme: &zmax_view::Theme,
    name: &str,
    lines: &[String],
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let title = if lines.is_empty() {
        format!(" {name}: no changes")
    } else {
        format!(" {name}")
    };
    let header_style = to_bold(theme.get("ui.text.focus"));
    surface.set_stringn(area.x, area.y, &title, area.width as usize, header_style);
    for (i, line) in lines.iter().take(area.height as usize - 1).enumerate() {
        let style = diff_line_style(theme, line);
        surface.set_stringn(
            area.x,
            area.y + 1 + i as u16,
            line,
            area.width as usize,
            style,
        );
    }
}

/// Run git in `repo` with `env` set: its stdout without the trailing newline,
/// or its stderr as the error.
fn git_env(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .envs(env.iter().copied())
        .output()
        .map_err(|e| e.to_string())?;
    crate::git_console::record(repo, args, out.status.success());
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// A commit of `tree` on `parent` with `message` and `source`'s author and
/// date, written without touching any branch, the index or the working tree.
fn commit_like(
    repo: &Path,
    source: &str,
    tree: &str,
    parent: Option<&str>,
    message: &str,
) -> Result<String, String> {
    let author = git_env(
        repo,
        &["log", "-1", "--format=%an%x00%ae%x00%aI", source],
        &[],
    )?;
    let author: Vec<&str> = author.split('\0').collect();
    let env = [
        ("GIT_AUTHOR_NAME", author[0]),
        ("GIT_AUTHOR_EMAIL", author[1]),
        ("GIT_AUTHOR_DATE", author[2]),
    ];
    let mut args = vec!["commit-tree", tree, "-m", message];
    if let Some(p) = parent {
        args.extend(["-p", p]);
    }
    git_env(repo, &args, &env)
}

/// The tree of applying the changes from `base` to `theirs` on top of
/// `ours` (`merge-tree --write-tree`), written to git's object store alone.
/// A conflict is an error of git's `CONFLICT` lines.
fn merge_tree(repo: &Path, base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    // merge-tree prints the tree, then on a conflict (exit 1) its messages,
    // all on stdout.
    let merge_base = format!("--merge-base={base}");
    let args = ["merge-tree", "--write-tree", &merge_base, ours, theirs];
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    crate::git_console::record(repo, &args, out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        let conflicts: Vec<&str> = stdout
            .lines()
            .filter(|l| l.starts_with("CONFLICT"))
            .collect();
        return Err(conflicts.join("; "));
    }
    Ok(stdout.lines().next().unwrap_or_default().to_string())
}

/// JetBrains "Add Commit to Remote Branch" (`Git.AddCommitToRemoteBranch`),
/// up to its push: fetch `remote_branch` (`origin/topic`) and cherry-pick
/// commit `sha` onto the fetched tip in git's object store
/// (`merge-tree --write-tree`, `commit-tree`), as
/// `GitAddCommitToRemoteBranchOperation` does, so no branch, index or
/// working tree is touched. A conflict stops it with git's conflict lines.
/// Returns the remote, the branch and the new commit to push.
fn add_commit_to_remote_branch(
    repo: &Path,
    sha: &str,
    remote_branch: &str,
) -> Result<(String, String, String), String> {
    let git = |args: &[&str]| git_env(repo, args, &[]);
    let remotes = git(&["remote"])?;
    let (remote, branch) = remotes
        .lines()
        .find_map(|r| {
            let branch = remote_branch.strip_prefix(r)?.strip_prefix('/')?;
            Some((r.to_string(), branch.to_string()))
        })
        .ok_or_else(|| format!("{remote_branch} is not a branch of a remote"))?;
    let commit = git(&["rev-parse", &format!("{sha}^{{commit}}")])?;
    let line = git(&["rev-list", "--parents", "-n", "1", &commit])?;
    let parents: Vec<&str> = line.split_whitespace().skip(1).collect();
    let [parent] = parents[..] else {
        return Err(format!("{sha} is a merge or root commit"));
    };
    git_env(
        repo,
        &["fetch", &remote, &branch],
        &[("GIT_TERMINAL_PROMPT", "0")],
    )?;
    let tip = git(&["rev-parse", &format!("refs/remotes/{remote}/{branch}")])?;
    let tree = merge_tree(repo, parent, &tip, &commit)
        .map_err(|e| format!("{sha} conflicts with {remote_branch}: {e}"))?;
    if git(&["rev-parse", &format!("{tip}^{{tree}}")])? == tree {
        return Err(format!("{remote_branch} already has the changes of {sha}"));
    }
    let message = git(&["log", "-1", "--format=%B", &commit])?;
    let new = commit_like(repo, &commit, &tree, Some(&tip), &message)?;
    Ok((remote, branch, new))
}

/// The files commit `sha` changes, against its parent (all of them for a
/// root commit).
fn commit_files(repo: &Path, sha: &str) -> Vec<String> {
    let args = [
        "diff-tree",
        "--no-commit-id",
        "--name-only",
        "-r",
        "--root",
        sha,
    ];
    git_env(repo, &args, &[])
        .map(|out| out.lines().map(String::from).collect())
        .unwrap_or_default()
}

/// Commit `sha` of the current branch, ready to have the changes `files`
/// got in it taken out: the branch ref, its tip, the commit, its parent
/// (none for a root commit) and the commits after it, oldest first. The
/// commit and every later one must not be merges, and `files` must be some
/// of the files it changes, not none or all, as JetBrains' "Extract" and
/// "Drop Selected Changes" require.
struct BranchCommit {
    branch: String,
    head: String,
    commit: String,
    parent: Option<String>,
    later: Vec<String>,
}

fn branch_commit(repo: &Path, sha: &str, files: &[String]) -> Result<BranchCommit, String> {
    let git = |args: &[&str]| git_env(repo, args, &[]);
    let branch = git(&["symbolic-ref", "-q", "HEAD"])
        .map_err(|_| "HEAD is detached: check out the branch first".to_string())?;
    let head = git(&["rev-parse", "HEAD"])?;
    let commit = git(&["rev-parse", &format!("{sha}^{{commit}}")])?;
    if git(&["merge-base", "--is-ancestor", &commit, &head]).is_err() {
        return Err(format!("{sha} is not on the current branch"));
    }
    let parents = |c: &str| -> Result<Vec<String>, String> {
        let line = git(&["rev-list", "--parents", "-n", "1", c])?;
        Ok(line.split_whitespace().skip(1).map(String::from).collect())
    };
    let parent = match parents(&commit)?.as_slice() {
        [] => None,
        [p] => Some(p.clone()),
        _ => return Err(format!("{sha} is a merge commit")),
    };
    let changed = commit_files(repo, &commit);
    if let Some(f) = files.iter().find(|f| !changed.contains(f)) {
        return Err(format!("{sha} does not change {f}"));
    }
    if files.is_empty() || changed.iter().all(|f| files.contains(f)) {
        return Err("select some of the commit's files, not none or all".into());
    }
    let range = format!("{commit}..{head}");
    let later = git(&["rev-list", "--reverse", "--ancestry-path", &range])?;
    let later: Vec<String> = later.lines().map(String::from).collect();
    for c in &later {
        if parents(c)?.len() != 1 {
            return Err(format!("{c} after {sha} is a merge commit"));
        }
    }
    Ok(BranchCommit {
        branch,
        head,
        commit,
        parent,
        later,
    })
}

/// The tree of `commit` with `files` as `parent` had them (absent for a root
/// commit or a file the parent lacked), built in an index of its own so the
/// real one is not touched.
fn tree_without(
    repo: &Path,
    commit: &str,
    parent: Option<&str>,
    files: &[String],
) -> Result<String, String> {
    let git = |args: &[&str]| git_env(repo, args, &[]);
    let index = repo.join(git(&["rev-parse", "--git-path", "zmax-extract-index"])?);
    let index_env = [("GIT_INDEX_FILE", index.to_str().unwrap_or_default())];
    let staged = |args: &[&str]| git_env(repo, args, &index_env);
    let tree = (|| -> Result<String, String> {
        staged(&["read-tree", commit])?;
        for f in files {
            let entry = match parent {
                Some(p) => git(&["ls-tree", p, "--", f])?,
                None => String::new(),
            };
            // `<mode> blob <id>\t<path>`, or nothing when the parent lacked it.
            match entry.split_once('\t') {
                Some((meta, _)) => {
                    let fields: Vec<&str> = meta.split(' ').collect();
                    let info = format!("{},{},{f}", fields[0], fields[2]);
                    staged(&["update-index", "--add", "--cacheinfo", &info])?;
                }
                None => {
                    staged(&["update-index", "--force-remove", f])?;
                }
            }
        }
        staged(&["write-tree"])
    })();
    let _ = std::fs::remove_file(&index);
    tree
}

/// JetBrains "Extract Selected Changes to Separate Commit"
/// (`Git.InMemory.Extract.Selected.Changes`): split the changes `files` got
/// in commit `sha` of the current branch out into a new commit with
/// `message`, placed right after it, and make the commits that followed
/// again on top. Like the IDE's in-memory rebase this works in git's object
/// store alone: each later commit keeps its tree, so `HEAD`'s tree, the
/// index and the working tree stay as they were. Every commit keeps its
/// author and date. Returns the branch's new tip.
fn extract_changes(
    repo: &Path,
    sha: &str,
    files: &[String],
    message: &str,
) -> Result<String, String> {
    let git = |args: &[&str]| git_env(repo, args, &[]);
    let bc = branch_commit(repo, sha, files)?;
    let kept_tree = tree_without(repo, &bc.commit, bc.parent.as_deref(), files)?;
    let tree_of = |c: &str| git(&["rev-parse", &format!("{c}^{{tree}}")]);
    let message_of = |c: &str| git(&["log", "-1", "--format=%B", c]);
    let kept = commit_like(
        repo,
        &bc.commit,
        &kept_tree,
        bc.parent.as_deref(),
        &message_of(&bc.commit)?,
    )?;
    let mut tip = commit_like(
        repo,
        &bc.commit,
        &tree_of(&bc.commit)?,
        Some(&kept),
        message,
    )?;
    for c in &bc.later {
        tip = commit_like(repo, c, &tree_of(c)?, Some(&tip), &message_of(c)?)?;
    }
    git(&[
        "update-ref",
        "-m",
        "extract selected changes",
        &bc.branch,
        &tip,
        &bc.head,
    ])?;
    Ok(tip)
}

/// JetBrains "Drop Selected Changes" (`Git.Drop.Selected.Changes`): take the
/// changes `files` got in commit `sha` of the current branch out of it,
/// keeping its message, and make the commits that followed again on top,
/// each applying its own changes with a three-way merge as the IDE's rebase
/// does. A conflict stops it before anything moves. The new commits are
/// written to git's object store, then the index and the working tree are
/// switched to the new tip (`read-tree -m -u`), which refuses when a path
/// it changes has local edits, and only then the branch moves. Every commit
/// keeps its author and date. Returns the branch's new tip.
fn drop_changes(repo: &Path, sha: &str, files: &[String]) -> Result<String, String> {
    let git = |args: &[&str]| git_env(repo, args, &[]);
    let bc = branch_commit(repo, sha, files)?;
    let message_of = |c: &str| git(&["log", "-1", "--format=%B", c]);
    let tree = tree_without(repo, &bc.commit, bc.parent.as_deref(), files)?;
    let mut tip = commit_like(
        repo,
        &bc.commit,
        &tree,
        bc.parent.as_deref(),
        &message_of(&bc.commit)?,
    )?;
    let mut base = bc.commit.clone();
    for c in &bc.later {
        let tree = merge_tree(repo, &base, &tip, c)
            .map_err(|e| format!("{c} conflicts once the changes are dropped from {sha}: {e}"))?;
        tip = commit_like(repo, c, &tree, Some(&tip), &message_of(c)?)?;
        base = c.clone();
    }
    git(&["read-tree", "-m", "-u", &bc.head, &tip])?;
    if let Err(e) = git(&[
        "update-ref",
        "-m",
        "drop selected changes",
        &bc.branch,
        &tip,
        &bc.head,
    ]) {
        let _ = git(&["read-tree", "-m", "-u", &tip, &bc.head]);
        return Err(e);
    }
    Ok(tip)
}

/// JetBrains "Apply Selected Changes" (`Vcs.ApplySelectedChanges`) and,
/// with `revert`, "Revert Selected Changes" (`Vcs.RevertSelectedChanges`):
/// the changes `files` got in commit `sha`, or their reverse, applied to the
/// working tree as local changes with nothing committed, as the IDE builds a
/// patch of the selected changes and applies it. A patch that does not apply
/// changes nothing and is an error with git's reason.
fn apply_commit_changes(
    repo: &Path,
    sha: &str,
    files: &[String],
    revert: bool,
) -> Result<(), String> {
    let git = |args: &[&str]| git_env(repo, args, &[]);
    let line = git(&["rev-list", "--parents", "-n", "1", sha])?;
    if line.split_whitespace().count() > 2 {
        return Err(format!("{sha} is a merge commit"));
    }
    let changed = commit_files(repo, sha);
    if files.is_empty() {
        return Err("select some of the commit's files".into());
    }
    if let Some(f) = files.iter().find(|f| !changed.contains(f)) {
        return Err(format!("{sha} does not change {f}"));
    }
    let mut args = vec!["diff-tree", "-p", "--binary", "--no-commit-id", "--root"];
    if revert {
        args.push("-R");
    }
    args.extend([sha, "--"]);
    args.extend(files.iter().map(String::as_str));
    let mut patch = git(&args)?;
    patch.push('\n');
    let path = repo.join(git(&["rev-parse", "--git-path", "zmax-apply.patch"])?);
    std::fs::write(&path, patch).map_err(|e| e.to_string())?;
    let applied = git(&["apply", &path.to_string_lossy()]);
    let _ = std::fs::remove_file(&path);
    applied.map(|_| ())
}

/// The JetBrains log "Commit Details" of `sha`: its message, hash, author
/// and email, date, GPG signature, the repository root, and the branches
/// that contain it.
fn commit_details(repo_dir: &Path, sha: &str) -> Vec<String> {
    let format = "--format=%B%x00%H%x00%an%x00%ae%x00%ad%x00%G?%x00%GS";
    let out = git_output(repo_dir, &["show", "-s", format, sha]).unwrap_or_default();
    let fields: Vec<&str> = out.split('\0').map(str::trim).collect();
    let [message, hash, author, email, date, signed, signer] = fields[..] else {
        return vec![format!("{sha}: no such commit")];
    };
    let signature = match signed {
        "N" => "none".to_string(),
        "G" => format!("good, {signer}"),
        "B" => "bad".to_string(),
        "U" => format!("good, unknown validity, {signer}"),
        "X" | "Y" => format!("good, expired key or signature, {signer}"),
        "R" => format!("good, revoked key, {signer}"),
        _ => "cannot be checked".to_string(),
    };
    let branches = git_output(
        repo_dir,
        &[
            "branch",
            "--all",
            "--contains",
            sha,
            "--format=%(refname:short)",
        ],
    )
    .unwrap_or_default();
    let branches: Vec<&str> = branches.lines().filter(|b| !b.is_empty()).collect();
    let mut lines: Vec<String> = message.lines().map(str::to_string).collect();
    lines.push(String::new());
    lines.push(hash.to_string());
    lines.push(format!("{author} <{email}> on {date}"));
    lines.push(format!("Signature: {signature}"));
    lines.push(format!("Root: {}", repo_dir.display()));
    lines.push(format!(
        "In {} branch{}: {}",
        branches.len(),
        if branches.len() == 1 { "" } else { "es" },
        branches.join(", ")
    ));
    lines
}

/// Add BOLD to a style.
fn to_bold(style: zmax_view::graphics::Style) -> zmax_view::graphics::Style {
    style.add_modifier(zmax_view::graphics::Modifier::BOLD)
}

/// Single-quote a string for safe use inside a shell command (git runs
/// `GIT_SEQUENCE_EDITOR` through the shell). Embedded single quotes are escaped
/// the POSIX way (`'\''`).
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Detect an in-progress rebase by probing the git state directory
/// (`rebase-merge` for interactive/merge rebases, `rebase-apply` for am-style),
/// returning its progress. `None` when no rebase is running.
fn detect_rebase(repo: &Path) -> Option<RebaseProgress> {
    // (state-dir name, current-step file, total-steps file).
    for (name, num_file, end_file) in [
        ("rebase-merge", "msgnum", "end"),
        ("rebase-apply", "next", "last"),
    ] {
        let Some(rel) = git_output(repo, &["rev-parse", "--git-path", name]) else {
            continue;
        };
        let p = PathBuf::from(rel.trim());
        // `--git-path` is relative to the repo (we ran with `-C repo`).
        let dir = if p.is_absolute() { p } else { repo.join(p) };
        if !dir.exists() {
            continue;
        }
        let onto = std::fs::read_to_string(dir.join("onto"))
            .ok()
            .map(|s| s.trim().chars().take(9).collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "?".to_string());
        let read_num = |file: &str| -> usize {
            std::fs::read_to_string(dir.join(file))
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0)
        };
        return Some(RebaseProgress {
            onto,
            done: read_num(num_file),
            total: read_num(end_file),
        });
    }
    None
}

/// Resolve the git work-tree root containing `start`.
fn git_repo_root(start: &Path) -> Option<PathBuf> {
    let dir = if start.is_dir() {
        start.to_path_buf()
    } else {
        start.parent()?.to_path_buf()
    };
    let out = git_output(&dir, &["rev-parse", "--show-toplevel"])?;
    let root = out.trim();
    if root.is_empty() {
        None
    } else {
        Some(PathBuf::from(root))
    }
}

/// The current branch, or a short detached-HEAD description.
fn git_head(repo: &Path) -> String {
    if let Some(branch) = git_output(repo, &["symbolic-ref", "--short", "HEAD"]) {
        let branch = branch.trim();
        if !branch.is_empty() {
            return branch.to_string();
        }
    }
    match git_output(repo, &["rev-parse", "--short", "HEAD"]) {
        Some(sha) if !sha.trim().is_empty() => format!("HEAD detached at {}", sha.trim()),
        _ => "(no commits yet)".to_string(),
    }
}

/// Run a mutating `git -C <dir> …`, returning `Ok(())` on success or the trimmed
/// stderr (falling back to stdout, then a generic message) on failure.
fn git_run(dir: &Path, args: &[&str]) -> Result<(), String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    for a in args {
        cmd.arg(a);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !stderr.is_empty() {
                Err(stderr)
            } else {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                Err(if stdout.is_empty() {
                    "command failed".to_string()
                } else {
                    stdout
                })
            }
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Run a read-only `git -C <dir> …`, returning stdout on success.
pub(crate) fn git_output(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    for a in args {
        cmd.arg(a);
    }
    let out = cmd.output().ok()?;
    // Every git call the editor makes goes in the VCS console.
    crate::git_console::record(dir, args, out.status.success());
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Forge: GitHub/GitLab topics (issues and pull requests).
//
// A Magit "forge" surface layered on the git status hub, opened with `N`. The
// topic list is read by shelling out to the `gh` CLI (`gh issue list` / `gh pr
// list --json …`) and parsed by the pure, unit-tested [`parse_forge_topics`];
// per-topic posts come from `gh api …/issues/<n>/comments` and are parsed by
// [`parse_forge_posts`]. It ports the forge topic commands the Spacemacs
// `SPC m` major-mode leader binds: edit labels, edit a personal note, edit the
// topic body, copy the topic URL as a kill, toggle a pull request's draft state,
// and delete a post.
// Emacs's personal note is local (forge keeps it in its own database, never on
// the server), so zmax mirrors that by keeping notes in the repo's git dir.
// ---------------------------------------------------------------------------

/// Whether a forge topic is an issue or a pull request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TopicKind {
    Issue,
    Pr,
}

impl TopicKind {
    /// The `gh` subcommand for this kind (`gh issue …` / `gh pr …`).
    fn subcommand(self) -> &'static str {
        match self {
            TopicKind::Issue => "issue",
            TopicKind::Pr => "pr",
        }
    }

    /// Short display tag shown before a topic number.
    fn tag(self) -> &'static str {
        match self {
            TopicKind::Issue => "issue",
            TopicKind::Pr => "pr",
        }
    }
}

/// One forge topic — a GitHub/GitLab issue or pull request — as listed by `gh`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ForgeTopic {
    pub kind: TopicKind,
    pub number: u64,
    pub title: String,
    pub labels: Vec<String>,
    /// Pull requests only: whether the PR is a draft.
    pub is_draft: bool,
    /// The topic's web URL, as reported by `gh` in the `url` field.
    pub url: String,
}

/// One post within a topic: the opening message, then each reply comment.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ForgePost {
    /// GitHub comment id, used to delete the post. `None` for the opening post,
    /// which cannot be deleted (only replies can — matching forge).
    pub id: Option<u64>,
    pub author: String,
    pub body: String,
}

/// Parse the JSON arrays from `gh issue list --json …` and `gh pr list --json …`
/// into [`ForgeTopic`]s (issues first, then PRs). Pure and unit-tested. Rows
/// missing a `number` are skipped; missing string fields default to empty.
pub fn parse_forge_topics(issues_json: &str, prs_json: &str) -> Vec<ForgeTopic> {
    let mut out = Vec::new();
    parse_topic_array(issues_json, TopicKind::Issue, &mut out);
    parse_topic_array(prs_json, TopicKind::Pr, &mut out);
    out
}

fn parse_topic_array(json: &str, kind: TopicKind, out: &mut Vec<ForgeTopic>) {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json)
    else {
        return;
    };
    for item in items {
        let Some(number) = item.get("number").and_then(|n| n.as_u64()) else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        let url = item
            .get("url")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        let is_draft = item
            .get("isDraft")
            .and_then(|d| d.as_bool())
            .unwrap_or(false);
        // `gh` reports labels as objects with a `name` field.
        let labels = item
            .get("labels")
            .and_then(|l| l.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|lb| lb.get("name").and_then(|n| n.as_str()).map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        out.push(ForgeTopic {
            kind,
            number,
            title,
            labels,
            is_draft,
            url,
        });
    }
}

/// Parse the JSON array from `gh api …/issues/<n>/comments` into [`ForgePost`]s,
/// appending to `out` (the opening post is pushed by the caller first). Pure and
/// unit-tested.
pub fn parse_forge_posts(json: &str, out: &mut Vec<ForgePost>) {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json)
    else {
        return;
    };
    for item in items {
        out.push(ForgePost {
            id: item.get("id").and_then(|i| i.as_u64()),
            author: item
                .get("user")
                .and_then(|u| u.get("login"))
                .and_then(|l| l.as_str())
                .unwrap_or("")
                .to_string(),
            body: item
                .get("body")
                .and_then(|b| b.as_str())
                .unwrap_or("")
                .to_string(),
        });
    }
}

/// Run a read-only `gh` command in `dir`, returning stdout on success or the
/// trimmed stderr (falling back to a generic message) on failure.
fn gh_output(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("gh");
    cmd.current_dir(dir);
    for a in args {
        cmd.arg(a);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if stderr.is_empty() {
                "gh command failed".to_string()
            } else {
                stderr
            })
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Run a mutating `gh` command in `dir`, discarding stdout.
fn gh_run(dir: &Path, args: &[&str]) -> Result<(), String> {
    gh_output(dir, args).map(|_| ())
}

/// The local forge-note store for a repo, kept in the git dir. Personal notes
/// are local-only in emacs's forge, so zmax never sends them anywhere.
fn forge_notes_path(repo_dir: &Path) -> PathBuf {
    let git_dir = git_output(repo_dir, &["rev-parse", "--git-dir"])
        .map(|s| {
            let p = PathBuf::from(s.trim());
            if p.is_absolute() {
                p
            } else {
                repo_dir.join(p)
            }
        })
        .unwrap_or_else(|| repo_dir.join(".git"));
    git_dir.join("zmax-forge-notes.json")
}

/// The note map key for a topic (`issue:12` / `pr:34`).
fn note_key(kind: TopicKind, number: u64) -> String {
    format!("{}:{number}", kind.tag())
}

fn load_forge_notes(repo_dir: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(forge_notes_path(repo_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Save (or, for empty text, clear) the personal note on a topic.
fn save_forge_note(
    repo_dir: &Path,
    kind: TopicKind,
    number: u64,
    note: &str,
) -> Result<(), String> {
    let mut notes = load_forge_notes(repo_dir);
    let key = note_key(kind, number);
    if note.trim().is_empty() {
        notes.remove(&key);
    } else {
        notes.insert(key, note.to_string());
    }
    let json = serde_json::to_string_pretty(&notes).map_err(|e| e.to_string())?;
    std::fs::write(forge_notes_path(repo_dir), json).map_err(|e| e.to_string())
}

/// Which single-line editor is open over the topic list, if any.
enum ForgeInput {
    /// `l` (`forge-edit-topic-labels`): comma-separated label set, server-side.
    Labels(String),
    /// `SPC m n` (`forge-edit-topic-note`): the local personal note text.
    Note(String),
    /// `SPC m m` (`forge-edit-topic-marks`): the topic's marks. A mark is forge's
    /// *unshared* label — it never leaves the local database — so this set lives
    /// next to the notes in the repo's git dir rather than on the forge.
    Marks(String),
    /// `SPC m M` (`forge-create-mark`): the name of a new mark to make available.
    CreateMark(String),
    /// `SPC m r` (`forge-edit-topic-review-requests`): comma-separated reviewers.
    Reviewers(String),
    /// `SPC m t` (`forge-edit-topic-title`).
    Title(String),
    /// `SPC m s` (`forge-edit-topic-state`): `open`, `closed`, `draft`, `ready`.
    State(String),
}

impl ForgeInput {
    /// The buffer the open editor is typing into, whichever kind it is.
    fn buffer(&mut self) -> &mut String {
        match self {
            ForgeInput::Labels(s)
            | ForgeInput::Note(s)
            | ForgeInput::Marks(s)
            | ForgeInput::CreateMark(s)
            | ForgeInput::Reviewers(s)
            | ForgeInput::Title(s)
            | ForgeInput::State(s) => s,
        }
    }

    /// The prompt drawn in the header while this editor is open.
    fn label(&self) -> &'static str {
        match self {
            ForgeInput::Labels(_) => "Labels",
            ForgeInput::Note(_) => "Note",
            ForgeInput::Marks(_) => "Marks",
            ForgeInput::CreateMark(_) => "New mark",
            ForgeInput::Reviewers(_) => "Reviewers",
            ForgeInput::Title(_) => "Title",
            ForgeInput::State(_) => "State",
        }
    }
}

/// Where the local marks live: the set of known mark names, and which topics
/// carry which. Forge keeps both in its own database and never sends them to the
/// forge, so zmax keeps them in the repo's git dir like the personal notes.
fn forge_marks_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join(".git").join("zmax-forge-marks.json")
}

/// The marks file: `{"marks": [...known...], "topics": {"issue:12": [...]}}`.
/// Missing or unreadable is an empty store.
fn load_forge_marks(repo_dir: &Path) -> (Vec<String>, HashMap<String, Vec<String>>) {
    let Ok(text) = std::fs::read_to_string(forge_marks_path(repo_dir)) else {
        return (Vec::new(), HashMap::new());
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (Vec::new(), HashMap::new());
    };
    let strings = |v: Option<&serde_json::Value>| -> Vec<String> {
        v.and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let known = strings(value.get("marks"));
    let topics = value
        .get("topics")
        .and_then(|t| t.as_object())
        .map(|o| {
            o.iter()
                .map(|(k, v)| (k.clone(), strings(Some(v))))
                .collect()
        })
        .unwrap_or_default();
    (known, topics)
}

fn save_forge_marks(
    repo_dir: &Path,
    known: &[String],
    topics: &HashMap<String, Vec<String>>,
) -> Result<(), String> {
    let value = serde_json::json!({ "marks": known, "topics": topics });
    let json = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    std::fs::write(forge_marks_path(repo_dir), json).map_err(|e| e.to_string())
}

/// The forge topic list, opened from the status buffer with `N`.
///
/// Lists open issues and pull requests (`gh issue list` / `gh pr list`). The keys
/// are Spacemacs's `SPC m …` forge map, which lives here rather than on the
/// leader because the list is a modal component that owns its own keys:
/// `j`/`k`/arrows move, `g`/`G` jump, `l` edit labels (`forge-edit-topic-labels`),
/// `m` edit the topic's marks and `M` create one (`forge-edit-topic-marks` /
/// `forge-create-mark` — marks are local, so they live in the repo's git dir),
/// `n` edit the personal note (`forge-edit-topic-note`), `t` retitle
/// (`forge-edit-topic-title`), `s` change state (`forge-edit-topic-state`), `r`
/// request reviews (`forge-edit-topic-review-requests`), `b` open the topic in a
/// browser (`forge-browse-topic`), `C` check a pull request out
/// (`forge-checkout-pullreq`), `u` copy the topic URL to the kill ring
/// (`forge-copy-url-at-point-as-kill`), `d` toggle a PR's draft state
/// (`forge-toggle-draft`), `e` edit the topic body (`forge-edit-post`), `Enter` open
/// the topic's posts (where `D` deletes a post, `forge-delete-comment`), `g` refresh
/// and `q`/`Esc` go back.
pub struct MagitForge {
    repo_dir: PathBuf,
    entries: Vec<ForgeTopic>,
    notes: HashMap<String, String>,
    selected: usize,
    scroll: usize,
    viewport: usize,
    input: Option<ForgeInput>,
    /// Set when `gh` is missing or errors; shown in place of the list.
    error: Option<String>,
}

impl MagitForge {
    fn new(repo_dir: PathBuf) -> Self {
        let mut me = MagitForge {
            repo_dir,
            entries: Vec::new(),
            notes: HashMap::new(),
            selected: 0,
            scroll: 0,
            viewport: 1,
            input: None,
            error: None,
        };
        me.refresh();
        me
    }

    /// Re-read the topic list and the local notes from disk.
    fn refresh(&mut self) {
        let issues = gh_output(
            &self.repo_dir,
            &[
                "issue",
                "list",
                "--state",
                "open",
                "--limit",
                "100",
                "--json",
                "number,title,labels,url",
            ],
        );
        let prs = gh_output(
            &self.repo_dir,
            &[
                "pr",
                "list",
                "--state",
                "open",
                "--limit",
                "100",
                "--json",
                "number,title,labels,url,isDraft",
            ],
        );
        match (issues, prs) {
            (Ok(i), Ok(p)) => {
                self.entries = parse_forge_topics(&i, &p);
                self.error = None;
            }
            (Err(e), _) | (_, Err(e)) => {
                self.entries.clear();
                self.error = Some(e);
            }
        }
        self.notes = load_forge_notes(&self.repo_dir);
        if self.selected >= self.entries.len() {
            self.selected = self.entries.len().saturating_sub(1);
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let max = self.entries.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }

    /// `u` (`forge-copy-url-at-point-as-kill`): push the selected topic's web URL
    /// onto the kill ring.
    fn copy_url(&self, cx: &mut Context) {
        if let Some(t) = self.entries.get(self.selected) {
            if t.url.is_empty() {
                cx.editor.set_status("no url for this topic");
            } else {
                crate::emacs_kill::record(t.url.clone());
                cx.editor.set_status(format!("copied {}", t.url));
            }
        }
    }

    /// `d` (`forge-toggle-draft`): flip the selected pull request between draft
    /// and ready via `gh pr ready` / `gh pr ready --undo`.
    fn toggle_draft(&mut self, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected).cloned() else {
            return;
        };
        if t.kind != TopicKind::Pr {
            cx.editor.set_status("only pull requests can be draft");
            return;
        }
        let num = t.number.to_string();
        let args: Vec<&str> = if t.is_draft {
            vec!["pr", "ready", &num]
        } else {
            vec!["pr", "ready", &num, "--undo"]
        };
        match gh_run(&self.repo_dir, &args) {
            Ok(()) => {
                let state = if t.is_draft { "ready" } else { "draft" };
                cx.editor
                    .set_status(format!("PR #{} marked {state}", t.number));
                self.refresh();
            }
            Err(e) => cx.editor.set_error(format!("gh pr ready: {e}")),
        }
    }

    /// `l` (`forge-edit-topic-labels`): open the label editor prefilled with the
    /// topic's current labels.
    fn begin_labels(&mut self, cx: &mut Context) {
        if let Some(t) = self.entries.get(self.selected) {
            self.input = Some(ForgeInput::Labels(t.labels.join(", ")));
            cx.editor
                .set_status("edit labels (comma-separated; Enter to apply, Esc to cancel)");
        }
    }

    /// `b` (`forge-browse-topic`, Spacemacs `SPC m b`): open the selected topic in
    /// the system browser.
    fn browse_topic(&self, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected) else {
            return;
        };
        if t.url.is_empty() {
            cx.editor.set_status("no url for this topic");
            return;
        }
        match crate::commands::open_in_browser(&t.url) {
            Ok(()) => cx.editor.set_status(format!("opening {}", t.url)),
            Err(e) => cx.editor.set_error(format!("failed to open browser: {e}")),
        }
    }

    /// `C` (`forge-checkout-pullreq`, Spacemacs `SPC m C`): check the selected
    /// pull request out into a local branch with `gh pr checkout`.
    fn checkout_pullreq(&mut self, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected).cloned() else {
            return;
        };
        if t.kind != TopicKind::Pr {
            cx.editor
                .set_status("only pull requests can be checked out");
            return;
        }
        let num = t.number.to_string();
        match gh_run(&self.repo_dir, &["pr", "checkout", &num]) {
            Ok(()) => cx
                .editor
                .set_status(format!("checked out pull request #{}", t.number)),
            Err(e) => cx.editor.set_error(format!("gh pr checkout: {e}")),
        }
    }

    /// `m` (`forge-edit-topic-marks`, Spacemacs `SPC m m`): edit the topic's local
    /// marks, prefilled with the ones it carries.
    fn begin_marks(&mut self, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected) else {
            return;
        };
        let (known, topics) = load_forge_marks(&self.repo_dir);
        let key = note_key(t.kind, t.number);
        let current = topics.get(&key).cloned().unwrap_or_default();
        self.input = Some(ForgeInput::Marks(current.join(", ")));
        cx.editor.set_status(if known.is_empty() {
            "edit marks (comma-separated; SPC m M creates one first)".to_string()
        } else {
            format!("edit marks (known: {})", known.join(", "))
        });
    }

    /// Write the edited mark set for the selected topic, adding any name that is
    /// not a known mark yet — the same thing forge does when you type a new one.
    fn apply_marks(&mut self, text: &str, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected).cloned() else {
            return;
        };
        let (mut known, mut topics) = load_forge_marks(&self.repo_dir);
        let want: Vec<String> = text
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        for mark in &want {
            if !known.contains(mark) {
                known.push(mark.clone());
            }
        }
        let key = note_key(t.kind, t.number);
        if want.is_empty() {
            topics.remove(&key);
        } else {
            topics.insert(key, want.clone());
        }
        match save_forge_marks(&self.repo_dir, &known, &topics) {
            Ok(()) => cx.editor.set_status(format!(
                "marks on #{}: {}",
                t.number,
                if want.is_empty() {
                    "(none)".to_string()
                } else {
                    want.join(", ")
                }
            )),
            Err(e) => cx.editor.set_error(format!("save marks: {e}")),
        }
    }

    /// `M` (`forge-create-mark`, Spacemacs `SPC m M`): make a mark available for
    /// topics without putting it on one.
    fn begin_create_mark(&mut self, cx: &mut Context) {
        self.input = Some(ForgeInput::CreateMark(String::new()));
        cx.editor.set_status("name of the new mark");
    }

    fn apply_create_mark(&mut self, text: &str, cx: &mut Context) {
        let name = text.trim().to_string();
        if name.is_empty() {
            return;
        }
        let (mut known, topics) = load_forge_marks(&self.repo_dir);
        if known.contains(&name) {
            cx.editor
                .set_status(format!("mark `{name}` already exists"));
            return;
        }
        known.push(name.clone());
        match save_forge_marks(&self.repo_dir, &known, &topics) {
            Ok(()) => cx.editor.set_status(format!("created mark `{name}`")),
            Err(e) => cx.editor.set_error(format!("save marks: {e}")),
        }
    }

    /// `r` (`forge-edit-topic-review-requests`, Spacemacs `SPC m r`): edit who is
    /// asked to review the selected pull request.
    fn begin_reviewers(&mut self, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected) else {
            return;
        };
        if t.kind != TopicKind::Pr {
            cx.editor
                .set_status("only pull requests have review requests");
            return;
        }
        self.input = Some(ForgeInput::Reviewers(String::new()));
        cx.editor
            .set_status("reviewers to request (comma-separated logins)");
    }

    fn apply_reviewers(&mut self, text: &str, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected).cloned() else {
            return;
        };
        let want = text.trim();
        if want.is_empty() {
            cx.editor.set_status("review requests unchanged");
            return;
        }
        let num = t.number.to_string();
        match gh_run(
            &self.repo_dir,
            &["pr", "edit", &num, "--add-reviewer", want],
        ) {
            Ok(()) => cx
                .editor
                .set_status(format!("requested review from {want} on #{}", t.number)),
            Err(e) => cx.editor.set_error(format!("gh pr edit: {e}")),
        }
    }

    /// `t` (`forge-edit-topic-title`, Spacemacs `SPC m t`): rename the topic.
    fn begin_title(&mut self, cx: &mut Context) {
        if let Some(t) = self.entries.get(self.selected) {
            self.input = Some(ForgeInput::Title(t.title.clone()));
            cx.editor.set_status("edit the topic title");
        }
    }

    fn apply_title(&mut self, text: &str, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected).cloned() else {
            return;
        };
        let title = text.trim();
        if title.is_empty() || title == t.title {
            cx.editor.set_status("title unchanged");
            return;
        }
        let num = t.number.to_string();
        let sub = t.kind.subcommand();
        match gh_run(&self.repo_dir, &[sub, "edit", &num, "--title", title]) {
            Ok(()) => {
                cx.editor
                    .set_status(format!("retitled #{} to {title}", t.number));
                self.refresh();
            }
            Err(e) => cx.editor.set_error(format!("gh {sub} edit: {e}")),
        }
    }

    /// `s` (`forge-edit-topic-state`, Spacemacs `SPC m s`): move the topic between
    /// `open`, `closed`, and — for a pull request — `draft` / `ready`.
    fn begin_state(&mut self, cx: &mut Context) {
        if self.entries.get(self.selected).is_some() {
            self.input = Some(ForgeInput::State(String::new()));
            cx.editor
                .set_status("new state: open, closed, draft or ready");
        }
    }

    fn apply_state(&mut self, text: &str, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected).cloned() else {
            return;
        };
        let num = t.number.to_string();
        let sub = t.kind.subcommand();
        let args: Vec<&str> = match text.trim() {
            "open" | "reopen" => vec![sub, "reopen", &num],
            "closed" | "close" => vec![sub, "close", &num],
            "draft" if t.kind == TopicKind::Pr => vec!["pr", "ready", &num, "--undo"],
            "ready" if t.kind == TopicKind::Pr => vec!["pr", "ready", &num],
            other => {
                cx.editor
                    .set_error(format!("forge: `{other}` is not a topic state"));
                return;
            }
        };
        match gh_run(&self.repo_dir, &args) {
            Ok(()) => {
                cx.editor
                    .set_status(format!("#{} is now {}", t.number, text.trim()));
                self.refresh();
            }
            Err(e) => cx.editor.set_error(format!("gh {sub}: {e}")),
        }
    }

    /// Apply the edited label set, diffing against the current labels and calling
    /// `gh <kind> edit --add-label/--remove-label`.
    fn apply_labels(&mut self, text: &str, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected).cloned() else {
            return;
        };
        let want: Vec<String> = text
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let add: Vec<String> = want
            .iter()
            .filter(|l| !t.labels.contains(l))
            .cloned()
            .collect();
        let remove: Vec<String> = t
            .labels
            .iter()
            .filter(|l| !want.contains(l))
            .cloned()
            .collect();
        if add.is_empty() && remove.is_empty() {
            cx.editor.set_status("labels unchanged");
            return;
        }
        let sub = t.kind.subcommand();
        let mut args: Vec<String> = vec![sub.to_string(), "edit".to_string(), t.number.to_string()];
        if !add.is_empty() {
            args.push("--add-label".to_string());
            args.push(add.join(","));
        }
        if !remove.is_empty() {
            args.push("--remove-label".to_string());
            args.push(remove.join(","));
        }
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        match gh_run(&self.repo_dir, &argv) {
            Ok(()) => {
                cx.editor
                    .set_status(format!("updated labels on #{}", t.number));
                self.refresh();
            }
            Err(e) => cx.editor.set_error(format!("gh {sub} edit: {e}")),
        }
    }

    /// `n` (`forge-edit-topic-note`): open the personal-note editor prefilled with
    /// the existing local note.
    fn begin_note(&mut self, cx: &mut Context) {
        if let Some(t) = self.entries.get(self.selected) {
            let existing = self
                .notes
                .get(&note_key(t.kind, t.number))
                .cloned()
                .unwrap_or_default();
            self.input = Some(ForgeInput::Note(existing));
            cx.editor
                .set_status("edit personal note (local; Enter to save, Esc to cancel)");
        }
    }

    /// Save the edited personal note to the local store.
    fn apply_note(&mut self, text: &str, cx: &mut Context) {
        let Some(t) = self.entries.get(self.selected).cloned() else {
            return;
        };
        match save_forge_note(&self.repo_dir, t.kind, t.number, text) {
            Ok(()) => {
                cx.editor.set_status(format!("saved note on #{}", t.number));
                self.notes = load_forge_notes(&self.repo_dir);
            }
            Err(e) => cx.editor.set_error(format!("save note: {e}")),
        }
    }

    /// `e` (`forge-edit-post`, `SPC m e`): open the multi-line body editor over
    /// the selected topic, pre-filled with its current body.
    fn edit_post(&self) -> Option<Callback> {
        let t = self.entries.get(self.selected)?.clone();
        let repo_dir = self.repo_dir.clone();
        Some(Box::new(move |compositor: &mut Compositor, _cx| {
            compositor.push(Box::new(MagitForgePostEdit::new(
                repo_dir.clone(),
                t.clone(),
            )));
        }))
    }

    /// `Enter`: open the selected topic's posts (the delete-comment surface).
    fn open_topic(&self) -> Option<Callback> {
        let t = self.entries.get(self.selected)?.clone();
        let repo_dir = self.repo_dir.clone();
        Some(Box::new(move |compositor: &mut Compositor, _cx| {
            compositor.push(Box::new(MagitForgeTopic::new(repo_dir.clone(), t.clone())));
        }))
    }
}

impl Component for MagitForge {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };

        // A label/note editor owns every key while it is open.
        if self.input.is_some() {
            match key {
                key!(Esc) | ctrl!('g') => {
                    self.input = None;
                    cx.editor.set_status("cancelled");
                }
                key!(Enter) => match self.input.take() {
                    Some(ForgeInput::Labels(text)) => self.apply_labels(&text, cx),
                    Some(ForgeInput::Note(text)) => self.apply_note(&text, cx),
                    Some(ForgeInput::Marks(text)) => self.apply_marks(&text, cx),
                    Some(ForgeInput::CreateMark(text)) => self.apply_create_mark(&text, cx),
                    Some(ForgeInput::Reviewers(text)) => self.apply_reviewers(&text, cx),
                    Some(ForgeInput::Title(text)) => self.apply_title(&text, cx),
                    Some(ForgeInput::State(text)) => self.apply_state(&text, cx),
                    None => {}
                },
                key!(Backspace) => {
                    if let Some(input) = &mut self.input {
                        input.buffer().pop();
                    }
                }
                KeyEvent {
                    code: KeyCode::Char(c),
                    modifiers,
                } if modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT => {
                    if let Some(input) = &mut self.input {
                        input.buffer().push(c);
                    }
                }
                _ => {}
            }
            return EventResult::Consumed(None);
        }

        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        match key {
            key!('q') | key!(Esc) | ctrl!('c') => return EventResult::Consumed(Some(close)),
            key!('j') | key!(Down) | ctrl!('n') => self.move_selection(1),
            key!('k') | key!(Up) | ctrl!('p') => self.move_selection(-1),
            key!('g') | key!(Home) => self.refresh(),
            key!('G') | key!(End) => self.selected = self.entries.len().saturating_sub(1),
            // The Spacemacs `SPC m …` forge map, which in zmax lives in the topic
            // list's own keymap because the list is a modal component.
            key!('l') => self.begin_labels(cx), // forge-edit-topic-labels
            key!('m') => self.begin_marks(cx),  // SPC m m : edit topic marks
            key!('M') => self.begin_create_mark(cx), // SPC m M : create a mark
            key!('n') => self.begin_note(cx),   // SPC m n : personal note
            key!('u') => self.copy_url(cx),     // SPC m u : copy the topic URL
            key!('b') => self.browse_topic(cx), // SPC m b : browse the topic
            key!('C') => self.checkout_pullreq(cx), // SPC m C : checkout the PR
            key!('r') => self.begin_reviewers(cx), // SPC m r : review requests
            key!('s') => self.begin_state(cx),  // SPC m s : topic state
            key!('t') => self.begin_title(cx),  // SPC m t : topic title
            key!('d') => self.toggle_draft(cx), // SPC m d : toggle draft
            key!('e') => {
                if let Some(cb) = self.edit_post() {
                    return EventResult::Consumed(Some(cb));
                }
            }
            key!(Enter) => {
                if let Some(cb) = self.open_topic() {
                    return EventResult::Consumed(Some(cb));
                }
            }
            _ => {}
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let text_style = theme.get("ui.text");
        let sel_style = theme.get("ui.selection");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 3 {
            return;
        }

        let title = " Forge topics";
        surface.set_stringn(area.x, area.y, title, area.width as usize, header_style);
        if let Some(input) = &self.input {
            let label = input.label();
            let buf = match input {
                ForgeInput::Labels(s)
                | ForgeInput::Note(s)
                | ForgeInput::Marks(s)
                | ForgeInput::CreateMark(s)
                | ForgeInput::Reviewers(s)
                | ForgeInput::Title(s)
                | ForgeInput::State(s) => s,
            };
            let line = format!("{label}: {buf}_");
            surface.set_stringn(
                area.x + title.len() as u16 + 2,
                area.y,
                &line,
                area.width as usize,
                info_style,
            );
        } else {
            let hint = "j/k move  l labels  m marks  M new-mark  n note  t title  s state  r reviewers  e body  b browse  C checkout  u url  d draft  Enter posts  q back";
            if (title.len() + hint.len() + 3) < area.width as usize {
                surface.set_stringn(
                    area.x + area.width - hint.len() as u16 - 1,
                    area.y,
                    hint,
                    hint.len(),
                    info_style,
                );
            }
        }

        let body_y = area.y + 2;
        let body_h = area.height.saturating_sub(2);
        self.viewport = body_h as usize;

        if let Some(err) = &self.error {
            surface.set_stringn(
                area.x,
                body_y,
                &format!("gh: {err}"),
                area.width as usize,
                info_style,
            );
            return;
        }

        if self.entries.is_empty() {
            surface.set_stringn(
                area.x,
                body_y,
                "no open topics",
                area.width as usize,
                info_style,
            );
            return;
        }

        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.viewport {
            self.scroll = self.selected - self.viewport + 1;
        }

        for (offset, t) in self
            .entries
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            if offset == self.selected {
                surface.set_style(Rect::new(area.x, y, area.width, 1), sel_style);
            }
            let note_mark = if self.notes.contains_key(&note_key(t.kind, t.number)) {
                "*"
            } else {
                " "
            };
            let draft = if t.kind == TopicKind::Pr && t.is_draft {
                " (draft)"
            } else {
                ""
            };
            let labels = if t.labels.is_empty() {
                String::new()
            } else {
                format!("  [{}]", t.labels.join(", "))
            };
            let line = format!(
                "{note_mark}{} #{}{draft}  {}{labels}",
                t.kind.tag(),
                t.number,
                t.title
            );
            let style = if offset == self.selected {
                sel_style
            } else {
                text_style
            };
            surface.set_stringn(area.x, y, &line, area.width as usize, style);
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-forge")
    }
}

/// A single topic's posts, opened from the topic list with `Enter`.
///
/// Lists the opening post and each reply comment (`gh api …/issues/<n>/comments`).
/// `D` (press twice to confirm) is `forge-delete-comment`: delete the post the
/// cursor is on via `gh api -X DELETE …/issues/comments/<id>`. The opening post
/// cannot be deleted, only replies — matching forge. `j`/`k` move, `q`/`Esc` back.
pub struct MagitForgeTopic {
    repo_dir: PathBuf,
    topic: ForgeTopic,
    posts: Vec<ForgePost>,
    selected: usize,
    scroll: usize,
    viewport: usize,
    /// Armed by a first `D`; a second `D` confirms the delete.
    pending_delete: bool,
    error: Option<String>,
}

impl MagitForgeTopic {
    fn new(repo_dir: PathBuf, topic: ForgeTopic) -> Self {
        let mut me = MagitForgeTopic {
            repo_dir,
            topic,
            posts: Vec::new(),
            selected: 0,
            scroll: 0,
            viewport: 1,
            pending_delete: false,
            error: None,
        };
        me.refresh();
        me
    }

    /// Re-read the opening post and the reply comments.
    fn refresh(&mut self) {
        let n = self.topic.number.to_string();
        let head_ep = format!("repos/{{owner}}/{{repo}}/issues/{n}");
        let comments_ep = format!("repos/{{owner}}/{{repo}}/issues/{n}/comments");
        let mut posts = Vec::new();
        match gh_output(&self.repo_dir, &["api", &head_ep]) {
            Ok(json) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
                    posts.push(ForgePost {
                        id: None,
                        author: v
                            .get("user")
                            .and_then(|u| u.get("login"))
                            .and_then(|l| l.as_str())
                            .unwrap_or("")
                            .to_string(),
                        body: v
                            .get("body")
                            .and_then(|b| b.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
            Err(e) => {
                self.error = Some(e);
                return;
            }
        }
        match gh_output(&self.repo_dir, &["api", &comments_ep]) {
            Ok(json) => {
                parse_forge_posts(&json, &mut posts);
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
        self.posts = posts;
        if self.selected >= self.posts.len() {
            self.selected = self.posts.len().saturating_sub(1);
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.posts.is_empty() {
            return;
        }
        let max = self.posts.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }

    /// `forge-delete-comment`: delete the post under point. The opening post has
    /// no id and cannot be deleted.
    fn delete_selected(&mut self, cx: &mut Context) {
        let Some(post) = self.posts.get(self.selected) else {
            return;
        };
        let Some(id) = post.id else {
            cx.editor
                .set_status("cannot delete the initial post; only replies");
            return;
        };
        let ep = format!("repos/{{owner}}/{{repo}}/issues/comments/{id}");
        match gh_run(&self.repo_dir, &["api", "-X", "DELETE", &ep]) {
            Ok(()) => {
                cx.editor.set_status("deleted comment");
                self.refresh();
            }
            Err(e) => cx.editor.set_error(format!("gh api delete: {e}")),
        }
    }
}

impl Component for MagitForgeTopic {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };

        // Any key other than a confirming `D` cancels a pending delete.
        if key != key!('D') && self.pending_delete {
            self.pending_delete = false;
        }

        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        match key {
            key!('q') | key!(Esc) | ctrl!('c') => return EventResult::Consumed(Some(close)),
            key!('j') | key!(Down) | ctrl!('n') => self.move_selection(1),
            key!('k') | key!(Up) | ctrl!('p') => self.move_selection(-1),
            key!('g') | key!(Home) => self.refresh(),
            key!('G') | key!(End) => self.selected = self.posts.len().saturating_sub(1),
            key!('D') => {
                if self.posts.is_empty() {
                    // nothing to delete
                } else if self.pending_delete {
                    self.pending_delete = false;
                    self.delete_selected(cx);
                } else {
                    self.pending_delete = true;
                    cx.editor.set_status("press D again to delete this post");
                }
            }
            _ => {}
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let text_style = theme.get("ui.text");
        let sel_style = theme.get("ui.selection");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 3 {
            return;
        }

        let title = format!(
            " {} #{}: {}",
            self.topic.kind.tag(),
            self.topic.number,
            self.topic.title
        );
        surface.set_stringn(area.x, area.y, &title, area.width as usize, header_style);
        let hint = "j/k move  D delete post  q back";
        if (title.len() + hint.len() + 3) < area.width as usize {
            surface.set_stringn(
                area.x + area.width - hint.len() as u16 - 1,
                area.y,
                hint,
                hint.len(),
                info_style,
            );
        }

        let body_y = area.y + 2;
        let body_h = area.height.saturating_sub(2);
        self.viewport = body_h as usize;

        if let Some(err) = &self.error {
            surface.set_stringn(
                area.x,
                body_y,
                &format!("gh: {err}"),
                area.width as usize,
                info_style,
            );
            return;
        }

        if self.posts.is_empty() {
            surface.set_stringn(area.x, body_y, "no posts", area.width as usize, info_style);
            return;
        }

        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.viewport {
            self.scroll = self.selected - self.viewport + 1;
        }

        for (offset, p) in self
            .posts
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            if offset == self.selected {
                surface.set_style(Rect::new(area.x, y, area.width, 1), sel_style);
            }
            // Collapse each post to one row: author plus the first body line.
            let first = p.body.lines().next().unwrap_or("");
            let tag = if p.id.is_none() { "(op)" } else { "    " };
            let line = format!("{tag} @{}: {first}", p.author);
            let style = if offset == self.selected {
                sel_style
            } else {
                text_style
            };
            surface.set_stringn(area.x, y, &line, area.width as usize, style);
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-forge-topic")
    }
}

/// Split a fetched topic body into editor lines: normalise CRLF (GitHub bodies use
/// `\r\n`) and drop the single trailing newline `gh --jq .body` appends. Pure and
/// unit-tested. Never returns an empty vector — an empty body is one blank line.
fn body_to_lines(body: &str) -> Vec<String> {
    let normalised = body.replace("\r\n", "\n");
    let trimmed = normalised.strip_suffix('\n').unwrap_or(&normalised);
    let mut lines: Vec<String> = trimmed.split('\n').map(str::to_string).collect();
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// A multi-line editor over a forge topic's body (`forge-edit-post`, `SPC m e`).
///
/// Opened from the topic list with `e`, pre-filled with the topic's current body
/// (`gh <kind> view <n> --json body`). `Ctrl-c Ctrl-c` (two presses) submits the
/// edited body with `gh <kind> edit <n> --body-file <tempfile>` — matching forge's
/// `forge-post-submit` — and `Ctrl-c Ctrl-k` or `Esc` cancels. The editing keys
/// mirror the commit-message editor: arrows / `C-b`/`C-f`/`C-p`/`C-n` move,
/// `C-a`/`C-e` jump to the line ends.
pub struct MagitForgePostEdit {
    repo_dir: PathBuf,
    topic: ForgeTopic,
    /// Body text, one entry per line (never empty: at least `[""]`).
    lines: Vec<String>,
    /// Cursor line index into `lines`.
    row: usize,
    /// Cursor column as a character index within `lines[row]`.
    col: usize,
    /// Top visible body row.
    scroll: usize,
    /// Body rows visible in the last render.
    viewport: usize,
    /// Set after one `Ctrl-c`; a second `Ctrl-c` submits the edited body.
    pending_confirm: bool,
    /// Set when the body could not be fetched; shown in place of the editor and
    /// submission is refused so a failed fetch never clobbers the real body.
    error: Option<String>,
}

impl MagitForgePostEdit {
    fn new(repo_dir: PathBuf, topic: ForgeTopic) -> Self {
        let number = topic.number.to_string();
        let (lines, error) = match gh_output(
            &repo_dir,
            &[
                topic.kind.subcommand(),
                "view",
                &number,
                "--json",
                "body",
                "--jq",
                ".body",
            ],
        ) {
            Ok(body) => (body_to_lines(&body), None),
            Err(e) => (vec![String::new()], Some(e)),
        };
        let row = lines.len() - 1;
        let col = lines[row].chars().count();
        MagitForgePostEdit {
            repo_dir,
            topic,
            lines,
            row,
            col,
            scroll: 0,
            viewport: 1,
            pending_confirm: false,
            error,
        }
    }

    /// Character length of the current line.
    fn cur_len(&self) -> usize {
        self.lines[self.row].chars().count()
    }

    fn insert_char(&mut self, c: char) {
        let b = char_to_byte(&self.lines[self.row], self.col);
        self.lines[self.row].insert(b, c);
        self.col += 1;
    }

    fn newline(&mut self) {
        let b = char_to_byte(&self.lines[self.row], self.col);
        let tail = self.lines[self.row].split_off(b);
        self.lines.insert(self.row + 1, tail);
        self.row += 1;
        self.col = 0;
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            let start = char_to_byte(&self.lines[self.row], self.col - 1);
            let end = char_to_byte(&self.lines[self.row], self.col);
            self.lines[self.row].replace_range(start..end, "");
            self.col -= 1;
        } else if self.row > 0 {
            let cur = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.cur_len();
            self.lines[self.row].push_str(&cur);
        }
    }

    fn move_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.cur_len();
        }
    }

    fn move_right(&mut self) {
        if self.col < self.cur_len() {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    fn move_up(&mut self) {
        if self.row > 0 {
            self.row -= 1;
            self.col = self.col.min(self.cur_len());
        }
    }

    fn move_down(&mut self) {
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = self.col.min(self.cur_len());
        }
    }

    /// The assembled body with trailing blank lines trimmed.
    fn body(&self) -> String {
        self.lines.join("\n").trim_end().to_string()
    }

    /// Submit the edited body with `gh <kind> edit <n> --body-file <tempfile>`
    /// (`forge-post-submit`). Returns a close callback on success (so the editor
    /// pops), or `None` to stay open (fetch failed / write / gh error).
    fn confirm(&self, cx: &mut Context) -> Option<Callback> {
        if self.error.is_some() {
            cx.editor
                .set_status("cannot submit: the body was not loaded");
            return None;
        }
        let body = self.body();
        let tmp = std::env::temp_dir().join(format!("zmax-forge-post-{}", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, &body) {
            cx.editor
                .set_error(format!("edit post: temp write failed: {e}"));
            return None;
        }
        let sub = self.topic.kind.subcommand();
        let number = self.topic.number.to_string();
        let tmp_arg = tmp.to_string_lossy().into_owned();
        let res = gh_run(
            &self.repo_dir,
            &[sub, "edit", &number, "--body-file", &tmp_arg],
        );
        let _ = std::fs::remove_file(&tmp);
        match res {
            Ok(()) => {
                cx.editor
                    .set_status(format!("updated {sub} #{} body", self.topic.number));
                Some(Box::new(|compositor: &mut Compositor, _cx| {
                    compositor.pop();
                }))
            }
            Err(e) => {
                cx.editor.set_error(format!("gh {sub} edit: {e}"));
                None
            }
        }
    }
}

impl Component for MagitForgePostEdit {
    fn handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        let key = match event {
            Event::Key(key) => *key,
            _ => return EventResult::Ignored(None),
        };

        // `C-c` opens the submit prefix: `C-c C-c` submits (`forge-post-submit`),
        // `C-c C-k` cancels (`forge-post-cancel`). Any other key drops the chord.
        if self.pending_confirm {
            self.pending_confirm = false;
            match key {
                ctrl!('c') => {
                    if let Some(cb) = self.confirm(cx) {
                        return EventResult::Consumed(Some(cb));
                    }
                }
                ctrl!('k') => {
                    return EventResult::Consumed(Some(Box::new(
                        |compositor: &mut Compositor, _cx| {
                            compositor.pop();
                        },
                    )))
                }
                _ => cx.editor.set_status("C-c is not a prefix for that key"),
            }
            return EventResult::Consumed(None);
        }
        if let ctrl!('c') = key {
            self.pending_confirm = true;
            cx.editor.set_status("C-c- (C-c submit · C-k cancel)");
            return EventResult::Consumed(None);
        }

        let close: Callback = Box::new(|compositor: &mut Compositor, _cx| {
            compositor.pop();
        });
        match key {
            key!(Esc) => return EventResult::Consumed(Some(close)),
            key!(Enter) => self.newline(),
            key!(Backspace) => self.backspace(),
            key!(Left) | ctrl!('b') => self.move_left(),
            key!(Right) | ctrl!('f') => self.move_right(),
            key!(Up) | ctrl!('p') => self.move_up(),
            key!(Down) | ctrl!('n') => self.move_down(),
            key!(Home) | ctrl!('a') => self.col = 0,
            key!(End) | ctrl!('e') => self.col = self.cur_len(),
            KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
            } if modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT => {
                self.insert_char(c)
            }
            _ => {}
        }
        EventResult::Consumed(None)
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, ctx: &mut Context) {
        let theme = &ctx.editor.theme;
        let mut bg = theme.get("ui.background");
        if ctx.editor.config().transparent_background {
            bg.bg = None;
        }
        let info_style = theme.get("ui.linenr");
        let header_style = to_bold(theme.get("ui.text.focus"));
        let text_style = theme.get("ui.text");
        let cursor_style = theme.get("ui.cursor");

        surface.clear_with(area, bg);
        if area.width < 8 || area.height < 4 {
            return;
        }

        let title = format!(
            " Edit {} #{} body",
            self.topic.kind.tag(),
            self.topic.number
        );
        surface.set_stringn(area.x, area.y, &title, area.width as usize, header_style);
        let hint = "C-c C-c submit  C-c C-k cancel  Esc cancel";
        if (title.len() + hint.len() + 3) < area.width as usize {
            surface.set_stringn(
                area.x + area.width - hint.len() as u16 - 1,
                area.y,
                hint,
                hint.len(),
                info_style,
            );
        }

        let body_y = area.y + 2;
        let body_h = area.height.saturating_sub(2);

        if let Some(err) = &self.error {
            surface.set_stringn(
                area.x,
                body_y,
                &format!("gh: {err}"),
                area.width as usize,
                info_style,
            );
            return;
        }

        self.viewport = body_h as usize;

        // Keep the cursor row inside the viewport.
        if self.row < self.scroll {
            self.scroll = self.row;
        } else if self.row >= self.scroll + self.viewport {
            self.scroll = self.row - self.viewport + 1;
        }

        for (offset, line) in self
            .lines
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body_h as usize)
        {
            let y = body_y + (offset - self.scroll) as u16;
            surface.set_stringn(area.x, y, line, area.width as usize, text_style);
            if offset == self.row {
                // Draw a block cursor over the character at the cursor column.
                let cx_col = area.x + self.col as u16;
                if cx_col < area.x + area.width {
                    surface.set_style(Rect::new(cx_col, y, 1, 1), cursor_style);
                }
            }
        }
    }

    fn id(&self) -> Option<&'static str> {
        Some("magit-forge-post-edit")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry<'a>(entries: &'a [StatusEntry], section: Section, path: &str) -> &'a StatusEntry {
        entries
            .iter()
            .find(|e| e.section == section && e.path == path)
            .unwrap_or_else(|| panic!("no {section:?} entry for {path}"))
    }

    #[test]
    fn classifies_untracked() {
        let entries = parse_status("?? new.txt\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].section, Section::Untracked);
        assert_eq!(entries[0].path, "new.txt");
    }

    #[test]
    fn ignored_files_are_listed_last_only_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        std::fs::write(dir.path().join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(dir.path().join("build.log"), "").unwrap();

        let mut status = MagitStatus::new(dir.path()).unwrap();
        assert!(status.entries.iter().all(|e| e.section != Section::Ignored));
        status.show_ignored = true;
        status.refresh();
        let last = status.entries.last().unwrap();
        assert_eq!(
            (last.section, last.path.as_str()),
            (Section::Ignored, "build.log")
        );
        assert_eq!(status.entries[0].path, ".gitignore", "untracked first");
    }

    #[test]
    fn status_selects_a_file_and_commit_all_covers_only_tracked_changes() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        git(&["init", "-q"]);
        write("a.rs", "a\n");
        write("b.rs", "b\n");
        git(&["add", "a.rs", "b.rs"]);
        git(&["commit", "-q", "-m", "base"]);
        write("b.rs", "b2\n");
        write("new.rs", "");

        let mut status = MagitStatus::new(dir.path()).unwrap();
        assert!(status.select_file(&dir.path().join("b.rs")));
        let Target::File(i) = status.targets()[status.selected] else {
            panic!("a file row is selected");
        };
        assert_eq!(status.entries[i].path, "b.rs");
        assert!(!status.select_file(&dir.path().join("a.rs")), "unchanged");

        let mut commit = MagitCommit::new(dir.path().to_path_buf(), false, "");
        assert!(commit.commit_files().is_empty(), "nothing staged");
        commit.all = true;
        assert_eq!(commit.commit_files(), ["b.rs"], "untracked files stay out");
        assert!(commit.commit_diff().contains("+b2"));
    }

    #[test]
    fn show_folds_one_file_or_all_of_them() {
        let lines = [
            "commit abc",
            " a | 1 +",
            "diff --git a/a b/a",
            "+x",
            "diff --git a/b b/b",
            "-y",
            "-z",
        ];
        let mut show = MagitShow {
            title: String::new(),
            lines: lines.iter().map(|l| l.to_string()).collect(),
            scroll: 0,
            viewport: 10,
            collapsed: HashSet::new(),
        };
        // From the commit header, the first file folds.
        assert_eq!(show.toggle_file().as_deref(), Some("diff --git a/a b/a"));
        assert_eq!(show.visible(), [0, 1, 2, 4, 5, 6]);
        assert_eq!(show.scroll, 2, "the folded header stays on top");

        // A row inside the second file folds the second file.
        show.scroll = 4;
        assert_eq!(show.toggle_file().as_deref(), Some("diff --git a/b b/b"));
        assert_eq!(show.visible(), [0, 1, 2, 4]);
        show.toggle_file();
        assert_eq!(show.visible(), [0, 1, 2, 4, 5, 6], "unfolded again");

        assert!(show.toggle_all_files(), "one file was open: fold all");
        assert_eq!(show.visible(), [0, 1, 2, 4]);
        assert!(!show.toggle_all_files(), "all folded: unfold all");
        assert_eq!(show.visible().len(), lines.len());
    }

    #[test]
    fn log_preview_follows_the_selected_commit() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        for name in ["first", "second"] {
            std::fs::write(dir.path().join(name), name).unwrap();
            git(&["add", name]);
            git(&["commit", "-q", "-m", name]);
        }
        let mut log = MagitLog::new(dir.path().to_path_buf());
        let previewed = |log: &mut MagitLog| {
            log.load_preview();
            let (sha, lines) = log.preview_lines.clone().unwrap();
            assert_eq!(sha, log.entries[log.selected].sha);
            lines
        };
        assert!(previewed(&mut log).iter().any(|l| l == "+second"));
        log.move_selection(1);
        let older = previewed(&mut log);
        assert!(older.iter().any(|l| l == "+first"));
        assert!(!older.iter().any(|l| l == "+second"));
    }

    #[test]
    fn refresh_lists_new_commits_and_rechecks_cherry_picks() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        let commit = |name: &str| {
            std::fs::write(dir.path().join(name), name).unwrap();
            git(&["add", name]);
            git(&["commit", "-q", "-m", name]);
        };
        git(&["init", "-q", "-b", "main"]);
        commit("base");
        git(&["checkout", "-q", "-b", "side"]);
        commit("fix");
        git(&["checkout", "-q", "main"]);

        let mut log = MagitLog::for_branch(dir.path().to_path_buf(), Some("side".into()));
        log.toggle_unpicked();
        let fix = log.entries[0].sha.clone();
        assert!(log.is_unpicked(&fix));
        log.move_selection(1);
        let base = log.entries[log.selected].sha.clone();

        git(&["cherry-pick", "side"]);
        git(&["checkout", "-q", "side"]);
        commit("more");
        git(&["checkout", "-q", "main"]);
        assert_eq!(log.entries.len(), 2, "nothing changes until refreshed");
        assert_eq!(log.refresh(), "log refreshed: 3 commits");
        assert_eq!(log.entries[log.selected].sha, base, "selection kept");
        assert!(!log.is_unpicked(&fix), "fix is on main now");
        assert!(log.is_unpicked(&log.entries[0].sha), "more is not");
    }

    #[test]
    fn columns_show_author_and_either_date_and_references_move_right() {
        let dir = tempfile::tempdir().unwrap();
        let commit = |subject: &str, author: &str, authored: &str| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["commit", "-q", "--allow-empty", "-m", subject])
                .env("GIT_AUTHOR_NAME", author)
                .env("GIT_AUTHOR_EMAIL", "a@example.com")
                .env("GIT_AUTHOR_DATE", authored)
                .env("GIT_COMMITTER_NAME", "Ann")
                .env("GIT_COMMITTER_EMAIL", "ann@example.com")
                .env("GIT_COMMITTER_DATE", "2021-05-06T07:08:00+0000")
                .status()
                .unwrap()
                .success();
            assert!(ok, "commit {subject}");
        };
        let git = |args: &[&str]| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "-q", "-b", "main"]);
        commit("first", "Ann", "2020-01-02T03:04:00+0000");
        commit("second", "Bob Builder", "2020-02-03T04:05:00+0000");
        git(&["tag", "v1"]);

        let mut log = MagitLog::new(dir.path().to_path_buf());
        let rows = |log: &MagitLog| -> Vec<String> {
            let shas: Vec<String> = log.entries.iter().map(|e| e.sha.clone()).collect();
            log.display_lines()
                .into_iter()
                .zip(&shas)
                .map(|((_, text, _), sha)| text.replacen(sha.as_str(), "SHA", 1))
                .collect()
        };
        assert_eq!(rows(&log)[1], "  SHA first");
        assert_eq!(log.toggle_columns(), "log columns: author and date");
        // Bob was committed by Ann, so he carries the `*`; Ann pads to him.
        assert_eq!(
            rows(&log),
            [
                "  SHA 2020-02-03 04:05 Bob Builder* (HEAD -> main, tag: v1) second",
                "  SHA 2020-01-02 03:04 Ann          first",
            ]
        );
        log.commit_date = true;
        log.refs_left = false;
        assert_eq!(
            rows(&log)[0],
            "  SHA 2021-05-06 07:08 Bob Builder* second (HEAD -> main, tag: v1)"
        );
        // A refresh keeps the columns current.
        commit("third", "Ann", "2020-03-04T05:06:00+0000");
        log.refresh();
        assert_eq!(
            rows(&log)[0],
            "  SHA 2021-05-06 07:08 Ann          third (HEAD -> main)"
        );
        assert_eq!(log.toggle_columns(), "log columns: hash only");
        assert_eq!(rows(&log)[0], "  SHA third (HEAD -> main)");
    }

    #[test]
    fn extract_splits_files_into_a_commit_after_and_keeps_the_tip_tree() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "Ann")
                .env("GIT_AUTHOR_EMAIL", "ann@example.com")
                .env("GIT_AUTHOR_DATE", "2020-01-02T03:04:05+0000")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim_end().to_string()
        };
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        git(&["init", "-q", "-b", "main"]);
        // extract_changes commits as whoever the repository says, so CI
        // machines without a global identity need one here.
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        write("a", "a0\n");
        git(&["add", "a"]);
        git(&["commit", "-q", "-m", "root"]);
        write("a", "a1\n");
        write("b", "new b\n");
        write("c", "new c\n");
        git(&["add", "a", "b", "c"]);
        git(&["commit", "-q", "-m", "big", "-m", "why"]);
        let big = git(&["rev-parse", "--short", "HEAD"]);
        write("c", "c2\n");
        git(&["commit", "-q", "-am", "later"]);
        let tip_tree = git(&["rev-parse", "HEAD^{tree}"]);
        let big_tree = git(&["rev-parse", "HEAD~1^{tree}"]);
        let files = |list: &[&str]| -> Vec<String> { list.iter().map(|s| s.to_string()).collect() };

        // Refusals leave the branch alone.
        let head = git(&["rev-parse", "HEAD"]);
        let all = extract_changes(dir.path(), &big, &files(&["a", "b", "c"]), "x");
        assert!(all.unwrap_err().contains("not none or all"));
        let stray = extract_changes(dir.path(), &big, &files(&["zzz"]), "x");
        assert!(stray.unwrap_err().ends_with("does not change zzz"));
        assert_eq!(git(&["rev-parse", "HEAD"]), head);

        let tip = extract_changes(dir.path(), &big, &files(&["a", "b"]), "a and b").unwrap();
        assert_eq!(git(&["rev-parse", "HEAD"]), tip);
        assert_eq!(
            git(&["log", "--format=%s|%an|%at"]),
            "later|Ann|1577934245\n\
             a and b|Ann|1577934245\n\
             big|Ann|1577934245\n\
             root|Ann|1577934245"
        );
        assert_eq!(git(&["log", "-1", "--format=%B", "HEAD~2"]), "big\n\nwhy");
        // The kept commit has only c's change; a is as the root had it, b
        // is not there yet.
        assert_eq!(git(&["show", "HEAD~2:a"]), "a0");
        assert_eq!(git(&["show", "HEAD~2:c"]), "new c");
        assert_eq!(git(&["ls-tree", "--name-only", "HEAD~2"]), "a\nc");
        // The extracted commit and everything after keep their trees, so the
        // working tree and the index do not move.
        assert_eq!(git(&["rev-parse", "HEAD~1^{tree}"]), big_tree);
        assert_eq!(git(&["rev-parse", "HEAD^{tree}"]), tip_tree);
        assert_eq!(git(&["status", "--porcelain"]), "");
        assert!(!dir.path().join(".git/zmax-extract-index").exists());
    }

    #[test]
    fn apply_and_revert_selected_changes_touch_only_the_working_tree() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim_end().to_string()
        };
        let path = |name: &str| dir.path().join(name);
        let write = |name: &str, text: &str| std::fs::write(path(name), text).unwrap();
        let read = |name: &str| std::fs::read_to_string(path(name)).unwrap();
        let files = |list: &[&str]| -> Vec<String> { list.iter().map(|s| s.to_string()).collect() };
        git(&["init", "-q", "-b", "main"]);
        write("a", "a\n");
        write("b", "b\n");
        git(&["add", "a", "b"]);
        git(&["commit", "-q", "-m", "root"]);
        git(&["checkout", "-q", "-b", "side"]);
        write("a", "a2\n");
        write("b", "b2\n");
        write("c", "c\n");
        git(&["add", "a", "b", "c"]);
        git(&["commit", "-q", "-m", "two"]);
        let two = git(&["rev-parse", "--short", "HEAD"]);

        // Revert a and c of the commit on the branch that has it: b keeps its
        // change and nothing is committed or staged.
        apply_commit_changes(dir.path(), &two, &files(&["a", "c"]), true).unwrap();
        assert_eq!((read("a"), read("b")), ("a\n".into(), "b2\n".into()));
        assert!(!path("c").exists());
        assert_eq!(git(&["status", "--porcelain"]), " M a\n D c");
        assert_eq!(git(&["rev-parse", "--short", "HEAD"]), two);
        git(&["checkout", "-q", "--", "."]);

        // Apply them on a branch without the commit.
        git(&["checkout", "-q", "main"]);
        let head = git(&["rev-parse", "HEAD"]);
        apply_commit_changes(dir.path(), &two, &files(&["a", "c"]), false).unwrap();
        assert_eq!(
            (read("a"), read("b"), read("c")),
            ("a2\n".into(), "b\n".into(), "c\n".into())
        );
        assert_eq!(git(&["status", "--porcelain"]), " M a\n?? c");
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
        std::fs::remove_file(path("c")).unwrap();
        git(&["checkout", "-q", "--", "."]);

        // A patch that does not apply changes nothing.
        write("a", "edited\n");
        let err = apply_commit_changes(dir.path(), &two, &files(&["a", "c"]), false).unwrap_err();
        assert!(err.contains("does not apply"), "{err}");
        assert_eq!(read("a"), "edited\n");
        assert!(!path("c").exists());
        let stray = apply_commit_changes(dir.path(), &two, &files(&["zzz"]), false);
        assert!(stray.unwrap_err().ends_with("does not change zzz"));
        assert!(apply_commit_changes(dir.path(), &two, &[], false).is_err());
        assert!(!dir.path().join(".git/zmax-apply.patch").exists());
    }

    #[test]
    fn drop_takes_file_changes_out_and_replays_later_commits_by_merge() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "Ann")
                .env("GIT_AUTHOR_EMAIL", "ann@example.com")
                .env("GIT_AUTHOR_DATE", "2020-01-02T03:04:05+0000")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim_end().to_string()
        };
        let path = |name: &str| dir.path().join(name);
        let write = |name: &str, text: &str| std::fs::write(path(name), text).unwrap();
        let read = |name: &str| std::fs::read_to_string(path(name)).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        write("a", "top\n2\n3\n4\nbot\n");
        write("c", "c0\n");
        write("u", "u0\n");
        git(&["add", "a", "c", "u"]);
        git(&["commit", "-q", "-m", "root"]);
        write("a", "TOP\n2\n3\n4\nbot\n");
        write("b", "new b\n");
        write("c", "c1\n");
        git(&["add", "a", "b", "c"]);
        git(&["commit", "-q", "-m", "big", "-m", "why"]);
        let big = git(&["rev-parse", "--short", "HEAD"]);
        write("a", "TOP\n2\n3\n4\nBOT\n");
        write("c", "c2\n");
        git(&["commit", "-q", "-am", "later"]);
        let files = |list: &[&str]| -> Vec<String> { list.iter().map(|s| s.to_string()).collect() };

        // Refusals leave the branch, the index and the working tree alone.
        let head = git(&["rev-parse", "HEAD"]);
        let all = drop_changes(dir.path(), &big, &files(&["a", "b", "c"]));
        assert!(all.unwrap_err().contains("not none or all"));
        // "later" changed c on top of big's c1: without it, it conflicts.
        let conflict = drop_changes(dir.path(), &big, &files(&["c"])).unwrap_err();
        assert!(
            conflict.contains("conflicts once the changes are dropped"),
            "{conflict}"
        );
        assert!(conflict.contains("CONFLICT"), "{conflict}");
        // A local edit to a path the drop changes stops it.
        write("a", "edited\n");
        assert!(drop_changes(dir.path(), &big, &files(&["a", "b"])).is_err());
        assert_eq!(read("a"), "edited\n");
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
        git(&["checkout", "--", "a"]);

        // A local edit elsewhere survives the drop.
        write("u", "local\n");
        let tip = drop_changes(dir.path(), &big, &files(&["a", "b"])).unwrap();
        assert_eq!(git(&["rev-parse", "HEAD"]), tip);
        assert_eq!(git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(
            git(&["log", "--format=%s|%an|%at"]),
            "later|Ann|1577934245\n\
             big|Ann|1577934245\n\
             root|Ann|1577934245"
        );
        assert_eq!(git(&["log", "-1", "--format=%B", "HEAD~1"]), "big\n\nwhy");
        // big keeps only its change to c.
        assert_eq!(git(&["diff", "--name-only", "HEAD~2", "HEAD~1"]), "c");
        // later's own change to a's last line is merged in, big's dropped
        // change to its first line is not.
        assert_eq!(git(&["show", "HEAD:a"]), "top\n2\n3\n4\nBOT");
        assert_eq!(git(&["show", "HEAD:c"]), "c2");
        assert_eq!(git(&["ls-tree", "--name-only", "HEAD"]), "a\nc\nu");
        // The index and the working tree follow the new tip.
        assert_eq!(read("a"), "top\n2\n3\n4\nBOT\n");
        assert!(!path("b").exists());
        assert_eq!(read("u"), "local\n");
        assert_eq!(git(&["status", "--porcelain"]), " M u");
        assert!(!dir.path().join(".git/zmax-extract-index").exists());
    }

    #[test]
    fn add_to_remote_branch_cherry_picks_onto_the_fetched_tip_only() {
        let dir = tempfile::tempdir().unwrap();
        let (remote, work) = (dir.path().join("remote.git"), dir.path().join("work"));
        let git = |cwd: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .env("GIT_AUTHOR_NAME", "Ann")
                .env("GIT_AUTHOR_EMAIL", "ann@example.com")
                .env("GIT_AUTHOR_DATE", "2020-01-02T03:04:05+0000")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim_end().to_string()
        };
        let write = |name: &str, text: &str| std::fs::write(work.join(name), text).unwrap();
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", "remote.git"],
        );
        git(dir.path(), &["init", "-q", "-b", "main", "work"]);
        git(&work, &["config", "user.name", "t"]);
        git(&work, &["config", "user.email", "t@example.com"]);
        git(
            &work,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        write("f", "1\n2\n3\n");
        git(&work, &["add", "f"]);
        git(&work, &["commit", "-q", "-m", "base"]);
        git(&work, &["checkout", "-q", "-b", "topic"]);
        write("f", "B\n2\n3\n");
        git(&work, &["commit", "-q", "-am", "topic work"]);
        let topic_commit = git(&work, &["rev-parse", "--short", "HEAD"]);
        git(&work, &["push", "-q", "origin", "topic"]);
        git(&work, &["checkout", "-q", "main"]);
        write("f", "1\n2\nfix\n");
        git(&work, &["commit", "-q", "-am", "fix three"]);
        let fix = git(&work, &["rev-parse", "--short", "HEAD"]);
        write("f", "A\n2\nfix\n");
        git(&work, &["commit", "-q", "-am", "clash"]);
        let clash = git(&work, &["rev-parse", "--short", "HEAD"]);
        // Someone else moves topic on; only a fetch sees it.
        let other = dir.path().join("other");
        let url = remote.to_str().unwrap();
        git(dir.path(), &["clone", "-q", "-b", "topic", url, "other"]);
        std::fs::write(other.join("r"), "theirs\n").unwrap();
        git(&other, &["add", "r"]);
        git(&other, &["commit", "-q", "-m", "remote side"]);
        git(&other, &["push", "-q", "origin", "topic"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        let topic_tip = git(&remote, &["rev-parse", "topic"]);

        let (remote_name, branch, new) =
            add_commit_to_remote_branch(&work, &fix, "origin/topic").unwrap();
        assert_eq!((remote_name.as_str(), branch.as_str()), ("origin", "topic"));
        assert_eq!(git(&work, &["rev-parse", &format!("{new}^")]), topic_tip);
        assert_eq!(git(&work, &["show", &format!("{new}:f")]), "B\n2\nfix");
        assert_eq!(git(&work, &["show", &format!("{new}:r")]), "theirs");
        assert_eq!(
            git(&work, &["log", "-1", "--format=%s|%an|%at", &new]),
            "fix three|Ann|1577934245"
        );
        // Nothing moved: not the branch, the remote, the index or the files.
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&remote, &["rev-parse", "topic"]), topic_tip);
        assert_eq!(git(&work, &["status", "--porcelain"]), "");
        // The push the confirmation runs is a fast-forward of the branch.
        git(
            &work,
            &["push", "-q", "origin", &format!("{new}:refs/heads/topic")],
        );
        assert_eq!(git(&remote, &["rev-parse", "topic"]), new);

        let conflict = add_commit_to_remote_branch(&work, &clash, "origin/topic").unwrap_err();
        assert!(conflict.contains("CONFLICT (content)"), "{conflict}");
        let again = add_commit_to_remote_branch(&work, &topic_commit, "origin/topic");
        assert!(again
            .unwrap_err()
            .ends_with(&format!("already has the changes of {topic_commit}")));
        let stray = add_commit_to_remote_branch(&work, &fix, "upstream/topic");
        assert_eq!(
            stray.unwrap_err(),
            "upstream/topic is not a branch of a remote"
        );
    }

    #[test]
    fn details_pane_shows_message_hash_author_signature_root_and_branches() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args([
                    "-c",
                    "user.name=Jane Doe",
                    "-c",
                    "user.email=jane@example.com",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "first",
            "-m",
            "why it was done",
        ]);
        git(&["branch", "keep"]);
        git(&["commit", "-q", "--allow-empty", "-m", "second"]);
        let first = git(&["rev-parse", "HEAD~1"]);

        let mut log = MagitLog::new(dir.path().to_path_buf());
        log.move_selection(1);
        log.load_details();
        let (sha, lines) = log.details_lines.clone().unwrap();
        assert!(first.starts_with(&sha));
        let root = format!("Root: {}", dir.path().display());
        assert_eq!(lines[..2], ["first", ""]);
        assert_eq!(lines[2], "why it was done");
        let tail = &lines[lines.len() - 5..];
        assert_eq!(tail[0], first);
        assert!(tail[1].starts_with("Jane Doe <jane@example.com> on "));
        assert_eq!(tail[2], "Signature: none");
        assert_eq!(tail[3], root);
        assert_eq!(tail[4], "In 2 branches: keep, main");

        // Moving on fetches the newer commit's, which only main contains.
        log.move_selection(-1);
        log.load_details();
        let lines = &log.details_lines.as_ref().unwrap().1;
        assert_eq!(lines.last().unwrap(), "In 1 branch: main");
    }

    #[test]
    fn branch_log_and_stash_preview() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        git(&["init", "-q", "-b", "main"]);
        write("f", "1\n");
        git(&["add", "f"]);
        git(&["commit", "-q", "-m", "base"]);
        git(&["checkout", "-q", "-b", "side"]);
        git(&["commit", "-q", "--allow-empty", "-m", "side only"]);
        git(&["checkout", "-q", "main"]);

        let side = MagitLog::for_branch(dir.path().to_path_buf(), Some("side".into()));
        assert_eq!(side.entries.len(), 2);
        assert!(side.entries[0].summary.ends_with("side only"));
        assert_eq!(MagitLog::new(dir.path().to_path_buf()).entries.len(), 1);
        assert!(
            MagitLog::open_at(dir.path().to_path_buf(), "side").is_err(),
            "side's head is not in main's history"
        );

        write("f", "2\n");
        git(&["stash", "push", "-q", "-m", "two"]);
        write("f", "3\n");
        git(&["stash", "push", "-q", "-m", "three"]);
        let mut stash = MagitStash::new(dir.path().to_path_buf());
        let previewed = |stash: &mut MagitStash, added: &str| {
            stash.load_preview();
            let (_, lines) = stash.preview_lines.as_ref().unwrap();
            assert!(lines.iter().any(|l| l == added), "{lines:?}");
        };
        previewed(&mut stash, "+3");
        stash.move_selection(1);
        previewed(&mut stash, "+2");
    }

    #[test]
    fn log_marks_commits_not_cherry_picked_to_head() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        let commit = |name: &str| {
            std::fs::write(dir.path().join(name), name).unwrap();
            git(&["add", name]);
            git(&["commit", "-q", "-m", name]);
        };
        git(&["init", "-q", "-b", "main"]);
        commit("base");
        git(&["checkout", "-q", "-b", "side"]);
        commit("picked");
        commit("left");
        git(&["checkout", "-q", "main"]);
        git(&["cherry-pick", "side~1"]);

        let mut log = MagitLog::for_branch(dir.path().to_path_buf(), Some("side".into()));
        assert_eq!(
            log.toggle_unpicked(),
            "1 listed commits not cherry-picked to HEAD"
        );
        let marked: Vec<String> = log
            .display_lines()
            .into_iter()
            .filter(|(_, text, _)| text.starts_with("+ "))
            .map(|(_, text, _)| text)
            .collect();
        assert_eq!(marked.len(), 1, "{marked:?}");
        assert!(marked[0].ends_with(" left"), "{marked:?}");
        log.toggle_unpicked();
        assert!(log
            .display_lines()
            .iter()
            .all(|(_, t, _)| t.starts_with("  ")));
    }

    #[test]
    fn branches_group_under_their_directories() {
        let entry = |name: &str, current| BranchEntry {
            name: name.into(),
            current,
        };
        let mut menu = MagitBranch {
            repo_dir: PathBuf::new(),
            entries: vec![
                entry("feature/a/x", false),
                entry("feature/a/y", true),
                entry("feature/b", false),
                entry("main", false),
            ],
            selected: 0,
            scroll: 0,
            viewport: 1,
            creating: None,
            group_dirs: false,
        };
        assert_eq!(menu.rows()[1], (Some(1), "* feature/a/y".to_string()));
        menu.group_dirs = true;
        let rows = menu.rows();
        let text: Vec<&str> = rows.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(
            text,
            [
                "  feature/",
                "    a/",
                "      x",
                "*     y",
                "    b",
                "  main"
            ]
        );
        let idx: Vec<Option<usize>> = rows.iter().map(|(i, _)| *i).collect();
        assert_eq!(idx, [None, None, Some(0), Some(1), Some(2), Some(3)]);
    }

    #[test]
    fn staged_only() {
        let entries = parse_status("M  staged.rs\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].section, Section::Staged);
        assert_eq!(entries[0].path, "staged.rs");
        assert_eq!(entries[0].x, 'M');
        assert_eq!(entries[0].y, ' ');
    }

    #[test]
    fn unstaged_only() {
        let entries = parse_status(" M work.rs\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].section, Section::Unstaged);
        assert_eq!(entries[0].path, "work.rs");
    }

    #[test]
    fn both_staged_and_unstaged() {
        // `MM` ⇒ a staged modification plus a further unstaged modification.
        let entries = parse_status("MM both.rs\n");
        assert_eq!(entries.len(), 2);
        entry(&entries, Section::Staged, "both.rs");
        entry(&entries, Section::Unstaged, "both.rs");
    }

    #[test]
    fn added_then_modified() {
        let entries = parse_status("AM added.rs\n");
        assert_eq!(entries.len(), 2);
        let staged = entry(&entries, Section::Staged, "added.rs");
        assert_eq!(staged.x, 'A');
        entry(&entries, Section::Unstaged, "added.rs");
    }

    #[test]
    fn conflict_states() {
        for code in ["UU", "AA", "DD", "AU", "UA", "DU", "UD"] {
            let entries = parse_status(&format!("{code} conflict.rs\n"));
            assert_eq!(entries.len(), 1, "{code} should be a single conflict entry");
            assert_eq!(entries[0].section, Section::Conflict, "{code}");
            assert_eq!(entries[0].path, "conflict.rs");
        }
    }

    #[test]
    fn rename_uses_new_path() {
        let entries = parse_status("R  old.rs -> new.rs\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].section, Section::Staged);
        assert_eq!(entries[0].path, "new.rs");
    }

    #[test]
    fn mixed_output_all_sections() {
        let porcelain = "\
?? untracked.txt
 M unstaged.rs
M  staged.rs
UU conflict.rs
MM both.rs
";
        let entries = parse_status(porcelain);
        // untracked + unstaged + staged + conflict + (staged & unstaged for MM)
        assert_eq!(entries.len(), 6);
        entry(&entries, Section::Untracked, "untracked.txt");
        entry(&entries, Section::Unstaged, "unstaged.rs");
        entry(&entries, Section::Staged, "staged.rs");
        entry(&entries, Section::Conflict, "conflict.rs");
        entry(&entries, Section::Staged, "both.rs");
        entry(&entries, Section::Unstaged, "both.rs");
    }

    #[test]
    fn ignores_blank_and_short_lines() {
        let entries = parse_status("\n\nM  ok.rs\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "ok.rs");
    }

    #[test]
    fn parse_log_splits_sha_and_summary() {
        let out = "abc1234 feat: do a thing\ndef5678 fix: another\n";
        let log = parse_log(out);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].sha, "abc1234");
        assert_eq!(log[0].summary, "feat: do a thing");
        assert_eq!(log[1].sha, "def5678");
        assert_eq!(log[1].summary, "fix: another");
    }

    #[test]
    fn strip_decoration_drops_only_a_leading_ref_list() {
        assert_eq!(
            strip_decoration("(HEAD -> main, origin/main) fix the thing"),
            "fix the thing"
        );
        // No decoration, and a subject that merely starts with a paren.
        assert_eq!(strip_decoration("fix the thing"), "fix the thing");
        assert_eq!(strip_decoration("(unclosed subject"), "(unclosed subject");
    }

    #[test]
    fn shape_decoration_drops_tags_and_keeps_the_first_ref() {
        let s = "(HEAD -> main, tag: v1, origin/main) release";
        assert_eq!(shape_decoration(s, true, false, true), s);
        assert_eq!(
            shape_decoration(s, false, false, true),
            "(HEAD -> main, origin/main) release"
        );
        assert_eq!(
            shape_decoration(s, true, true, true),
            "(HEAD -> main) release"
        );
        assert_eq!(
            shape_decoration("(tag: v1) release", false, false, true),
            "release"
        );
        assert_eq!(
            shape_decoration("plain subject", false, true, true),
            "plain subject"
        );
        assert_eq!(
            shape_decoration("(unclosed", false, true, true),
            "(unclosed"
        );
    }

    #[test]
    fn parse_parents_reads_every_parent_of_a_merge() {
        let parents = parse_parents("c3 b2 a1\nb2 a1\na1 \n");
        assert_eq!(parents["c3"], ["b2", "a1"]);
        assert_eq!(parents["b2"], ["a1"]);
        assert!(parents["a1"].is_empty());
    }

    #[test]
    fn log_selects_the_commit_a_ref_names() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&["tag", "v1"]);
        git(&["commit", "-q", "--allow-empty", "-m", "second"]);

        let mut log = MagitLog::new(dir.path().to_path_buf());
        assert_eq!(2, log.entries.len());
        assert!(log.select_ref("v1").is_ok());
        assert_eq!(1, log.selected, "the tagged commit is the older one");
        assert!(log.select_ref("HEAD").is_ok());
        assert_eq!(0, log.selected);
        assert!(log.select_ref("no-such-ref").is_err());
        assert_eq!(0, log.selected, "a bad ref leaves the selection");
        assert_eq!(
            1,
            MagitLog::open_at(dir.path().to_path_buf(), "v1")
                .unwrap()
                .selected
        );
    }

    #[test]
    fn log_filters_messages_by_case_and_regex() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "Fix parser"]);
        git(&["commit", "-q", "--allow-empty", "-m", "fix a.b lexer"]);
        git(&["commit", "-q", "--allow-empty", "-m", "docs"]);

        let mut log = MagitLog::new(dir.path().to_path_buf());
        assert_eq!(3, log.entries.len());
        log.selected = 1;
        let selected = log.entries[1].sha.clone();

        log.filter = "fix".into();
        log.reload();
        assert_eq!(2, log.entries.len(), "any case by default");
        assert_eq!(selected, log.entries[log.selected].sha, "selection kept");

        log.match_case = true;
        log.reload();
        assert_eq!(1, log.entries.len());
        assert!(log.entries[0].summary.ends_with("fix a.b lexer"));

        // `.` is literal as plain text and any character as a regex.
        log.match_case = false;
        log.filter = "a.b".into();
        log.reload();
        assert_eq!(1, log.entries.len());
        log.filter = "fix.p".into();
        log.reload();
        assert!(log.entries.is_empty());
        log.regex = true;
        log.reload();
        assert_eq!(1, log.entries.len());
        assert!(log.entries[0].summary.ends_with("Fix parser"));

        log.filter.clear();
        log.reload();
        assert_eq!(3, log.entries.len());
    }

    #[test]
    fn log_paths_filter_lists_commits_and_can_narrow_their_changes() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        let commit = |files: &[&str], message: &str| {
            for name in files {
                std::fs::write(dir.path().join(name), message).unwrap();
            }
            git(&[&["add"][..], files].concat());
            git(&["commit", "-q", "-m", message]);
        };
        git(&["init", "-q"]);
        commit(&["a.txt", "b.txt"], "both");
        commit(&["b.txt"], "b only");
        commit(&["c.txt"], "c only");

        let mut log = MagitLog::new(dir.path().to_path_buf());
        assert_eq!(3, log.entries.len());
        log.paths = vec!["a.txt".into(), "c.txt".into()];
        log.reload();
        let subjects: Vec<_> = log.entries.iter().map(|e| e.summary.as_str()).collect();
        assert!(
            subjects.len() == 2 && subjects[0].ends_with("c only") && subjects[1].ends_with("both"),
            "{subjects:?}"
        );

        let both = log.entries[1].sha.clone();
        log.selected = 1;
        let lists = |lines: &[String], name: &str| lines.iter().any(|l| l.contains(name));
        assert!(lists(
            &show_lines(&log.repo_dir, &both, false, log.diff_paths()),
            "b.txt"
        ));
        assert!(
            log.affected_files(&both).contains("b.txt"),
            "whole commit by default"
        );

        log.only_affected = true;
        let diff = show_lines(&log.repo_dir, &both, false, log.diff_paths());
        assert!(lists(&diff, "a.txt") && !lists(&diff, "b.txt"), "{diff:?}");
        let files = log.affected_files(&both);
        assert!(
            files.contains("a.txt") && !files.contains("b.txt"),
            "{files}"
        );

        log.paths.clear();
        log.reload();
        assert_eq!(3, log.entries.len());
        assert!(
            log.affected_files(&both).contains("b.txt"),
            "no filter, nothing left out"
        );
    }

    #[test]
    fn show_lists_a_merge_against_each_parent() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        let write = |name: &str| std::fs::write(dir.path().join(name), name).unwrap();
        git(&["init", "-q", "-b", "main"]);
        write("base");
        git(&["add", "base"]);
        git(&["commit", "-q", "-m", "base"]);
        git(&["checkout", "-q", "-b", "side"]);
        write("side_file");
        git(&["add", "side_file"]);
        git(&["commit", "-q", "-m", "side"]);
        git(&["checkout", "-q", "main"]);
        write("main_file");
        git(&["add", "main_file"]);
        git(&["commit", "-q", "-m", "main"]);
        git(&["merge", "-q", "--no-edit", "side"]);

        let lists = |show: &MagitShow, name: &str| show.lines.iter().any(|l| l.contains(name));
        let per_parent = MagitShow::new(dir.path().to_path_buf(), "HEAD", true, &[]);
        assert!(
            lists(&per_parent, "side_file"),
            "the change from main's side"
        );
        assert!(
            lists(&per_parent, "main_file"),
            "the change from side's side"
        );
    }

    #[test]
    fn log_walks_to_parent_and_child_rows() {
        let mut log = MagitLog {
            repo_dir: PathBuf::new(),
            entries: parse_log("c3 third\nb2 second\na1 first\n"),
            selected: 0,
            scroll: 0,
            viewport: 1,
            expanded: Vec::new(),
            bodies: Default::default(),
            parents: parse_parents("c3 b2\nb2 a1\na1 \n"),
            show_tags: true,
            compact_refs: false,
            refs_left: true,
            columns: None,
            commit_date: false,
            filter: String::new(),
            match_case: false,
            regex: false,
            paths: Vec::new(),
            only_affected: false,
            per_parent: false,
            branch: None,
            preview: false,
            preview_right: false,
            preview_lines: None,
            details: false,
            details_lines: None,
            unpicked: None,
        };
        assert_eq!(log.go_to_parent(), "parent of c3");
        assert_eq!(log.selected, 1);
        log.go_to_parent();
        assert_eq!(log.selected, 2);
        assert_eq!(log.go_to_parent(), "a1 has no parent");
        assert_eq!(log.go_to_child(), "child of a1");
        assert_eq!(log.selected, 1);
        log.go_to_child();
        assert_eq!(log.go_to_child(), "c3 has no listed child");
    }

    #[test]
    fn parse_log_keeps_decorations_in_summary() {
        let out = "deadbee (HEAD -> main, origin/main) release: v1\n";
        let log = parse_log(out);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].sha, "deadbee");
        assert_eq!(log[0].summary, "(HEAD -> main, origin/main) release: v1");
    }

    #[test]
    fn parse_log_handles_sha_only_and_blanks() {
        let log = parse_log("\nabc1234\n\n");
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].sha, "abc1234");
        assert_eq!(log[0].summary, "");
    }

    #[test]
    fn parse_log_empty() {
        assert!(parse_log("").is_empty());
    }

    #[test]
    fn ahead_behind_tab_separated() {
        // `--left-right --count @{u}...HEAD` prints "<behind>\t<ahead>".
        assert_eq!(parse_ahead_behind("3\t5\n"), Some((3, 5)));
        assert_eq!(parse_ahead_behind("0 0"), Some((0, 0)));
    }

    #[test]
    fn ahead_behind_rejects_garbage() {
        assert_eq!(parse_ahead_behind(""), None);
        assert_eq!(parse_ahead_behind("nope"), None);
        assert_eq!(parse_ahead_behind("1"), None);
    }

    const TWO_HUNK_DIFF: &str = "\
diff --git a/foo.rs b/foo.rs
index 1111111..2222222 100644
--- a/foo.rs
+++ b/foo.rs
@@ -1,3 +1,3 @@
 fn a() {}
-old line
+new line
 fn b() {}
@@ -10,2 +10,3 @@
 tail
+added
 end
";

    #[test]
    fn parse_diff_hunks_splits_header_and_hunks() {
        let (header, hunks) = parse_diff_hunks(TWO_HUNK_DIFF);
        // Four header lines precede the first @@.
        assert_eq!(header.len(), 4);
        assert_eq!(header[0], "diff --git a/foo.rs b/foo.rs");
        assert_eq!(header[3], "+++ b/foo.rs");
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].header, "@@ -1,3 +1,3 @@");
        // body: context, -, +, context.
        assert_eq!(
            hunks[0].body,
            vec![" fn a() {}", "-old line", "+new line", " fn b() {}"]
        );
        assert_eq!(hunks[1].header, "@@ -10,2 +10,3 @@");
        assert_eq!(hunks[1].body, vec![" tail", "+added", " end"]);
    }

    #[test]
    fn parse_diff_hunks_empty_and_no_hunks() {
        let (header, hunks) = parse_diff_hunks("");
        assert!(header.is_empty());
        assert!(hunks.is_empty());

        // A header with no @@ (e.g. a pure mode/rename change) yields no hunks.
        let only_header = "diff --git a/x b/x\nold mode 100644\nnew mode 100755\n";
        let (header, hunks) = parse_diff_hunks(only_header);
        assert_eq!(header.len(), 3);
        assert!(hunks.is_empty());
    }

    #[test]
    fn hunk_patch_reassembles_appliable_shape() {
        let (header, hunks) = parse_diff_hunks(TWO_HUNK_DIFF);
        let patch = hunk_patch(&header, &hunks[0]);
        // The patch is the header + just the first hunk, newline-terminated.
        let expected = "\
diff --git a/foo.rs b/foo.rs
index 1111111..2222222 100644
--- a/foo.rs
+++ b/foo.rs
@@ -1,3 +1,3 @@
 fn a() {}
-old line
+new line
 fn b() {}
";
        assert_eq!(patch, expected);
        assert!(patch.ends_with('\n'));
        // Round-trips: re-parsing the single-hunk patch gives one hunk.
        let (h2, hunks2) = parse_diff_hunks(&patch);
        assert_eq!(h2, header);
        assert_eq!(hunks2.len(), 1);
        assert_eq!(hunks2[0], hunks[0]);
    }

    #[test]
    fn parse_branches_marks_current_and_splits() {
        let out = "* main\n  feature/x\n  release\n";
        let branches = parse_branches(out);
        assert_eq!(branches.len(), 3);
        assert_eq!(branches[0].name, "main");
        assert!(branches[0].current);
        assert_eq!(branches[1].name, "feature/x");
        assert!(!branches[1].current);
        assert_eq!(branches[2].name, "release");
    }

    #[test]
    fn parse_branches_skips_detached_and_blanks() {
        let out = "* (HEAD detached at abc1234)\n  main\n\n";
        let branches = parse_branches(out);
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].name, "main");
        assert!(!branches[0].current);
    }

    #[test]
    fn parse_stash_splits_ref_and_summary() {
        let out = "\
stash@{0}: WIP on main: 1234567 fix things
stash@{1}: On feature: experiment
";
        let stashes = parse_stash(out);
        assert_eq!(stashes.len(), 2);
        assert_eq!(stashes[0].reff, "stash@{0}");
        assert_eq!(stashes[0].summary, "WIP on main: 1234567 fix things");
        assert_eq!(stashes[1].reff, "stash@{1}");
        assert_eq!(stashes[1].summary, "On feature: experiment");
    }

    #[test]
    fn parse_stash_empty() {
        assert!(parse_stash("").is_empty());
        assert!(parse_stash("\n\n").is_empty());
    }

    #[test]
    fn rebase_action_verbs() {
        assert_eq!(RebaseAction::Pick.verb(), "pick");
        assert_eq!(RebaseAction::Reword.verb(), "reword");
        assert_eq!(RebaseAction::Edit.verb(), "edit");
        assert_eq!(RebaseAction::Squash.verb(), "squash");
        assert_eq!(RebaseAction::Fixup.verb(), "fixup");
        assert_eq!(RebaseAction::Drop.verb(), "drop");
    }

    #[test]
    fn parse_rebase_todo_defaults_to_pick_in_order() {
        // `git log --reverse --format=%h %s <base>..HEAD` — oldest first.
        let out = "aaa1111 first commit\nbbb2222 second commit\nccc3333 third\n";
        let rows = parse_rebase_todo(out);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| r.action == RebaseAction::Pick));
        assert_eq!(rows[0].sha, "aaa1111");
        assert_eq!(rows[0].subject, "first commit");
        assert_eq!(rows[1].sha, "bbb2222");
        assert_eq!(rows[1].subject, "second commit");
        assert_eq!(rows[2].sha, "ccc3333");
        assert_eq!(rows[2].subject, "third");
    }

    #[test]
    fn parse_rebase_todo_handles_empty_subject_and_blanks() {
        let rows = parse_rebase_todo("\nabc1234\n\n");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sha, "abc1234");
        assert_eq!(rows[0].subject, "");
        assert!(parse_rebase_todo("").is_empty());
    }

    #[test]
    fn render_todo_emits_verb_sha_subject_in_order() {
        let rows = vec![
            RebaseRow {
                action: RebaseAction::Pick,
                sha: "aaa1111".into(),
                subject: "first".into(),
                message: None,
            },
            RebaseRow {
                action: RebaseAction::Squash,
                sha: "bbb2222".into(),
                subject: "second".into(),
                message: None,
            },
            RebaseRow {
                action: RebaseAction::Fixup,
                sha: "ccc3333".into(),
                subject: "third".into(),
                message: None,
            },
            RebaseRow {
                action: RebaseAction::Drop,
                sha: "ddd4444".into(),
                subject: "fourth".into(),
                message: None,
            },
        ];
        let todo = render_todo(&rows);
        assert_eq!(
            todo,
            "pick aaa1111 first\nsquash bbb2222 second\nfixup ccc3333 third\ndrop ddd4444 fourth\n"
        );
    }

    #[test]
    fn render_todo_keeps_dropped_rows() {
        // A dropped row still emits a `drop …` line (git removes it on apply).
        let rows = vec![RebaseRow {
            action: RebaseAction::Drop,
            sha: "deadbee".into(),
            subject: "obsolete change".into(),
            message: None,
        }];
        assert_eq!(render_todo(&rows), "drop deadbee obsolete change\n");
    }

    #[test]
    fn render_todo_roundtrips_through_parse() {
        // Parsing a `%h %s` log then rendering prepends the default `pick` verb.
        let out = "aaa1111 a\nbbb2222 b\n";
        assert_eq!(
            render_todo(&parse_rebase_todo(out)),
            "pick aaa1111 a\npick bbb2222 b\n"
        );
    }

    #[test]
    fn render_todo_empty() {
        assert_eq!(render_todo(&[]), "");
    }

    #[test]
    fn reword_and_edit_rewrite_the_message_and_stop_for_amending() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "Ann")
                .env("GIT_AUTHOR_EMAIL", "ann@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .env("GIT_EDITOR", "true")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim_end().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        for (i, subject) in ["root", "one", "two", "three"].iter().enumerate() {
            std::fs::write(dir.path().join("f"), "x\n".repeat(i + 1)).unwrap();
            git(&["add", "f"]);
            git(&["commit", "-q", "-m", subject, "-m", "body"]);
        }
        let base = git(&["rev-parse", "HEAD~3"]);
        let log = git(&[
            "log",
            "--reverse",
            "--format=%h %s",
            &format!("{base}..HEAD"),
        ]);
        let mut rows = parse_rebase_todo(&log);
        // Quotes, a backslash and a blank line must reach the commit intact.
        rows[0].action = RebaseAction::Reword;
        rows[0].message = Some("it's \"new\" C:\\new %s\n\nbody".into());
        rows[1].action = RebaseAction::Edit;

        let out = rebase_with_todo(dir.path(), &base, &render_todo(&rows)).unwrap();
        assert!(out.status.success(), "{out:?}");
        // Stopped at the edited commit, the reword already applied below it.
        assert!(detect_rebase(dir.path()).is_some());
        assert_eq!(git(&["log", "-1", "--format=%s"]), "two");
        assert_eq!(
            git(&["log", "-1", "--format=%B", "HEAD~1"]),
            "it's \"new\" C:\\new %s\n\nbody"
        );
        git(&["commit", "-q", "--amend", "-m", "two amended"]);
        git(&["rebase", "--continue"]);
        assert!(detect_rebase(dir.path()).is_none());
        assert_eq!(
            git(&["log", "--format=%s|%an"]),
            "three|Ann\ntwo amended|Ann\nit's \"new\" C:\\new %s|Ann\nroot|Ann"
        );
        assert_eq!(git(&["show", "HEAD:f"]), "x\nx\nx\nx");
    }

    #[test]
    fn shell_quote_wraps_and_escapes() {
        assert_eq!(shell_quote("/tmp/todo"), "'/tmp/todo'");
        assert_eq!(shell_quote("/has space/x"), "'/has space/x'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    // --- vc-dir marks -------------------------------------------------------

    /// A status buffer over a fake repo: enough to exercise the mark set without
    /// touching git (the file operations shell out; the *selection* rules do not).
    fn fake_status(porcelain: &str) -> MagitStatus {
        let mut entries = parse_status(porcelain);
        entries.sort_by(|a, b| {
            a.section
                .order()
                .cmp(&b.section.order())
                .then_with(|| a.path.cmp(&b.path))
        });
        MagitStatus {
            repo_dir: PathBuf::from("/nonexistent"),
            head: "main".into(),
            entries,
            selected: 0,
            scroll: 0,
            viewport: 10,
            pending_discard: false,
            pending_force_push: false,
            upstream: None,
            expanded: HashSet::new(),
            diffs: HashMap::new(),
            rebase: None,
            marked: HashSet::new(),
            mark_regexp: None,
            edit_next: false,
            edit_command: None,
            remote: None,
            show_ignored: false,
            group_dirs: false,
            line_cursor: None,
        }
    }

    /// A hunk replacing `a`/`b` with `A`/`B` between two context lines.
    fn replace_hunk() -> Hunk {
        Hunk {
            header: "@@ -1,4 +1,4 @@ fn f".into(),
            body: [" x", "-a", "-b", "+A", "+B", " y"]
                .map(String::from)
                .to_vec(),
        }
    }

    #[test]
    fn line_patch_keeps_one_change_and_recounts_the_hunk() {
        let header = vec!["--- a/f".to_string(), "+++ b/f".to_string()];
        // Staging `+A` alone: the other addition goes, the removals stay as context.
        assert_eq!(
            line_patch(&header, &replace_hunk(), 3..=3, false).unwrap(),
            "--- a/f\n+++ b/f\n@@ -1,4 +1,5 @@ fn f\n x\n a\n b\n+A\n y\n"
        );
        // Unstaging `-b` (a reverse apply): the other removal goes, the
        // additions, which the index holds, stay as context.
        assert_eq!(
            line_patch(&header, &replace_hunk(), 2..=2, true).unwrap(),
            "--- a/f\n+++ b/f\n@@ -1,5 +1,4 @@ fn f\n x\n-b\n A\n B\n y\n"
        );
        assert_eq!(
            line_patch(&header, &replace_hunk(), 0..=0, false),
            None,
            "context"
        );
        assert_eq!(hunk_starts("@@ -7 +9,2 @@"), Some((7, 9, "")));
    }

    #[test]
    fn a_change_block_patch_takes_the_whole_run_around_a_line() {
        let hunk = Hunk {
            header: "@@ -1,4 +1,4 @@".into(),
            body: [
                " x",
                "-a",
                "+A",
                " m",
                "-b",
                "+B",
                "\\ No newline at end of file",
            ]
            .map(String::from)
            .to_vec(),
        };
        assert_eq!(change_block(&hunk.body, 2), 1..=2);
        assert_eq!(change_block(&hunk.body, 4), 4..=6, "the note joins its run");
        assert_eq!(change_block(&hunk.body, 3), 3..=3, "context is its own run");

        // The first run's change goes in whole; the second is neutralised,
        // its `+B` taking its no-newline note with it.
        assert_eq!(
            line_patch(&[], &hunk, 1..=2, false).unwrap(),
            "@@ -1,4 +1,4 @@\n x\n-a\n+A\n m\n b\n"
        );
    }

    #[test]
    fn a_line_patch_stages_and_unstages_one_line_through_git() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "user@example.com"]);
        git(&["config", "user.name", "user"]);
        std::fs::write(dir.path().join("f"), "x\na\nb\ny\n").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(dir.path().join("f"), "x\nA\nB\ny\n").unwrap();

        let apply = |diff: &str, pick: &str, reverse: bool| {
            let (header, hunks) = parse_diff_hunks(diff);
            let line = hunks[0].body.iter().position(|l| l == pick).unwrap();
            let patch = line_patch(&header, &hunks[0], line..=line, reverse).unwrap();
            let file = dir.path().join("line.patch");
            std::fs::write(&file, patch).unwrap();
            let file = file.to_string_lossy().into_owned();
            let mut args = vec!["apply", "--cached"];
            if reverse {
                args.push("--reverse");
            }
            args.push(&file);
            git(&args);
        };

        apply(&git(&["diff", "--", "f"]), "+A", false);
        assert_eq!(git(&["show", ":f"]), "x\na\nb\nA\ny\n");
        apply(&git(&["diff", "--cached", "--", "f"]), "+A", true);
        assert_eq!(git(&["show", ":f"]), "x\na\nb\ny\n", "index back at HEAD");
    }

    #[test]
    fn j_and_k_step_through_the_selected_hunks_changed_lines() {
        let mut status = fake_status(" M f\n");
        let key = (Section::Unstaged, "f".to_string());
        status.expanded.insert(key.clone());
        status.diffs.insert(
            key,
            FileDiff {
                header: Vec::new(),
                hunks: vec![replace_hunk()],
            },
        );
        assert_eq!(status.step_line(true), None, "a file row has no lines");

        status.selected = 1;
        let mut seen = Vec::new();
        while let Some(text) = status.step_line(true) {
            seen.push(text);
        }
        assert_eq!(seen, ["-a", "-b", "+A", "+B"]);
        assert_eq!(status.picked_line(), Some(4), "stays on the last one");
        assert_eq!(status.step_line(false).as_deref(), Some("+A"));

        // Moving the selection off the hunk drops the picked line.
        status.selected = 0;
        assert_eq!(status.picked_line(), None);
    }

    #[test]
    fn status_groups_each_sections_files_by_directory() {
        let mut status = fake_status(
            "?? src/ui/b.rs\n?? src/ui/a.rs\n?? src/main.rs\n?? README.md\n?? newdir/\n M src/lib.rs\n",
        );
        let shown = |status: &MagitStatus| -> Vec<String> {
            status
                .rows()
                .iter()
                .filter_map(|row| match row {
                    Row::File(i) => Some(status.entries[*i].path.clone()),
                    Row::Dir(text) => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        let flat = shown(&status);
        let targets = status.targets();
        status.group_dirs = true;
        assert_eq!(
            shown(&status),
            [
                "README.md",
                "newdir/",
                "      src/",
                "src/main.rs",
                "        ui/",
                "src/ui/a.rs",
                "src/ui/b.rs",
                "      src/",
                "src/lib.rs",
            ]
        );
        // Headings are not selectable: the same files, in the same order.
        assert_eq!(status.targets(), targets);
        status.group_dirs = false;
        assert_eq!(shown(&status), flat);
        assert_eq!(split_dirs("a/b/"), ("a", "b/"));
        assert_eq!(split_dirs("newdir/"), ("", "newdir/"));
    }

    /// The whole point of a mark: with none set, an operation acts on the row
    /// under the cursor; with marks set, it acts on the marked files instead.
    #[test]
    fn marks_decide_what_an_operation_acts_on() {
        let mut status = fake_status("?? new.txt\n M src/a.rs\n M src/b.rs\n");
        // Nothing marked: the file under the cursor (the first row) is the target.
        assert_eq!(status.acted_on(), vec!["new.txt".to_string()]);

        status.marked.insert("src/b.rs".into());
        status.marked.insert("src/a.rs".into());
        // Marked files win over the cursor, and come out in buffer order (not the
        // hash set's), so the status message is stable.
        assert_eq!(
            status.acted_on(),
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );
    }

    /// A file with both a staged and an unstaged change is two rows but one path:
    /// marking it must not stage it twice.
    #[test]
    fn a_path_in_two_sections_is_acted_on_once() {
        let mut status = fake_status("MM src/a.rs\n");
        assert_eq!(
            status.entries.len(),
            2,
            "MM yields a staged and an unstaged row"
        );
        status.marked.insert("src/a.rs".into());
        assert_eq!(status.acted_on(), vec!["src/a.rs".to_string()]);
    }

    /// `vc-dir-mark-registered-files` marks the tracked files only — an untracked
    /// file is not registered with the VCS.
    #[test]
    fn registered_marks_skip_untracked_files() {
        let status = fake_status("?? new.txt\n M src/a.rs\nA  src/b.rs\nUU src/c.rs\n");
        let registered: Vec<String> = status
            .entries
            .iter()
            .filter(|e| e.section != Section::Untracked)
            .map(|e| e.path.clone())
            .collect();
        assert!(registered.contains(&"src/a.rs".to_string()));
        assert!(registered.contains(&"src/b.rs".to_string()));
        assert!(registered.contains(&"src/c.rs".to_string()));
        assert!(
            !registered.contains(&"new.txt".to_string()),
            "an untracked file is not registered"
        );
    }

    /// A refresh drops marks on files that no longer have a change — a stale mark
    /// would otherwise silently include a file in the next operation.
    #[test]
    fn refresh_drops_marks_on_vanished_files() {
        let mut status = fake_status(" M src/a.rs\n M src/b.rs\n");
        status.marked.insert("src/a.rs".into());
        status.marked.insert("src/b.rs".into());
        // Simulate `git status` no longer reporting b.rs (it was committed).
        status.entries.retain(|e| e.path != "src/b.rs");
        let live: HashSet<String> = status.entries.iter().map(|e| e.path.clone()).collect();
        status.marked.retain(|p| live.contains(p));
        assert_eq!(
            status.marked.iter().cloned().collect::<Vec<_>>(),
            vec!["src/a.rs".to_string()]
        );
    }

    // --- vc-edit-next-command / remote selection ----------------------------

    /// The `!` prompt hands the edited line back as argv: quoting has to survive,
    /// or a path with a space would silently become two arguments.
    #[test]
    fn split_argv_honours_quotes_and_escapes() {
        assert_eq!(split_argv("push origin main"), ["push", "origin", "main"]);
        assert_eq!(split_argv("   add   -A  "), ["add", "-A"]);
        assert_eq!(
            split_argv("add -- 'my file.txt'"),
            ["add", "--", "my file.txt"]
        );
        assert_eq!(
            split_argv(r#"commit -m "a b" --amend"#),
            ["commit", "-m", "a b", "--amend"]
        );
        assert_eq!(split_argv(r"add my\ file.txt"), ["add", "my file.txt"]);
        assert!(split_argv("   ").is_empty());
    }

    /// `!` is one-shot and only intercepts keys that run git: it presents the
    /// argv the key would have run, and nothing for a key that runs no command.
    #[test]
    fn edit_next_command_offers_the_argv_a_key_would_run() {
        let mut status = fake_status(" M src/a.rs\n");
        assert_eq!(
            status.pending_git_argv(key!('s')),
            Some(vec![
                "add".to_string(),
                "--".to_string(),
                "src/a.rs".to_string()
            ])
        );
        assert_eq!(
            status.pending_git_argv(key!('P')),
            Some(vec!["push".to_string()])
        );
        // A rebase key is only a command while a rebase is in progress.
        assert_eq!(status.pending_git_argv(key!('r')), None);
        // Movement and sub-views run no git command, so `!` just drops.
        assert_eq!(status.pending_git_argv(key!('j')), None);
        assert_eq!(status.pending_git_argv(key!('l')), None);
        // A picked remote is part of the command that is offered for editing.
        status.set_remote("upstream".into());
        assert_eq!(
            status.pending_git_argv(key!('F')),
            Some(vec!["fetch".to_string(), "upstream".to_string()])
        );
    }

    /// Without a picked remote the argv stays bare, so git resolves the branch's
    /// configured default instead of us guessing `origin`.
    #[test]
    fn remote_args_name_the_remote_only_once_picked() {
        let mut status = fake_status("");
        assert_eq!(status.remote_args("pull"), ["pull".to_string()]);
        status.set_remote("origin".into());
        assert_eq!(
            status.remote_args("pull"),
            ["pull".to_string(), "origin".to_string()]
        );
    }

    /// `git remote -v` prints a fetch *and* a push line per remote; the picker
    /// must list each remote once.
    #[test]
    fn parse_remotes_keeps_one_row_per_remote() {
        let out = "origin\tgit@github.com:o/r.git (fetch)\n\
                   origin\tgit@github.com:o/r.git (push)\n\
                   upstream\thttps://example.invalid/u.git (fetch)\n\
                   upstream\thttps://example.invalid/push.git (push)\n";
        let remotes = parse_remotes(out);
        assert_eq!(
            remotes.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["origin", "upstream"]
        );
        assert_eq!(remotes[1].url, "https://example.invalid/u.git");
    }

    #[test]
    fn listing_names_one_file_and_counts_many() {
        assert_eq!(listing(&["a.rs".to_string()]), "a.rs");
        assert_eq!(listing(&[]), "nothing");
        let many: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        assert_eq!(listing(&many), "4 files (a, b, c, …)");
        let three: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        assert_eq!(listing(&three), "3 files (a, b, c)");
    }

    #[test]
    fn parse_forge_topics_classifies_issues_and_prs() {
        let issues = r#"[
            {"number": 12, "title": "a bug", "url": "https://github.com/o/r/issues/12",
             "labels": [{"name": "bug"}, {"name": "help wanted"}]}
        ]"#;
        let prs = r#"[
            {"number": 34, "title": "a fix", "url": "https://github.com/o/r/pull/34",
             "isDraft": true, "labels": []}
        ]"#;
        let topics = parse_forge_topics(issues, prs);
        assert_eq!(topics.len(), 2);
        assert_eq!(topics[0].kind, TopicKind::Issue);
        assert_eq!(topics[0].number, 12);
        assert_eq!(topics[0].labels, vec!["bug", "help wanted"]);
        assert!(!topics[0].is_draft);
        assert_eq!(topics[1].kind, TopicKind::Pr);
        assert_eq!(topics[1].number, 34);
        assert!(topics[1].is_draft);
        assert_eq!(topics[1].url, "https://github.com/o/r/pull/34");
    }

    #[test]
    fn parse_forge_topics_skips_rows_without_number_and_tolerates_junk() {
        // A row missing `number` is dropped; malformed JSON yields nothing.
        let issues = r#"[{"title": "no number"}, {"number": 7, "title": "keep"}]"#;
        let topics = parse_forge_topics(issues, "not json");
        assert_eq!(topics.len(), 1);
        assert_eq!(topics[0].number, 7);
        assert!(topics[0].labels.is_empty());
    }

    #[test]
    fn parse_forge_posts_reads_id_author_body() {
        let json = r#"[
            {"id": 100, "user": {"login": "alice"}, "body": "first reply"},
            {"id": 101, "user": {"login": "bob"}, "body": "second"}
        ]"#;
        // The opening post (no id) is pushed by the caller first.
        let mut posts = vec![ForgePost {
            id: None,
            author: "author".into(),
            body: "op".into(),
        }];
        parse_forge_posts(json, &mut posts);
        assert_eq!(posts.len(), 3);
        assert_eq!(posts[0].id, None);
        assert_eq!(posts[1].id, Some(100));
        assert_eq!(posts[1].author, "alice");
        assert_eq!(posts[2].id, Some(101));
    }

    #[test]
    fn note_key_tags_kind_and_number() {
        assert_eq!(note_key(TopicKind::Issue, 12), "issue:12");
        assert_eq!(note_key(TopicKind::Pr, 34), "pr:34");
    }

    #[test]
    fn body_to_lines_normalises_crlf_and_trailing_newline() {
        // GitHub bodies are CRLF and `--jq .body` appends a trailing newline.
        assert_eq!(body_to_lines("first\r\nsecond\n"), vec!["first", "second"]);
        // A blank interior line is preserved; only the final newline is dropped.
        assert_eq!(body_to_lines("a\n\nb\n"), vec!["a", "", "b"]);
        // An empty body is a single blank line, never an empty vector.
        assert_eq!(body_to_lines(""), vec![""]);
        assert_eq!(
            body_to_lines("no trailing newline"),
            vec!["no trailing newline"]
        );
    }
}
