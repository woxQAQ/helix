use std::{collections::HashMap, path::PathBuf, process::Stdio, time::Duration};

use helix_core::{text_annotations::InlineAnnotation, Rope};
use helix_view::{current_ref, graphics::Style, DocumentId, Editor};
use tokio::{io::AsyncWriteExt, process::Command, task::AbortHandle};

use crate::{commands, job, job::Jobs};

/// A request identifies the exact buffer snapshot whose line was blamed.
#[derive(Clone, PartialEq, Eq)]
struct BlameRequest {
    document: DocumentId,
    version: i32,
    diff_base_revision: u64,
    line: usize,
    path: PathBuf,
}

impl BlameRequest {
    fn current(editor: &Editor) -> Option<Self> {
        let (view, doc) = current_ref!(editor);
        Some(Self {
            document: doc.id(),
            version: doc.version(),
            diff_base_revision: doc.diff_base_revision(),
            line: doc
                .selection(view.id)
                .primary()
                .cursor_line(doc.text().slice(..)),
            path: doc.path()?.to_owned(),
        })
    }

    fn matches(&self, editor: &Editor) -> bool {
        let (view, doc) = current_ref!(editor);
        doc.id() == self.document
            && doc.version() == self.version
            && doc.diff_base_revision() == self.diff_base_revision
            && doc.path() == Some(self.path.as_path())
            && doc
                .selection(view.id)
                .primary()
                .cursor_line(doc.text().slice(..))
                == self.line
    }
}

#[derive(Default)]
pub(super) struct InlineBlame {
    enabled: bool,
    generation: u64,
    request: Option<BlameRequest>,
    annotation: Vec<InlineAnnotation>,
    in_flight: Option<AbortHandle>,
    cache_snapshot: Option<(DocumentId, i32, u64, PathBuf)>,
    cache: HashMap<usize, String>,
}

impl Drop for InlineBlame {
    fn drop(&mut self) {
        if let Some(handle) = self.in_flight.take() {
            handle.abort();
        }
    }
}

impl InlineBlame {
    fn cancel_in_flight(&mut self) {
        if let Some(handle) = self.in_flight.take() {
            handle.abort();
        }
    }

    pub fn toggle(&mut self, editor: &mut Editor, jobs: &mut Jobs) {
        self.enabled = !self.enabled;
        self.generation += 1;
        self.cancel_in_flight();
        self.request = None;
        self.annotation.clear();
        if self.enabled {
            self.refresh(editor, jobs);
        }
    }

    pub fn annotations(&self, editor: &Editor) -> &[InlineAnnotation] {
        if self.enabled && self.request.as_ref().is_some_and(|req| req.matches(editor)) {
            &self.annotation
        } else {
            &[]
        }
    }

    pub fn refresh(&mut self, editor: &mut Editor, _jobs: &mut Jobs) {
        if !self.enabled {
            return;
        }
        let Some(request) = BlameRequest::current(editor) else {
            if self.request.take().is_some() {
                self.generation += 1;
                self.cancel_in_flight();
            }
            self.annotation.clear();
            return;
        };
        if self.request.as_ref() == Some(&request) {
            return;
        }
        self.cancel_in_flight();
        self.request = Some(request.clone());
        self.annotation.clear();
        self.generation += 1;
        let generation = self.generation;
        let (_, doc) = current_ref!(editor);
        let anchor = doc.text().line_to_char(request.line)
            + helix_core::line_ending::line_without_line_ending(
                &doc.text().slice(..),
                request.line,
            )
            .len_chars();

        let snapshot_key = (
            request.document,
            request.version,
            request.diff_base_revision,
            request.path.clone(),
        );
        if self.cache_snapshot.as_ref() != Some(&snapshot_key) {
            self.cache.clear();
            self.cache_snapshot = Some(snapshot_key.clone());
        } else if let Some(cached) = self.cache.get(&request.line) {
            self.annotation = vec![InlineAnnotation::new(anchor, cached.clone())];
            return;
        }

        // Clone the Rope in O(1) instead of materializing the full file into a String on the UI thread.
        let text = doc.text().clone();
        let modified = doc.is_modified();
        let handle = tokio::spawn(async move {
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                blame_line(&request.path, request.line, text, modified),
            )
            .await;
            job::dispatch(move |editor, compositor| {
                let Some(view) = compositor.find::<super::EditorView>() else {
                    return;
                };
                let blame = &mut view.inline_blame;
                if !blame.enabled || blame.generation != generation {
                    return;
                }
                blame.in_flight = None;
                match result {
                    Ok(Ok(message)) => {
                        let formatted = format!("  {message}");
                        if blame.cache_snapshot.as_ref() == Some(&snapshot_key) {
                            if blame.cache.len() >= 256 {
                                blame.cache.clear();
                            }
                            blame.cache.insert(request.line, formatted.clone());
                        }
                        blame.annotation = vec![InlineAnnotation::new(anchor, formatted)];
                    }
                    Ok(Err(err)) => {
                        if request.matches(editor) {
                            editor.set_status(format!("Git blame: {err}"));
                        }
                    }
                    Err(_) => {
                        blame.request = None;
                        editor.set_status("Git blame timed out");
                    }
                }
            })
            .await;
        });
        self.in_flight = Some(handle.abort_handle());
    }
}

