//! `aedit` — standalone, cross-platform atomic file editor for agents and humans (Layer 2).
//!
//! Pure POSIX/Windows CLI with ZERO coupling to `anix-core` (`$ANIX_WAL`/`$ANIX_CTL`) or
//! `anix-agent`: reads edit instructions from CLI args or `stdin`, validates matches strictly
//! before writing (all-or-nothing atomic updates preserving CRLF/BOM/permissions), and emits
//! standard unified diff to `stdout`.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode as StdExitCode;

use uuid::Uuid;

const MAX_DIFF_PREVIEW_LINES: usize = 120;
const DIFF_CONTEXT_LINES: usize = 3;
const MAX_LCS_CELLS: usize = 2_000_000;

const USAGE: &str = "\
Usage:
  aedit write <PATH> [--create-only] [--dry-run]
      Write UTF-8 content from stdin to <PATH> (creates parent dirs).

  aedit replace <PATH> [--old <TEXT> --new <TEXT>] [--all] [--dry-run]
      Replace exact match(es) in <PATH>. Without --old/--new, reads one or more
      SEARCH/REPLACE blocks from stdin:
        <<<<<<< SEARCH
        old lines
        =======
        new lines
        >>>>>>> REPLACE

  aedit patch [--dry-run]
      Atomically apply a multi-file patch from stdin (supports both
      `*** Begin Patch` blocks and standard unified diffs).

Options:
  --create-only   (write) Fail if <PATH> already exists
  --all           (replace) Replace every occurrence instead of requiring a unique match
  --dry-run       Validate and print unified diff without modifying files on disk
  -h, --help      Show this help message
  -V, --version   Show version";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEnding {
    Lf,
    Crlf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadedFile {
    text: String,
    ending: LineEnding,
    had_bom: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchReplaceBlock {
    search_lines: Vec<String>,
    replace_lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PatchOp {
    Add {
        path: PathBuf,
        content: String,
    },
    Delete {
        path: PathBuf,
    },
    Update {
        path: PathBuf,
        move_to: Option<PathBuf>,
        hunks: Vec<PatchHunk>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PatchHunk {
    context_hint: Option<String>,
    old_start_hint: Option<usize>,
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    at_eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlannedChange {
    Write {
        path: PathBuf,
        existed: bool,
        old_text: String,
        new_text: String,
        raw_bytes: Vec<u8>,
    },
    Delete {
        path: PathBuf,
        old_text: String,
    },
    Move {
        from: PathBuf,
        to: PathBuf,
        old_text: String,
        new_text: String,
        raw_bytes: Vec<u8>,
    },
}

fn main() -> StdExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return StdExitCode::SUCCESS;
    }
    if args.len() == 1 && (args[0] == "-V" || args[0] == "--version") {
        println!("aedit {}", env!("CARGO_PKG_VERSION"));
        return StdExitCode::SUCCESS;
    }

    let sub = args[0].as_str();
    let rest = &args[1..];
    let res = match sub {
        "write" => cmd_write(rest),
        "replace" => cmd_replace(rest),
        "patch" => cmd_patch(rest),
        other => Err((2, format!("unknown subcommand `{other}`\n\n{USAGE}"))),
    };

    match res {
        Ok(output) => {
            if !output.is_empty() {
                print!("{output}");
                if !output.ends_with('\n') {
                    println!();
                }
            }
            StdExitCode::SUCCESS
        }
        Err((code, msg)) => {
            eprintln!("aedit: {msg}");
            StdExitCode::from(code)
        }
    }
}

fn read_stdin_utf8() -> Result<String, (u8, String)> {
    let mut bytes = Vec::new();
    io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|e| (1, format!("failed reading stdin: {e}")))?;
    String::from_utf8(bytes).map_err(|_| (1, "stdin is not valid UTF-8".to_owned()))
}

fn load_utf8_file(path: &Path) -> Result<LoadedFile, (u8, String)> {
    let bytes =
        fs::read(path).map_err(|e| (1, format!("failed reading `{}`: {e}", display_path(path))))?;
    if bytes.contains(&0) {
        return Err((
            1,
            format!("refusing to edit binary file `{}`", display_path(path)),
        ));
    }
    let raw = String::from_utf8(bytes).map_err(|_| {
        (
            1,
            format!("refusing to edit non-UTF-8 file `{}`", display_path(path)),
        )
    })?;
    let (had_bom, without_bom) = match raw.strip_prefix('\u{FEFF}') {
        Some(stripped) => (true, stripped),
        None => (false, raw.as_str()),
    };
    let ending = if without_bom.contains("\r\n") {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    };
    let text = normalize_newlines(without_bom);
    Ok(LoadedFile {
        text,
        ending,
        had_bom,
    })
}

fn encode_file_bytes(text: &str, ending: LineEnding, bom: bool) -> Vec<u8> {
    let mut out = String::with_capacity(text.len() + if bom { 3 } else { 0 });
    if bom {
        out.push('\u{FEFF}');
    }
    match ending {
        LineEnding::Lf => out.push_str(text),
        LineEnding::Crlf => out.push_str(&text.replace('\n', "\r\n")),
    }
    out.into_bytes()
}

fn normalize_newlines(s: &str) -> String {
    if s.contains('\r') {
        s.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        s.to_owned()
    }
}

fn display_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), (u8, String)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| {
        (
            1,
            format!("failed creating directory `{}`: {e}", display_path(parent)),
        )
    })?;

    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let tmp = parent.join(format!(".aedit.{}.tmp", Uuid::new_v4().simple()));
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
        drop(f);
        if let Some(perms) = existing_perms {
            let _ = fs::set_permissions(&tmp, perms);
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err((1, format!("failed writing `{}`: {err}", display_path(path))));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: write
// ---------------------------------------------------------------------------

fn cmd_write(args: &[String]) -> Result<String, (u8, String)> {
    let mut path: Option<PathBuf> = None;
    let mut create_only = false;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--create-only" => create_only = true,
            "--dry-run" | "--check" => dry_run = true,
            flag if flag.starts_with('-') => {
                return Err((2, format!("unknown option `{flag}` for `write`")));
            }
            val => {
                if path.is_some() {
                    return Err((2, format!("unexpected extra argument `{val}`")));
                }
                path = Some(PathBuf::from(val));
            }
        }
        i += 1;
    }

    let path = path.ok_or_else(|| (2, "missing <PATH> for `write`".to_owned()))?;
    let stdin_raw = read_stdin_utf8()?;
    run_write(&path, &stdin_raw, create_only, dry_run)
}

