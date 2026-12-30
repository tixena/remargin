//! Document access layer: ls, get, write, rm, metadata.
//!
//! All filesystem access goes through path sandboxing, file type allowlisting,
//! and dotfile hiding.

pub mod allowlist;
pub mod get_image;
pub mod mime;

#[cfg(test)]
mod tests;

use core::cmp::Reverse;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use os_shim::System;
use os_shim::bucket::Condition;
use serde::Serialize;
use serde_json::{Value, json};

use tixschema::model_schema;

use crate::advice::{self, Advice, Warning, warning_schema};
use crate::config::ResolvedConfig;
use crate::frontmatter;
use crate::operations::links::{self, Link};
use crate::operations::verify::commit_with_verify;
use crate::parser;
use crate::permissions::op_guard::pre_mutate_check_for_caller;
use crate::wait::Wait as _;
use crate::writer::ensure_not_forbidden_target;

/// Bytes + mime + size for a binary file read.
///
/// Returned by [`read_binary`]. Callers decide how to surface the
/// payload: base64 in JSON, raw bytes to stdout, or written to a caller-named
/// file. The helper deliberately does not special-case image/* vs other
/// binary mimes — that is an adapter-level concern (e.g. MCP returning an
/// image content block).
#[derive(Debug)]
#[non_exhaustive]
pub struct BinaryPayload {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub path: PathBuf,
    pub size_bytes: u64,
}

/// A single entry from a directory listing.
#[model_schema(enable = ["jsonschema"])]
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct ListEntry {
    pub is_dir: bool,
    pub path: PathBuf,
    /// Only populated for markdown files with remargin comments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remargin_last_activity: Option<String>,
    /// Only populated for markdown files with remargin comments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remargin_pending: Option<u32>,
    /// `None` for directories.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Result of a single-file removal operation.
#[derive(Debug)]
#[non_exhaustive]
pub struct RmResult {
    pub existed: bool,
    pub path: PathBuf,
}

/// What `rm` answers for a file.
#[model_schema(enable = ["jsonschema"])]
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct RmFileAnswer {
    pub deleted: String,
    /// How long the call took.
    pub elapsed_ms: u64,
    pub existed: bool,
}

/// What `rm` answers for a directory.
#[model_schema(enable = ["jsonschema"])]
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct RmDirAnswer {
    pub deleted: String,
    /// How long the call took.
    pub elapsed_ms: u64,
    pub files_deleted: Vec<String>,
    pub folders_left_behind: Vec<String>,
    pub folders_removed: Vec<String>,
    pub is_directory: bool,
}

/// What `rm` answers: a file's outcome, or a directory's report.
#[model_schema(enable = ["jsonschema"])]
#[derive(Debug, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum RmAnswer {
    Directory(RmDirAnswer),
    File(RmFileAnswer),
}

/// What `write` answers; `warnings` appears only when there is something to say.
#[model_schema(enable = ["jsonschema"])]
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct WriteAnswer {
    pub binary: bool,
    /// How long the call took.
    pub elapsed_ms: u64,
    pub noop: bool,
    pub raw: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
    pub written: String,
}

impl RmResult {
    /// `deleted` echoes the caller-supplied path verbatim so the
    /// response round-trips through the same surface.
    #[must_use = "the return value is the only result of this call"]
    pub fn answer(&self, requested_path: &str) -> RmFileAnswer {
        RmFileAnswerDraft {
            deleted: String::from(requested_path),
            elapsed_ms: 0,
            existed: self.existed,
        }
        .into()
    }
}

/// Report of a recursive directory removal.
///
/// Produced by the directory branch of [`rm`]. Every listed resource
/// passed the readability + per-file gate pre-flight (a failure aborts
/// before any deletion, so a populated report is always a fully-applied
/// delete). Paths are the resolved (canonical) on-disk paths the walk
/// observed.
///
/// `folders_left_behind` records directories remargin could not remove
/// without force because they still held entries remargin cannot list
/// (hidden / non-visible files, or a nested `.remargin.yaml`). This is
/// not an error — remargin deleted everything it could see and left the
/// rest intact.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct RmDirReport {
    /// Deepest-first.
    pub files_deleted: Vec<PathBuf>,
    pub folders_left_behind: Vec<PathBuf>,
    /// Deepest-first.
    pub folders_removed: Vec<PathBuf>,
}

impl RmDirReport {
    fn answer(&self, requested_path: &str) -> RmDirAnswer {
        RmDirAnswerDraft {
            deleted: String::from(requested_path),
            elapsed_ms: 0,
            files_deleted: display_paths(&self.files_deleted),
            folders_left_behind: display_paths(&self.folders_left_behind),
            folders_removed: display_paths(&self.folders_removed),
            is_directory: true,
        }
        .into()
    }

    fn render_text(&self, requested_path: &str) -> String {
        use core::fmt::Write as _;

        let mut out = format!(
            "deleted directory: {requested_path} ({} file(s), {} folder(s) removed)",
            self.files_deleted.len(),
            self.folders_removed.len()
        );
        if !self.folders_left_behind.is_empty() {
            let _ = write!(
                out,
                "\n{} folder(s) left behind (not empty / unlistable contents):",
                self.folders_left_behind.len()
            );
            for path in &self.folders_left_behind {
                let _ = write!(out, "\n  {}", path.display());
            }
        }
        out
    }
}

/// Outcome of an [`rm`] call.
///
/// `rm` deletes a single file or, when pointed at a directory, removes
/// the directory tree recursively. The two cases carry different reports.
#[derive(Debug)]
#[non_exhaustive]
pub enum RmOutcome {
    Directory(RmDirReport),
    File(RmResult),
}

impl RmOutcome {
    /// `requested_path` echoes the caller-supplied path verbatim so the
    /// response round-trips through the same surface.
    #[must_use = "the return value is the only result of this call"]
    pub fn answer(&self, requested_path: &str) -> RmAnswer {
        match self {
            Self::Directory(report) => {
                RmAnswerDraft::Directory(report.answer(requested_path)).into()
            }
            Self::File(result) => RmAnswerDraft::File(result.answer(requested_path)).into(),
        }
    }

    /// Human-readable one-or-more-line summary for non-JSON output.
    #[must_use = "the return value is the only result of this call"]
    pub fn render_text(&self, requested_path: &str) -> String {
        match self {
            Self::Directory(report) => report.render_text(requested_path),
            Self::File(result) => {
                if result.existed {
                    format!("deleted: {requested_path}")
                } else {
                    format!("already absent: {requested_path}")
                }
            }
        }
    }

