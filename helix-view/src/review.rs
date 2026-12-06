use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write,
    path::PathBuf,
    sync::Arc,
};

use helix_core::{
    diff::compare_ropes, doc_formatter::FormattedGrapheme, graphemes::grapheme_width,
    line_ending::line_end_char_index, text_annotations::LineAnnotation,
    unicode::segmentation::UnicodeSegmentation, ChangeSet, Position, Range, Rope, Transaction,
};
use helix_stdx::path::get_relative_path;

use crate::{Document, Editor};

/// The comment identity and visual row within its frame in one view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewFocus {
    pub id: u64,
    pub row: usize,
}

pub struct ReviewRow<'a> {
    pub focus: ReviewFocus,
    pub text: &'a str,
    pub kind: ReviewRowKind,
    pub multiline_target: bool,
}

#[derive(Clone, Copy)]
pub enum ReviewRowKind {
    Header,
    Body,
    Footer,
}

#[derive(Clone, Copy)]
struct Anchor {
    range: Range,
    removed: bool,
}

impl Anchor {
    fn map(self, changes: &ChangeSet) -> Self {
        let range = self.range.map(changes);
        if !self.range.is_empty() && range.anchor >= range.head {
            Self {
                range: Range::point(range.head),
                removed: true,
            }
        } else {
            Self { range, ..self }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Comment {
    id: u64,
    revision: usize,
    anchor: Anchor,
    text: String,
}

impl Comment {
    fn remove(comments: &mut Vec<Self>, id: u64) -> bool {
        let Some(index) = comments.iter().position(|comment| comment.id == id) else {
            return false;
        };
        comments.remove(index);
        true
    }

    fn resolve(&self, doc: &Document) -> Anchor {
        let mut anchor = self.anchor;
        if let Some(committed) = doc.committed_changes_since(self.revision) {
            anchor = anchor.map(committed.changes());
        }
        anchor.map(doc.changes())
    }
}

/// Resolve committed history changes once per distinct comment revision instead of
/// replaying `History::changes_since` independently for every comment.
fn resolve_committed_batch<'a>(
    doc: &Document,
    comments: impl Iterator<Item = &'a Comment>,
) -> HashMap<u64, Anchor> {
    let mut tx_by_rev: HashMap<usize, Option<Transaction>> = HashMap::new();
    let mut resolved = HashMap::new();
    for comment in comments {
        let committed = tx_by_rev
            .entry(comment.revision)
            .or_insert_with(|| doc.committed_changes_since(comment.revision));
        let anchor = match committed {
            Some(tx) => comment.anchor.map(tx.changes()),
            None => comment.anchor,
        };
        resolved.insert(comment.id, anchor);
    }
    resolved
}

impl Editor {
    pub fn clear_review_comments(&mut self) -> anyhow::Result<()> {
        let review = self
            .review
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Start Helix with --comments to review files"))?;
        review.closed.clear();
        for doc in self.documents_mut() {
            doc.comments.clear();
            doc.invalidate_review_all();
        }
        Ok(())
    }

    pub fn add_review_comment(&mut self, text: String) -> anyhow::Result<()> {
        anyhow::ensure!(!text.trim().is_empty(), "Enter a comment");
        let comment = self.new_review_comment(text)?;
        let (_, doc) = crate::current!(self);
        doc.comments.push(comment);
        doc.invalidate_review_all();
        Ok(())
    }

    fn new_review_comment(&mut self, text: String) -> anyhow::Result<Comment> {
        let review = self
            .review
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Start Helix with --comments to review files"))?;
        let (view, doc) = crate::current!(self);
        anyhow::ensure!(
            doc.path().is_some(),
            "Save the buffer to a file before commenting"
        );
        doc.append_changes_to_history(view);
        let selection = doc.selection(view.id).primary();
        let (first, last) = selection.line_range(doc.text().slice(..));
        let range = if first == last {
            let start = doc.text().line_to_char(first);
            Range::new(start, start + doc.text().line(first).len_chars())
        } else {
            Range::new(selection.from(), selection.to())
        };
        doc.invalidate_review_all();
        let id = review.next_id;
        review.next_id += 1;
        Ok(Comment {
            id,
            revision: doc.current_revision(),
            anchor: Anchor {
                range,
                removed: false,
            },
            text,
        })
    }

    pub fn begin_review_edit(&mut self) -> anyhow::Result<()> {
        let (view, doc) = crate::current!(self);
        let comment = if let Some(focus) = doc.review_focus(view.id) {
            doc.comments
                .iter()
                .find(|comment| comment.id == focus.id)
                .unwrap()
                .clone()
        } else {
            self.new_review_comment(String::new())?
        };
        let (view, doc) = crate::current!(self);
        doc.review_draft = Some(ReviewDraft {
            view: view.id,
            cursor: comment.text.len(),
            comment,
        });
        doc.invalidate_review_all();
        Ok(())
    }
}

pub(crate) struct ReviewDraft {
    view: crate::ViewId,
    cursor: usize,
    comment: Comment,
}

#[derive(Default)]
pub(crate) struct ReviewCache {
    committed_revision: Option<usize>,
    committed_anchors: HashMap<u64, Anchor>,
    snapshot: Option<Arc<ReviewSnapshot>>,
    snapshot_valid: bool,
}

impl Document {
    pub(crate) fn invalidate_review_snapshot(&mut self) {
        self.review_notes.get_mut().snapshot_valid = false;
    }

    pub(crate) fn invalidate_review_all(&mut self) {
        let cache = self.review_notes.get_mut();
        cache.committed_revision = None;
        cache.committed_anchors.clear();
        cache.snapshot_valid = false;
    }

    pub fn remove_review_comment(&mut self, id: u64) -> bool {
        let removed = Comment::remove(&mut self.comments, id);
        if removed {
            self.invalidate_review_all();
        }
        removed
    }

    pub fn review_text(&self, id: u64) -> Option<&str> {
        self.comments
            .iter()
            .find(|note| note.id == id)
            .map(|note| note.text.as_str())
    }

    pub fn review_input(&self) -> Option<&str> {
        Some(&self.review_draft.as_ref()?.comment.text)
    }

    pub fn update_review_input(&mut self, text: &str, cursor: usize) {
        let Some(draft) = &mut self.review_draft else {
            return;
        };
        draft.cursor = cursor;
        if draft.comment.text == text {
            return;
        }
        draft.comment.text.clear();
        draft.comment.text.push_str(text);
        let draft_id = draft.comment.id;
        let cache = self.review_notes.get_mut();
        // Update only the edited draft note in place without replaying history or re-wrapping
        // untouched comments.
        if cache.snapshot_valid {
            if let Some(snapshot) = cache.snapshot.as_mut() {
                let snapshot = Arc::make_mut(snapshot);
                if let Some(note) = snapshot.notes.iter_mut().find(|n| n.id == draft_id) {
                    note.text = draft.comment.text.chars().map(display_char).collect();
                    note.wrapped = compute_wrapped_ranges(&note.text, snapshot.width);
                    return;
                }
            }
        }
        cache.snapshot_valid = false;
    }

    pub fn finish_review_edit(&mut self, save: bool) {
        let Some(draft) = self.review_draft.take() else {
            return;
        };
        if save {
            if let Some(original) = self.comments.iter_mut().find(|c| c.id == draft.comment.id) {
                original.text = draft.comment.text;
            } else {
                self.comments.push(draft.comment);
            }
        }
        self.invalidate_review_all();
    }

    pub fn review_caret(&self, view: crate::ViewId, width: u16) -> Option<(ReviewFocus, usize)> {
        let draft = self
            .review_draft
            .as_ref()
            .filter(|draft| draft.view == view)?;
        if width == 0 {
            return None;
        }
        let (index, (start, _)) = body_rows(&draft.comment.text, width)
            .enumerate()
            .take_while(|(_, (start, _))| *start <= draft.cursor)
            .last()?;
        let col = draft.comment.text[start..draft.cursor]
            .graphemes(true)
            .map(grapheme_width)
            .sum::<usize>();
        Some((
            ReviewFocus {
                id: draft.comment.id,
                row: index + 1,
            },
            (2 + col).min(usize::from(width) - 1),
        ))
    }

    pub fn vertical_review_input_offset(
        &self,
        view: crate::ViewId,
        width: u16,
        down: bool,
    ) -> Option<usize> {
        let draft = self.review_draft.as_ref()?;
        if width == 0 || draft.view != view {
            return None;
        }
        // Wrap the draft text once and reuse the slice offsets for both current-row lookup
        // and target-row column mapping.
        let rows: Vec<(usize, &str)> = body_rows(&draft.comment.text, width).collect();
        let (current_idx, (current_start, _)) = rows
            .iter()
            .enumerate()
            .take_while(|(_, (start, _))| *start <= draft.cursor)
            .last()?;
        let col = draft.comment.text[*current_start..draft.cursor]
            .graphemes(true)
            .map(grapheme_width)
            .sum::<usize>();
        let column = (2 + col).min(usize::from(width) - 1);
        let target_idx = if down {
            current_idx + 1
        } else {
            current_idx.checked_sub(1)?
        };
        let &(start, line) = rows.get(target_idx)?;
        let mut c = 2;
        for (byte, grapheme) in line.grapheme_indices(true) {
            c += grapheme_width(grapheme);
            if c > column {
                return Some(start + byte);
            }
        }
        Some(start + line.len())
    }

    /// Share resolved anchors and wrapped rows across layout, hit testing, and painting.
    pub fn review_annotations(&self, width: u16) -> Option<ReviewAnnotations> {
        if (self.comments.is_empty() && self.review_draft.is_none()) || width == 0 {
            return None;
        }
        let rev = self.current_revision();
        {
            let cache = self.review_notes.borrow();
            if cache.snapshot_valid && cache.committed_revision == Some(rev) {
                if let Some(snapshot) = &cache.snapshot {
                    if snapshot.width == width {
                        return Some(ReviewAnnotations {
                            snapshot: snapshot.clone(),
                            height: 0,
                        });
                    }
                }
            }
        }
        let mut cache = self.review_notes.borrow_mut();
        let draft = self.review_draft.as_ref().map(|d| &d.comment);
        if cache.committed_revision != Some(rev) {
            let iter = self
                .comments
                .iter()
                .filter(|c| draft.is_none_or(|d| d.id != c.id))
                .chain(draft);
            cache.committed_anchors = resolve_committed_batch(self, iter);
            cache.committed_revision = Some(rev);
            cache.snapshot_valid = false;
        }
        if cache.snapshot_valid {
            if let Some(snapshot) = cache.snapshot.as_mut() {
                if snapshot.width != width {
                    let snapshot = Arc::make_mut(snapshot);
                    snapshot.width = width;
                    for note in &mut snapshot.notes {
                        note.wrapped = compute_wrapped_ranges(&note.text, width);
                    }
                }
                return Some(ReviewAnnotations {
                    snapshot: cache.snapshot.as_ref().unwrap().clone(),
                    height: 0,
                });
            }
        }

        let text = self.text().slice(..);
        let uncommitted = self.changes();
        let mut notes: Vec<ReviewNote> = self
            .comments
            .iter()
            .filter(|c| draft.is_none_or(|d| d.id != c.id))
            .chain(draft)
            .map(|comment| {
                let committed = cache
                    .committed_anchors
                    .get(&comment.id)
                    .copied()
                    .unwrap_or_else(|| {
                        let mut anchor = comment.anchor;
                        if let Some(tx) = self.committed_changes_since(comment.revision) {
                            anchor = anchor.map(tx.changes());
                        }
                        anchor
                    });
                let target = committed.map(uncommitted);
                let (first, last) = target.range.line_range(text);
                let mut label = format!("L{}", first + 1);
                if first != last {
                    write!(label, "–L{}", last + 1).unwrap();
                }
                if target.removed {
                    label.push_str(" (target removed)");
                }
                let anchor = line_end_char_index(&text, last);
                let sanitized: String = comment.text.chars().map(display_char).collect();
                let wrapped = compute_wrapped_ranges(&sanitized, width);
                ReviewNote {
                    first,
                    last,
                    id: comment.id,
                    label,
                    anchor,
                    text: sanitized,
                    wrapped,
                }
            })
            .collect();
        notes.sort_by_key(|note| (note.anchor, note.id));

        let mut multiline_spans: Vec<(usize, usize)> = notes
            .iter()
            .filter(|n| n.first != n.last)
            .map(|n| (n.first, n.last))
            .collect();
        multiline_spans.sort_unstable();
        let mut max_end_prefix = Vec::with_capacity(multiline_spans.len());
        let mut running_max = 0;
        for &(_, last) in &multiline_spans {
            running_max = running_max.max(last);
            max_end_prefix.push(running_max);
        }

        let snapshot = Arc::new(ReviewSnapshot {
            notes,
            multiline_spans,
            max_end_prefix,
            width,
        });
        cache.snapshot = Some(snapshot.clone());
        cache.snapshot_valid = true;
        Some(ReviewAnnotations {
            snapshot,
            height: 0,
        })
    }
}

fn display_char(ch: char) -> char {
    match ch {
        '\t' => ' ',
        '\n' => '\n',
        ch if ch.is_control() => '\u{FFFD}',
        ch => ch,
    }
}

fn compute_wrapped_ranges(text: &str, width: u16) -> Vec<(usize, usize)> {
    body_rows(text, width)
        .map(|(start, slice)| (start, start + slice.len()))
        .collect()
}

#[derive(Clone)]
pub(crate) struct ReviewNote {
    first: usize,
    last: usize,
    id: u64,
    label: String,
    anchor: usize,
    text: String,
    wrapped: Vec<(usize, usize)>,
}

impl ReviewNote {
    #[inline]
    fn row_count(&self) -> usize {
        // Header + wrapped body rows + Footer.
        2 + self.wrapped.len()
    }
}

#[derive(Clone)]
struct ReviewSnapshot {
    notes: Vec<ReviewNote>,
    /// Multiline comment spans `(first_line, last_line)`, sorted by `first_line`.
    multiline_spans: Vec<(usize, usize)>,
    /// Prefix maxima of `last_line` for O(log M) early exit in `block_guide`.
    max_end_prefix: Vec<usize>,
    width: u16,
}

pub struct ReviewAnnotations {
    snapshot: Arc<ReviewSnapshot>,
    height: usize,
}

impl ReviewAnnotations {
    pub fn block_guide(&self, line: usize, first_visual_line: bool) -> Option<&'static str> {
        let spans = &self.snapshot.multiline_spans;
        if spans.is_empty() {
            return None;
        }
        let upper = spans.partition_point(|&(first, _)| first <= line);
        let mut start = false;
        for i in (0..upper).rev() {
            if self.snapshot.max_end_prefix[i] < line {
                break;
            }
            let (first, last) = spans[i];
            if last >= line {
                if first < line || !first_visual_line {
                    return Some("│");
                }
                start = true;
            }
        }
        start.then_some("╭")
    }

    pub fn row_count_at(&self, anchor: usize) -> usize {
        let start = self
            .snapshot
            .notes
            .partition_point(|note| note.anchor < anchor);
        self.snapshot.notes[start..]
            .iter()
            .take_while(|note| note.anchor == anchor)
            .map(ReviewNote::row_count)
            .sum()
    }

    pub fn rows_at(&self, anchor: usize) -> impl Iterator<Item = ReviewRow<'_>> {
        let start = self
            .snapshot
            .notes
            .partition_point(|note| note.anchor < anchor);
        self.snapshot.notes[start..]
            .iter()
            .take_while(move |note| note.anchor == anchor)
            .flat_map(move |note| {
                let body = note
                    .wrapped
                    .iter()
                    .map(move |&(s, e)| (ReviewRowKind::Body, &note.text[s..e]));
                std::iter::once((ReviewRowKind::Header, note.label.as_str()))
                    .chain(body)
                    .chain(std::iter::once((ReviewRowKind::Footer, "")))
                    .enumerate()
                    .map(move |(row, (kind, text))| ReviewRow {
                        focus: ReviewFocus { id: note.id, row },
                        kind,
                        multiline_target: note.first != note.last,
                        text,
                    })
            })
    }