async fn blame_line(
    path: &std::path::Path,
    line: usize,
    text: Rope,
    modified: bool,
) -> anyhow::Result<String> {
    let total_lines = text.len_lines().saturating_sub(usize::from(
        text.len_chars() > 0 && text.line(text.len_lines() - 1).len_chars() == 0,
    ));
    if line >= total_lines {
        return Ok("Not committed yet".into());
    }
    let mut cmd = Command::new("git");
    cmd.arg("--no-pager")
        .arg("-C")
        .arg(path.parent().unwrap())
        .args(["blame", "--line-porcelain"]);
    if modified {
        cmd.args(["--contents", "-"]);
    }
    cmd.arg("-L")
        .arg(format!("{0},{0}", line + 1))
        .arg("--")
        .arg(path.file_name().unwrap())
        .stdin(if modified {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let output = if modified {
        let mut stdin = child.stdin.take().unwrap();
        let write = async move {
            for chunk in text.chunks() {
                stdin.write_all(chunk.as_bytes()).await?;
            }
            stdin.shutdown().await
        };
        let (output, _) = tokio::join!(child.wait_with_output(), write);
        output?
    } else {
        child.wait_with_output().await?
    };
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let output = String::from_utf8(output.stdout)?;
    let hash = output.split_whitespace().next().unwrap_or_default();
    if hash.chars().all(|ch| ch == '0') {
        return Ok("Not committed yet".into());
    }
    let field = |prefix| {
        output
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap_or_default()
    };
    let mut parts = vec![
        hash[..hash.len().min(8)].to_string(),
        field("author ").to_string(),
    ];
    if let Some(date) = author_date(field("author-time"), field("author-tz")) {
        parts.push(date);
    }
    parts.push(field("summary ").to_string());
    Ok(parts.join(" · "))
}

/// Render the porcelain `author-time`/`author-tz` pair as `YYYY-MM-DD` in the
/// author's zone, keeping the annotation compact next to the blamed line.
fn author_date(secs: &str, tz: &str) -> Option<String> {
    let secs: i64 = secs.trim().parse().ok()?;
    // Porcelain zones look like `+0800`/`-0530`; a plain integer parse keeps the
    // sign on both components, so `-530` splits into -5 hours and -30 minutes.
    let tz: i64 = tz.trim().parse().unwrap_or(0);
    let offset = (tz / 100) * 3600 + (tz % 100) * 60;
    let days = (secs + offset).div_euclid(86_400);
    // Howard Hinnant's civil_from_days, converting days since the epoch.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// Draw at the line end without changing wrapping or document coordinates.
pub(super) struct BlameDecoration<'a> {
    annotation: &'a InlineAnnotation,
    style: Style,
    ready: bool,
}

impl<'a> BlameDecoration<'a> {
    pub fn new(annotation: &'a InlineAnnotation, theme: &helix_view::Theme) -> Self {
        Self {
            annotation,
            style: theme
                .try_get("ui.virtual.blame")
                .unwrap_or_else(|| theme.get("ui.virtual.inlay-hint")),
            ready: false,
        }
    }
}

impl super::text_decorations::Decoration for BlameDecoration<'_> {
    fn reset_pos(&mut self, pos: usize) -> usize {
        self.ready = false;
        if pos <= self.annotation.char_idx {
            self.annotation.char_idx
        } else {
            usize::MAX
        }
    }

    fn decorate_grapheme(
        &mut self,
        _: &mut super::document::TextRenderer,
        _: &helix_core::doc_formatter::FormattedGrapheme,
    ) -> usize {
        self.ready = true;
        usize::MAX
    }

    fn render_virt_lines(
        &mut self,
        renderer: &mut super::document::TextRenderer,
        pos: super::document::LinePos,
        offset: helix_core::Position,
    ) -> helix_core::Position {
        if self.ready {
            self.ready = false;
            let column = offset.col.saturating_sub(renderer.offset.col);
            if column < renderer.viewport.width as usize {
                renderer.set_stringn(
                    renderer.viewport.x + column as u16,
                    pos.visual_line,
                    &self.annotation.text,
                    renderer.viewport.width as usize - column,
                    self.style,
                );
            }
        }
        helix_core::Position::new(0, 0)
    }
}

pub(super) struct HunkDecoration<'a> {
    preview: &'a helix_view::annotations::git::InlineHunk,
    header_style: Style,
    removed_style: Style,
    added_style: Style,
    tab_width: u16,
    ready: bool,
}