    #[must_use = "the return value is the only result of this call"]
    pub fn to_json(&self, requested_path: &str) -> Value {
        serde_json::to_value(self.answer(requested_path)).unwrap_or(Value::Null)
    }
}

/// Result of a `write` call.
///
/// `noop == true` means the prospective content was byte-identical to the
/// on-disk file and no disk write was performed. Retries and idempotent
/// re-submits of the same content settle here, keeping file mtime stable
/// and avoiding downstream watcher/reload noise.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct WriteOutcome {
    pub noop: bool,
    /// Advisory only: the write has already succeeded when these are attached.
    pub warnings: Vec<Advice>,
}

impl WriteOutcome {
    /// `raw` is forced true for binary writes (they skip the frontmatter
    /// / comment-preservation pass), so callers don't need to OR it in.
    #[must_use = "the return value is the only result of this call"]
    pub fn answer(self, written: &str, binary: bool, raw: bool) -> WriteAnswer {
        WriteAnswerDraft {
            binary,
            elapsed_ms: 0,
            noop: self.noop,
            raw: raw || binary,
            warnings: self.warnings.into_iter().map(Warning::from).collect(),
            written: String::from(written),
        }
        .into()
    }

    /// A completed write carrying no advice yet; [`write`] attaches any.
    #[must_use = "the return value is the only result of this call"]
    const fn new(noop: bool) -> Self {
        Self {
            noop,
            warnings: Vec::new(),
        }
    }

    #[must_use = "the return value is the only result of this call"]
    pub fn to_json(self, written: &str, binary: bool, raw: bool) -> Value {
        serde_json::to_value(self.answer(written, binary, raw)).unwrap_or(Value::Null)
    }
}

/// Metadata for a single document.
///
/// Shape-switches on file type:
/// - File-level fields (`binary`, `mime`, `path`, `size_bytes`) are always
///   populated so callers can peek at any allowlisted file.
/// - Markdown-only fields (`comment_count`, `frontmatter`, `last_activity`,
///   `line_count`, `pending_count`, `pending_for`) are `None` / empty for
///   binary files because the parse step is skipped.
#[derive(Debug)]
#[non_exhaustive]
pub struct DocumentMetadata {
    /// True when the file is not `text/*` (derived from `mime`).
    pub binary: bool,
    pub comment_count: Option<usize>,
    pub frontmatter: Option<serde_yaml::Value>,
    pub last_activity: Option<String>,
    pub line_count: Option<usize>,
    /// Extension-based MIME type. Unknown extensions → `application/octet-stream`.
    pub mime: &'static str,
    pub path: PathBuf,
    pub pending_count: Option<usize>,
    /// Unique recipients on unacked comments. Empty for binary files.
    pub pending_for: Vec<String>,
    pub size_bytes: u64,
}

impl DocumentMetadata {
    /// CLI passes `include_frontmatter=false` (round-tripping via
    /// `get`/`write`); MCP passes `true` so agents get one round trip.
    #[must_use = "the return value is the only result of this call"]
    pub fn to_json(&self, include_frontmatter: bool) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("binary".into(), json!(self.binary));
        map.insert("mime".into(), json!(self.mime));
        map.insert("path".into(), json!(self.path));
        map.insert("size_bytes".into(), json!(self.size_bytes));
        if let Some(count) = self.comment_count {
            map.insert("comment_count".into(), json!(count));
        }
        if let Some(count) = self.line_count {
            map.insert("line_count".into(), json!(count));
        }
        if let Some(count) = self.pending_count {
            map.insert("pending_count".into(), json!(count));
        }
        if !self.pending_for.is_empty() {
            map.insert("pending_for".into(), json!(self.pending_for));
        }
        if let Some(last) = &self.last_activity {
            map.insert("last_activity".into(), json!(last));
        }
        if include_frontmatter && let Some(fm) = &self.frontmatter {
            map.insert("frontmatter".into(), json!(fm));
        }
        Value::Object(map)
    }
}

/// Options for the `write` function.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct WriteOptions {
    /// Base64-encoded binary data; implies `raw`.
    pub binary: bool,
    /// Missing parent dirs are created; the file itself must not already exist.
    pub create: bool,
    /// Replace only lines `[start..=end]` (1-indexed, inclusive), leaving the rest byte-identical.
    /// Incompatible with `create`, `raw` and `binary`.
    pub lines: Option<(usize, usize)>,
    /// Skip frontmatter/comment management.
    pub raw: bool,
}

impl WriteOptions {
    #[must_use = "the change applies only to the returned value"]
    pub const fn binary(mut self, value: bool) -> Self {
        self.binary = value;
        self
    }

    #[must_use = "the change applies only to the returned value"]
    pub const fn create(mut self, value: bool) -> Self {
        self.create = value;
        self
    }

    #[must_use = "the change applies only to the returned value"]
    pub const fn lines(mut self, range: Option<(usize, usize)>) -> Self {
        self.lines = range;
        self
    }

    #[must_use = "the return value is the only result of this call"]
    pub const fn new() -> Self {
        Self {
            binary: false,
            create: false,
            lines: None,
            raw: false,
        }
    }

    #[must_use = "the change applies only to the returned value"]
    pub const fn raw(mut self, value: bool) -> Self {
        self.raw = value;
        self
    }
}

/// Projection result for a planned `write` op.
///
/// Returned by [`project_write`] — the projection-only sibling of
/// [`write`] — so the `plan write` subcommand can report what the op
/// would do without touching disk.
#[derive(Debug)]
#[non_exhaustive]
pub enum WriteProjection {
    /// `before` is the on-disk document (empty for `--create`); `after` has its frontmatter
    /// normalized.
    Markdown {
        after: parser::ParsedDocument,
        before: parser::ParsedDocument,
        noop: bool,
    },
    /// `--raw` or `--binary`: not representable as a markdown document diff.
    Unsupported { reason: String },
}

