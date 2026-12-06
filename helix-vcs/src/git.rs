use anyhow::{bail, Context, Result};
use arc_swap::ArcSwap;
use gix::filter::plumbing::driver::apply::Delay;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use gix::bstr::ByteSlice;
use gix::diff::Rewrites;
use gix::dir::entry::Status;
use gix::objs::tree::EntryKind;
use gix::sec::trust::DefaultForLevel;
use gix::status::{
    index_worktree::Item,
    plumbing::index_as_worktree::{Change, EntryStatus},
    UntrackedFiles,
};
use gix::{Commit, ObjectId, Repository, ThreadSafeRepository};

use crate::{DocumentSnapshot, FileChange};

#[cfg(test)]
mod test;

#[inline]
fn get_repo_dir(file: &Path) -> Result<&Path> {
    file.parent().context("file has no parent directory")
}

fn resolve_common_dir(git_dir: &Path) -> PathBuf {
    let Ok(contents) = std::fs::read_to_string(git_dir.join("commondir")) else {
        return git_dir.to_owned();
    };
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return git_dir.to_owned();
    }
    let path = git_dir.join(trimmed);
    std::fs::canonicalize(&path).unwrap_or(path)
}

pub fn watch_paths(directory: &Path) -> Result<Vec<(PathBuf, bool)>> {
    let discover_options = gix::discover::upwards::Options {
        dot_git_only: true,
        ..Default::default()
    };
    let (repo_path, _) = gix::discover::upwards_opts(directory, discover_options)
        .context("failed to discover git repo")?;
    let (git_dir, _work_dir) = repo_path.into_repository_and_work_tree_directories();
    let common_dir = resolve_common_dir(&git_dir);
    let mut paths = vec![
        (git_dir, false),
        (common_dir.clone(), false),
        (common_dir.join("refs"), true),
    ];
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn read_diff_base_from_repo(repo: &Repository, head: &Commit, file: &Path) -> Result<Vec<u8>> {
    let file_oid = find_file_in_commit(repo, head, file)?;
    let file_object = repo.find_object(file_oid)?;
    let data = file_object.detach().data;
    // Get the actual data that git would make out of the git object.
    // This will apply the user's git config or attributes like crlf conversions.
    //
    // The whole filter pipeline still runs in untrusted (`Trust::Reduced`) mode so built-in
    // conversions like autocrlf keep working, but gix drops `filter.*.clean` / `filter.*.smudge`
    // drivers defined in untrusted (repository-local) config, so those external programs are not
    // executed unless the workspace was explicitly trusted. This relies on `open_repo` forcing the
    // trust level instead of letting gix re-derive it from `.git` ownership; see the note there.
    if let Some(work_dir) = repo.workdir() {
        let rela_path = file.strip_prefix(work_dir)?;
        // Git index paths use forward slashes when resolving .gitattributes.
        let rela_path =
            gix::path::to_unix_separators_on_windows(gix::path::try_into_bstr(rela_path)?);
        let (mut pipeline, _) = repo.filter_pipeline(None)?;
        let mut worktree_outcome =
            pipeline.convert_to_worktree(&data, rela_path.as_ref(), Delay::Forbid)?;
        let mut buf = Vec::with_capacity(data.len());
        worktree_outcome.read_to_end(&mut buf)?;
        Ok(buf)
    } else {
        Ok(data)
    }
}

fn read_head_name_from_repo(repo: &Repository, head: &Commit) -> Result<Box<str>> {
    let head_ref = repo.head_ref()?;
    let name = match head_ref {
        Some(reference) => reference.name().shorten().to_string(),
        None => head.id.to_hex_with_len(8).to_string(),
    };
    Ok(name.into_boxed_str())
}

type RepoCacheEntry = Option<(Repository, Option<Box<str>>)>;

/// Batch-read diff bases and HEAD names, opening each discovered repository at most once.
pub fn snapshot_documents(docs: &[(PathBuf, bool)]) -> Vec<DocumentSnapshot> {
    let mut discovered: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut repos: HashMap<(PathBuf, bool), RepoCacheEntry> = HashMap::new();

    docs.iter()
        .map(|(path, trust_full)| {
            let Ok(file) = gix::path::realpath(path) else {
                return DocumentSnapshot::default();
            };
            let Ok(repo_dir) = get_repo_dir(&file) else {
                return DocumentSnapshot::default();
            };
            let git_dir = discovered
                .entry(repo_dir.to_owned())
                .or_insert_with(|| {
                    let discover_options = gix::discover::upwards::Options {
                        dot_git_only: true,
                        ..Default::default()
                    };
                    gix::discover::upwards_opts(repo_dir, discover_options)
                        .ok()
                        .map(|(repo_path, _)| {
                            repo_path.into_repository_and_work_tree_directories().0
                        })
                })
                .clone();
            let Some(git_dir) = git_dir else {
                return DocumentSnapshot::default();
            };
            let entry = repos
                .entry((git_dir.clone(), *trust_full))
                .or_insert_with(|| {
                    let repo = open_git_dir(git_dir, *trust_full).ok()?.to_thread_local();
                    let head_name = repo
                        .head_commit()
                        .ok()
                        .and_then(|head| read_head_name_from_repo(&repo, &head).ok());
                    Some((repo, head_name))
                });
            let Some((repo, head_name)) = entry.as_ref() else {
                return DocumentSnapshot::default();
            };
            let diff_base = repo
                .head_commit()
                .ok()
                .and_then(|head| read_diff_base_from_repo(repo, &head, &file).ok());
            DocumentSnapshot {
                diff_base,
                head_name: head_name.clone(),
            }
        })
        .collect()
}

pub fn get_diff_base(file: &Path, trust_full: bool) -> Result<Vec<u8>> {
    debug_assert!(!file.exists() || file.is_file());
    debug_assert!(file.is_absolute());
    let file = gix::path::realpath(file).context("resolve symlinks")?;

    let repo_dir = get_repo_dir(&file)?;
    let repo = open_repo(repo_dir, trust_full)
        .context("failed to open git repo")?
        .to_thread_local();
    let head = repo.head_commit()?;
    read_diff_base_from_repo(&repo, &head, &file)
}

pub fn get_current_head_name(file: &Path, trust_full: bool) -> Result<Arc<ArcSwap<Box<str>>>> {
    debug_assert!(!file.exists() || file.is_file());
    debug_assert!(file.is_absolute());
    let file = gix::path::realpath(file).context("resolve symlinks")?;

    let repo_dir = get_repo_dir(&file)?;
    let repo = open_repo(repo_dir, trust_full)
        .context("failed to open git repo")?
        .to_thread_local();
    let head_commit = repo.head_commit()?;
    let name = read_head_name_from_repo(&repo, &head_commit)?;

    Ok(Arc::new(ArcSwap::from_pointee(name)))
}

struct StatusOptions {
    include_staged: bool,
    untracked_files: UntrackedFiles,
    index_worktree_rewrites: Option<Rewrites>,
}

pub fn for_each_changed_file(
    cwd: &Path,
    trust_full: bool,
    f: impl Fn(Result<FileChange>) -> bool,
) -> Result<()> {
    status(
        &open_repo(cwd, trust_full)?.to_thread_local(),
        StatusOptions {
            include_staged: false,
            untracked_files: UntrackedFiles::Files,
            index_worktree_rewrites: Some(Rewrites {
                copies: None,
                percentage: Some(0.5),
                limit: 1000,
                ..Default::default()
            }),
        },
        None,
        f,
    )
}

pub fn file_statuses(
    cwd: &Path,
    trust_full: bool,
    should_interrupt: Arc<AtomicBool>,
) -> Result<Vec<FileChange>> {
    let mut changes = Vec::new();
    let mut error = None;
    let interrupt_check = should_interrupt.clone();
    status(
        &open_repo(cwd, trust_full)?.to_thread_local(),
        StatusOptions {
            include_staged: true,
            // Collapse untracked directories so large unignored subtrees do not
            // enumerate every nested file during background refreshes.
            untracked_files: UntrackedFiles::Collapsed,
            // Skip expensive unstaged similarity rename detection in background scans;
            // staged renames are still reported via tree-index diff.
            index_worktree_rewrites: None,
        },
        Some(should_interrupt),
        |change| {
            if interrupt_check.load(Ordering::Relaxed) {
                return false;
            }
            match change {
                Ok(change) => {
                    changes.push(change);
                    true
                }
                Err(err) => {
                    error = Some(err);
                    false
                }
            }
        },
    )?;
    if let Some(err) = error {
        return Err(err);
    }
    Ok(changes)
}

fn open_git_dir(git_dir: PathBuf, trust_full: bool) -> Result<ThreadSafeRepository> {
    let trust = if trust_full {
        gix::sec::Trust::Full
    } else {
        gix::sec::Trust::Reduced
    };

    // On Windows various configuration options are bundled as part of the git installation. The
    // lookup is expensive; only do it there.
    let config = gix::open::permissions::Config {
        system: true,
        git: true,
        user: true,
        env: true,
        includes: true,
        git_binary: cfg!(windows),
    };

    let permissions = gix::open::Permissions {
        config,
        ..gix::open::Permissions::default_for_level(trust)
    };

    let options = gix::open::Options::default()
        .permissions(permissions)
        // `git_dir` is the discovered `.git` directory (or a linked-worktree git dir), so open it
        // as-is rather than letting gix append `.git` again.
        .open_path_as_is(true)
        .with(trust);

    Ok(ThreadSafeRepository::open_opts(git_dir, options)?)
}

fn open_repo(path: &Path, trust_full: bool) -> Result<ThreadSafeRepository> {
    // `trust_full` is the workspace-trust decision made by the caller, and it must be the
    // authority on the gix trust level. gix's own discovery (`discover_*`) ignores a
    // caller-supplied trust level: it always re-derives trust from `.git` ownership, so a malicious
    // `.git/config` in a user-owned directory would be opened as `Trust::Full` regardless of our
    // gate. Worse, the GIT_DIR-environment branch of that discovery panics because it never sets a
    // trust level at all. So we split discovery from opening: find the repository path ourselves,
    // then `open_opts(..).with(trust)`, which forces the trust level and skips gix's ownership
    // check. Under `Trust::Reduced`, gix then refuses to honor untrusted repository-local config
    // such as `filter.*` smudge/clean drivers.

    let discover_options = gix::discover::upwards::Options {
        dot_git_only: true,
        ..Default::default()
    };
    let (repo_path, _trust_from_ownership) = gix::discover::upwards_opts(path, discover_options)
        .context("failed to discover git repo")?;
    let (git_dir, _work_dir) = repo_path.into_repository_and_work_tree_directories();

    open_git_dir(git_dir, trust_full)
}

/// Emulates the result of running `git status` from the command line.
fn status(
    repo: &Repository,
    options: StatusOptions,
    should_interrupt: Option<Arc<AtomicBool>>,
    mut f: impl FnMut(Result<FileChange>) -> bool,
) -> Result<()> {
    let work_dir = repo
        .workdir()
        .ok_or_else(|| anyhow::anyhow!("working tree not found"))?
        .to_path_buf();

    let mut status_platform = repo
        .status(gix::progress::Discard)?
        .untracked_files(options.untracked_files)
        .index_worktree_rewrites(options.index_worktree_rewrites);

    if let Some(should_interrupt) = should_interrupt {
        status_platform = status_platform.should_interrupt_owned(should_interrupt);
    }

    // No filtering based on path
    let empty_patterns = vec![];

    let status_iter: Box<dyn Iterator<Item = Result<gix::status::Item>>> = if options.include_staged
    {
        Box::new(
            status_platform
                .into_iter(empty_patterns)?
                .map(|item| item.map_err(Into::into)),
        )
    } else {
        Box::new(
            status_platform
                .into_index_worktree_iter(empty_patterns)?
                .map(|item| {
                    item.map(gix::status::Item::IndexWorktree)
                        .map_err(Into::into)
                }),
        )
    };

    for item in status_iter {
        let Ok(item) = item.map_err(|err| f(Err(err))) else {
            continue;
        };
        let change = match item {
            gix::status::Item::IndexWorktree(Item::Modification {
                rela_path, status, ..
            }) => {
                let path = work_dir.join(rela_path.to_path()?);
                match status {
                    EntryStatus::Conflict { .. } => FileChange::Conflict { path },
                    EntryStatus::Change(Change::Removed) => FileChange::Deleted { path },
                    EntryStatus::Change(Change::Modification { .. }) => {
                        FileChange::Modified { path }
                    }
                    // Files marked with `git add --intent-to-add`. Such files
                    // still show up as new in `git status`, so it's appropriate
                    // to show them the same way as untracked files in the
                    // "changed file" picker. One example of this being used
                    // is Jujutsu, a Git-compatible VCS. It marks all new files
                    // with `--intent-to-add` automatically.
                    EntryStatus::IntentToAdd => FileChange::Untracked { path },
                    _ => continue,
                }
            }
            gix::status::Item::IndexWorktree(Item::DirectoryContents { entry, .. })
                if entry.status == Status::Untracked =>
            {
                FileChange::Untracked {
                    path: work_dir.join(entry.rela_path.to_path()?),
                }
            }
            gix::status::Item::IndexWorktree(Item::Rewrite {
                source,
                dirwalk_entry,
                ..
            }) => FileChange::Renamed {
                from_path: work_dir.join(source.rela_path().to_path()?),
                to_path: work_dir.join(dirwalk_entry.rela_path.to_path()?),
            },
            gix::status::Item::TreeIndex(change) => {
                use gix::diff::index::Change;
                let path = work_dir.join(change.location().to_path()?);
                match change {
                    Change::Addition { .. } => FileChange::Added { path },
                    Change::Deletion { .. } => FileChange::Deleted { path },
                    Change::Modification { .. } => FileChange::Modified { path },
                    Change::Rewrite {
                        source_location, ..
                    } => FileChange::Renamed {
                        from_path: work_dir.join(source_location.to_path()?),
                        to_path: path,
                    },
                }
            }
            _ => continue,
        };
        if !f(Ok(change)) {
            break;
        }
    }

    Ok(())
}

/// Finds the object that contains the contents of a file at a specific commit.
fn find_file_in_commit(repo: &Repository, commit: &Commit, file: &Path) -> Result<ObjectId> {
    let repo_dir = repo.workdir().context("repo has no worktree")?;
    let rel_path = file.strip_prefix(repo_dir)?;
    let tree = commit.tree()?;
    let tree_entry = tree
        .lookup_entry_by_path(rel_path)?
        .context("file is untracked")?;
    match tree_entry.mode().kind() {
        // not a file, everything is new, do not show diff
        mode @ (EntryKind::Tree | EntryKind::Commit | EntryKind::Link) => {
            bail!("entry at {} is not a file but a {mode:?}", file.display())
        }
        // found a file
        EntryKind::Blob | EntryKind::BlobExecutable => Ok(tree_entry.object_id()),
    }
}
