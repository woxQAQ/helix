//! Filesystem events invalidate disk and VCS snapshots; applying them stays on the editor thread.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use arc_swap::ArcSwap;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use crate::{compositor::Compositor, job::Jobs, ui::EditorView};
use helix_view::{
    document::{diff_base_bytes_digest, from_reader},
    DocumentId, Editor,
};

#[derive(Default, Clone, PartialEq, Eq)]
struct WatchInputs {
    doc_parents: Vec<PathBuf>,
    explorer_root: Option<PathBuf>,
}

pub(crate) struct FileWatcher {
    inputs: Arc<Mutex<WatchInputs>>,
    registrations: std::sync::mpsc::SyncSender<()>,
    stopped: Arc<AtomicBool>,
    doc_count: usize,
    doc_paths: Vec<(DocumentId, PathBuf)>,
    explorer_root: Option<PathBuf>,
    trigger: mpsc::Sender<()>,
    events: mpsc::Receiver<()>,
    worker: tokio::task::JoinHandle<()>,
    generation: Arc<AtomicU64>,
    conflicts: Arc<Mutex<HashMap<PathBuf, std::time::SystemTime>>>,
}

impl FileWatcher {
    pub(crate) fn new(diff_providers: helix_vcs::DiffProviderRegistry) -> Self {
        // Both channels are bounded: bursts invalidate a snapshot once, regardless of event count.
        let (trigger, mut raw_events) = mpsc::channel(1);
        let (ready, events) = mpsc::channel(1);
        let inputs = Arc::new(Mutex::new(WatchInputs::default()));
        let (registrations, requests) = std::sync::mpsc::sync_channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let has_recursive_roots = Arc::new(AtomicBool::new(false));
        let registration_inputs = inputs.clone();
        let registration_stop = stopped.clone();
        let registration_sender = registrations.clone();
        let registration_recursive = has_recursive_roots.clone();
        let retired = Arc::new(Mutex::new(HashSet::<PathBuf>::new()));
        let retired_events = retired.clone();
        let sender = trigger.clone();
        std::thread::spawn(move || {
            let changes = sender.clone();
            let mut watcher: RecommendedWatcher =
                match notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                    match event {
                        Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => (),
                        Ok(event) => {
                            let is_remove_or_rename = matches!(
                                event.kind,
                                notify::EventKind::Remove(_)
                                    | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                            );
                            if is_remove_or_rename {
                                retired_events
                                    .lock()
                                    .unwrap()
                                    .extend(event.paths.iter().cloned());
                            }
                            // Only directories change the set of watched paths, and only when
                            // recursive subtrees (e.g. git refs or an open explorer) are watched.
                            // Re-registering for plain file churn wastes work and restarts
                            // macOS's single FSEvent stream.
                            if has_recursive_roots.load(Ordering::Relaxed)
                                && matches!(
                                    event.kind,
                                    notify::EventKind::Create(_)
                                        | notify::EventKind::Remove(_)
                                        | notify::EventKind::Modify(
                                            notify::event::ModifyKind::Name(_)
                                        )
                                )
                                && (matches!(
                                    event.kind,
                                    notify::EventKind::Create(notify::event::CreateKind::Folder)
                                        | notify::EventKind::Remove(
                                            notify::event::RemoveKind::Folder
                                        )
                                        | notify::EventKind::Modify(
                                            notify::event::ModifyKind::Name(_)
                                        )
                                ) || event.paths.iter().any(|path| path.is_dir()))
                            {
                                let _ = registration_sender.try_send(());
                            }
                            let _ = changes.try_send(());
                        }
                        Err(err) => {
                            log::warn!("file watcher: {err}");
                            let _ = changes.try_send(());
                        }
                    }
                }) {
                    Ok(watcher) => watcher,
                    Err(err) => {
                        log::warn!("could not start file watcher: {err}");
                        return;
                    }
                };
            let mut watched = HashSet::<PathBuf>::new();
            // Cache VCS watch-path discovery on the background thread so it never blocks UI ticks.
            let mut vcs_paths = HashMap::<PathBuf, Vec<(PathBuf, bool)>>::new();
            while requests.recv().is_ok() {
                if registration_stop.load(Ordering::Relaxed) {
                    break;
                }
                let snapshot = registration_inputs.lock().unwrap().clone();
                let mut directories: HashSet<PathBuf> = snapshot.doc_parents.into_iter().collect();
                if let Some(root) = &snapshot.explorer_root {
                    directories.insert(root.clone());
                }
                vcs_paths.retain(|path, _| directories.contains(path));
                for directory in &directories {
                    vcs_paths
                        .entry(directory.clone())
                        .or_insert_with(|| diff_providers.watch_paths(directory));
                }
                let mut roots: HashSet<(PathBuf, bool)> =
                    vcs_paths.values().flatten().cloned().collect();
                // Explicit document parents remain watched even when ignored by the workspace walker.
                roots.extend(directories.into_iter().map(|path| (path, false)));
                if let Some(root) = snapshot.explorer_root {
                    roots.insert((root, true));
                }
                registration_recursive.store(
                    roots.iter().any(|(_, recursive)| *recursive),
                    Ordering::Relaxed,
                );
                let mut desired = HashSet::new();
                for (root, recursive) in roots {
                    desired.insert(root.clone());
                    if recursive {
                        // Register directories individually so ignored build output consumes no watches.
                        for entry in ignore::WalkBuilder::new(&root)
                            .hidden(false)
                            .filter_entry(|entry| entry.file_name() != ".git")
                            .build()
                            .filter_map(Result::ok)
                        {
                            if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                                desired.insert(entry.into_path());
                            }
                        }
                    }
                }
                let retired = std::mem::take(&mut *retired.lock().unwrap());
                // Batch the whole diff into one watch change: on macOS each individual
                // watch/unwatch restarts the single FSEvent stream and drops the events
                // emitted in between.
                let mut paths = watcher.paths_mut();
                for path in &watched {
                    if retired.iter().any(|removed| path.starts_with(removed)) {
                        let _ = paths.remove(path);
                    }
                }
                watched.retain(|path| !retired.iter().any(|removed| path.starts_with(removed)));
                for path in watched.difference(&desired) {
                    let _ = paths.remove(path);
                }
                watched.retain(|path| desired.contains(path));
                let added: Vec<_> = desired.difference(&watched).cloned().collect();
                for path in added {
                    match paths.add(&path, RecursiveMode::NonRecursive) {
                        Ok(()) => (),
                        Err(err) => {
                            log::debug!("could not watch {}: {err}", path.display());
                            continue;
                        }
                    }
                    watched.insert(path);
                }
                if let Err(err) = paths.commit() {
                    log::debug!("could not apply watch changes: {err}");
                }
                let _ = sender.try_send(());
            }
        });
        let worker = tokio::spawn(async move {
            while raw_events.recv().await.is_some() {
                tokio::time::sleep(Duration::from_millis(200)).await;
                while raw_events.try_recv().is_ok() {}
                if ready.send(()).await.is_err() {
                    break;
                }
            }
        });
        Self {
            inputs,
            registrations,
            stopped,
            doc_count: usize::MAX,
            doc_paths: Vec::new(),
            explorer_root: None,
            trigger,
            events,
            worker,
            generation: Arc::new(AtomicU64::new(0)),
            conflicts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn request_refresh(&self) {
        let _ = self.trigger.try_send(());
    }

    pub(crate) async fn next(&mut self) -> Option<()> {
        self.events.recv().await
    }

    pub(crate) fn update(&mut self, editor: &Editor, compositor: &mut Compositor) {
        let explorer_root = compositor
            .find::<EditorView>()
            .and_then(|view| view.file_explorer_root());
        // Fast path: skip all allocations, locks, and background notifications when the set of
        // open document paths and explorer root has not changed since the last event-loop tick.
        if self.doc_count == editor.documents.len()
            && self.explorer_root.as_deref() == explorer_root
            && editor
                .documents()
                .filter_map(|doc| Some((doc.id(), doc.path()?)))
                .eq(self
                    .doc_paths
                    .iter()
                    .map(|(id, path)| (*id, path.as_path())))
        {
            return;
        }
        self.doc_count = editor.documents.len();
        self.doc_paths.clear();
        self.doc_paths.extend(
            editor
                .documents()
                .filter_map(|doc| Some((doc.id(), doc.path()?.to_owned()))),
        );
        self.explorer_root = explorer_root.map(ToOwned::to_owned);

        let mut doc_parents: Vec<PathBuf> = self
            .doc_paths
            .iter()
            .filter_map(|(_, path)| path.parent().map(ToOwned::to_owned))
            .collect();
        doc_parents.sort();
        doc_parents.dedup();
        let next = WatchInputs {
            doc_parents,
            explorer_root: self.explorer_root.clone(),
        };
        let mut inputs = self.inputs.lock().unwrap();
        if *inputs != next {
            *inputs = next;
            let _ = self.registrations.try_send(());
        }
    }

    pub(crate) fn refresh(&self, editor: &Editor, compositor: &mut Compositor, jobs: &mut Jobs) {
        // Saves publish their own disk state. A subsequent save completion requests another scan.
        if editor.write_count != 0 {
            return;
        }
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let latest = self.generation.clone();
        let conflicts = self.conflicts.clone();
        let providers = editor.diff_providers.clone();
        let explorer_request = compositor
            .find::<EditorView>()
            .and_then(|view| view.file_explorer_refresh_request(editor));
        let documents: Vec<_> = editor
            .documents()
            .filter_map(|doc| {
                Some((
                    doc.id(),
                    doc.path()?.to_owned(),
                    doc.version(),
                    doc.last_saved_time(),
                    doc.is_modified(),
                    doc.encoding(),
                    doc.diff_base_digest(),
                    doc.version_control_head(),
                    editor
                        .workspace_trust
                        .query(
                            doc.workspace_root(),
                            helix_loader::workspace_trust::TrustQuery::Git,
                        )
                        .is_trusted(),
                ))
            })
            .collect();
        jobs.callback(async move {
            let (snapshots, explorer_snapshot) = tokio::task::spawn_blocking(move || {
                let explorer_snapshot = explorer_request.and_then(|req| match req.run() {
                    Ok(snapshot) => Some(snapshot),
                    Err(err) => {
                        log::debug!("failed to refresh file explorer: {err}");
                        None
                    }
                });
                let vcs_queries: Vec<(PathBuf, bool)> = documents
                    .iter()
                    .map(|(_, path, .., trusted)| (path.clone(), *trusted))
                    .collect();
                let vcs_results = providers.snapshot_documents(&vcs_queries);
                let snapshots = documents
                    .into_iter()
                    .zip(vcs_results)
                    .map(
                        |(
                            (
                                id,
                                path,
                                version,
                                previous_save,
                                was_modified,
                                encoding,
                                prev_digest,
                                prev_head,
                                _trusted,
                            ),
                            helix_vcs::DocumentSnapshot {
                                diff_base: base,
                                head_name: head,
                            },
                        )| {
                            let disk = (|| -> anyhow::Result<_> {
                                let mut file = std::fs::File::open(&path)?;
                                let before = file.metadata()?.modified()?;
                                if before == previous_save {
                                    return Ok(None);
                                }
                                let (text, ..) = from_reader(&mut file, Some(encoding))?;
                                anyhow::ensure!(
                                    before == std::fs::metadata(&path)?.modified()?,
                                    "file changed during read"
                                );
                                Ok(Some((text, before)))
                            })();
                            let readonly = helix_stdx::faccess::readonly(&path);
                            let new_digest = base.as_deref().map(diff_base_bytes_digest);
                            let head_changed =
                                prev_head.as_deref().map(|h| h.as_ref()) != head.as_deref();
                            let base_changed = new_digest != prev_digest;
                            // Decode changed diff bases off the UI thread; skip untouched ones completely.
                            let vcs_update = if base_changed || head_changed {
                                let decoded_base = if base_changed {
                                    base.and_then(|bytes| {
                                        let digest = new_digest?;
                                        from_reader(&mut bytes.as_slice(), Some(encoding))
                                            .ok()
                                            .map(|(rope, ..)| (rope, digest))
                                    })
                                } else {
                                    None
                                };
                                Some((
                                    base_changed.then_some(decoded_base),
                                    head.map(|name| Arc::new(ArcSwap::from_pointee(name))),
                                ))
                            } else {
                                None
                            };
                            (
                                id,
                                path,
                                version,
                                previous_save,
                                was_modified,
                                readonly,
                                disk,
                                vcs_update,
                            )
                        },
                    )
                    .collect::<Vec<_>>();
                (snapshots, explorer_snapshot)
            })
            .await?;
            Ok(crate::job::Callback::EditorCompositor(Box::new(
                move |editor, compositor| {
                    if latest.load(Ordering::Relaxed) != generation || editor.write_count != 0 {
                        return;
                    }
                    let scrolloff = editor.config().scrolloff;
                    let mut conflicts = conflicts.lock().unwrap();
                    conflicts.retain(|path, _| editor.document_id_by_path(path).is_some());
                    let mut any_changed = false;
                    for (
                        id,
                        path,
                        version,
                        previous_save,
                        was_modified,
                        readonly,
                        disk,
                        vcs_update,
                    ) in snapshots
                    {
                        let Some(doc) = editor.document_mut(id) else {
                            continue;
                        };
                        if doc.path() != Some(path.as_path()) {
                            continue;
                        }
                        if let Some((base_update, head)) = vcs_update {
                            any_changed = true;
                            match base_update {
                                Some(base) => doc.refresh_diff_base_rope(base, head),
                                None => doc.set_version_control_head(head),
                            }
                        }
                        if doc.readonly != readonly {
                            doc.set_readonly(readonly);
                            any_changed = true;
                        }
                        if !doc.is_modified() {
                            conflicts.remove(&path);
                        }
                        let (text, saved_time) = match disk {
                            Ok(Some(disk)) => disk,
                            Ok(None) => continue,
                            Err(err) => {
                                log::debug!("could not refresh {}: {err}", path.display());
                                continue;
                            }
                        };
                        if doc.version() != version || doc.last_saved_time() != previous_save {
                            continue;
                        }
                        if doc.is_modified() {
                            if saved_time != doc.last_saved_time()
                                && doc.text() != &text
                                && conflicts.insert(path.clone(), saved_time) != Some(saved_time)
                            {
                                any_changed = true;
                                editor.set_warning(format!(
                                    "{} changed on disk; unsaved edits preserved",
                                    path.display()
                                ));
                            }
                            continue;
                        }
                        if was_modified {
                            continue;
                        }
                        let changed = doc.text() != &text;
                        let view_id = doc
                            .selections()
                            .keys()
                            .next()
                            .copied()
                            .unwrap_or(editor.tree.focus);
                        let view = helix_view::view_mut!(editor, view_id);
                        let doc = helix_view::doc_mut!(editor, &id);
                        doc.ensure_view_init(view_id);
                        doc.reload_text(view, text, saved_time);
                        let doc = helix_view::doc_mut!(editor, &id);
                        for (view, _) in editor.tree.views_mut() {
                            if view.doc == id {
                                view.ensure_cursor_in_view(doc, scrolloff);
                            }
                        }
                        if changed {
                            any_changed = true;
                            editor
                                .language_servers
                                .file_event_handler
                                .file_changed(path);
                        }
                    }
                    if let Some(snapshot) = explorer_snapshot {
                        if let Some(view) = compositor.find::<EditorView>() {
                            view.apply_file_explorer_snapshot(snapshot, editor);
                            any_changed = true;
                        }
                    }
                    if any_changed {
                        helix_event::request_redraw();
                    }
                },
            )))
        });
    }
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        let _ = self.registrations.try_send(());
        self.worker.abort();
    }
}