/// Body text + outbound links for a `get` call.
///
/// `content` is the same text [`get`] returns (sliced, optionally
/// line-numbered). `links` is the deduped outbound-link list extracted
/// from the same window — whole-file on a whole-file read, slice-relative
/// (with slice-relative reference lines) on a sliced read. Both are
/// produced by [`get_with_links`] so CLI and MCP cannot drift.
#[derive(Debug)]
#[non_exhaustive]
pub struct GetResult {
    pub content: String,
    pub links: Vec<Link>,
    /// Line count of the whole file, regardless of the requested window.
    pub total_lines: usize,
}

/// List files and directories at the given path.
///
/// Filters by allowlist, hides dotfiles and dot-directories.
/// Respects ignore patterns from config.
/// For markdown files, includes remargin metadata (pending count, last activity).
///
/// # Errors
///
/// Returns an error if the path escapes the sandbox or the directory cannot be read.
pub fn ls(
    system: &dyn System,
    base_dir: &Path,
    path: &Path,
    config: &ResolvedConfig,
) -> Result<Vec<ListEntry>> {
    let resolved = allowlist::resolve_sandboxed(
        system,
        base_dir,
        path,
        config.unrestricted,
        &config.trusted_roots,
    )?;
    config.ensure_can_read(system, &resolved)?;

    let entries = system
        .read_dir(&resolved)
        .wait()
        .with_context(|| format!("reading directory {}", resolved.display()))?;

    let ignore_set: HashSet<&str> = config.ignore.iter().map(String::as_str).collect();

    let mut gate = config.read_gate();
    let mut result = Vec::new();
    for entry_path in &entries {
        let Some(filename) = entry_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if ignore_set.contains(filename) {
            continue;
        }

        let is_dir = system.is_dir(entry_path).wait().unwrap_or(false);

        if !allowlist::is_visible(entry_path, is_dir) {
            continue;
        }

        let size = if is_dir {
            None
        } else {
            system.metadata(entry_path).wait().ok().map(|m| m.len)
        };

        let has_md_extension = is_markdown_extension(Path::new(filename));
        let (remargin_pending, remargin_last_activity) = if !is_dir && has_md_extension {
            // A managed document in a nested strict realm that does not
            // admit the caller is dropped, metadata read and all.
            if !gate.admits(system, entry_path)? {
                continue;
            }
            get_remargin_metadata(system, entry_path)
        } else {
            (None, None)
        };

        let relative = entry_path
            .strip_prefix(&resolved)
            .unwrap_or(entry_path)
            .to_path_buf();

        result.push(
            ListEntryDraft {
                is_dir,
                path: relative,
                remargin_last_activity,
                remargin_pending,
                size,
            }
            .into(),
        );
    }

    Ok(result)
}

/// Reads a text file, whole or as the 1-indexed inclusive `lines` window, optionally with line
/// numbers.
///
/// # Errors
///
/// Returns an error if the path escapes the sandbox, the file is a dotfile or has a disallowed
/// extension, `lines` is given for a binary file, or the file cannot be read.
pub fn get(
    system: &dyn System,
    base_dir: &Path,
    path: &Path,
    lines: Option<(usize, usize)>,
    line_numbers: bool,
    config: &ResolvedConfig,
) -> Result<String> {
    let resolved = allowlist::resolve_sandboxed(
        system,
        base_dir,
        path,
        config.unrestricted,
        &config.trusted_roots,
    )?;
    config.ensure_can_read(system, &resolved)?;

    if !allowlist::is_visible(&resolved, false) {
        bail!("{}", allowlist::not_visible_message(path));
    }

    if lines.is_some() && !allowlist::is_text(&resolved) {
        bail!("--lines is not supported for binary files");
    }

    if line_numbers && !allowlist::is_text(&resolved) {
        bail!("--line-numbers is not supported for binary files");
    }

    let content = system
        .read_to_string(&resolved)
        .wait()
        .with_context(|| format!("reading {}", resolved.display()))?;

    match lines {
        Some((start, end)) => {
            let selected: Vec<&str> = content
                .split('\n')
                .enumerate()
                .filter(|(i, _)| *i + 1 >= start && *i < end)
                .map(|(_, line)| line)
                .collect();
            if line_numbers {
                Ok(format_with_line_numbers(&selected, start))
            } else {
                Ok(selected.join("\n"))
            }
        }
        None => {
            if line_numbers {
                let all_lines: Vec<&str> = content.split('\n').collect();
                Ok(format_with_line_numbers(&all_lines, 1))
            } else {
                Ok(content)
            }
        }
    }
}

/// Normalize an (optional start, optional end) pair into an inclusive
/// 1-indexed line window.
///
/// A lone bound yields a half-open range: a lone `start` is a tail to EOF
/// (the slicer clamps `end` past EOF), a lone `end` is a head from line 1.
/// Neither bound means "whole document".
#[must_use = "the return value is the only result of this call"]
pub const fn resolve_line_window(
    start: Option<usize>,
    end: Option<usize>,
) -> Option<(usize, usize)> {
    match (start, end) {
        (Some(s), Some(e)) => Some((s, e)),
        (Some(s), None) => Some((s, usize::MAX)),
        (None, Some(e)) => Some((1, e)),
        (None, None) => None,
    }
}

/// Shared `get` core that returns body text **and** the outbound links in
/// the same window.
///
/// Links are scanned from the body only: the read text is parsed and any
/// remargin comment block is blanked out (newline-preserving) before the
/// scan, so comment blocks, checksums, and signatures are excluded for
/// free and reference line numbers stay aligned with what the caller read.
/// Internal targets resolve same-folder only (against the document's own
/// directory); a broken internal link is dropped, external URLs are kept
/// with `path: None`. When sliced, only the slice is scanned and reference
/// lines are slice-relative.
///
/// `content` mirrors [`get`] exactly (including `line_numbers`
/// formatting); link extraction always runs over the un-numbered text.
///
/// # Errors
///
/// Mirrors [`get`]: sandbox escape, invisible file, binary-file slice /
/// line-number requests, or a read failure.
pub fn get_with_links(
    system: &dyn System,
    base_dir: &Path,
    path: &Path,
    lines: Option<(usize, usize)>,
    line_numbers: bool,
    config: &ResolvedConfig,
) -> Result<GetResult> {
    let resolved = allowlist::resolve_sandboxed(
        system,
        base_dir,
        path,
        config.unrestricted,
        &config.trusted_roots,
    )?;
    config.ensure_can_read(system, &resolved)?;

    if !allowlist::is_visible(&resolved, false) {
        bail!("{}", allowlist::not_visible_message(path));
    }

    if lines.is_some() && !allowlist::is_text(&resolved) {
        bail!("--lines is not supported for binary files");
    }

    if line_numbers && !allowlist::is_text(&resolved) {
        bail!("--line-numbers is not supported for binary files");
    }

    let full = system
        .read_to_string(&resolved)
        .wait()
        .with_context(|| format!("reading {}", resolved.display()))?;
    let total_lines = full.split('\n').count();

    let window: String = match lines {
        Some((start, end)) => full
            .split('\n')
            .enumerate()
            .filter(|(i, _)| *i + 1 >= start && *i < end)
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
            .join("\n"),
        None => full,
    };

    // Blank comment blocks, keeping their newlines, so reference lines stay aligned with the window.
    let scan_text = mask_comment_blocks(&window);
    let doc_dir = resolved.parent().unwrap_or_else(|| Path::new("."));
    let outbound = links::extract_links(&scan_text, doc_dir, system);

    let content = if line_numbers {
        let start_num = lines.map_or(1, |(s, _)| s);
        let numbered: Vec<&str> = window.split('\n').collect();
        format_with_line_numbers(&numbered, start_num)
    } else {
        window
    };

    Ok(GetResult {
        content,
        links: outbound,
        total_lines,
    })
}