    /// Resolve the focused row again after edits or a split resize in O(k) without re-wrapping.
    pub fn position(&self, focus: ReviewFocus) -> Option<(usize, usize)> {
        let idx = self
            .snapshot
            .notes
            .iter()
            .position(|note| note.id == focus.id)?;
        let note = &self.snapshot.notes[idx];
        let anchor = note.anchor;
        let start = self.snapshot.notes.partition_point(|n| n.anchor < anchor);
        let first: usize = self.snapshot.notes[start..idx]
            .iter()
            .map(ReviewNote::row_count)
            .sum();
        let max_row = note.row_count().saturating_sub(1);
        Some((anchor, 1 + first + focus.row.min(max_row)))
    }
}

fn body_rows(text: &str, width: u16) -> impl Iterator<Item = (usize, &str)> {
    let width = usize::from(width.saturating_sub(4).max(1));
    text.split('\n')
        .scan(0, |offset, line| {
            let start = *offset;
            *offset += line.len() + 1;
            Some((start, line))
        })
        .flat_map(move |(start, line)| {
            wrap_review_line(line, width).scan(start, |offset, chunk| {
                let start = *offset;
                *offset += chunk.len();
                Some((start, chunk))
            })
        })
}

/// Break only between grapheme clusters, including when a split is narrower than one cluster.
fn wrap_review_line(line: &str, width: usize) -> impl Iterator<Item = &str> {
    let mut rest = Some(line);
    std::iter::from_fn(move || {
        let line = rest.take()?;
        let mut col = 0;
        for (byte, grapheme) in line.grapheme_indices(true) {
            col += grapheme_width(grapheme);
            if byte != 0 && col > width {
                rest = Some(&line[byte..]);
                return Some(&line[..byte]);
            }
        }
        Some(line)
    })
}