impl<'a> HunkDecoration<'a> {
    pub fn new(
        preview: &'a helix_view::annotations::git::InlineHunk,
        theme: &helix_view::Theme,
        tab_width: usize,
    ) -> Self {
        let base = theme.get("ui.text");
        Self {
            preview,
            header_style: base.patch(theme.get("diff.delta")),
            removed_style: base.patch(theme.get("diff.minus")),
            added_style: base.patch(theme.get("diff.plus")),
            tab_width: tab_width as u16,
            ready: false,
        }
    }
}

impl super::text_decorations::Decoration for HunkDecoration<'_> {
    fn reset_pos(&mut self, pos: usize) -> usize {
        self.ready = false;
        if pos <= self.preview.anchor {
            self.preview.anchor
        } else {
            usize::MAX
        }
    }

    fn decorate_grapheme(
        &mut self,
        _: &mut super::document::TextRenderer,
        _: &helix_core::doc_formatter::FormattedGrapheme,
    ) -> usize {
        self.ready = true;
        usize::MAX
    }

    fn render_virt_lines(
        &mut self,
        renderer: &mut super::document::TextRenderer,
        pos: super::document::LinePos,
        offset: helix_core::Position,
    ) -> helix_core::Position {
        use helix_core::{
            graphemes::Grapheme, unicode::segmentation::UnicodeSegmentation, Position,
        };
        use helix_view::{annotations::git::HunkLineKind, graphics::Rect};
        if !std::mem::take(&mut self.ready) {
            return Position::new(0, 0);
        }
        let start = pos.visual_line as usize + offset.row;
        let first = renderer.offset.row.saturating_sub(start);
        let end =
            self.preview.lines.len().min(
                (renderer.offset.row + renderer.viewport.height as usize).saturating_sub(start),
            );
        let left = renderer.offset.col;
        let right = left + renderer.viewport.width as usize;
        for index in first..end {
            let line = &self.preview.lines[index];
            let style = match line.kind {
                HunkLineKind::Header => self.header_style,
                HunkLineKind::Removed => self.removed_style,
                HunkLineKind::Added => self.added_style,
            };
            let row = (start + index) as u16;
            renderer.set_style(
                Rect::new(renderer.viewport.x, row, renderer.viewport.width, 1),
                style,
            );
            let mut column = 0;
            for text in line.text.graphemes(true) {
                let is_tab = text == "\t";
                let grapheme = Grapheme::new(text.into(), column, self.tab_width);
                let control = !is_tab && text.chars().any(char::is_control);
                let width = if control { 1 } else { grapheme.width() };
                let end_column = column + width;
                if column >= right {
                    break;
                }
                if column >= left && end_column <= right {
                    let x = renderer.viewport.x + (column - left) as u16;
                    if is_tab {
                        renderer.set_spaces(x, row, width, style);
                    } else if control {
                        renderer.set_grapheme(x, row, "\u{FFFD}", 1, style);
                    } else {
                        renderer.set_grapheme(x, row, text, width, style);
                    }
                }
                column = end_column;
            }
        }
        Position::new(self.preview.lines.len(), 0)
    }
}

pub(crate) fn show_hunk(cx: &mut commands::Context) {
    let (view, doc) = helix_view::current!(cx.editor);
    let line = doc
        .selection(view.id)
        .primary()
        .cursor_line(doc.text().slice(..));
    if let Some(preview) = view.inline_hunk(doc) {
        let range = &preview.hunk.after;
        if range.contains(&(line as u32)) || range.is_empty() && range.start as usize == line {
            view.inline_hunk = None;
            return;
        }
    }
    let Some(handle) = doc.diff_handle() else {
        cx.editor
            .set_status("Diff is not available in current buffer");
        return;
    };
    let diff = handle.load();
    // Diff workers can still be processing the latest edit. Never pair old ranges with new text.
    if diff.doc() != doc.text() {
        drop(diff);
        cx.editor.set_status("Diff is updating; try again");
        return;
    }
    let Some(index) = diff.hunk_at(line as u32, true) else {
        drop(diff);
        if view.inline_hunk.take().is_none() {
            cx.editor.set_status("No change at the cursor");
        }
        return;
    };
    view.inline_hunk = Some(helix_view::annotations::git::InlineHunk::new(
        doc,
        diff.diff_base().clone(),
        diff.nth_hunk(index),
    ));
}