/// Blank every line inside a remargin comment block (a ```` ```remargin ````
/// fenced block), replacing each such line with an empty line so a
/// body-only link scan never sees comment-block contents while line
/// numbers stay aligned with the original `text`. Non-comment text,
/// including ordinary code fences, is preserved verbatim.
fn mask_comment_blocks(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut in_comment = false;
    let mut fence_ticks: usize = 0;

    for line in text.split('\n') {
        let trimmed = line.trim_start();
        let ticks = trimmed.chars().take_while(|&c| c == '`').count();

        if in_comment {
            let rest_after_ticks = trimmed[ticks.min(trimmed.len())..].trim();
            if ticks == fence_ticks && rest_after_ticks.is_empty() {
                in_comment = false;
                fence_ticks = 0;
            }
            out.push("");
            continue;
        }

        let tag = trimmed[ticks.min(trimmed.len())..].trim();
        if ticks >= 3 && tag == "remargin" {
            in_comment = true;
            fence_ticks = ticks;
            out.push("");
            continue;
        }

        out.push(line);
    }

    out.join("\n")
}

/// Read a file as raw bytes, enforcing the same sandbox + visibility rules as
/// [`get`]. Rejects markdown files so the comment-preservation pipeline is
/// never bypassed through the binary path.
///
/// Mime is derived from the file extension; unknown extensions map to
/// `application/octet-stream`. This is symmetric with [`write`]'s `binary`
/// option and is the shared core for CLI `get --binary` and MCP `get` with
/// `binary: true`.
///
/// # Errors
///
/// Returns an error if the path escapes the sandbox, the file is hidden, has a disallowed
/// extension or is markdown, or it cannot be read.
pub fn read_binary(
    system: &dyn System,
    base_dir: &Path,
    path: &Path,
    config: &ResolvedConfig,
) -> Result<BinaryPayload> {
    let resolved = allowlist::resolve_sandboxed(
        system,
        base_dir,
        path,
        config.unrestricted,
        &config.trusted_roots,
    )?;
    config.ensure_can_read(system, &resolved)?;

    if !allowlist::is_visible(&resolved, false) {
        bail!("{}", allowlist::not_visible_message(path));
    }

    // Markdown must never bypass comment preservation through the binary surface.
    if is_markdown_extension(&resolved) {
        bail!(
            "cannot fetch markdown file as binary: {} (use `get` without --binary)",
            path.display()
        );
    }

    let size_bytes = system
        .metadata(&resolved)
        .wait()
        .with_context(|| format!("stat {}", resolved.display()))?
        .len;

    let (bytes, _revision) = system
        .read(&resolved)
        .wait()
        .with_context(|| format!("reading {}", resolved.display()))?;

    let mime = mime::mime_for_extension(&resolved);

    Ok(BinaryPayload {
        bytes,
        mime,
        path: resolved,
        size_bytes,
    })
}

/// `start_num` is the 1-indexed line number of the first line in the slice.
fn format_with_line_numbers(lines: &[&str], start_num: usize) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let end_num = start_num + lines.len() - 1;
    let width = end_num.to_string().len();
    lines
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{:>width$}\u{2502} {line}", start_num + i))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remove a file, or — when pointed at a directory — remove the
/// directory tree recursively.
///
/// Directory removal is always recursive (there is no `--recursive`
/// flag) and is driven by what remargin can *see*: it walks the tree,
/// keeps only the resources `ls` would list (visible extensions,
/// dotfiles hidden), pre-flights readability + the per-file gate over
/// every one of them, then deletes bottom-up. The pre-flight is
/// all-or-nothing — if any listed resource fails, nothing is deleted and
/// the error names the blocking path. Each directory is removed with a
/// no-force rmdir: a directory that still holds entries remargin could
/// not list (hidden files, a nested `.remargin.yaml`) is left in place
/// and recorded in the report, with no error. A nested realm's
/// `.remargin.yaml` is a dotfile, so its folder always looks non-empty
/// to the no-force remove and survives.
///
/// Idempotent: deleting a file that does not exist returns the `File`
/// variant with `existed: false`.
///
/// # Errors
///
/// Returns an error if the path escapes the sandbox, is a forbidden target or a file that is not
/// visible, or any listed resource of a directory fails the pre-flight.
pub fn rm(
    system: &dyn System,
    base_dir: &Path,
    path: &Path,
    config: &ResolvedConfig,
) -> Result<RmOutcome> {
    ensure_not_forbidden_target(path)?;
    let resolved = allowlist::resolve_sandboxed(
        system,
        base_dir,
        path,
        config.unrestricted,
        &config.trusted_roots,
    )?;
    ensure_not_forbidden_target(&resolved)?;

    if system.is_dir(&resolved).wait().unwrap_or(false) {
        return rm_directory(system, &resolved, config).map(RmOutcome::Directory);
    }

    if !allowlist::is_visible(&resolved, false) {
        bail!("{}", allowlist::not_visible_message(path));
    }

    // Existence is a filesystem fact: `read_to_string` fails on binary files, so it cannot decide it.
    let existed = system.exists(&resolved).wait().unwrap_or(false);

    if existed {
        config.ensure_can_write(system, &resolved)?;
        ensure_no_comments(system, &resolved)?;
        system
            .remove_file(&resolved)
            .wait()
            .with_context(|| format!("removing {}", resolved.display()))?;
    }

    Ok(RmOutcome::File(RmResult {
        existed,
        path: path.to_path_buf(),
    }))
}