impl LineAnnotation for ReviewAnnotations {
    fn reset_pos(&mut self, pos: usize) -> usize {
        self.height = 0;
        let index = self
            .snapshot
            .notes
            .partition_point(|note| note.anchor < pos);
        self.snapshot
            .notes
            .get(index)
            .map_or(usize::MAX, |note| note.anchor)
    }

    fn process_anchor(&mut self, grapheme: &FormattedGrapheme) -> usize {
        let next = self.reset_pos(grapheme.char_idx + 1);
        self.height = self.row_count_at(grapheme.char_idx);
        next
    }

    fn insert_virtual_lines(&mut self, _: usize, _: Position, _: usize) -> Position {
        Position::new(std::mem::take(&mut self.height), 0)
    }
}

/// Closed buffers retain one shared rope snapshot so their anchors can be rebased on reopen.
#[derive(Default)]
pub struct Review {
    next_id: u64,
    closed: BTreeMap<PathBuf, (Rope, Vec<Comment>)>,
}

pub struct Entry {
    pub path: PathBuf,
    pub location: String,
    id: u64,
    lines: (usize, usize),
    pub text: String,
}

impl Entry {
    fn new(
        path: &std::path::Path,
        rel_display: &str,
        id: u64,
        lines: (usize, usize),
        removed: bool,
        text: String,
    ) -> Self {
        let mut location = String::with_capacity(rel_display.len() + 24);
        location.push_str(rel_display);
        let (first, last) = lines;
        write!(location, ":{}", first + 1).unwrap();
        if first != last {
            write!(location, "-{}", last + 1).unwrap();
        }
        if removed {
            location.push_str(" (target removed)");
        }
        Self {
            path: path.to_owned(),
            location,
            id,
            lines,
            text,
        }
    }

