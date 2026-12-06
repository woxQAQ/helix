use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

use arc_swap::ArcSwap;
use helix_core::syntax::Loader;
use helix_vcs::FileChange;

use helix_view::{
    editor::{Action, FileExplorerConfig},
    graphics::{Color, Rect, Style},
    input::{Event, MouseButton, MouseEventKind},
    Editor, Theme,
};
use tui::buffer::Buffer as Surface;

use crate::{ctrl, key};

use super::file_icons;

#[cfg(all(test, feature = "integration", feature = "git"))]
#[path = "file_explorer_tests.rs"]
mod tests;

struct Entry {
    path: PathBuf,
    name: String,
    is_dir: bool,
    ignored: bool,
    depth: usize,
    expanded: bool,
    /// Cached icon glyphs: `[file_or_collapsed_dir, expanded_dir]`.
    icon: [char; 2],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GitStatus {
    Untracked = 0,
    Added = 1,
    Deleted = 2,
    Renamed = 3,
    Modified = 4,
    Conflict = 5,
}

impl GitStatus {
    const ALL: [Self; 6] = [
        Self::Untracked,
        Self::Added,
        Self::Deleted,
        Self::Renamed,
        Self::Modified,
        Self::Conflict,
    ];

    fn display(self) -> (&'static str, &'static str) {
        match self {
            Self::Untracked => ("?", "diff.plus"),
            Self::Added => ("A", "diff.plus"),
            Self::Deleted => ("D", "diff.minus"),
            Self::Renamed => ("R", "diff.delta.moved"),
            Self::Modified => ("M", "diff.delta"),
            Self::Conflict => ("!", "diff.delta.conflict"),
        }
    }

    fn foreground(self, theme: &Theme) -> Option<Color> {
        if self == Self::Modified {
            return theme
                .try_get_exact("ui.file-explorer.git.modified")
                .and_then(|style| style.fg)
                .or_else(|| theme.get("warning").fg)
                .or_else(|| theme.get("diff.delta").fg);
        }
        theme.get(self.display().1).fg
    }
}

/// A deduplicated set of Git states for a path and all of its descendants.
#[derive(Clone, Copy, Default)]
struct GitStatuses(u8);

impl GitStatuses {
    fn insert(&mut self, status: GitStatus) {
        self.0 |= 1 << status as u8;
    }

    fn iter(self) -> impl Iterator<Item = GitStatus> {
        // Keep badge order independent of Git's asynchronous traversal order.
        [
            GitStatus::Conflict,
            GitStatus::Modified,
            GitStatus::Renamed,
            GitStatus::Deleted,
            GitStatus::Added,
            GitStatus::Untracked,
        ]
        .into_iter()
        .filter(move |status| self.0 & (1 << *status as u8) != 0)
    }

    fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    fn label_width(self, width: usize) -> usize {
        width.saturating_sub(self.len() + usize::from(self.len() != 0))
    }