/// Refuse to delete a markdown file that still carries comment threads —
/// comments are durable, signed records, so `rm` must point the caller at
/// `purge` rather than destroy them. Non-markdown files have no comments
/// and pass through untouched.
fn ensure_no_comments(system: &dyn System, resolved: &Path) -> Result<()> {
    if !is_markdown_extension(resolved) {
        return Ok(());
    }
    let content = system
        .read_to_string(resolved)
        .wait()
        .with_context(|| format!("reading {}", resolved.display()))?;
    let doc = parser::parse(&content).with_context(|| format!("parsing {}", resolved.display()))?;
    if !doc.comments().is_empty() {
        bail!(
            "{} has {} comment(s); purge it first to delete",
            resolved.display(),
            doc.comments().len()
        );
    }
    Ok(())
}

/// Recursive directory removal. `resolved` is the canonical directory
/// path (already past the sandbox + forbidden-target guards).
///
/// 1. Walk the tree and keep only the resources `ls` would list
///    (`allowlist::is_visible`) — these are the resources remargin can
///    see. The directories under `resolved` are kept regardless (we
///    remove them bottom-up); the root itself is removed last.
/// 2. Pre-flight the caller against the realm of `resolved` and every realm
///    inside it, then every visible file: forbidden-target guard + readability
///    (`system.metadata`). A failure aborts before any deletion.
/// 3. Delete visible files deepest-first, then directories deepest-first
///    via a no-force rmdir (a directory that still holds entries
///    remargin could not list is left in place and recorded).
fn rm_directory(
    system: &dyn System,
    resolved: &Path,
    config: &ResolvedConfig,
) -> Result<RmDirReport> {
    config.ensure_can_write(system, resolved)?;
    let entries = system
        .walk_dir(resolved, false, false)
        .wait()
        .with_context(|| format!("walking {}", resolved.display()))?;

    let mut visible_files: Vec<PathBuf> = Vec::new();
    let mut directories: Vec<PathBuf> = Vec::new();
    for entry in &entries {
        if !allowlist::is_visible(&entry.path, entry.is_dir) {
            continue;
        }
        if entry.is_dir {
            directories.push(entry.path.clone());
        } else {
            visible_files.push(entry.path.clone());
        }
    }

    // Readability is an actual open: a `stat`-only check passes for a `000`-mode file.
    for file in &visible_files {
        ensure_not_forbidden_target(file)?;
        if system.open(file).wait().is_err() {
            bail!("cannot read {}: aborting, nothing deleted", file.display());
        }
        if is_markdown_extension(file) {
            let content = system
                .read_to_string(file)
                .wait()
                .with_context(|| format!("reading {}", file.display()))?;
            let doc =
                parser::parse(&content).with_context(|| format!("parsing {}", file.display()))?;
            if !doc.comments().is_empty() {
                bail!(
                    "{} has {} comment(s): aborting, nothing deleted; purge it first to delete",
                    file.display(),
                    doc.comments().len()
                );
            }
        }
    }

    let mut report = RmDirReport::default();

    visible_files.sort_by_key(|path| Reverse(depth_of(path)));
    for file in visible_files {
        system
            .remove_file(&file)
            .wait()
            .with_context(|| format!("removing {}", file.display()))?;
        report.files_deleted.push(file);
    }

    directories.push(resolved.to_path_buf());
    directories.sort_by_key(|path| Reverse(depth_of(path)));
    for dir in directories {
        if remove_dir_no_force(system, &dir) {
            report.folders_removed.push(dir);
        } else {
            report.folders_left_behind.push(dir);
        }
    }

    Ok(report)
}

/// No-force directory removal. Returns `true` when the directory was
/// removed. The `System` trait only exposes a recursive `remove_dir_all`;
/// to emulate `rmdir` (which refuses a non-empty directory) we read the
/// directory first and only remove it when it has no remaining entries.
/// A directory still holding entries remargin could not list (hidden
/// files, a nested `.remargin.yaml`) is reported back as `false` and left
/// in place — no error.
fn remove_dir_no_force(system: &dyn System, dir: &Path) -> bool {
    match system.read_dir(dir).wait() {
        Ok(entries) if entries.is_empty() => system.remove_dir_all(dir).wait().is_ok(),
        _ => false,
    }
}

/// Component count of a path — used to order deepest-first deletes.
fn depth_of(path: &Path) -> usize {
    path.components().count()
}

/// Display-form of every path, for the directory-report JSON arrays.
fn display_paths(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect()
}

/// Write document contents with comment preservation enforcement.
///
/// The payload must include all existing comment blocks with their original
/// IDs, checksums, and signatures intact.
///
/// When `create` is true, the file is expected to be new: missing parent
/// directories are created automatically (subject to the sandbox check), and
/// the file itself must not already exist. Comment preservation checks are
/// skipped since there is no existing file to compare against.
///
/// # Errors
///
/// Returns an error if the path escapes the sandbox, comments were added, removed or modified,
/// `create` is set and the file already exists, or the file cannot be written.
pub fn write(
    system: &dyn System,
    base_dir: &Path,
    path: &Path,
    content: &str,
    config: &ResolvedConfig,
    opts: WriteOptions,
) -> Result<WriteOutcome> {
    let warnings = review_payload(path, content, &opts);
    let mut outcome = write_content(system, base_dir, path, content, config, opts)?;
    // Attached after the write lands, so advice never rides on a failure
    // and never has a say in whether the write happened.
    outcome.warnings = warnings;
    Ok(outcome)
}

/// Advisory notes for the payload the caller supplied.
///
/// Reviews the caller's own text rather than the finished document: a
/// partial write must never be advised about prose someone else wrote
/// elsewhere in the file. Binary payloads and non-markdown targets carry
/// no prose to review. A partial write's notes are shifted to the file's
/// own line numbering.
fn review_payload(path: &Path, content: &str, opts: &WriteOptions) -> Vec<Advice> {
    if opts.binary || !is_markdown_extension(path) {
        return Vec::new();
    }
    let notes = advice::review(content);
    match opts.lines {
        Some((start, _)) => advice::offset_lines(notes, start.saturating_sub(1)),
        None => notes,
    }
}