fn run_write(
    path: &Path,
    raw_content: &str,
    create_only: bool,
    dry_run: bool,
) -> Result<String, (u8, String)> {
    let existed = path.exists();
    if create_only && existed {
        return Err((
            1,
            format!(
                "`{}` already exists (--create-only set)",
                display_path(path)
            ),
        ));
    }

    let (old_text, ending, had_bom) = if existed {
        let loaded = load_utf8_file(path)?;
        (loaded.text, loaded.ending, loaded.had_bom)
    } else {
        let ending = if raw_content.contains("\r\n") {
            LineEnding::Crlf
        } else {
            LineEnding::Lf
        };
        (String::new(), ending, false)
    };

    let new_text = normalize_newlines(raw_content.strip_prefix('\u{FEFF}').unwrap_or(raw_content));
    let out_bytes = encode_file_bytes(&new_text, ending, had_bom);

    if !dry_run {
        atomic_write_file(path, &out_bytes)?;
    }

    if existed && old_text == new_text {
        return Ok(format!("[aedit] `{}` unchanged", display_path(path)));
    }

    let p = display_path(path);
    let diff = format_unified_diff(
        existed.then_some(p.as_str()),
        Some(p.as_str()),
        &old_text,
        &new_text,
    );
    Ok(diff)
}

// ---------------------------------------------------------------------------
// Subcommand: replace
// ---------------------------------------------------------------------------

fn cmd_replace(args: &[String]) -> Result<String, (u8, String)> {
    let mut path: Option<PathBuf> = None;
    let mut old_arg: Option<String> = None;
    let mut new_arg: Option<String> = None;
    let mut replace_all = false;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--old" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| (2, "`--old` requires a value".to_owned()))?;
                old_arg = Some(v.clone());
            }
            "--new" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| (2, "`--new` requires a value".to_owned()))?;
                new_arg = Some(v.clone());
            }
            "--all" => replace_all = true,
            "--dry-run" | "--check" => dry_run = true,
            flag if flag.starts_with('-') => {
                return Err((2, format!("unknown option `{flag}` for `replace`")));
            }
            val => {
                if path.is_some() {
                    return Err((2, format!("unexpected extra argument `{val}`")));
                }
                path = Some(PathBuf::from(val));
            }
        }
        i += 1;
    }

    let path = path.ok_or_else(|| (2, "missing <PATH> for `replace`".to_owned()))?;
    match (old_arg, new_arg) {
        (Some(old_s), Some(new_s)) => {
            run_replace_literal(&path, &old_s, &new_s, replace_all, dry_run)
        }
        (Some(_), None) | (None, Some(_)) => Err((
            2,
            "`--old` and `--new` must be provided together".to_owned(),
        )),
        (None, None) => {
            let stdin_raw = read_stdin_utf8()?;
            run_replace_blocks(&path, &stdin_raw, replace_all, dry_run)
        }
    }
}

fn run_replace_literal(
    path: &Path,
    old_raw: &str,
    new_raw: &str,
    replace_all: bool,
    dry_run: bool,
) -> Result<String, (u8, String)> {
    let old_s = normalize_newlines(old_raw);
    let new_s = normalize_newlines(new_raw);
    if old_s.is_empty() {
        return Err((2, "`--old` must not be empty".to_owned()));
    }
    let loaded = load_utf8_file(path)?;
    let matches: Vec<usize> = loaded
        .text
        .match_indices(&old_s)
        .map(|(idx, _)| idx)
        .collect();
    if matches.is_empty() {
        return Err((
            1,
            format!("search text not found in `{}`", display_path(path)),
        ));
    }
    if matches.len() > 1 && !replace_all {
        let lines: Vec<String> = matches
            .iter()
            .map(|&off| line_number_at_offset(&loaded.text, off).to_string())
            .collect();
        return Err((
            1,
            format!(
                "search text matched {} times in `{}` (lines {}); provide more context or pass `--all`",
                matches.len(),
                display_path(path),
                lines.join(", ")
            ),
        ));
    }

    let new_text = if replace_all {
        loaded.text.replace(&old_s, &new_s)
    } else {
        let idx = matches[0];
        let mut out = String::with_capacity(loaded.text.len() + new_s.len());
        out.push_str(&loaded.text[..idx]);
        out.push_str(&new_s);
        out.push_str(&loaded.text[idx + old_s.len()..]);
        out
    };

    if !dry_run {
        let bytes = encode_file_bytes(&new_text, loaded.ending, loaded.had_bom);
        atomic_write_file(path, &bytes)?;
    }

    if loaded.text == new_text {
        return Ok(format!("[aedit] `{}` unchanged", display_path(path)));
    }
    let p = display_path(path);
    Ok(format_unified_diff(
        Some(p.as_str()),
        Some(p.as_str()),
        &loaded.text,
        &new_text,
    ))
}

fn parse_search_replace_blocks(stdin_raw: &str) -> Result<Vec<SearchReplaceBlock>, (u8, String)> {
    let text = normalize_newlines(stdin_raw);
    let mut blocks = Vec::new();
    let mut lines = text.lines().enumerate().peekable();

    while let Some((line_idx, line)) = lines.next() {
        if line.trim().is_empty() {
            continue;
        }
        if !(line == "<<<<<<< SEARCH" || line == "<<<<<<<") {
            return Err((
                2,
                format!(
                    "expected `<<<<<<< SEARCH` at stdin line {}, found `{}`",
                    line_idx + 1,
                    line
                ),
            ));
        }

        let mut search_lines = Vec::new();
        let mut found_sep = false;
        for (_, l) in lines.by_ref() {
            if l == "=======" {
                found_sep = true;
                break;
            }
            search_lines.push(l.to_owned());
        }
        if !found_sep {
            return Err((
                2,
                format!(
                    "unterminated SEARCH block starting at stdin line {} (missing `=======`)",
                    line_idx + 1
                ),
            ));
        }
        if search_lines.is_empty() {
            return Err((
                2,
                format!("empty SEARCH block starting at stdin line {}", line_idx + 1),
            ));
        }

        let mut replace_lines = Vec::new();
        let mut found_end = false;
        for (_, l) in lines.by_ref() {
            if l == ">>>>>>> REPLACE" || l == ">>>>>>>" {
                found_end = true;
                break;
            }
            replace_lines.push(l.to_owned());
        }
        if !found_end {
            return Err((
                2,
                format!(
                    "unterminated REPLACE block starting at stdin line {} (missing `>>>>>>> REPLACE`)",
                    line_idx + 1
                ),
            ));
        }

        blocks.push(SearchReplaceBlock {
            search_lines,
            replace_lines,
        });
    }

    if blocks.is_empty() {
        return Err((
            2,
            "no SEARCH/REPLACE blocks found on stdin (expected `<<<<<<< SEARCH` ... `=======` ... `>>>>>>> REPLACE`)"
                .to_owned(),
        ));
    }
    Ok(blocks)
}