    pub fn location(&self) -> &str {
        &self.location
    }

    pub fn range(&self, doc: &Document) -> Option<Range> {
        doc.comments
            .iter()
            .find(|comment| comment.id == self.id)
            .map(|comment| comment.resolve(doc).range)
    }

    pub fn remove(&self, editor: &mut Editor) -> bool {
        if let Some(doc) = editor.document_by_path_mut(&self.path) {
            if doc.remove_review_comment(self.id) {
                return true;
            }
        }
        let Some(review) = &mut editor.review else {
            return false;
        };
        let Some((_, comments)) = review.closed.get_mut(&self.path) else {
            return false;
        };
        let removed = Comment::remove(comments, self.id);
        if comments.is_empty() {
            review.closed.remove(&self.path);
        }
        removed
    }
}

impl Review {
    pub(crate) fn close(&mut self, doc: &mut Document) {
        if doc.comments.is_empty() {
            return;
        }
        let committed = resolve_committed_batch(doc, doc.comments.iter());
        let uncommitted = doc.changes().clone();
        let mut comments = std::mem::take(&mut doc.comments);
        for comment in &mut comments {
            let base = committed
                .get(&comment.id)
                .copied()
                .unwrap_or(comment.anchor);
            comment.anchor = base.map(&uncommitted);
        }
        doc.invalidate_review_all();
        if let Some(path) = doc.path() {
            self.closed
                .insert(path.to_owned(), (doc.text().clone(), comments));
        }
    }