fn write_content(
    system: &dyn System,
    base_dir: &Path,
    path: &Path,
    content: &str,
    config: &ResolvedConfig,
    opts: WriteOptions,
) -> Result<WriteOutcome> {
    ensure_not_forbidden_target(path)?;
    pre_mutate_check_for_caller(system, "write", path, &config.caller_info())?;
    validate_write_opts(path, &opts)?;

    let resolved = if opts.create {
        let target = allowlist::resolve_sandboxed_create(
            system,
            base_dir,
            path,
            config.unrestricted,
            &config.trusted_roots,
        )?;
        if system.read_to_string(&target).wait().is_ok() {
            bail!(
                "file already exists (use write without --create): {}",
                path.display()
            );
        }
        target
    } else {
        allowlist::resolve_sandboxed(
            system,
            base_dir,
            path,
            config.unrestricted,
            &config.trusted_roots,
        )?
    };
    ensure_not_forbidden_target(&resolved)?;

    if !allowlist::is_visible(&resolved, false) {
        bail!("{}", allowlist::not_visible_message(path));
    }

    // The markdown path below checks the caller in `commit_markdown`.
    if opts.binary || opts.raw || !is_markdown_extension(&resolved) {
        config.ensure_can_write(system, &resolved)?;
    }

    if opts.binary {
        let bytes = BASE64_STANDARD
            .decode(content)
            .context("invalid base64 content")?;
        if is_byte_identical(system, &resolved, &bytes) {
            return Ok(WriteOutcome::new(true));
        }
        system
            .write(&resolved, &bytes, Condition::None)
            .wait()
            .with_context(|| format!("writing {}", resolved.display()))?;
        return Ok(WriteOutcome::new(false));
    }

    if opts.raw {
        if is_byte_identical(system, &resolved, content.as_bytes()) {
            return Ok(WriteOutcome::new(true));
        }
        system
            .write(&resolved, content.as_bytes(), Condition::None)
            .wait()
            .with_context(|| format!("writing {}", resolved.display()))?;
        return Ok(WriteOutcome::new(false));
    }

    // Non-markdown files are written as-is: no parse, no frontmatter, no verify.
    if !is_markdown_extension(&resolved) {
        let bytes: Vec<u8> = if let Some((start, end)) = opts.lines {
            let existing = system
                .read_to_string(&resolved)
                .wait()
                .with_context(|| format!("reading {} for partial write", resolved.display()))?;
            splice_lines(&existing, start, end, content).into_bytes()
        } else {
            content.as_bytes().to_vec()
        };
        if is_byte_identical(system, &resolved, &bytes) {
            return Ok(WriteOutcome::new(true));
        }
        system
            .write(&resolved, &bytes, Condition::None)
            .wait()
            .with_context(|| format!("writing {}", resolved.display()))?;
        return Ok(WriteOutcome::new(false));
    }

    // A partial write is spliced, then treated as a full-document payload, so the preservation
    // check and the verify gate still run on it.
    let content_to_parse: String = if let Some((start, end)) = opts.lines {
        let existing = system
            .read_to_string(&resolved)
            .wait()
            .with_context(|| format!("reading {} for partial write", resolved.display()))?;
        splice_lines(&existing, start, end, content)
    } else {
        String::from(content)
    };

    commit_markdown(system, config, &resolved, &content_to_parse, opts.create)
}

/// Shared markdown-commit tail for whole-document mutations.
///
/// Runs the exact integrity pipeline `write` uses on its markdown path:
/// parse the candidate content, enforce comment preservation against the
/// on-disk document (skipped when `create`), normalize frontmatter,
/// short-circuit byte-identical no-ops, then commit through the
/// post-verify subset gate ([`commit_with_verify`]). `resolved` must be a
/// path that has already passed sandbox resolution, the forbidden-target
/// check, and the visibility check; the op-guard (`pre_mutate_check_*`)
/// must already have run under the caller's own op name. This factoring
/// lets `replace` reuse the identical commit semantics without inheriting
/// `write`'s op name (so `deny write / allow replace` policies stay
/// independent).
///
/// # Errors
///
/// Surfaces parse failures, comment-preservation violations, frontmatter
/// errors, and the subset-gate refusal — the same diagnostics `write`
/// raises on its markdown path.
pub(crate) fn commit_markdown(
    system: &dyn System,
    config: &ResolvedConfig,
    resolved: &Path,
    content_to_parse: &str,
    create: bool,
) -> Result<WriteOutcome> {
    let new_doc = parser::parse(content_to_parse).context("parsing incoming content")?;

    // The doc's realm is the source of truth for the author gate.
    let realm_cfg = config.escalate_for_doc(system, resolved)?;

    let old_author = if create {
        None
    } else if let Ok(old_content) = system.read_to_string(resolved).wait() {
        let old_doc = parser::parse(&old_content).context("parsing existing document")?;
        check_comment_preservation(&old_doc, &new_doc)?;
        frontmatter::read_author(&old_doc)?
    } else {
        None
    };

    let mut final_doc = new_doc;
    frontmatter::ensure_frontmatter_authored(
        &mut final_doc,
        &realm_cfg,
        create,
        old_author.as_deref(),
    )?;

    // A byte-identical output skips the write and the verify gate: the file is already in the
    // verified state this payload would produce.
    let final_content = final_doc.to_markdown()?;
    if !create && is_byte_identical(system, resolved, final_content.as_bytes()) {
        return Ok(WriteOutcome::new(true));
    }

    commit_with_verify(system, &final_doc, &realm_cfg, resolved, |verified_doc| {
        let serialized = verified_doc.to_markdown()?;
        system
            .write(resolved, serialized.as_bytes(), Condition::None)
            .wait()
            .with_context(|| format!("writing {}", resolved.display()))?;
        Ok(())
    })?;

    Ok(WriteOutcome::new(false))
}