    fn render(
        self,
        right: u16,
        y: u16,
        surface: &mut Surface,
        colors: &[Option<Color>; 6],
        base: Style,
    ) {
        let x = right - self.len() as u16;
        for (offset, status) in self.iter().enumerate() {
            let mut style = base;
            style.fg = colors[status as usize].or(style.fg);
            surface.set_grapheme(x + offset as u16, y, status.display().0, 1, style);
        }
    }
}

/// Snapshot parameters captured on the UI thread for off-thread directory tree rebuilds.
pub(crate) struct RefreshRequest {
    root: PathBuf,
    workspace_root: PathBuf,
    expanded: HashSet<PathBuf>,
    config: FileExplorerConfig,
    icons: Arc<file_icons::IconTheme>,
    syn_loader: Arc<Loader>,
    generation: u64,
}

pub(crate) struct RefreshSnapshot {
    root: PathBuf,
    root_ignored: bool,
    entries: Vec<Entry>,
    icons_ptr: usize,
    loader_ptr: usize,
    generation: u64,
}

impl RefreshRequest {
    pub(crate) fn run(self) -> io::Result<RefreshSnapshot> {
        let root_ignored = is_root_ignored(
            &self.root,
            &self.workspace_root,
            self.config.follow_symlinks,
        );
        let mut entries = Vec::new();
        let icons_ref = self.config.icons.then_some(self.icons.as_ref());
        build_tree_dfs(
            &self.root,
            0,
            root_ignored,
            &self.expanded,
            &self.config,
            icons_ref,
            &self.syn_loader,
            &mut entries,
        )?;
        Ok(RefreshSnapshot {
            root: self.root,
            root_ignored,
            entries,
            icons_ptr: if self.config.icons {
                Arc::as_ptr(&self.icons) as usize
            } else {
                0
            },
            loader_ptr: if self.config.icons {
                Arc::as_ptr(&self.syn_loader) as usize
            } else {
                0
            },
            generation: self.generation,
        })
    }
}

fn is_root_ignored(root: &Path, workspace_root: &Path, follow_symlinks: bool) -> bool {
    // Only inspect ancestors inside the workspace root; never walk above it toward `/`.
    if !root.starts_with(workspace_root) || root == workspace_root {
        return false;
    }
    let config_ignore = helix_loader::config_dir().join("ignore");
    let mut current = root;
    while current != workspace_root {
        let Some(parent) = current.parent() else {
            break;
        };
        let target = current.to_path_buf();
        let parent_buf = parent.to_path_buf();
        let visible = ignore::WalkBuilder::new(parent)
            .hidden(false)
            .parents(true)
            .follow_links(follow_symlinks)
            .max_depth(Some(1))
            .add_custom_ignore_filename(&config_ignore)
            .add_custom_ignore_filename(".helix/ignore")
            .filter_entry(move |entry| entry.path() == parent_buf || entry.path() == target)
            .build()
            .filter_map(Result::ok)
            .any(|entry| entry.path() == current);
        if !visible {
            return true;
        }
        current = parent;
    }
    false
}

fn list_directory(dir: &Path, config: &FileExplorerConfig) -> io::Result<Vec<(PathBuf, bool)>> {
    dir.read_dir()?;
    let config_ignore = helix_loader::config_dir().join("ignore");
    let mut content: Vec<(PathBuf, bool)> = ignore::WalkBuilder::new(dir)
        .hidden(config.hidden)
        .parents(config.parents)
        .ignore(config.ignore)
        .follow_links(config.follow_symlinks)
        .git_ignore(config.git_ignore)
        .git_global(config.git_global)
        .git_exclude(config.git_exclude)
        .max_depth(Some(1))
        .add_custom_ignore_filename(&config_ignore)
        .add_custom_ignore_filename(".helix/ignore")
        .types(super::get_excluded_types())
        .build()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if path == dir {
                return None;
            }
            let is_dir = entry
                .file_type()
                .map_or_else(|| path.is_dir(), |ft| ft.is_dir());
            Some((path.to_path_buf(), is_dir))
        })
        .collect();
    content.sort_by(|(path1, is_dir1), (path2, is_dir2)| (!is_dir1, path1).cmp(&(!is_dir2, path2)));
    Ok(content)
}

fn unignored_children(dir: &Path, config: &FileExplorerConfig) -> Option<HashSet<PathBuf>> {
    // When all ignore filters are already enabled in the listing walk, every returned child
    // is guaranteed unignored, so a second WalkBuilder pass is unnecessary.
    if config.parents
        && config.ignore
        && config.git_ignore
        && config.git_global
        && config.git_exclude
    {
        return None;
    }
    let config_ignore = helix_loader::config_dir().join("ignore");
    Some(
        ignore::WalkBuilder::new(dir)
            .hidden(false)
            .parents(true)
            .follow_links(config.follow_symlinks)
            .max_depth(Some(1))
            .add_custom_ignore_filename(&config_ignore)
            .add_custom_ignore_filename(".helix/ignore")
            .build()
            .filter_map(Result::ok)
            .map(|entry| entry.into_path())
            .collect(),
    )
}

fn resolve_entry_icons(
    path: &Path,
    is_dir: bool,
    icons: Option<&file_icons::IconTheme>,
    loader: &Loader,
) -> [char; 2] {
    let Some(icons) = icons else {
        return ['\0', '\0'];
    };
    if is_dir {
        [
            icons.directory_icon(path, false),
            icons.directory_icon(path, true),
        ]
    } else {
        let glyph = icons.file_icon(path, loader);
        [glyph, glyph]
    }
}

fn read_children(
    dir: &Path,
    depth: usize,
    parent_ignored: bool,
    config: &FileExplorerConfig,
    icons: Option<&file_icons::IconTheme>,
    loader: &Loader,
) -> io::Result<Vec<Entry>> {
    let items = list_directory(dir, config)?;
    let unignored = if parent_ignored {
        None
    } else {
        unignored_children(dir, config)
    };
    Ok(items
        .into_iter()
        .map(|(path, is_dir)| {
            let name = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let ignored =
                parent_ignored || unignored.as_ref().is_some_and(|set| !set.contains(&path));
            let icon = resolve_entry_icons(&path, is_dir, icons, loader);
            Entry {
                path,
                name,
                is_dir,
                ignored,
                depth,
                expanded: false,
                icon,
            }
        })
        .collect())
}