    pub(crate) fn reopen(&mut self, doc: &mut Document) {
        let Some((text, mut comments)) = doc.path().and_then(|p| self.closed.remove(p)) else {
            return;
        };
        let edits = (text != *doc.text()).then(|| compare_ropes(&text, doc.text()));
        for comment in &mut comments {
            if let Some(edits) = &edits {
                comment.anchor = comment.anchor.map(edits.changes());
            }
            comment.revision = doc.current_revision();
        }
        doc.comments = comments;
        doc.invalidate_review_all();
    }

    pub fn entries(&self, editor: &Editor) -> Vec<Entry> {
        let mut entries = Vec::new();
        for doc in editor.documents() {
            if doc.comments.is_empty() {
                continue;
            }
            let Some(path) = doc.path() else {
                continue;
            };
            let rel_display = get_relative_path(path).display().to_string();
            let committed = resolve_committed_batch(doc, doc.comments.iter());
            let uncommitted = doc.changes();
            let slice = doc.text().slice(..);
            for comment in &doc.comments {
                let anchor = committed
                    .get(&comment.id)
                    .copied()
                    .unwrap_or(comment.anchor)
                    .map(uncommitted);
                entries.push(Entry::new(
                    path,
                    &rel_display,
                    comment.id,
                    anchor.range.line_range(slice),
                    anchor.removed,
                    comment.text.clone(),
                ));
            }
        }
        for (path, (text, comments)) in &self.closed {
            if comments.is_empty() {
                continue;
            }
            let rel_display = get_relative_path(path).display().to_string();
            let slice = text.slice(..);
            for comment in comments {
                entries.push(Entry::new(
                    path,
                    &rel_display,
                    comment.id,
                    comment.anchor.range.line_range(slice),
                    comment.anchor.removed,
                    comment.text.clone(),
                ));
            }
        }
        entries.sort_by(|a, b| (&a.path, a.lines).cmp(&(&b.path, b.lines)));
        entries
    }

    pub fn report(&self, editor: &Editor) -> String {
        let mut output = String::new();
        for entry in self.entries(editor) {
            writeln!(output, "{} — {}", entry.location(), entry.text).unwrap();
        }
        output
    }
}
