//! `helix_vcs` provides types for working with diffs from a Version Control System (VCS).
//! Currently `git` is the only supported provider for diffs, but this architecture allows
//! for other providers to be added in the future.

use anyhow::{anyhow, bail, Result};
use arc_swap::ArcSwap;
use std::{
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
};

#[cfg(feature = "git")]
mod git;

mod diff;

pub use diff::{DiffHandle, Hunk};

mod status;

pub use status::FileChange;

/// Pre-fetched VCS state for one document, produced in a single batched repository pass.
#[derive(Default, Clone)]
pub struct DocumentSnapshot {
    pub diff_base: Option<Vec<u8>>,
    pub head_name: Option<Box<str>>,
}

/// Contains all active diff providers. Diff providers are compiled in via features. Currently
/// only `git` is supported.
#[derive(Clone)]
pub struct DiffProviderRegistry {
    providers: Vec<DiffProvider>,
}

impl DiffProviderRegistry {
    /// Directories containing working-tree and repository state, including linked worktrees.
    /// The boolean requests recursive watching; repository metadata itself only needs its refs subtree.
    pub fn watch_paths(&self, directory: &Path) -> Vec<(PathBuf, bool)> {
        #[cfg(feature = "git")]
        if let Ok(paths) = git::watch_paths(directory) {
            return paths;
        }
        vec![(directory.to_owned(), false)]
    }

    /// Get the given file from the VCS. This provides the unedited document as a "base"
    /// for a diff to be created.
    pub fn get_diff_base(&self, file: &Path, trust_full: bool) -> Option<Vec<u8>> {
        self.providers
            .iter()
            .find_map(|provider| match provider.get_diff_base(file, trust_full) {
                Ok(res) => Some(res),
                Err(err) => {
                    log::debug!("{err:#?}");
                    log::debug!("failed to open diff base for {}", file.display());
                    None
                }
            })
    }

    /// Get the current name of the current [HEAD](https://stackoverflow.com/questions/2304087/what-is-head-in-git).
    pub fn get_current_head_name(
        &self,
        file: &Path,
        trust_full: bool,
    ) -> Option<Arc<ArcSwap<Box<str>>>> {
        self.providers.iter().find_map(|provider| {
            match provider.get_current_head_name(file, trust_full) {
                Ok(res) => Some(res),
                Err(err) => {
                    log::debug!("{err:#?}");
                    log::debug!("failed to obtain current head name for {}", file.display());
                    None
                }
            }
        })
    }

    /// Batch-read diff bases and HEAD names across multiple documents, reusing opened repositories.
    pub fn snapshot_documents(&self, docs: &[(PathBuf, bool)]) -> Vec<DocumentSnapshot> {
        #[cfg(feature = "git")]
        if self
            .providers
            .iter()
            .any(|provider| matches!(provider, DiffProvider::Git))
        {
            return git::snapshot_documents(docs);
        }
        vec![DocumentSnapshot::default(); docs.len()]
    }

    /// Collect staged and working-tree changes off the UI thread.
    /// Returns `None` when no provider can read the repository.
    pub async fn file_statuses(
        self,
        cwd: PathBuf,
        trust_full: bool,
        should_interrupt: Arc<AtomicBool>,
    ) -> Option<Vec<FileChange>> {
        tokio::task::spawn_blocking(move || {
            self.providers.iter().find_map(|provider| {
                match provider.file_statuses(&cwd, trust_full, should_interrupt.clone()) {
                    Ok(changes) => Some(changes),
                    Err(err) => {
                        log::debug!(
                            "failed to obtain file status for {}: {err:#}",
                            cwd.display()
                        );
                        None
                    }
                }
            })
        })
        .await
        .ok()
        .flatten()
    }

    /// Fire-and-forget changed file iteration. Runs everything in a background task. Keeps
    /// iteration until `on_change` returns `false`.
    pub fn for_each_changed_file(
        self,
        cwd: PathBuf,
        trust_full: bool,
        f: impl Fn(Result<FileChange>) -> bool + Send + 'static,
    ) {
        tokio::task::spawn_blocking(move || {
            if self
                .providers
                .iter()
                .find_map(|provider| provider.for_each_changed_file(&cwd, trust_full, &f).ok())
                .is_none()
            {
                f(Err(anyhow!("no diff provider returns success")));
            }
        });
    }
}

impl Default for DiffProviderRegistry {
    fn default() -> Self {
        // currently only git is supported
        // TODO make this configurable when more providers are added
        let providers = vec![
            #[cfg(feature = "git")]
            DiffProvider::Git,
            DiffProvider::None,
        ];
        DiffProviderRegistry { providers }
    }
}

/// A union type that includes all types that implement [DiffProvider]. We need this type to allow
/// cloning [DiffProviderRegistry] as `Clone` cannot be used in trait objects.
///
/// `Copy` is simply to ensure the `clone()` call is the simplest it can be.
#[derive(Copy, Clone)]
enum DiffProvider {
    #[cfg(feature = "git")]
    Git,
    None,
}

impl DiffProvider {
    fn get_diff_base(&self, file: &Path, trust_full: bool) -> Result<Vec<u8>> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::get_diff_base(file, trust_full),
            Self::None => bail!("No diff support compiled in"),
        }
    }

    fn get_current_head_name(
        &self,
        file: &Path,
        trust_full: bool,
    ) -> Result<Arc<ArcSwap<Box<str>>>> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::get_current_head_name(file, trust_full),
            Self::None => bail!("No diff support compiled in"),
        }
    }

    fn file_statuses(
        &self,
        cwd: &Path,
        trust_full: bool,
        should_interrupt: Arc<AtomicBool>,
    ) -> Result<Vec<FileChange>> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::file_statuses(cwd, trust_full, should_interrupt),
            Self::None => bail!("No diff support compiled in"),
        }
    }

    fn for_each_changed_file(
        &self,
        cwd: &Path,
        trust_full: bool,
        f: impl Fn(Result<FileChange>) -> bool,
    ) -> Result<()> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::for_each_changed_file(cwd, trust_full, f),
            Self::None => bail!("No diff support compiled in"),
        }
    }
}
