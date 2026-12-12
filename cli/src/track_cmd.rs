//! `git lfs track`: add LFS patterns to `.gitattributes`, or list them.
//!
//! The file itself is edited by [`crate::track`]. This module checks the
//! repository, skips patterns that are already tracked, touches the files
//! a new pattern matches, and sets lockable files read-only or writable.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::install;
use crate::lockable::{self, HeldLocks};
use crate::quote::go_quote_bytes;
use crate::track::{
    self, LockableMode, TrackError, TrackOptions, TrackResult, unescape_attr_pattern,
};

/// Why `git lfs track` failed.
#[derive(Debug, thiserror::Error)]
pub enum TrackCommandError {
    #[error("--lockable and --not-lockable are mutually exclusive")]
    LockableConflict,
    #[error(transparent)]
    File(#[from] crate::error::FileError),
    /// The files in the index that match a pattern couldn't be listed.
    #[error("can't list the files that match {pattern:?}")]
    ListFiles {
        pattern: String,
        #[source]
        source: git_lfs_git::BackendError,
    },
    #[error(transparent)]
    Git(#[from] git_lfs_git::Error),
    /// The attributes files couldn't be read.
    #[error("can't read the attributes files")]
    Attributes(#[from] git_lfs_git::FileError),
    #[error(transparent)]
    Track(#[from] TrackError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub struct Args<'a> {
    pub repo: &'a git_lfs_git::Repo,
    pub patterns: &'a [OsString],
    pub lockable: bool,
    pub not_lockable: bool,
    pub dry_run: bool,
    pub verbose: bool,
    pub json: bool,
    pub no_excluded: bool,
    /// `--filename`: each pattern is a file name, not a glob.
    pub filename: bool,
    /// `--no-modify-attrs`: don't write `.gitattributes`, but still touch
    /// the matching files.
    pub no_modify_attrs: bool,
}

pub fn run(args: Args<'_>) -> Result<u8, TrackCommandError> {
    if args.lockable && args.not_lockable {
        return Err(TrackCommandError::LockableConflict);
    }

    // `.gitattributes` in the current directory is the one edited, or the
    // one at the root when run from outside the work tree with
    // `GIT_WORK_TREE` set.
    let work_tree = match check_repo_context(args.repo) {
        Ok(p) => p,
        Err(code) => return Ok(code),
    };
    if let Some(code) = crate::verify_repository_version(args.repo) {
        return Ok(code);
    }
    let attrs_dir = if args.repo.is_inside_work_tree() == Some(true) {
        args.repo.cwd().to_path_buf()
    } else {
        work_tree.clone()
    };

    // Best effort, like upstream.
    if !git_lfs_git::config::env_bool("GIT_LFS_TRACK_NO_INSTALL_HOOKS", false) {
        let _ = install::try_install_hooks(args.repo);
    }

    if args.patterns.is_empty() {
        return list(args.repo, args.json, args.no_excluded);
    }

    let lockable = if args.lockable {
        LockableMode::Yes
    } else if args.not_lockable {
        LockableMode::No
    } else {
        LockableMode::Default
    };

    // Like upstream, a pattern is already tracked if any `.gitattributes`
    // has it for the same path, so `git lfs track x` run in `a` finds
    // `a/x` in the root file. With `--lockable` or `--not-lockable`, the
    // entry must also have the requested state.
    let cwd_prefix = args.repo.prefix().unwrap_or_default();
    // The work tree's root isn't always next to the Git directory: not in
    // a linked worktree or a submodule.
    let known_full: Vec<(Vec<u8>, bool)> = match args
        .repo
        .work_tree()
        .ok()
        .and_then(|root| git_lfs_git::attr::list_lfs_patterns(args.repo, root).ok())
    {
        Some(listing) => listing
            .tracked()
            .map(|entry| (full_pattern_path(entry), entry.lockable))
            .collect(),
        None => Vec::new(),
    };
    let mut already_supported: Vec<OsString> = Vec::new();
    let mut to_track: Vec<OsString> = Vec::new();
    if args.no_modify_attrs {
        to_track.extend(args.patterns.iter().cloned());
    } else {
        for pat in args.patterns {
            let full = join_repo_relative(&cwd_prefix, pat.as_encoded_bytes());
            let already = known_full.iter().any(|(p, is_lockable)| {
                *p == full
                    && match lockable {
                        LockableMode::Default => true,
                        LockableMode::Yes => *is_lockable,
                        LockableMode::No => !*is_lockable,
                    }
            });
            if already {
                already_supported.push(pat.clone());
            } else {
                to_track.push(pat.clone());
            }
        }
    }

    // A new pattern that matches a forbidden file is left out, as in
    // upstream, and the others are tracked. The refusal comes after the
    // `Tracking` lines. t-track.sh greps stdout for it.
    let mut refusals: Vec<String> = Vec::new();
    let mut refused: Vec<OsString> = Vec::new();
    to_track.retain(|pat| {
        let forbidden = track::forbidden_matches(args.repo, pat);
        let pat = pat.to_string_lossy();
        for file in &forbidden {
            refusals.push(format!(
                "Pattern '{pat}' matches forbidden file '{file}'. If you would like \
                 to track {file}, modify '.gitattributes' manually."
            ));
        }
        if forbidden.is_empty() {
            true
        } else {
            refused.push(pat.as_ref().into());
            false
        }
    });

    let opts = TrackOptions {
        lockable,
        dry_run: args.dry_run,
        literal_filename: args.filename,
    };
    let outcome = if args.no_modify_attrs {
        // Treat every pattern as added, so its files are touched below.
        track::TrackOutcome {
            patterns: to_track
                .iter()
                .map(|pat| track::TrackedPattern {
                    pattern: pat.as_encoded_bytes().to_vec(),
                    result: TrackResult::Added,
                })
                .collect(),
        }
    } else {
        track::track(&attrs_dir, args.repo.config(), &to_track, opts)?
    };

    // Report in argument order. `outcome.patterns` holds the arguments
    // that weren't already supported, in order.
    let mut tracked_iter = outcome.patterns.iter();
    for pat in args.patterns {
        if already_supported.iter().any(|p| p == pat) {
            println!(
                "{} already supported",
                go_quote_bytes(pat.as_encoded_bytes())
            );
            continue;
        }
        if refused.iter().any(|p| p == pat) {
            let display = unescape_attr_pattern(&track::normalize_pattern(pat, args.filename));
            println!("Tracking {}", go_quote_bytes(&display));
            continue;
        }
        let Some(p) = tracked_iter.next() else {
            continue;
        };
        let display = unescape_attr_pattern(&p.pattern);
        match p.result {
            TrackResult::Added | TrackResult::Replaced => {
                println!("Tracking {}", go_quote_bytes(&display));
            }
            TrackResult::AlreadyTracked => {
                println!("{} already supported", go_quote_bytes(&display));
            }
        }
    }

    for refusal in &refusals {
        println!("{refusal}");
    }

    // Files in the index that an added or changed pattern matches get a
    // new mtime, so Git sees them as modified. Like upstream, they aren't
    // staged again. `Touching` is printed with `--verbose` or
    // `--dry-run`. With `--lockable` or `--not-lockable`, permissions are
    // set for the files of every pattern, including ones already tracked.
    // `--dry-run` changes no files.
    //
    // `attrs` and `held` are built on first use, so no lock query is sent
    // when no file matches.
    let mut attrs: Option<git_lfs_git::AttrSet> = None;
    let mut held: Option<HeldLocks> = None;
    let mut saw_error = false;

    for p in &outcome.patterns {
        let restage = !matches!(p.result, TrackResult::AlreadyTracked);
        let pattern = crate::ref_args::from_bytes(&p.pattern);
        let matches = lockable::ls_files_matching(args.repo, &pattern).map_err(|source| {
            TrackCommandError::ListFiles {
                pattern: pattern.to_string_lossy().into_owned(),
                source,
            }
        })?;
        if restage {
            if args.verbose {
                println!(
                    "Found {} files previously added to Git matching pattern: {}",
                    matches.len(),
                    pattern.to_string_lossy()
                );
            }
            for path in &matches {
                let quoted = go_quote_bytes(path.as_os_str().as_encoded_bytes());
                if args.verbose || args.dry_run {
                    println!("Touching {quoted}");
                }
                if !args.dry_run
                    && let Err(e) = touch_mtime(args.repo.cwd(), path)
                {
                    eprintln!("Error marking {quoted} modified: {e}");
                    saw_error = true;
                }
            }
        }

        if args.dry_run || matches.is_empty() {
            continue;
        }
        match lockable {
            LockableMode::Yes => {
                let attrs = match &mut attrs {
                    Some(attrs) => attrs,
                    None => attrs.insert(git_lfs_git::AttrSet::from_workdir(
                        args.repo,
                        args.repo.cwd(),
                    )?),
                };
                let held = held.get_or_insert_with(|| HeldLocks::load(args.repo));
                lockable::apply_modes(args.repo.cwd(), matches, attrs, held)?;
            }
            LockableMode::No => {
                for path in &matches {
                    lockable::force_writable(args.repo.cwd(), path)?;
                }
            }
            LockableMode::Default => {}
        }
    }

    if saw_error {
        return Ok(2);
    }
    // Like upstream, it's only an error if the forbidden patterns left
    // nothing new to track.
    let added = |p: &track::TrackedPattern| matches!(p.result, TrackResult::Added);
    if !refused.is_empty() && !outcome.patterns.iter().any(added) {
        return Ok(1);
    }
    Ok(0)
}

/// List the tracked and excluded patterns, for `track` with no patterns.
fn list(repo: &git_lfs_git::Repo, json: bool, no_excluded: bool) -> Result<u8, TrackCommandError> {
    let listing = git_lfs_git::attr::list_lfs_patterns(repo, repo.cwd())?;
    if json {
        // t-track.sh compares this with upstream's output, so the key
        // order and single-space indent matter.
        #[derive(Serialize)]
        struct Entry<'a> {
            pattern: &'a str,
            source: &'a str,
            lockable: bool,
            tracked: bool,
        }
        #[derive(Serialize)]
        struct Doc<'a> {
            patterns: Vec<Entry<'a>>,
        }
        let doc = Doc {
            patterns: listing
                .patterns
                .iter()
                .map(|p| Entry {
                    pattern: &p.pattern,
                    source: &p.source,
                    lockable: p.lockable,
                    tracked: p.tracked,
                })
                .collect(),
        };
        crate::stdio::print_json_indented(&doc)?;
        return Ok(0);
    }

    // As upstream: nothing without patterns, both headings otherwise, and
    // a lockable pattern under the tracked ones whatever its filter.
    if listing.patterns.is_empty() {
        return Ok(0);
    }
    // A pattern is printed with its bytes, as upstream prints it.
    let print = |p: &git_lfs_git::attr::PatternEntry, tag: &str| {
        let mut line = b"    ".to_vec();
        line.extend_from_slice(&p.pattern_bytes);
        line.extend_from_slice(format!("{tag} ({})\n", p.source).as_bytes());
        crate::stdio::write_stdout_bytes(&line);
    };
    println!("Listing tracked patterns");
    for p in &listing.patterns {
        if p.lockable {
            print(p, " [lockable]");
        } else if p.tracked {
            print(p, "");
        }
    }
    if !no_excluded {
        println!("Listing excluded patterns");
        for p in listing
            .patterns
            .iter()
            .filter(|p| !p.tracked && !p.lockable)
        {
            print(p, "");
        }
    }
    Ok(0)
}

/// The root of the work tree, which honors `GIT_WORK_TREE`.
///
/// Outside a repository, in a bare one, or inside the Git directory,
/// prints upstream's message on stdout and returns exit code 128.
pub(crate) fn check_repo_context(repo: &git_lfs_git::Repo) -> Result<PathBuf, u8> {
    if !repo.exists() {
        println!("Not in a Git repository.");
        return Err(128);
    }
    match repo.work_tree() {
        Ok(work_tree) if repo.is_inside_git_dir() != Some(true) => Ok(work_tree.to_path_buf()),
        _ => {
            println!("This operation must be run in a work tree.");
            Err(128)
        }
    }
}

/// A pattern joined to the directory of the `.gitattributes` it came
/// from, so `x` in `a/.gitattributes` gives `a/x`.
fn full_pattern_path(entry: &git_lfs_git::attr::PatternEntry) -> Vec<u8> {
    let source_dir = Path::new(&entry.source)
        .parent()
        .map(|d| d.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let mut pat = entry.pattern_bytes.as_slice();
    while let Some(rest) = pat.strip_prefix(b"/") {
        pat = rest;
    }
    join_repo_relative(&source_dir, pat)
}

/// Join a pattern argument, minus any leading `./`, to the current
/// directory's prefix from [`git_lfs_git::repo::prefix`].
fn join_repo_relative(cwd_prefix: &str, pattern: &[u8]) -> Vec<u8> {
    let trimmed = pattern.strip_prefix(b"./").unwrap_or(pattern);
    let prefix = cwd_prefix.trim_end_matches('/');
    if prefix.is_empty() {
        trimmed.to_vec()
    } else {
        [prefix.as_bytes(), b"/", trimmed].concat()
    }
}

/// Set the mtime of `cwd/path` to now.
///
/// A read-only file, such as a lockable one, is fine: on Unix its owner
/// can set the time through a handle opened for reading. Windows needs
/// one opened for writing, which is tried next.
fn touch_mtime(cwd: &Path, path: &Path) -> std::io::Result<()> {
    let full = cwd.join(path);
    let now = std::time::SystemTime::now();
    let touched = std::fs::File::open(&full).and_then(|f| f.set_modified(now));
    touched.or_else(|_| {
        let f = std::fs::OpenOptions::new().write(true).open(&full)?;
        f.set_modified(now)
    })
}