fn run_replace_blocks(
    path: &Path,
    stdin_raw: &str,
    replace_all: bool,
    dry_run: bool,
) -> Result<String, (u8, String)> {
    let blocks = parse_search_replace_blocks(stdin_raw)?;
    let loaded = load_utf8_file(path)?;
    let (mut cur_lines, mut trailing_nl) = split_lines_preserving_trailing(&loaded.text);

    for (bidx, blk) in blocks.iter().enumerate() {
        let positions = find_line_slice_matches(&cur_lines, &blk.search_lines);
        if positions.is_empty() {
            let trimmed_hint = find_trimmed_line_hint(&cur_lines, &blk.search_lines)
                .map(|ln| format!(" (hint: similar lines at line {ln} differ in whitespace)"))
                .unwrap_or_default();
            return Err((
                1,
                format!(
                    "block #{}: search text not found in `{}`{trimmed_hint}",
                    bidx + 1,
                    display_path(path)
                ),
            ));
        }
        if positions.len() > 1 && !replace_all {
            let line_nums: Vec<String> = positions.iter().map(|&p| (p + 1).to_string()).collect();
            return Err((
                1,
                format!(
                    "block #{}: matched {} times in `{}` (lines {}); include more context or pass `--all`",
                    bidx + 1,
                    positions.len(),
                    display_path(path),
                    line_nums.join(", ")
                ),
            ));
        }

        if replace_all {
            let mut next = Vec::with_capacity(cur_lines.len());
            let mut pos = 0usize;
            let needle_len = blk.search_lines.len();
            while pos < cur_lines.len() {
                if pos + needle_len <= cur_lines.len()
                    && cur_lines[pos..pos + needle_len] == blk.search_lines[..]
                {
                    next.extend(blk.replace_lines.iter().cloned());
                    pos += needle_len;
                } else {
                    next.push(cur_lines[pos].clone());
                    pos += 1;
                }
            }
            cur_lines = next;
        } else {
            let at = positions[0];
            cur_lines.splice(
                at..at + blk.search_lines.len(),
                blk.replace_lines.iter().cloned(),
            );
        }
        if cur_lines.is_empty() {
            trailing_nl = false;
        }
    }

    let new_text = join_lines_preserving_trailing(&cur_lines, trailing_nl);
    if !dry_run {
        let bytes = encode_file_bytes(&new_text, loaded.ending, loaded.had_bom);
        atomic_write_file(path, &bytes)?;
    }

    if loaded.text == new_text {
        return Ok(format!("[aedit] `{}` unchanged", display_path(path)));
    }
    let p = display_path(path);
    Ok(format_unified_diff(
        Some(p.as_str()),
        Some(p.as_str()),
        &loaded.text,
        &new_text,
    ))
}

// ---------------------------------------------------------------------------
// Subcommand: patch (Codex-style `*** Begin Patch` + Standard Unified Diff)
// ---------------------------------------------------------------------------

fn cmd_patch(args: &[String]) -> Result<String, (u8, String)> {
    let mut dry_run = false;
    for arg in args {
        match arg.as_str() {
            "--dry-run" | "--check" => dry_run = true,
            other => return Err((2, format!("unknown option `{other}` for `patch`"))),
        }
    }
    let stdin_raw = read_stdin_utf8()?;
    run_patch(&stdin_raw, dry_run)
}