/// No-write projection of [`commit_markdown`].
///
/// Runs the identical integrity pipeline — parse, comment-preservation,
/// frontmatter normalization, byte-identical no-op detection, and the
/// post-verify subset gate — against an **existing** file, but never
/// touches disk. Returns `true` when the candidate content would change
/// the on-disk bytes, `false` when it is a no-op. Powers `replace
/// --dry-run`: a gate refusal surfaces as an `Err` exactly as it would on
/// a real commit, but no byte is written. `resolved` must already have
/// passed sandbox resolution, the forbidden-target check, and the
/// visibility check.
///
/// # Errors
///
/// Surfaces the same diagnostics [`commit_markdown`] raises on its
/// pre-write path: parse failures, comment-preservation violations,
/// frontmatter errors, and the subset-gate refusal.
pub(crate) fn project_commit_markdown(
    system: &dyn System,
    config: &ResolvedConfig,
    resolved: &Path,
    content_to_parse: &str,
) -> Result<bool> {
    let new_doc = parser::parse(content_to_parse).context("parsing incoming content")?;

    let realm_cfg = config.escalate_for_doc(system, resolved)?;

    let old_author = if let Ok(old_content) = system.read_to_string(resolved).wait() {
        let old_doc = parser::parse(&old_content).context("parsing existing document")?;
        check_comment_preservation(&old_doc, &new_doc)?;
        frontmatter::read_author(&old_doc)?
    } else {
        None
    };

    let mut final_doc = new_doc;
    frontmatter::ensure_frontmatter_authored(
        &mut final_doc,
        &realm_cfg,
        false,
        old_author.as_deref(),
    )?;

    let final_content = final_doc.to_markdown()?;
    if is_byte_identical(system, resolved, final_content.as_bytes()) {
        return Ok(false);
    }

    // The no-op closure runs the subset gate without writing.
    commit_with_verify(system, &final_doc, &realm_cfg, resolved, |_verified_doc| {
        Ok(())
    })?;

    Ok(true)
}

/// Pure projection of a `write` op: runs the same pipeline [`write`]
/// does up through `ensure_frontmatter`, but stops before invoking
/// [`commit_with_verify`] and never calls `system.write`.
///
/// Used by the `remargin plan write` subcommand to feed a
/// before/after pair into
/// [`crate::operations::plan::project_report`]. The returned
/// [`WriteProjection::Markdown::before`] is the on-disk document (empty
/// for `--create`), and `after` is the prospective document with
/// frontmatter normalized.
///
/// # Errors
///
/// Surfaces the same diagnostics [`write`] would on its pre-commit
/// path: invalid option combinations, sandbox escapes, allowlist
/// rejections, parse failures, and comment-preservation violations.
pub fn project_write(
    system: &dyn System,
    base_dir: &Path,
    path: &Path,
    content: &str,
    config: &ResolvedConfig,
    opts: WriteOptions,
) -> Result<WriteProjection> {
    ensure_not_forbidden_target(path)?;
    validate_write_opts(path, &opts)?;

    let resolved = if opts.create {
        let target = allowlist::resolve_sandboxed_create(
            system,
            base_dir,
            path,
            config.unrestricted,
            &config.trusted_roots,
        )?;
        if system.read_to_string(&target).wait().is_ok() {
            bail!(
                "file already exists (use write without --create): {}",
                path.display()
            );
        }
        target
    } else {
        allowlist::resolve_sandboxed(
            system,
            base_dir,
            path,
            config.unrestricted,
            &config.trusted_roots,
        )?
    };
    ensure_not_forbidden_target(&resolved)?;

    if !allowlist::is_visible(&resolved, false) {
        bail!("{}", allowlist::not_visible_message(path));
    }

    if opts.binary {
        return Ok(WriteProjection::Unsupported {
            reason: String::from("binary mode is not representable as a markdown plan"),
        });
    }
    if opts.raw {
        return Ok(WriteProjection::Unsupported {
            reason: String::from("raw mode is not representable as a markdown plan"),
        });
    }

    let content_to_parse: String = if let Some((start, end)) = opts.lines {
        let existing = system
            .read_to_string(&resolved)
            .wait()
            .with_context(|| format!("reading {} for partial write", resolved.display()))?;
        splice_lines(&existing, start, end, content)
    } else {
        String::from(content)
    };

    let new_doc = parser::parse(&content_to_parse).context("parsing incoming content")?;

    let realm_cfg = config.escalate_for_doc(system, &resolved)?;

    let (before, old_author) = if opts.create {
        (
            parser::parse("").context("parsing empty before-document for create")?,
            None,
        )
    } else {
        match system.read_to_string(&resolved).wait() {
            Ok(existing) => {
                let old_doc = parser::parse(&existing).context("parsing existing document")?;
                check_comment_preservation(&old_doc, &new_doc)?;
                let old_author = frontmatter::read_author(&old_doc)?;
                (old_doc, old_author)
            }
            Err(_) => (
                parser::parse("").context("parsing empty before-document")?,
                None,
            ),
        }
    };

    let mut after = new_doc;
    frontmatter::ensure_frontmatter_authored(
        &mut after,
        &realm_cfg,
        opts.create,
        old_author.as_deref(),
    )?;

    let after_bytes = after.to_markdown()?;
    let noop = !opts.create && is_byte_identical(system, &resolved, after_bytes.as_bytes());

    Ok(WriteProjection::Markdown {
        after,
        before,
        noop,
    })
}

/// True when the path's extension marks it as part of the markdown family
/// (`.md` or `.mdx`, case-insensitive). Frontmatter injection,
/// comment-preservation, and the post-mutation verify gate apply only to
/// these files.
fn is_markdown_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            let lower = ext.to_ascii_lowercase();
            lower == "md" || lower == "mdx"
        })
}

/// `true` when the on-disk bytes at `path` exactly match `new_bytes`. A missing file or a read
/// error returns `false`, so the caller falls through to a real write.
fn is_byte_identical(system: &dyn System, path: &Path, new_bytes: &[u8]) -> bool {
    system
        .read_to_string(path)
        .wait()
        .is_ok_and(|existing| existing.as_bytes() == new_bytes)
}

/// Validate mutually-exclusive `WriteOptions` combinations up front so
/// both CLI and MCP callers surface identical diagnostics.
fn validate_write_opts(path: &Path, opts: &WriteOptions) -> Result<()> {
    let is_md = is_markdown_extension(path);

    if opts.binary && is_md {
        bail!("binary mode is not supported for markdown files");
    }
    if opts.raw && is_md {
        bail!("raw mode is not supported for markdown files");
    }

    if let Some((start, end)) = opts.lines {
        if opts.create {
            bail!("--lines is incompatible with --create");
        }
        if opts.raw {
            bail!("--lines is incompatible with --raw");
        }
        if opts.binary {
            bail!("--lines is incompatible with --binary");
        }
        if start == 0 || start > end {
            bail!("--lines range is invalid: start={start}, end={end} (require 1 <= start <= end)");
        }
    }

    Ok(())
}