#[allow(clippy::too_many_arguments)]
fn build_tree_dfs(
    dir: &Path,
    depth: usize,
    parent_ignored: bool,
    expanded: &HashSet<PathBuf>,
    config: &FileExplorerConfig,
    icons: Option<&file_icons::IconTheme>,
    loader: &Loader,
    out: &mut Vec<Entry>,
) -> io::Result<()> {
    let children = read_children(dir, depth, parent_ignored, config, icons, loader)?;
    for mut entry in children {
        let should_expand = entry.is_dir && expanded.contains(&entry.path);
        let child_path = should_expand.then(|| entry.path.clone());
        let child_ignored = entry.ignored;
        entry.expanded = should_expand;
        out.push(entry);
        if let Some(child_path) = child_path {
            if let Err(err) = build_tree_dfs(
                &child_path,
                depth + 1,
                child_ignored,
                expanded,
                config,
                icons,
                loader,
                out,
            ) {
                log::debug!(
                    "could not expand {} during refresh: {err}",
                    child_path.display()
                );
                if let Some(last) = out.last_mut() {
                    last.expanded = false;
                }
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct GitStatusSnapshot {
    statuses: HashMap<PathBuf, GitStatuses>,
    /// Directories reported as collapsed untracked subtrees by `gix`.
    untracked_dirs: HashSet<PathBuf>,
}

/// A persistent directory tree beside the editor's document views.
pub(super) struct FileExplorer {
    root: PathBuf,
    root_title: String,
    workspace_root: PathBuf,
    root_ignored: bool,
    icons: Arc<file_icons::IconTheme>,
    root_icon: char,
    cached_icons_ptr: usize,
    cached_loader_ptr: usize,
    entries: Vec<Entry>,
    selected: usize,
    offset: usize,
    reveal_selection: bool,
    current_path: Option<PathBuf>,
    area: Rect,
    git_status: Arc<ArcSwap<GitStatusSnapshot>>,
    git_status_gen: Arc<AtomicU64>,
    git_status_cancel: Arc<AtomicBool>,
    tree_generation: u64,
    pub focused: bool,
}

pub(super) enum Outcome {
    Ignored,
    Consumed,
    Close,
    OpenExternal(PathBuf),
    Delete(PathBuf),
    Rename(PathBuf),
    Create(PathBuf),
    CreateDirectory(PathBuf),
    ContextMenu {
        position: helix_core::Position,
        path: PathBuf,
        is_dir: bool,
    },
}

impl FileExplorer {
    pub fn new(root: PathBuf, editor: &Editor) -> io::Result<Self> {
        let config = &editor.config().file_explorer;
        let workspace_root = helix_loader::find_workspace_in(&root).0;
        let root_ignored = is_root_ignored(&root, &workspace_root, config.follow_symlinks);
        let icons = if config.icons {
            file_icons::IconTheme::load(&helix_loader::config_dir().join("icons.toml"))
        } else {
            file_icons::IconTheme::builtin()
        };
        let loader = editor.syn_loader.load();
        let icons_ref = config.icons.then_some(icons.as_ref());
        let entries = read_children(&root, 0, root_ignored, config, icons_ref, &loader)?;
        let root_title = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned();
        let root_icon = if config.icons {
            icons.directory_icon(&root, true)
        } else {
            '\0'
        };
        let cached_icons_ptr = if config.icons {
            Arc::as_ptr(&icons) as usize
        } else {
            0
        };
        let cached_loader_ptr = if config.icons {
            Arc::as_ptr(&loader) as usize
        } else {
            0
        };
        let mut explorer = Self {
            root,
            root_title,
            workspace_root,
            root_ignored,
            icons,
            root_icon,
            cached_icons_ptr,
            cached_loader_ptr,
            entries,
            selected: 0,
            offset: 0,
            reveal_selection: true,
            current_path: None,
            area: Rect::default(),
            git_status: Arc::new(ArcSwap::from_pointee(GitStatusSnapshot::default())),
            git_status_gen: Arc::new(AtomicU64::new(0)),
            git_status_cancel: Arc::new(AtomicBool::new(false)),
            tree_generation: 0,
            focused: true,
        };
        explorer.sync_current_file(editor)?;
        explorer.refresh_git_status(editor);
        Ok(explorer)
    }

    pub(super) fn reveal_current_file(&mut self, editor: &Editor) -> io::Result<()> {
        self.current_path = None;
        self.sync_current_file(editor)
    }

    fn sync_current_file(&mut self, editor: &Editor) -> io::Result<()> {
        let path = helix_view::doc!(editor).path();
        if self.current_path.as_deref() == path {
            return Ok(());
        }
        self.current_path = path.map(Path::to_path_buf);
        let Some(path) = path else {
            return Ok(());
        };
        if !path.starts_with(&self.root) {
            return Ok(());
        }
        // Reveal only the ancestors of the current file; other directories remain lazy.
        let mut index = 0;
        while index < self.entries.len() {
            let entry = &self.entries[index];
            if entry.path == path {
                self.selected = index;
                self.reveal_selection = true;
                break;
            }
            if entry.is_dir && path.starts_with(&entry.path) {
                self.expand(index, editor)?;
            }
            index += 1;
        }
        Ok(())
    }

    fn refresh_git_status(&mut self, editor: &Editor) {
        // Cancel any previous in-flight status scan before launching a new one.
        self.git_status_cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.git_status_cancel = cancel.clone();
        let generation = self.git_status_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let latest = self.git_status_gen.clone();
        let snapshot = self.git_status.clone();
        let root = self.root.clone();
        let providers = editor.diff_providers.clone();
        let trust_full = editor
            .workspace_trust
            .query(
                &self.workspace_root,
                helix_loader::workspace_trust::TrustQuery::Git,
            )
            .is_trusted();
        tokio::spawn(async move {
            let mut statuses = HashMap::<PathBuf, GitStatuses>::new();
            let mut untracked_dirs = HashSet::<PathBuf>::new();
            if let Some(changes) = providers
                .file_statuses(root.clone(), trust_full, cancel.clone())
                .await
            {
                if cancel.load(Ordering::Relaxed) || latest.load(Ordering::Relaxed) != generation {
                    return;
                }
                for change in changes {
                    let status = match &change {
                        FileChange::Untracked { path } => {
                            if path.is_dir() {
                                untracked_dirs.insert(path.clone());
                            }
                            GitStatus::Untracked
                        }
                        FileChange::Added { .. } => GitStatus::Added,
                        FileChange::Deleted { .. } => GitStatus::Deleted,
                        FileChange::Renamed { .. } => GitStatus::Renamed,
                        FileChange::Modified { .. } => GitStatus::Modified,
                        FileChange::Conflict { .. } => GitStatus::Conflict,
                    };
                    let mut record = |path: &Path| {
                        for ancestor in path.ancestors().take_while(|path| path.starts_with(&root))
                        {
                            if let Some(existing) = statuses.get_mut(ancestor) {
                                existing.insert(status);
                            } else {
                                let mut s = GitStatuses::default();
                                s.insert(status);
                                statuses.insert(ancestor.to_path_buf(), s);
                            }
                        }
                    };
                    record(change.path());
                    if let FileChange::Renamed { from_path, .. } = &change {
                        record(from_path);
                    }
                }
            }
            if cancel.load(Ordering::Relaxed) || latest.load(Ordering::Relaxed) != generation {
                return;
            }
            snapshot.store(Arc::new(GitStatusSnapshot {
                statuses,
                untracked_dirs,
            }));
            helix_event::request_redraw();
        });
    }

    fn expand(&mut self, index: usize, editor: &Editor) -> io::Result<()> {
        let entry = &self.entries[index];
        if !entry.is_dir || entry.expanded {
            return Ok(());
        }
        let config = &editor.config().file_explorer;
        let loader = editor.syn_loader.load();
        let icons_ref = config.icons.then_some(self.icons.as_ref());
        let children = read_children(
            &entry.path,
            entry.depth + 1,
            entry.ignored,
            config,
            icons_ref,
            &loader,
        )?;
        self.entries[index].expanded = true;
        self.entries.splice(index + 1..index + 1, children);
        self.tree_generation = self.tree_generation.wrapping_add(1);
        Ok(())
    }

    fn collapse(&mut self) {
        let depth = self.entries[self.selected].depth;
        let end = self.entries[self.selected + 1..]
            .iter()
            .position(|entry| entry.depth <= depth)
            .map_or(self.entries.len(), |index| self.selected + 1 + index);
        self.entries.drain(self.selected + 1..end);
        self.entries[self.selected].expanded = false;
        self.tree_generation = self.tree_generation.wrapping_add(1);
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn snapshot_request(&self, editor: &Editor) -> RefreshRequest {
        let expanded = self
            .entries
            .iter()
            .filter(|entry| entry.expanded)
            .map(|entry| entry.path.clone())
            .collect();
        RefreshRequest {
            root: self.root.clone(),
            workspace_root: self.workspace_root.clone(),
            expanded,
            config: editor.config().file_explorer.clone(),
            icons: self.icons.clone(),
            syn_loader: editor.syn_loader.load_full(),
            generation: self.tree_generation,
        }
    }

    pub(crate) fn apply_snapshot(&mut self, snapshot: RefreshSnapshot, editor: &Editor) {
        if snapshot.root != self.root || snapshot.generation != self.tree_generation {
            return;
        }
        self.replace_entries(
            snapshot.entries,
            snapshot.root_ignored,
            snapshot.icons_ptr,
            snapshot.loader_ptr,
            editor,
        );
    }

    fn replace_entries(
        &mut self,
        new_entries: Vec<Entry>,
        root_ignored: bool,
        icons_ptr: usize,
        loader_ptr: usize,
        editor: &Editor,
    ) {
        let next_selected = if let Some(selected) = self.entries.get(self.selected) {
            new_entries
                .iter()
                .position(|e| e.path == selected.path)
                .unwrap_or_else(|| {
                    // After deletion, follow the next surviving entry in the old display order.
                    // Unrelated inserts or removals may have shifted all its row numbers.
                    let rows: HashMap<_, _> = new_entries
                        .iter()
                        .enumerate()
                        .map(|(row, entry)| (&entry.path, row))
                        .collect();
                    self.entries[self.selected + 1..]
                        .iter()
                        .chain(self.entries[..self.selected].iter().rev())
                        .find_map(|entry| rows.get(&entry.path).copied())
                        .unwrap_or(0)
                })
        } else {
            0
        };
        self.entries = new_entries;
        self.root_ignored = root_ignored;
        self.selected = next_selected;
        self.cached_icons_ptr = icons_ptr;
        self.cached_loader_ptr = loader_ptr;
        self.tree_generation = self.tree_generation.wrapping_add(1);
        self.refresh_git_status(editor);
    }

    pub(super) fn refresh(&mut self, editor: &Editor) -> io::Result<()> {
        let request = self.snapshot_request(editor);
        let snapshot = request.run()?;
        self.replace_entries(
            snapshot.entries,
            snapshot.root_ignored,
            snapshot.icons_ptr,
            snapshot.loader_ptr,
            editor,
        );
        Ok(())
    }

    fn validate_name(name: &str) -> io::Result<()> {
        let mut components = Path::new(name).components();
        if !matches!(components.next(), Some(std::path::Component::Normal(_)))
            || components.next().is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "enter a name without directory components",
            ));
        }
        Ok(())
    }

    pub(super) fn create_path(parent: &Path, name: &str) -> io::Result<PathBuf> {
        let is_dir = name.ends_with(std::path::is_separator);
        let name = name.trim_end_matches(std::path::is_separator);
        Self::validate_name(name)?;
        let path = parent.join(name);
        if is_dir {
            std::fs::create_dir(&path)?;
        } else {
            std::fs::File::create_new(&path)?;
        }
        Ok(path)
    }

    pub(super) fn refresh_after_create(&mut self, path: &Path, editor: &Editor) -> io::Result<()> {
        self.refresh(editor)?;
        let mut index = 0;
        while index < self.entries.len() {
            let entry = &self.entries[index];
            if entry.path == path {
                self.selected = index;
                self.reveal_selection = true;
                break;
            }
            if entry.is_dir && path.starts_with(&entry.path) {
                self.expand(index, editor)?;
            }
            index += 1;
        }
        Ok(())
    }

    pub(super) fn rename_path(
        old_path: &Path,
        name: &str,
        editor: &mut Editor,
    ) -> io::Result<PathBuf> {
        Self::validate_name(name)?;
        let new_path = old_path.with_file_name(name);
        if new_path == old_path {
            return Ok(new_path);
        }
        std::fs::symlink_metadata(old_path)?;
        match std::fs::symlink_metadata(&new_path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} already exists", new_path.display()),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let descendants: Vec<_> = editor
            .documents()
            .filter_map(|doc| {
                let relative = doc.path()?.strip_prefix(old_path).ok()?;
                (!relative.as_os_str().is_empty()).then(|| (doc.id(), new_path.join(relative)))
            })
            .collect();
        editor.move_path(old_path, &new_path)?;
        for (id, path) in descendants {
            editor.set_doc_path(id, &path);
        }
        Ok(new_path)
    }

    pub(super) fn refresh_after_rename(
        &mut self,
        old_path: &Path,
        new_path: &Path,
        editor: &Editor,
    ) -> io::Result<()> {
        for entry in &mut self.entries {
            if let Ok(relative) = entry.path.strip_prefix(old_path) {
                entry.path = new_path.join(relative);
            }
        }
        self.refresh(editor)
    }

    fn activate(&mut self, editor: &mut Editor, action: Action) -> Outcome {
        let Some(entry) = self.entries.get(self.selected) else {
            return Outcome::Consumed;
        };
        let result = if entry.is_dir {
            if entry.expanded {
                self.collapse();
                Ok(())
            } else {
                self.expand(self.selected, editor)
                    .map_err(anyhow::Error::from)
            }
        } else {
            let path = entry.path.clone();
            return self.open_path(&path, editor, action);
        };
        if let Err(err) = result {
            editor.set_error(format!("File explorer: {err}"));
        }
        Outcome::Consumed
    }

    pub(super) fn open_path(
        &mut self,
        path: &Path,
        editor: &mut Editor,
        action: Action,
    ) -> Outcome {
        match crate::file_is_binary(path) {
            Ok(true) => return Outcome::OpenExternal(path.to_path_buf()),
            Err(err) => {
                editor.set_error(format!("File explorer: {err}"));
                return Outcome::Consumed;
            }
            Ok(false) => {}
        }
        match editor.open(path, action) {
            Ok(_) => self.focused = false,
            Err(err) => editor.set_error(format!("File explorer: {err}")),
        }
        Outcome::Consumed
    }

    fn move_selection(&mut self, amount: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(amount)
            .min(self.entries.len().saturating_sub(1));
    }

    pub fn handle_event(&mut self, event: &Event, editor: &mut Editor) -> Outcome {
        if self.focused && matches!(event, Event::Key(_) | Event::Paste(_)) {
            editor.status_msg = None;
            editor.reset_idle_timer();
            if matches!(event, Event::Key(_)) {
                self.reveal_selection = true;
            }
        }
        let result: anyhow::Result<()> = match event {
            Event::Mouse(mouse) => {
                if mouse.column < self.area.x
                    || mouse.column >= self.area.right()
                    || mouse.row < self.area.y
                    || mouse.row >= self.area.bottom()
                {
                    if matches!(
                        mouse.kind,
                        MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
                    ) {
                        self.focused = false;
                    }
                    return Outcome::Ignored;
                }
                match mouse.kind {
                    MouseEventKind::Down(_)
                    | MouseEventKind::ScrollUp
                    | MouseEventKind::ScrollDown => {
                        editor.status_msg = None;
                        editor.reset_idle_timer();
                    }
                    // Unhandled hover/release/drag events over the sidebar must not trigger
                    // full-editor redraws.
                    _ => return Outcome::Ignored,
                }
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Right) => {
                        self.focused = true;
                        let entry = mouse.row.checked_sub(self.area.y + 1).and_then(|row| {
                            let index = self.offset + usize::from(row);
                            self.entries.get(index).map(|entry| (index, entry))
                        });
                        let (path, is_dir) = if let Some((index, entry)) = entry {
                            self.selected = index;
                            self.reveal_selection = true;
                            (entry.path.clone(), entry.is_dir)
                        } else {
                            (self.root.clone(), true)
                        };
                        return Outcome::ContextMenu {
                            position: helix_core::Position::new(
                                mouse.row.into(),
                                mouse.column.into(),
                            ),
                            path,
                            is_dir,
                        };
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        self.focused = true;
                        if mouse.row > self.area.y && mouse.column < self.area.right() - 1 {
                            let index = self.offset + usize::from(mouse.row - self.area.y - 1);
                            if index < self.entries.len() {
                                self.selected = index;
                                self.reveal_selection = true;
                                return self.activate(editor, Action::Replace);
                            }
                        }
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let amount = if mouse.kind == MouseEventKind::ScrollUp {
                            -3
                        } else {
                            3
                        };
                        let height = usize::from(self.area.height.saturating_sub(1));
                        self.offset = self
                            .offset
                            .saturating_add_signed(amount)
                            .min(self.entries.len().saturating_sub(height));
                        self.reveal_selection = false;
                    }
                    _ => {}
                }
                return Outcome::Consumed;
            }
            Event::Key(key) if self.focused => match *key {
                key!(Esc) | key!(Tab) => {
                    self.focused = false;
                    return Outcome::Consumed;
                }
                key!('q') => return Outcome::Close,
                // Hand command prompts and window/keymap prefixes back to the editor.
                key!(':') | key!(' ') | ctrl!('w') => {
                    self.focused = false;
                    return Outcome::Ignored;
                }
                key!('j') | key!(Down) => {
                    self.move_selection(1);
                    Ok(())
                }
                key!('k') | key!(Up) => {
                    self.move_selection(-1);
                    Ok(())
                }
                key!(Home) | key!('g') => {
                    self.selected = 0;
                    Ok(())
                }
                key!(End) | key!('G') => {
                    self.selected = self.entries.len().saturating_sub(1);
                    Ok(())
                }
                key!(PageDown) | ctrl!('d') => {
                    self.move_selection(self.area.height.saturating_sub(2) as isize);
                    Ok(())
                }
                key!(PageUp) | ctrl!('u') => {
                    self.move_selection(-(self.area.height.saturating_sub(2) as isize));
                    Ok(())
                }
                key!('h') | key!(Left) => {
                    if let Some(entry) = self.entries.get(self.selected) {
                        if entry.expanded {
                            self.collapse();
                        } else if let Some(parent) = self.entries[..self.selected]
                            .iter()
                            .rposition(|parent| parent.depth < entry.depth)
                        {
                            self.selected = parent;
                        }
                    }
                    Ok(())
                }
                key!('l') | key!(Right) => {
                    if let Some(entry) = self.entries.get(self.selected) {
                        if entry.is_dir {
                            if entry.expanded {
                                if self
                                    .entries
                                    .get(self.selected + 1)
                                    .is_some_and(|child| child.depth > entry.depth)
                                {
                                    self.selected += 1;
                                }
                                Ok(())
                            } else {
                                self.expand(self.selected, editor).map_err(Into::into)
                            }
                        } else {
                            return self.activate(editor, Action::Replace);
                        }
                    } else {
                        Ok(())
                    }
                }
                key!(Enter) => return self.activate(editor, Action::Replace),
                ctrl!('v') => return self.activate(editor, Action::VerticalSplit),
                ctrl!('s') => return self.activate(editor, Action::HorizontalSplit),
                key!('a') => {
                    let parent =
                        self.entries
                            .get(self.selected)
                            .map_or(self.root.as_path(), |entry| {
                                if entry.is_dir {
                                    &entry.path
                                } else {
                                    entry.path.parent().unwrap_or(&self.root)
                                }
                            });
                    return Outcome::Create(parent.to_path_buf());
                }
                key!('d') => {
                    if let Some(entry) = self.entries.get(self.selected) {
                        return Outcome::Delete(entry.path.clone());
                    }
                    Ok(())
                }
                key!('r') => {
                    if let Some(entry) = self.entries.get(self.selected) {
                        return Outcome::Rename(entry.path.clone());
                    }
                    Ok(())
                }
                key!('R') => self.refresh(editor).map_err(Into::into),
                _ => Ok(()),
            },
            Event::Paste(_) if self.focused => return Outcome::Consumed,
            _ => return Outcome::Ignored,
        };
        if let Err(err) = result {
            editor.set_error(format!("File explorer: {err}"));
        }
        Outcome::Consumed
    }

    /// Reserve space only when both the tree and document remain usable.
    pub fn layout(&mut self, area: Rect, width: u16) -> Rect {
        let width = if area.width >= 33 && area.height >= 3 {
            width.clamp(12, area.width - 21)
        } else {
            self.focused = false;
            0
        };
        let explorer_area = area.clip_bottom(1).with_width(width);
        if explorer_area.height != self.area.height {
            self.reveal_selection = true;
        }
        self.area = explorer_area;
        Rect::new(area.x + width, area.y, area.width - width, area.height)
    }

    fn ensure_icon_cache(&mut self, editor: &Editor) {
        let loader = editor.syn_loader.load();
        let icons_ptr = Arc::as_ptr(&self.icons) as usize;
        let loader_ptr = Arc::as_ptr(&loader) as usize;
        if self.cached_icons_ptr == icons_ptr && self.cached_loader_ptr == loader_ptr {
            return;
        }
        self.root_icon = self.icons.directory_icon(&self.root, true);
        for entry in &mut self.entries {
            entry.icon = resolve_entry_icons(
                &entry.path,
                entry.is_dir,
                Some(self.icons.as_ref()),
                &loader,
            );
        }
        self.cached_icons_ptr = icons_ptr;
        self.cached_loader_ptr = loader_ptr;
    }

    pub fn render(&mut self, surface: &mut Surface, editor: &Editor) {
        if let Err(err) = self.sync_current_file(editor) {
            log::warn!("Failed to reveal current file in explorer: {err}");
        }
        let area = self.area;
        if area.width == 0 {
            return;
        }
        let theme = &editor.theme;
        let icons = editor.config().file_explorer.icons;
        if icons {
            self.ensure_icon_cache(editor);
        }
        let git_status = self.git_status.load();
        let width = usize::from(area.width - 1);

        // Hoist all theme lookups once per frame instead of repeating them per visible row.
        let header_style = theme.get(if self.focused {
            "ui.statusline"
        } else {
            "ui.statusline.inactive"
        });
        let bg_style = theme.get("ui.background");
        let selected_style = theme.get(if self.focused {
            "ui.selection.primary"
        } else {
            "ui.selection"
        });
        let dir_style = theme.get("ui.text.directory");
        let text_style = theme.get("ui.text");
        let ignored_style = theme
            .try_get_exact("ui.file-explorer.ignored")
            .unwrap_or_else(|| theme.get("ui.text.inactive"));
        let window_style = theme.get("ui.window");
        let git_colors = GitStatus::ALL.map(|status| status.foreground(theme));

        surface.set_style(area.with_height(1), header_style);
        let root_status = git_status
            .statuses
            .get(&self.root)
            .copied()
            .unwrap_or_default();
        let root_label_width = root_status.label_width(width);
        let mut icon_buf = [0u8; 4];
        if icons && root_label_width > 0 {
            let icon_str = self.root_icon.encode_utf8(&mut icon_buf);
            surface.set_grapheme(area.x, area.y, icon_str, 1, header_style);
            if root_label_width > 2 {
                surface.set_stringn(
                    area.x + 2,
                    area.y,
                    &self.root_title,
                    root_label_width - 2,
                    header_style,
                );
            }
        } else {
            surface.set_stringn(
                area.x,
                area.y,
                &self.root_title,
                root_label_width,
                header_style,
            );
        }
        root_status.render(area.right() - 1, area.y, surface, &git_colors, header_style);

        let height = usize::from(area.height - 1);
        // Mouse scrolling may leave the selection outside the viewport.
        if self.reveal_selection {
            self.offset = self.offset.min(self.selected);
            if self.selected >= self.offset + height {
                self.offset = self.selected + 1 - height;
            }
            self.reveal_selection = false;
        }
        self.offset = self.offset.min(self.entries.len().saturating_sub(height));

        // Propagate collapsed untracked directory state to visible descendants without
        // enumerating every file inside untracked directories during `git status`.
        let mut untracked_ancestor_depth: Option<usize> = None;
        if self.offset > 0 && !git_status.untracked_dirs.is_empty() {
            let mut min_depth = self.entries[self.offset].depth;
            for entry in self.entries[..self.offset].iter().rev() {
                if entry.depth < min_depth {
                    min_depth = entry.depth;
                    if entry.is_dir && git_status.untracked_dirs.contains(&entry.path) {
                        untracked_ancestor_depth = Some(entry.depth);
                    }
                    if min_depth == 0 {
                        break;
                    }
                }
            }
        }

        for (row, entry) in self
            .entries
            .iter()
            .skip(self.offset)
            .take(height)
            .enumerate()
        {
            if untracked_ancestor_depth.is_some_and(|d| entry.depth <= d) {
                untracked_ancestor_depth = None;
            }
            let index = self.offset + row;
            let y = area.y + 1 + row as u16;
            let base = if index == self.selected {
                selected_style
            } else {
                bg_style
            };
            surface.set_style(Rect::new(area.x, y, area.width - 1, 1), base);
            let mut status = git_status
                .statuses
                .get(&entry.path)
                .copied()
                .unwrap_or_default();
            if untracked_ancestor_depth.is_some() && !entry.ignored {
                status.insert(GitStatus::Untracked);
            }
            if entry.is_dir
                && entry.expanded
                && untracked_ancestor_depth.is_none()
                && git_status.untracked_dirs.contains(&entry.path)
            {
                untracked_ancestor_depth = Some(entry.depth);
            }
            let label_width = status.label_width(width);
            let show_icon = icons && label_width >= 4;
            let prefix_width = if show_icon { 2 } else { 0 };
            let indent = (entry.depth * 2).min(label_width.saturating_sub(prefix_width + 1));
            let foreground = status
                .iter()
                .next()
                .and_then(|status| git_colors[status as usize]);
            let mut style = base.patch(if entry.is_dir { dir_style } else { text_style });
            // Preserve directory identity and selection backgrounds while coloring changed files.
            if !entry.is_dir {
                style.fg = foreground.or(style.fg);
            }
            if entry.ignored {
                style = style.patch(ignored_style);
                style.bg = base.bg;
            }
            let mut x = area.x + indent as u16;
            let mut rem = label_width.saturating_sub(indent);
            if show_icon && rem > 0 {
                let glyph = entry.icon[usize::from(entry.expanded)];
                let icon_str = glyph.encode_utf8(&mut icon_buf);
                surface.set_grapheme(x, y, icon_str, 1, style);
                x += 2;
                rem = rem.saturating_sub(2);
            }
            if rem > 0 {
                surface.set_stringn(x, y, &entry.name, rem, style);
            }
            status.render(area.right() - 1, y, surface, &git_colors, style);
        }
        if self.entries.is_empty() && area.height > 1 {
            surface.set_stringn(
                area.x,
                area.y + 1,
                "(empty)",
                width,
                theme.get("ui.text.inactive"),
            );
        }
        for y in area.y..area.bottom() {
            surface.set_grapheme(area.right() - 1, y, "│", 1, window_style);
        }
        if self.entries.len() > height && height > 0 {
            let thumb_height = (height * height).div_ceil(self.entries.len());
            let thumb_top = (height - thumb_height) * self.offset / (self.entries.len() - height);
            let style = window_style.patch(theme.get("ui.menu.scroll"));
            for row in thumb_top..thumb_top + thumb_height {
                surface.set_grapheme(area.right() - 1, area.y + 1 + row as u16, "▐", 1, style);
            }
        }
    }
}

impl Drop for FileExplorer {
    fn drop(&mut self) {
        self.git_status_cancel.store(true, Ordering::Relaxed);
    }
}