fn run_patch(stdin_raw: &str, dry_run: bool) -> Result<String, (u8, String)> {
    let normalized = normalize_newlines(stdin_raw);
    let ops = if normalized.lines().any(|l| l.trim() == "*** Begin Patch") {
        parse_begin_patch(&normalized)?
    } else {
        parse_unified_diff_patch(&normalized)?
    };
    if ops.is_empty() {
        return Err((2, "patch contained no file operations".to_owned()));
    }

    // Phase 1: Validate & compute every file change in memory (all-or-nothing).
    let mut planned: Vec<PlannedChange> = Vec::with_capacity(ops.len());
    // Track virtual state so sequential ops on the same file compose cleanly.
    let mut virtual_files: BTreeMap<PathBuf, Option<LoadedFile>> = BTreeMap::new();

    for op in ops {
        match op {
            PatchOp::Add { path, content } => {
                let exists = match virtual_files.get(&path) {
                    Some(slot) => slot.is_some(),
                    None => path.exists(),
                };
                if exists {
                    return Err((
                        1,
                        format!("cannot add `{}`: file already exists", display_path(&path)),
                    ));
                }
                let raw_bytes = encode_file_bytes(&content, LineEnding::Lf, false);
                virtual_files.insert(
                    path.clone(),
                    Some(LoadedFile {
                        text: content.clone(),
                        ending: LineEnding::Lf,
                        had_bom: false,
                    }),
                );
                planned.push(PlannedChange::Write {
                    path,
                    existed: false,
                    old_text: String::new(),
                    new_text: content,
                    raw_bytes,
                });
            }
            PatchOp::Delete { path } => {
                let loaded = match virtual_files.get(&path) {
                    Some(Some(f)) => f.clone(),
                    Some(None) => {
                        return Err((
                            1,
                            format!("cannot delete `{}`: already deleted", display_path(&path)),
                        ));
                    }
                    None => load_utf8_file(&path)?,
                };
                virtual_files.insert(path.clone(), None);
                planned.push(PlannedChange::Delete {
                    path,
                    old_text: loaded.text,
                });
            }
            PatchOp::Update {
                path,
                move_to,
                hunks,
            } => {
                let loaded = match virtual_files.get(&path) {
                    Some(Some(f)) => f.clone(),
                    Some(None) => {
                        return Err((
                            1,
                            format!("cannot update `{}`: file was deleted", display_path(&path)),
                        ));
                    }
                    None => load_utf8_file(&path)?,
                };
                let new_text = apply_hunks_to_text(&path, &loaded.text, &hunks)?;
                let raw_bytes = encode_file_bytes(&new_text, loaded.ending, loaded.had_bom);
                if let Some(dest) = move_to {
                    if dest != path {
                        let dest_exists = match virtual_files.get(&dest) {
                            Some(slot) => slot.is_some(),
                            None => dest.exists(),
                        };
                        if dest_exists {
                            return Err((
                                1,
                                format!(
                                    "cannot move `{}` to `{}`: destination already exists",
                                    display_path(&path),
                                    display_path(&dest)
                                ),
                            ));
                        }
                        virtual_files.insert(path.clone(), None);
                        virtual_files.insert(
                            dest.clone(),
                            Some(LoadedFile {
                                text: new_text.clone(),
                                ending: loaded.ending,
                                had_bom: loaded.had_bom,
                            }),
                        );
                        planned.push(PlannedChange::Move {
                            from: path,
                            to: dest,
                            old_text: loaded.text,
                            new_text,
                            raw_bytes,
                        });
                        continue;
                    }
                }
                virtual_files.insert(
                    path.clone(),
                    Some(LoadedFile {
                        text: new_text.clone(),
                        ending: loaded.ending,
                        had_bom: loaded.had_bom,
                    }),
                );
                planned.push(PlannedChange::Write {
                    path,
                    existed: true,
                    old_text: loaded.text,
                    new_text,
                    raw_bytes,
                });
            }
        }
    }

    // Phase 2: Commit to disk (unless --dry-run) and collect unified diff output.
    let mut diffs = Vec::new();
    for change in planned {
        match change {
            PlannedChange::Write {
                path,
                existed,
                old_text,
                new_text,
                raw_bytes,
            } => {
                if !dry_run {
                    atomic_write_file(&path, &raw_bytes)?;
                }
                let p = display_path(&path);
                if existed && old_text == new_text {
                    continue;
                }
                diffs.push(format_unified_diff(
                    if existed { Some(p.as_str()) } else { None },
                    Some(p.as_str()),
                    &old_text,
                    &new_text,
                ));
            }
            PlannedChange::Delete { path, old_text } => {
                if !dry_run {
                    fs::remove_file(&path).map_err(|e| {
                        (1, format!("failed deleting `{}`: {e}", display_path(&path)))
                    })?;
                }
                let p = display_path(&path);
                diffs.push(format_unified_diff(Some(p.as_str()), None, &old_text, ""));
            }
            PlannedChange::Move {
                from,
                to,
                old_text,
                new_text,
                raw_bytes,
            } => {
                if !dry_run {
                    atomic_write_file(&to, &raw_bytes)?;
                    fs::remove_file(&from).map_err(|e| {
                        (
                            1,
                            format!(
                                "moved to `{}`, but failed removing old `{}`: {e}",
                                display_path(&to),
                                display_path(&from)
                            ),
                        )
                    })?;
                }
                let from_s = display_path(&from);
                let to_s = display_path(&to);
                let mut block = format!("rename from {from_s}\nrename to {to_s}\n");
                block.push_str(&format_unified_diff(
                    Some(from_s.as_str()),
                    Some(to_s.as_str()),
                    &old_text,
                    &new_text,
                ));
                diffs.push(block);
            }
        }
    }

    if diffs.is_empty() {
        Ok("[aedit] patch produced no changes".to_owned())
    } else {
        Ok(diffs.join("\n"))
    }
}

fn parse_begin_patch(text: &str) -> Result<Vec<PatchOp>, (u8, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(start_idx) = lines.iter().position(|l| l.trim() == "*** Begin Patch") else {
        return Err((2, "missing `*** Begin Patch`".to_owned()));
    };
    let mut i = start_idx + 1;
    let mut ops = Vec::new();
    let mut saw_end = false;

    while i < lines.len() {
        let line = lines[i];
        if line.trim() == "*** End Patch" {
            saw_end = true;
            break;
        }
        if line.trim().is_empty() {
            i += 1;
            continue;
        }

        if let Some(rest) = line.strip_prefix("*** Add File:") {
            let path = parse_patch_path(rest, i + 1)?;
            i += 1;
            let mut added_lines = Vec::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                if let Some(body) = lines[i].strip_prefix('+') {
                    added_lines.push(body);
                } else {
                    return Err((
                        2,
                        format!(
                            "line {}: expected `+` line inside `*** Add File: {}`, got `{}`",
                            i + 1,
                            display_path(&path),
                            lines[i]
                        ),
                    ));
                }
                i += 1;
            }
            let content = if added_lines.is_empty() {
                String::new()
            } else {
                format!("{}\n", added_lines.join("\n"))
            };
            ops.push(PatchOp::Add { path, content });
        } else if let Some(rest) = line.strip_prefix("*** Delete File:") {
            let path = parse_patch_path(rest, i + 1)?;
            ops.push(PatchOp::Delete { path });
            i += 1;
        } else if let Some(rest) = line.strip_prefix("*** Update File:") {
            let path = parse_patch_path(rest, i + 1)?;
            i += 1;
            let move_to = if i < lines.len() {
                if let Some(m) = lines[i].strip_prefix("*** Move to:") {
                    i += 1;
                    Some(parse_patch_path(m, i)?)
                } else {
                    None
                }
            } else {
                None
            };

            let mut hunks = Vec::new();
            while i < lines.len() && !is_begin_patch_directive(lines[i]) {
                if lines[i].starts_with("@@") {
                    let header = lines[i].trim_start_matches("@@").trim();
                    let context_hint = if header.is_empty() {
                        None
                    } else {
                        Some(header.to_owned())
                    };
                    i += 1;
                    let mut old_lines = Vec::new();
                    let mut new_lines = Vec::new();
                    let mut at_eof = false;
                    while i < lines.len()
                        && !lines[i].starts_with("@@")
                        && !is_begin_patch_directive(lines[i])
                    {
                        let l = lines[i];
                        if l.trim() == "*** End of File" {
                            at_eof = true;
                            i += 1;
                            break;
                        }
                        if let Some(body) = l.strip_prefix(' ') {
                            old_lines.push(body.to_owned());
                            new_lines.push(body.to_owned());
                        } else if let Some(body) = l.strip_prefix('-') {
                            old_lines.push(body.to_owned());
                        } else if let Some(body) = l.strip_prefix('+') {
                            new_lines.push(body.to_owned());
                        } else if l.is_empty() {
                            old_lines.push(String::new());
                            new_lines.push(String::new());
                        } else {
                            return Err((
                                2,
                                format!(
                                    "line {}: unexpected line in hunk for `{}`: `{l}`",
                                    i + 1,
                                    display_path(&path)
                                ),
                            ));
                        }
                        i += 1;
                    }
                    hunks.push(PatchHunk {
                        context_hint,
                        old_start_hint: None,
                        old_lines,
                        new_lines,
                        at_eof,
                    });
                } else if lines[i].trim().is_empty() {
                    i += 1;
                } else {
                    return Err((
                        2,
                        format!(
                            "line {}: expected `@@` hunk inside `*** Update File: {}`, got `{}`",
                            i + 1,
                            display_path(&path),
                            lines[i]
                        ),
                    ));
                }
            }
            if hunks.is_empty() && move_to.is_none() {
                return Err((
                    2,
                    format!("`*** Update File: {}` has no hunks", display_path(&path)),
                ));
            }
            ops.push(PatchOp::Update {
                path,
                move_to,
                hunks,
            });
        } else {
            return Err((
                2,
                format!("line {}: unexpected patch directive `{line}`", i + 1),
            ));
        }
    }

    if !saw_end {
        return Err((2, "missing `*** End Patch` terminator".to_owned()));
    }
    Ok(ops)
}