/// Enforce the comment-preservation invariant: every comment in
/// `old_doc` must still be present (by id and byte-for-byte checksum)
/// in `new_doc`, and no unexpected ids may have appeared.
fn check_comment_preservation(
    old_doc: &parser::ParsedDocument,
    new_doc: &parser::ParsedDocument,
) -> Result<()> {
    let old_ids: HashSet<&str> = old_doc.comment_ids();
    let new_ids: HashSet<&str> = new_doc.comment_ids();

    for old_id in &old_ids {
        if !new_ids.contains(old_id) {
            bail!("comment {old_id:?} was removed — preservation check failed");
        }
    }

    for new_id in &new_ids {
        if !old_ids.contains(new_id) {
            bail!("unexpected comment {new_id:?} appeared — preservation check failed");
        }
    }

    for old_comment in old_doc.comments() {
        if let Some(new_comment) = new_doc.find_comment(&old_comment.id)
            && new_comment.checksum != old_comment.checksum
        {
            bail!(
                "comment {:?} checksum was modified — preservation check failed",
                old_comment.id
            );
        }
    }

    Ok(())
}

/// Splice `replacement` into `existing` at 1-indexed inclusive range
/// `[start..=end]`, replacing those lines and leaving every other line
/// byte-identical. If `end` exceeds the line count of `existing`, the
/// range is clamped to the actual line count (matching how `get`
/// treats out-of-bounds ranges — the caller gets what's reasonable
/// rather than an error).
///
/// One trailing `\n` is stripped from `replacement` before splicing so
/// that `--lines 3-3 "new line"` and `--lines 3-3 "new line\n"` behave
/// identically — otherwise the trailing newline would introduce a
/// spurious empty line at the splice boundary.
pub(crate) fn splice_lines(existing: &str, start: usize, end: usize, replacement: &str) -> String {
    let existing_lines: Vec<&str> = existing.split('\n').collect();
    let line_count = existing_lines.len();

    // When `end` overshoots the file the splice runs to the end; when `start` does too, it is an
    // append.
    let start_idx = start.saturating_sub(1).min(line_count);
    let end_idx = end.min(line_count);

    let trimmed = replacement.strip_suffix('\n').unwrap_or(replacement);
    let replacement_lines: Vec<&str> = trimmed.split('\n').collect();

    let mut out: Vec<&str> = Vec::with_capacity(line_count + replacement_lines.len());
    out.extend_from_slice(&existing_lines[..start_idx]);
    out.extend_from_slice(&replacement_lines);
    if end_idx < line_count {
        out.extend_from_slice(&existing_lines[end_idx..]);
    }

    out.join("\n")
}

/// # Errors
///
/// Returns an error if the path escapes the sandbox or the file cannot be read or parsed.
pub fn metadata(
    system: &dyn System,
    base_dir: &Path,
    path: &Path,
    config: &ResolvedConfig,
) -> Result<DocumentMetadata> {
    let resolved = allowlist::resolve_sandboxed(
        system,
        base_dir,
        path,
        config.unrestricted,
        &config.trusted_roots,
    )?;
    config.ensure_can_read(system, &resolved)?;

    if !allowlist::is_visible(&resolved, false) {
        bail!("{}", allowlist::not_visible_message(path));
    }

    let mime_type = mime::mime_for_extension(&resolved);
    let binary = mime::is_binary_mime(mime_type);

    let size_bytes = system
        .metadata(&resolved)
        .wait()
        .with_context(|| format!("stat {}", resolved.display()))?
        .len;

    if binary {
        return Ok(DocumentMetadata {
            binary,
            comment_count: None,
            frontmatter: None,
            last_activity: None,
            line_count: None,
            mime: mime_type,
            path: resolved,
            pending_count: None,
            pending_for: Vec::new(),
            size_bytes,
        });
    }

    let content = system
        .read_to_string(&resolved)
        .wait()
        .with_context(|| format!("reading {}", resolved.display()))?;

    let line_count = content.split('\n').count();
    let doc = parser::parse(&content).context("parsing document")?;
    let comments = doc.comments();

    let comment_count = comments.len();
    let pending_count = comments.iter().filter(|cm| cm.is_pending()).count();

    let mut pending_for: Vec<String> = Vec::new();
    for cm in &comments {
        if !cm.is_pending() {
            continue;
        }
        for recipient in &cm.to {
            if cm.is_pending_for(recipient) && !pending_for.contains(recipient) {
                pending_for.push(recipient.clone());
            }
        }
    }
    pending_for.sort();

    let last_activity = comments
        .iter()
        .map(|cm| cm.ts)
        .max()
        .map(|ts| parser::rfc3339_z(&ts));

    let fm = extract_frontmatter(&content);

    Ok(DocumentMetadata {
        binary,
        comment_count: Some(comment_count),
        frontmatter: fm,
        last_activity,
        line_count: Some(line_count),
        mime: mime_type,
        path: resolved,
        pending_count: Some(pending_count),
        pending_for,
        size_bytes,
    })
}

fn extract_frontmatter(content: &str) -> Option<serde_yaml::Value> {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        return None;
    }

    let lines: Vec<&str> = content.split('\n').collect();
    let opener = lines.iter().position(|line| line.trim() == "---")?;
    let closer = lines
        .iter()
        .enumerate()
        .skip(opener + 1)
        .find(|(_, line)| line.trim() == "---")
        .map(|(i, _)| i)?;

    let yaml_str: String = lines[opener + 1..closer].join("\n");
    serde_yaml::from_str(&yaml_str).ok()
}

fn get_remargin_metadata(system: &dyn System, path: &Path) -> (Option<u32>, Option<String>) {
    let Ok(content) = system.read_to_string(path).wait() else {
        return (None, None);
    };

    let Ok(doc) = parser::parse(&content) else {
        return (None, None);
    };

    let comments = doc.comments();
    if comments.is_empty() {
        return (None, None);
    }

    let pending = comments.iter().filter(|cm| cm.is_pending()).count();
    let last_activity = comments
        .iter()
        .map(|cm| cm.ts)
        .max()
        .map(|ts| parser::rfc3339_z(&ts));

    (u32::try_from(pending).ok(), last_activity)
}