fn is_begin_patch_directive(line: &str) -> bool {
    line.starts_with("*** Update File:")
        || line.starts_with("*** Add File:")
        || line.starts_with("*** Delete File:")
        || line.trim() == "*** End Patch"
}

fn parse_patch_path(raw: &str, line_num: usize) -> Result<PathBuf, (u8, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err((2, format!("line {line_num}: empty file path")));
    }
    Ok(PathBuf::from(trimmed))
}

fn parse_unified_diff_patch(text: &str) -> Result<Vec<PatchOp>, (u8, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    let mut ops = Vec::new();

    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("--- ") {
            let old_hdr = strip_diff_header_path(line.trim_start_matches("--- "));
            i += 1;
            if i >= lines.len() || !lines[i].starts_with("+++ ") {
                return Err((2, format!("line {}: expected `+++ ` after `--- `", i + 1)));
            }
            let new_hdr = strip_diff_header_path(lines[i].trim_start_matches("+++ "));
            i += 1;

            let mut hunks = Vec::new();
            while i < lines.len()
                && !lines[i].starts_with("--- ")
                && !lines[i].starts_with("diff --git ")
            {
                if lines[i].starts_with("@@") {
                    let old_start_hint = parse_unified_old_start(lines[i]);
                    i += 1;
                    let mut old_lines = Vec::new();
                    let mut new_lines = Vec::new();
                    while i < lines.len()
                        && !lines[i].starts_with("@@")
                        && !lines[i].starts_with("--- ")
                        && !lines[i].starts_with("diff --git ")
                    {
                        let l = lines[i];
                        if l.starts_with("\\ No newline at end of file") {
                            i += 1;
                            continue;
                        }
                        if let Some(body) = l.strip_prefix(' ') {
                            old_lines.push(body.to_owned());
                            new_lines.push(body.to_owned());
                        } else if let Some(body) = l.strip_prefix('-') {
                            old_lines.push(body.to_owned());
                        } else if let Some(body) = l.strip_prefix('+') {
                            new_lines.push(body.to_owned());
                        } else if l.is_empty() {
                            old_lines.push(String::new());
                            new_lines.push(String::new());
                        } else {
                            break;
                        }
                        i += 1;
                    }
                    hunks.push(PatchHunk {
                        context_hint: None,
                        old_start_hint,
                        old_lines,
                        new_lines,
                        at_eof: false,
                    });
                } else {
                    i += 1;
                }
            }

            if old_hdr == "/dev/null" {
                if new_hdr == "/dev/null" {
                    continue;
                }
                let added: Vec<String> = hunks
                    .into_iter()
                    .flat_map(|h| h.new_lines.into_iter())
                    .collect();
                let content = if added.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", added.join("\n"))
                };
                ops.push(PatchOp::Add {
                    path: PathBuf::from(new_hdr),
                    content,
                });
            } else if new_hdr == "/dev/null" {
                ops.push(PatchOp::Delete {
                    path: PathBuf::from(old_hdr),
                });
            } else {
                let move_to = if old_hdr != new_hdr {
                    Some(PathBuf::from(&new_hdr))
                } else {
                    None
                };
                ops.push(PatchOp::Update {
                    path: PathBuf::from(old_hdr),
                    move_to,
                    hunks,
                });
            }
        } else {
            i += 1;
        }
    }

    if ops.is_empty() {
        return Err((
            2,
            "unrecognized patch format on stdin (expected `*** Begin Patch` or unified diff `--- `/`+++ `)"
                .to_owned(),
        ));
    }
    Ok(ops)
}

fn strip_diff_header_path(raw: &str) -> String {
    let trimmed = raw.split('\t').next().unwrap_or(raw).trim();
    if trimmed == "/dev/null" {
        return "/dev/null".to_owned();
    }
    trimmed
        .strip_prefix("a/")
        .or_else(|| trimmed.strip_prefix("b/"))
        .unwrap_or(trimmed)
        .to_owned()
}

fn parse_unified_old_start(header: &str) -> Option<usize> {
    let after = header.strip_prefix("@@ -")?;
    let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    let one_based: usize = num_str.parse().ok()?;
    Some(one_based.saturating_sub(1))
}

fn apply_hunks_to_text(
    path: &Path,
    original: &str,
    hunks: &[PatchHunk],
) -> Result<String, (u8, String)> {
    let (mut cur_lines, mut trailing_nl) = split_lines_preserving_trailing(original);
    let mut cursor: usize = 0;

    for (hidx, hunk) in hunks.iter().enumerate() {
        if hunk.old_lines.is_empty() {
            // Pure insertion (into empty file or at EOF/hint).
            let insert_at = if hunk.at_eof {
                cur_lines.len()
            } else if let Some(hint) = hunk.old_start_hint {
                hint.min(cur_lines.len())
            } else {
                cur_lines.len()
            };
            cur_lines.splice(insert_at..insert_at, hunk.new_lines.iter().cloned());
            cursor = insert_at + hunk.new_lines.len();
            if !cur_lines.is_empty() {
                trailing_nl = true;
            }
            continue;
        }

        // Narrow search start if a `@@ <context_hint>` anchor was supplied.
        let mut search_from = cursor;
        if let Some(ref anchor) = hunk.context_hint {
            if let Some(rel) = cur_lines[cursor..]
                .iter()
                .position(|l| l.trim() == anchor.trim() || l.contains(anchor.as_str()))
            {
                search_from = cursor + rel;
            } else if let Some(abs) = cur_lines
                .iter()
                .position(|l| l.trim() == anchor.trim() || l.contains(anchor.as_str()))
            {
                search_from = abs;
            }
        }

        let chosen = locate_hunk(
            &cur_lines,
            &hunk.old_lines,
            search_from,
            hunk.old_start_hint,
            hunk.at_eof,
        )
        .map_err(|reason| {
            (
                1,
                format!(
                    "hunk #{} in `{}` failed: {reason}",
                    hidx + 1,
                    display_path(path)
                ),
            )
        })?;

        cur_lines.splice(
            chosen..chosen + hunk.old_lines.len(),
            hunk.new_lines.iter().cloned(),
        );
        cursor = chosen + hunk.new_lines.len();
        if cur_lines.is_empty() {
            trailing_nl = false;
        }
    }

    Ok(join_lines_preserving_trailing(&cur_lines, trailing_nl))
}

fn locate_hunk(
    haystack: &[String],
    needle: &[String],
    search_from: usize,
    old_start_hint: Option<usize>,
    at_eof: bool,
) -> Result<usize, String> {
    if at_eof && haystack.len() >= needle.len() {
        let eof_pos = haystack.len() - needle.len();
        if haystack[eof_pos..] == *needle {
            return Ok(eof_pos);
        }
    }

    // 1. Exact unified-diff line hint if present.
    if let Some(hint) = old_start_hint
        && hint + needle.len() <= haystack.len()
        && haystack[hint..hint + needle.len()] == *needle
    {
        return Ok(hint);
    }

    // 2. Forward matches at or after `search_from`.
    let forward: Vec<usize> = find_line_slice_matches(haystack, needle)
        .into_iter()
        .filter(|&p| p >= search_from)
        .collect();
    if forward.len() == 1 {
        return Ok(forward[0]);
    }
    if forward.len() > 1 {
        if let Some(hint) = old_start_hint {
            // Pick closest match to unified diff hint when uniquely closest.
            let mut scored: Vec<(usize, usize)> =
                forward.iter().map(|&p| (p.abs_diff(hint), p)).collect();
            scored.sort_unstable();
            if scored[0].0 < scored[1].0 {
                return Ok(scored[0].1);
            }
        }
        let nums: Vec<String> = forward.iter().map(|&p| (p + 1).to_string()).collect();
        return Err(format!(
            "ambiguous match at lines {}; add more context lines",
            nums.join(", ")
        ));
    }

    // 3. Fallback to full-file unique match (in case hunks were ordered out of line order).
    let all = find_line_slice_matches(haystack, needle);
    if all.len() == 1 {
        return Ok(all[0]);
    }
    if all.len() > 1 {
        let nums: Vec<String> = all.iter().map(|&p| (p + 1).to_string()).collect();
        return Err(format!(
            "ambiguous match at lines {}; add more context lines",
            nums.join(", ")
        ));
    }

    let hint = find_trimmed_line_hint(haystack, needle)
        .map(|ln| format!(" (similar lines at line {ln} differ in whitespace)"))
        .unwrap_or_default();
    Err(format!("context lines not found{hint}"))
}

// ---------------------------------------------------------------------------
// Line Helpers & Pure-Rust Unified Diff Generator
// ---------------------------------------------------------------------------

fn split_lines_preserving_trailing(text: &str) -> (Vec<String>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let trailing_nl = text.ends_with('\n');
    let body = text.strip_suffix('\n').unwrap_or(text);
    let lines = body.split('\n').map(ToOwned::to_owned).collect();
    (lines, trailing_nl)
}

fn join_lines_preserving_trailing(lines: &[String], trailing_nl: bool) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    if trailing_nl {
        out.push('\n');
    }
    out
}

fn find_line_slice_matches(haystack: &[String], needle: &[String]) -> Vec<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..=(haystack.len() - needle.len()) {
        if haystack[i..i + needle.len()] == *needle {
            out.push(i);
        }
    }
    out
}

fn find_trimmed_line_hint(haystack: &[String], needle: &[String]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    for i in 0..=(haystack.len() - needle.len()) {
        if haystack[i..i + needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.trim() == b.trim())
        {
            return Some(i + 1);
        }
    }
    None
}

fn line_number_at_offset(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        + 1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

fn compute_diff_ops<'a>(old: &'a [&'a str], new: &'a [&'a str]) -> Vec<DiffOp<'a>> {
    // Fast common-prefix / common-suffix trim.
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (old.len() - prefix)
        && suffix < (new.len() - prefix)
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];

    let mut ops = Vec::with_capacity(old.len() + new.len());
    for &l in &old[..prefix] {
        ops.push(DiffOp::Equal(l));
    }

    if old_mid.is_empty() {
        for &l in new_mid {
            ops.push(DiffOp::Insert(l));
        }
    } else if new_mid.is_empty() {
        for &l in old_mid {
            ops.push(DiffOp::Delete(l));
        }
    } else if old_mid.len().saturating_mul(new_mid.len()) <= MAX_LCS_CELLS {
        let m = old_mid.len();
        let n = new_mid.len();
        let cols = n + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if old_mid[i] == new_mid[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                ops.push(DiffOp::Equal(old_mid[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                ops.push(DiffOp::Delete(old_mid[i]));
                i += 1;
            } else {
                ops.push(DiffOp::Insert(new_mid[j]));
                j += 1;
            }
        }
        while i < m {
            ops.push(DiffOp::Delete(old_mid[i]));
            i += 1;
        }
        while j < n {
            ops.push(DiffOp::Insert(new_mid[j]));
            j += 1;
        }
    } else {
        // Oversized middle region fallback: emit single clean replacement hunk.
        for &l in old_mid {
            ops.push(DiffOp::Delete(l));
        }
        for &l in new_mid {
            ops.push(DiffOp::Insert(l));
        }
    }

    for &l in &old[old.len() - suffix..] {
        ops.push(DiffOp::Equal(l));
    }
    ops
}

fn format_unified_diff(
    old_path: Option<&str>,
    new_path: Option<&str>,
    old_text: &str,
    new_text: &str,
) -> String {
    let old_lines: Vec<&str> = if old_text.is_empty() {
        Vec::new()
    } else {
        old_text
            .strip_suffix('\n')
            .unwrap_or(old_text)
            .split('\n')
            .collect()
    };
    let new_lines: Vec<&str> = if new_text.is_empty() {
        Vec::new()
    } else {
        new_text
            .strip_suffix('\n')
            .unwrap_or(new_text)
            .split('\n')
            .collect()
    };

    let ops = compute_diff_ops(&old_lines, &new_lines);
    let mut rendered_lines = Vec::new();
    let old_hdr = old_path
        .map(|p| format!("a/{p}"))
        .unwrap_or_else(|| "/dev/null".to_owned());
    let new_hdr = new_path
        .map(|p| format!("b/{p}"))
        .unwrap_or_else(|| "/dev/null".to_owned());
    rendered_lines.push(format!("--- {old_hdr}"));
    rendered_lines.push(format!("+++ {new_hdr}"));

    // Build hunk ranges over `ops` indices.
    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_))).then_some(idx))
        .collect();

    if changed_indices.is_empty() {
        return rendered_lines.join("\n");
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in changed_indices {
        let start = idx.saturating_sub(DIFF_CONTEXT_LINES);
        let end = (idx + DIFF_CONTEXT_LINES + 1).min(ops.len());
        if let Some(last) = ranges.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
            continue;
        }
        ranges.push((start, end));
    }

    // Track 1-based line numbers across ops.
    let mut old_pos_before = vec![1usize; ops.len() + 1];
    let mut new_pos_before = vec![1usize; ops.len() + 1];
    for (idx, op) in ops.iter().enumerate() {
        old_pos_before[idx + 1] =
            old_pos_before[idx] + usize::from(matches!(op, DiffOp::Equal(_) | DiffOp::Delete(_)));
        new_pos_before[idx + 1] =
            new_pos_before[idx] + usize::from(matches!(op, DiffOp::Equal(_) | DiffOp::Insert(_)));
    }

    for (start, end) in ranges {
        let slice = &ops[start..end];
        let old_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal(_) | DiffOp::Delete(_)))
            .count();
        let new_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal(_) | DiffOp::Insert(_)))
            .count();
        let old_start = if old_count == 0 {
            old_pos_before[start].saturating_sub(1)
        } else {
            old_pos_before[start]
        };
        let new_start = if new_count == 0 {
            new_pos_before[start].saturating_sub(1)
        } else {
            new_pos_before[start]
        };
        rendered_lines.push(format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        ));
        for op in slice {
            match op {
                DiffOp::Equal(l) => rendered_lines.push(format!(" {l}")),
                DiffOp::Delete(l) => rendered_lines.push(format!("-{l}")),
                DiffOp::Insert(l) => rendered_lines.push(format!("+{l}")),
            }
        }
    }

    if rendered_lines.len() > MAX_DIFF_PREVIEW_LINES {
        let omitted = rendered_lines.len() - MAX_DIFF_PREVIEW_LINES;
        rendered_lines.truncate(MAX_DIFF_PREVIEW_LINES);
        rendered_lines.push(format!("... (+{omitted} more diff lines)"));
    }
    rendered_lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "anix-aedit-{tag}-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_creates_parents_respects_create_only_and_emits_unified_diff() {
        let dir = temp_dir("write");
        let file = dir.join("nested/hello.txt");

        let diff = run_write(&file, "line 1\nline 2\n", true, false).unwrap();
        assert!(diff.contains("--- /dev/null"));
        assert!(diff.contains("+++ b/"));
        assert!(diff.contains("+line 1"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "line 1\nline 2\n");

        // --create-only refuses overwrite.
        let err = run_write(&file, "overwrite\n", true, false).unwrap_err();
        assert_eq!(err.0, 1);
        assert!(err.1.contains("already exists"));

        // Overwrite works without --create-only and --dry-run does not modify disk.
        let dry = run_write(&file, "line 1\nline 2b\n", false, true).unwrap();
        assert!(dry.contains("-line 2"));
        assert!(dry.contains("+line 2b"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "line 1\nline 2\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_blocks_preserves_crlf_and_is_atomic_on_error() {
        let dir = temp_dir("replace");
        let file = dir.join("win.rs");
        fs::write(&file, "fn a() {}\r\nfn b() {}\r\nfn c() {}\r\n").unwrap();

        let blocks = "\
<<<<<<< SEARCH
fn a() {}
=======
fn a() { println!(\"ok\"); }
>>>>>>> REPLACE

<<<<<<< SEARCH
fn b() {}
=======
>>>>>>> REPLACE
";
        let diff = run_replace_blocks(&file, blocks, false, false).unwrap();
        assert!(diff.contains("-fn a() {}"));
        assert!(diff.contains("+fn a() { println!(\"ok\"); }"));
        assert!(diff.contains("-fn b() {}"));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "fn a() { println!(\"ok\"); }\r\nfn c() {}\r\n"
        );

        // Failing second block must NOT partially apply the first block.
        let bad_blocks = "\
<<<<<<< SEARCH
fn c() {}
=======
fn c() { panic!(); }
>>>>>>> REPLACE

<<<<<<< SEARCH
does_not_exist
=======
nope
>>>>>>> REPLACE
";
        let err = run_replace_blocks(&file, bad_blocks, false, false).unwrap_err();
        assert_eq!(err.0, 1);
        assert!(err.1.contains("block #2"));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "fn a() { println!(\"ok\"); }\r\nfn c() {}\r\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_literal_rejects_ambiguous_match_unless_all_is_passed() {
        let dir = temp_dir("ambig");
        let file = dir.join("dup.txt");
        fs::write(&file, "foo\nbar\nfoo\n").unwrap();

        let err = run_replace_literal(&file, "foo", "baz", false, false).unwrap_err();
        assert_eq!(err.0, 1);
        assert!(err.1.contains("matched 2 times"));
        assert!(err.1.contains("lines 1, 3"));

        let diff = run_replace_literal(&file, "foo", "baz", true, false).unwrap();
        assert!(diff.contains("+baz"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "baz\nbar\nbaz\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_supports_begin_patch_multi_file_update_add_move_delete_and_rollback_on_error() {
        let dir = temp_dir("patch-begin");
        let f1 = dir.join("a.txt");
        let f2 = dir.join("old_name.txt");
        let f3 = dir.join("remove_me.txt");
        let f_new = dir.join("created.txt");
        let f_moved = dir.join("new_name.txt");
        fs::write(&f1, "alpha\nbeta\ngamma\n").unwrap();
        fs::write(&f2, "hello\nworld\n").unwrap();
        fs::write(&f3, "bye\n").unwrap();

        // First test atomic failure: bad hunk in second file must leave first file untouched.
        let bad_patch = [
            "*** Begin Patch".to_owned(),
            format!("*** Update File: {}", display_path(&f1)),
            "@@".to_owned(),
            " alpha".to_owned(),
            "-beta".to_owned(),
            "+BETA".to_owned(),
            " gamma".to_owned(),
            format!("*** Update File: {}", display_path(&f2)),
            "@@".to_owned(),
            "-missing_line".to_owned(),
            "+replacement".to_owned(),
            "*** End Patch".to_owned(),
        ]
        .join("\n");
        let bad_err = run_patch(&bad_patch, false).unwrap_err();
        assert_eq!(bad_err.0, 1);
        assert_eq!(fs::read_to_string(&f1).unwrap(), "alpha\nbeta\ngamma\n");

        // Now apply valid multi-file patch (update + move + add + delete).
        let good_patch = [
            "*** Begin Patch".to_owned(),
            format!("*** Update File: {}", display_path(&f1)),
            "@@".to_owned(),
            " alpha".to_owned(),
            "-beta".to_owned(),
            "+BETA".to_owned(),
            " gamma".to_owned(),
            format!("*** Update File: {}", display_path(&f2)),
            format!("*** Move to: {}", display_path(&f_moved)),
            "@@".to_owned(),
            " hello".to_owned(),
            "-world".to_owned(),
            "+anix".to_owned(),
            format!("*** Add File: {}", display_path(&f_new)),
            "+fresh line".to_owned(),
            format!("*** Delete File: {}", display_path(&f3)),
            "*** End Patch".to_owned(),
        ]
        .join("\n");
        let diff = run_patch(&good_patch, false).unwrap();
        assert!(diff.contains("+BETA"));
        assert!(diff.contains("rename from "));
        assert!(diff.contains("+fresh line"));
        assert_eq!(fs::read_to_string(&f1).unwrap(), "alpha\nBETA\ngamma\n");
        assert!(!f2.exists());
        assert_eq!(fs::read_to_string(&f_moved).unwrap(), "hello\nanix\n");
        assert_eq!(fs::read_to_string(&f_new).unwrap(), "fresh line\n");
        assert!(!f3.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_supports_standard_unified_diff() {
        let dir = temp_dir("patch-udiff");
        let f = dir.join("calc.rs");
        fs::write(&f, "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n").unwrap();

        let p = display_path(&f);
        let udiff = [
            format!("--- a/{p}"),
            format!("+++ b/{p}"),
            "@@ -1,3 +1,3 @@".to_owned(),
            " fn add(a: i32, b: i32) -> i32 {".to_owned(),
            "-    a - b".to_owned(),
            "+    a + b".to_owned(),
            " }".to_owned(),
        ]
        .join("\n");
        let out = run_patch(&udiff, false).unwrap();
        assert!(out.contains("+    a + b"));
        assert_eq!(
            fs::read_to_string(&f).unwrap(),
            "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_disambiguates_hunks_with_context_header_and_preserves_bom() {
        let dir = temp_dir("patch-ctx");
        let f = dir.join("bom.rs");
        fs::write(
            &f,
            "\u{FEFF}fn first() {\r\n    let x = 1;\r\n}\r\n\r\nfn second() {\r\n    let x = 1;\r\n}\r\n",
        )
        .unwrap();

        let patch = [
            "*** Begin Patch".to_owned(),
            format!("*** Update File: {}", display_path(&f)),
            "@@ fn second()".to_owned(),
            "-    let x = 1;".to_owned(),
            "+    let x = 2;".to_owned(),
            "*** End Patch".to_owned(),
        ]
        .join("\n");
        let diff = run_patch(&patch, false).unwrap();
        assert!(diff.contains("+    let x = 2;"));
        let raw = fs::read_to_string(&f).unwrap();
        assert!(raw.starts_with('\u{FEFF}'), "UTF-8 BOM must be preserved");
        assert!(raw.contains("\r\n"), "CRLF must be preserved");
        assert_eq!(
            raw,
            "\u{FEFF}fn first() {\r\n    let x = 1;\r\n}\r\n\r\nfn second() {\r\n    let x = 2;\r\n}\r\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_binary_files_cleanly() {
        let dir = temp_dir("bin");
        let f = dir.join("data.bin");
        fs::write(&f, b"\x00\x01\x02hello").unwrap();
        let err = run_replace_literal(&f, "hello", "world", false, false).unwrap_err();
        assert_eq!(err.0, 1);
        assert!(err.1.contains("binary"));
        let _ = fs::remove_dir_all(&dir);
    }
}
