use crate::{
    commands::{self, OnKeyCallback, OnKeyCallbackKind},
    compositor::{Component, Context, Event, EventResult},
    events::{OnModeSwitch, PostCommand},
    handlers::completion::CompletionItem,
    key,
    keymap::{KeymapResult, Keymaps},
    ui::{
        context_menu::{ContextMenu, MenuItem},
        document::{render_document, LinePos, TextRenderer},
        file_explorer::{FileExplorer, Outcome},
        statusline,
        terminal::{self, Terminal, TerminalId},
        terminal_panel::TerminalPanel,
        text_decorations::{self, Decoration, DecorationManager, InlineDiagnostics},
        Completion, ProgressSpinners,
    },
};

use helix_core::{
    diagnostic::NumberOrString,
    graphemes::{next_grapheme_boundary, prev_grapheme_boundary},
    movement::Direction,
    syntax::{self, OverlayHighlights},
    text_annotations::TextAnnotations,
    unicode::width::UnicodeWidthStr,
    visual_offset_from_block, Change, Position, Range, Selection, Transaction,
};
use helix_view::{
    annotations::diagnostics::DiagnosticFilter,
    document::{Mode, SCRATCH_BUFFER_NAME},
    editor::{Action, CompleteAction, CursorShapeConfig},
    graphics::{Color, CursorKind, Modifier, Rect, Style},
    input::{KeyEvent, MouseButton, MouseEvent, MouseEventKind},
    keyboard::{KeyCode, KeyModifiers},
    Document, DocumentId, Editor, Theme, View, ViewId,
};
use std::{mem::take, num::NonZeroUsize, ops, path::PathBuf, rc::Rc};

use tui::{buffer::Buffer as Surface, text::Span};

pub struct EditorView {
    pub keymaps: Keymaps,
    on_next_key: Option<(OnKeyCallback, OnKeyCallbackKind)>,
    pseudo_pending: Vec<KeyEvent>,
    pub(crate) last_insert: (commands::MappableCommand, Vec<InsertEvent>),
    pub(crate) completion: Option<Completion>,
    spinners: ProgressSpinners,
    /// Tracks if the terminal window is focused by reaction to terminal focus events
    terminal_focused: bool,
    pub(super) inline_blame: super::git::InlineBlame,
    file_explorer: Option<FileExplorer>,
    bufferline_area: Rect,
    bufferline_tabs: Vec<(Rect, DocumentId)>,
    bufferline_labels: Vec<(DocumentId, Option<PathBuf>, String)>,
    bufferline_scratch: String,
    terminal_statusline: Rect,
    terminal_panel: TerminalPanel,
}

enum ExplorerMenuAction {
    Open(Action),
    OpenTerminal,
    Create { directory: bool },
    Rename,
    Delete,
    CopyPath,
}

enum BufferMenuAction {
    Save,
    OpenTerminal,
    Close,
    CloseOthers,
    Reveal,
    CopyPath,
}

#[derive(Debug, Clone)]
pub enum InsertEvent {
    Key(KeyEvent),
    CompletionApply {
        trigger_offset: usize,
        changes: Vec<Change>,
    },
    TriggerCompletion,
    RequestCompletion,
}

impl EditorView {
    pub(super) fn terminal_mut(&mut self, id: TerminalId) -> Option<&mut Terminal> {
        self.terminal_panel.session_mut(id)
    }

    pub(super) fn remove_terminal(&mut self, id: TerminalId) {
        self.terminal_panel.remove(id);
    }

    pub(super) fn open_terminal_panel(
        &mut self,
        directory: &std::path::Path,
        area: Rect,
        editor: &mut Editor,
    ) -> anyhow::Result<()> {
        self.terminal_panel.open(directory, area, editor)?;
        self.clear_completion(editor);
        if let Some(explorer) = &mut self.file_explorer {
            explorer.focused = false;
        }
        Ok(())
    }

    pub fn toggle_terminal_panel(&mut self, area: Rect, editor: &mut Editor) -> anyhow::Result<()> {
        self.terminal_panel.toggle(area, editor)?;
        self.clear_completion(editor);
        if let Some(explorer) = &mut self.file_explorer {
            explorer.focused = false;
        }
        Ok(())
    }

    pub fn new(keymaps: Keymaps) -> Self {
        Self {
            keymaps,
            on_next_key: None,
            pseudo_pending: Vec::new(),
            last_insert: (commands::MappableCommand::normal_mode, Vec::new()),
            completion: None,
            spinners: ProgressSpinners::default(),
            terminal_focused: true,
            inline_blame: super::git::InlineBlame::default(),
            file_explorer: None,
            bufferline_area: Rect::default(),
            bufferline_tabs: Vec::new(),
            bufferline_labels: Vec::new(),
            bufferline_scratch: String::new(),
            terminal_statusline: Rect::default(),
            terminal_panel: TerminalPanel::default(),
        }
    }

    pub(crate) fn file_explorer_root(&self) -> Option<&std::path::Path> {
        self.file_explorer.as_ref().map(FileExplorer::root)
    }

    pub(crate) fn file_explorer_refresh_request(
        &self,
        editor: &Editor,
    ) -> Option<super::file_explorer::RefreshRequest> {
        self.file_explorer
            .as_ref()
            .map(|explorer| explorer.snapshot_request(editor))
    }

    pub(crate) fn apply_file_explorer_snapshot(
        &mut self,
        snapshot: super::file_explorer::RefreshSnapshot,
        editor: &Editor,
    ) {
        if let Some(explorer) = &mut self.file_explorer {
            explorer.apply_snapshot(snapshot, editor);
        }
    }

    pub(crate) fn refresh_file_explorer(&mut self, editor: &mut Editor) {
        if let Some(explorer) = &mut self.file_explorer {
            if let Err(err) = explorer.refresh(editor) {
                log::debug!("failed to refresh file explorer: {err}");
            }
        }
    }

    pub fn toggle_file_explorer(&mut self, editor: &mut Editor) {
        if self.file_explorer.is_some() {
            self.file_explorer = None;
        } else {
            self.focus_file_explorer(editor);
        }
    }

    pub fn focus_file_explorer(&mut self, editor: &mut Editor) {
        if let Some(explorer) = &mut self.file_explorer {
            explorer.focused = true;
            return;
        }
        match FileExplorer::new(helix_loader::find_workspace().0, editor) {
            Ok(explorer) => self.file_explorer = Some(explorer),
            Err(err) => editor.set_error(format!("File explorer: {err}")),
        }
    }

    pub fn toggle_inline_blame(&mut self, editor: &mut Editor, jobs: &mut crate::job::Jobs) {
        self.inline_blame.toggle(editor, jobs);
    }

    pub fn spinners_mut(&mut self) -> &mut ProgressSpinners {
        &mut self.spinners
    }

    pub fn render_view(
        &self,
        editor: &Editor,
        doc: &Document,
        view: &View,
        viewport: Rect,
        surface: &mut Surface,
        is_focused: bool,
    ) {
        let inner = view.inner_area(doc);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let area = view.area;
        let theme = &editor.theme;
        let config = editor.config();
        let loader = editor.syn_loader.load();

        let view_offset = doc.view_offset(view.id);

        let caret = is_focused
            .then(|| doc.review_caret(view.id, inner.width))
            .flatten();
        let review_focus = caret
            .map(|(focus, _)| focus)
            .or_else(|| is_focused.then(|| doc.review_focus(view.id)).flatten());
        let text_annotations = view.text_annotations(doc, Some(theme));
        let mut decorations = DecorationManager::default();

        if is_focused && config.cursorline {
            decorations.add_decoration(Self::cursorline(doc, view, theme));
        }

        if is_focused && config.cursorcolumn {
            Self::highlight_cursorcolumn(doc, view, surface, theme, inner, &text_annotations);
        }

        // Set DAP highlights, if needed.
        if let Some(frame) = editor.current_stack_frame() {
            let dap_line = frame.line.saturating_sub(1);
            let style = theme.get("ui.highlight.frameline");
            let line_decoration = move |renderer: &mut TextRenderer, pos: LinePos| {
                if pos.doc_line != dap_line {
                    return;
                }
                renderer.set_style(Rect::new(inner.x, pos.visual_line, inner.width, 1), style);
            };

            decorations.add_decoration(line_decoration);
        }

        let text = doc.text().slice(..);
        let row = text.char_to_line(view_offset.anchor.min(text.len_chars()));
        let visible_bytes = Self::viewport_byte_range(text, row, inner.height, &text_annotations);
        let visible_chars =
            text.byte_to_char(visible_bytes.start)..text.byte_to_char(visible_bytes.end);

        let syntax_highlighter = doc.syntax().map(|syntax| {
            syntax.highlighter(
                text,
                &loader,
                visible_bytes.start as u32..visible_bytes.end as u32,
            )
        });
        let mut overlays = Vec::new();

        overlays.push(text_annotations.collect_overlay_highlights(visible_chars.clone()));

        if doc
            .language_config()
            .and_then(|config| config.rainbow_brackets)
            .unwrap_or(config.rainbow_brackets)
        {
            if let Some(overlay) =
                Self::doc_rainbow_highlights_in_range(doc, visible_bytes.clone(), theme, &loader)
            {
                overlays.push(overlay);
            }
        }

        if let Some(overlay) = Self::doc_document_link_highlights(doc, theme, visible_chars.clone())
        {
            overlays.push(overlay);
        }

        Self::doc_diagnostics_highlights_into(doc, theme, visible_chars, &mut overlays);

        if is_focused {
            if config.lsp.auto_document_highlight {
                if let Some(overlay) = Self::doc_document_highlights(doc, view, theme) {
                    overlays.push(overlay);
                }
            }
            if let Some(tabstops) = Self::tabstop_highlights(doc, theme) {
                overlays.push(tabstops);
            }
            if review_focus.is_none() {
                overlays.push(Self::doc_selection_highlights(
                    editor.mode(),
                    doc,
                    view,
                    theme,
                    &config.cursor_shape,
                    self.terminal_focused,
                ));
            }
            if let Some(overlay) = Self::highlight_focused_view_elements(view, doc, theme) {
                overlays.push(overlay);
            }
        }

        let gutter_overflow = view.gutter_offset(doc) == 0;
        if !gutter_overflow {
            Self::render_gutter(
                editor,
                doc,
                view,
                view.area,
                theme,
                is_focused & self.terminal_focused,
                &mut decorations,
            );
        }

        Self::render_rulers(editor, doc, view, inner, surface, theme);

        let primary_cursor = doc
            .selection(view.id)
            .primary()
            .cursor(doc.text().slice(..));
        if is_focused && review_focus.is_none() {
            decorations.add_decoration(text_decorations::Cursor {
                cache: &editor.cursor_cache,
                primary_cursor,
            });
        }
        let width = view.inner_width(doc);
        let config = doc.config.load();
        let enable_cursor_line = view
            .diagnostics_handler
            .show_cursorline_diagnostics(doc, view.id);
        let inline_diagnostic_config = config.inline_diagnostics.prepare(width, enable_cursor_line);
        if let Some(annotations) = doc.review_annotations(width) {
            let selected = review_focus.and_then(|f| annotations.position(f));
            if selected.is_some() {
                editor.cursor_cache.set(None);
            }
            decorations.add_decoration(text_decorations::ReviewComments {
                annotations,
                selected,
                caret_col: caret.map(|(_, col)| col),
                has_guide_column: inner.x > view.area.x,
                cache: &editor.cursor_cache,
                style: theme.get("ui.virtual.review"),
                body_style: theme.get("ui.text"),
                selected_style: theme.get("ui.selection.primary"),
                cursor_style: theme.get("ui.cursor.primary"),
            });
        }
        if let Some(hunk) = view.inline_hunk(doc) {
            decorations.add_decoration(super::git::HunkDecoration::new(
                hunk,
                theme,
                doc.tab_width(),
            ));
        }
        decorations.add_decoration(InlineDiagnostics::new(
            doc,
            theme,
            primary_cursor,
            inline_diagnostic_config,
            config.end_of_line_diagnostics,
        ));
        if is_focused {
            for annotation in self.inline_blame.annotations(editor) {
                decorations.add_decoration(super::git::BlameDecoration::new(annotation, theme));
            }
        }
        render_document(
            surface,
            inner,
            doc,
            view_offset,
            &text_annotations,
            syntax_highlighter,
            overlays,
            theme,
            decorations,
        );

        // if we're not at the edge of the screen, draw a right border
        if viewport.right() != view.area.right() {
            let x = area.right();
            let border_style = theme.get("ui.window");
            for y in area.top()..area.bottom() {
                surface[(x, y)]
                    .set_symbol(tui::symbols::line::VERTICAL)
                    //.set_symbol(" ")
                    .set_style(border_style);
            }
        }

        if config.inline_diagnostics.disabled()
            && config.end_of_line_diagnostics == DiagnosticFilter::Disable
        {
            Self::render_diagnostics(doc, view, inner, surface, theme);
        }

        let statusline_area = view
            .area
            .clip_top(view.area.height.saturating_sub(1))
            .clip_bottom(1); // -1 from bottom to remove commandline

        let mut context =
            statusline::RenderContext::new(editor, doc, view, is_focused, &self.spinners);

        statusline::render(&mut context, statusline_area, surface);
    }

    pub fn render_rulers(
        editor: &Editor,
        doc: &Document,
        view: &View,
        viewport: Rect,
        surface: &mut Surface,
        theme: &Theme,
    ) {
        let editor_rulers = &editor.config().rulers;
        let ruler_theme = theme
            .try_get("ui.virtual.ruler")
            .unwrap_or_else(|| Style::default().bg(Color::Red));

        let rulers = doc
            .language_config()
            .and_then(|config| config.rulers.as_ref())
            .unwrap_or(editor_rulers);

        let view_offset = doc.view_offset(view.id);

        rulers
            .iter()
            // View might be horizontally scrolled, convert from absolute distance
            // from the 1st column to relative distance from left of viewport
            .filter_map(|ruler| ruler.checked_sub(1 + view_offset.horizontal_offset as u16))
            .filter(|ruler| ruler < &viewport.width)
            .map(|ruler| viewport.clip_left(ruler).with_width(1))
            .for_each(|area| surface.set_style(area, ruler_theme))
    }

    pub(crate) fn viewport_byte_range(
        text: helix_core::RopeSlice,
        row: usize,
        height: u16,
        annotations: &TextAnnotations,
    ) -> std::ops::Range<usize> {
        // Hidden document lines do not consume viewport rows. Soft wrapping and
        // virtual lines can only shorten this conservative document range.
        let last_line = text.len_lines().saturating_sub(1);
        let anchor = text.line_to_char(row.min(last_line));
        let row = annotations
            .fold_at(anchor)
            .map_or(row.min(last_line), |fold| text.char_to_line(fold.start));
        let start_char = text.line_to_char(row);
        let mut last_visible_line = (row + height as usize).saturating_sub(1);
        let folds = annotations.folds();
        let first_fold = folds.partition_point(|fold| fold.end <= start_char);
        for fold in &folds[first_fold..] {
            let first = text.char_to_line(fold.start);
            if first > last_visible_line {
                break;
            }
            if first >= row {
                last_visible_line += text.char_to_line(fold.end) - first;
            }
        }
        let last_visible_line = last_visible_line.min(last_line);
        let start = text.line_to_byte(row);
        let end = text.line_to_byte(last_visible_line + 1);

        start..end
    }

    /// Get the syntax highlighter for a document in a view represented by the first line
    /// and column (`offset`) and the last line. This is done instead of using a view
    /// directly to enable rendering syntax highlighted docs anywhere (eg. picker preview)
    pub fn doc_syntax_highlighter<'editor>(
        doc: &'editor Document,
        anchor: usize,
        height: u16,
        annotations: &TextAnnotations,
        loader: &'editor syntax::Loader,
    ) -> Option<syntax::Highlighter<'editor>> {
        let syntax = doc.syntax()?;
        let text = doc.text().slice(..);
        let row = text.char_to_line(anchor.min(text.len_chars()));
        let range = Self::viewport_byte_range(text, row, height, annotations);
        let range = range.start as u32..range.end as u32;

        let highlighter = syntax.highlighter(text, loader, range);
        Some(highlighter)
    }

    pub fn overlay_syntax_highlights(
        doc: &Document,
        anchor: usize,
        height: u16,
        text_annotations: &TextAnnotations,
    ) -> OverlayHighlights {
        let text = doc.text().slice(..);
        let row = text.char_to_line(anchor.min(text.len_chars()));

        let mut range = Self::viewport_byte_range(text, row, height, text_annotations);
        range = text.byte_to_char(range.start)..text.byte_to_char(range.end);

        text_annotations.collect_overlay_highlights(range)
    }

    pub fn doc_rainbow_highlights(
        doc: &Document,
        anchor: usize,
        height: u16,
        annotations: &TextAnnotations,
        theme: &Theme,
        loader: &syntax::Loader,
    ) -> Option<OverlayHighlights> {
        let text = doc.text().slice(..);
        let row = text.char_to_line(anchor.min(text.len_chars()));
        let visible_range = Self::viewport_byte_range(text, row, height, annotations);
        Self::doc_rainbow_highlights_in_range(doc, visible_range, theme, loader)
    }

    fn doc_rainbow_highlights_in_range(
        doc: &Document,
        visible_range: ops::Range<usize>,
        theme: &Theme,
        loader: &syntax::Loader,
    ) -> Option<OverlayHighlights> {
        let syntax = doc.syntax()?;
        let text = doc.text().slice(..);
        let start = syntax::child_for_byte_range(
            &syntax.tree().root_node(),
            visible_range.start as u32..visible_range.end as u32,
        )
        .map_or(visible_range.start as u32, |node| node.start_byte());
        let range = start..visible_range.end as u32;

        Some(syntax.rainbow_highlights(text, theme.rainbow_length(), loader, range))
    }

    /// Get highlight spans for document diagnostics intersecting `visible_range`.
    pub fn doc_diagnostics_highlights_into(
        doc: &Document,
        theme: &Theme,
        visible_range: ops::Range<usize>,
        overlay_highlights: &mut Vec<OverlayHighlights>,
    ) {
        let diagnostics = doc.diagnostics();
        // Skip redundant work if no diagnostics.
        if diagnostics.is_empty() {
            return;
        }
        let end_idx = diagnostics.partition_point(|d| d.range.start < visible_range.end);
        let diagnostics = &diagnostics[..end_idx];
        if diagnostics.is_empty() {
            return;
        }

        use helix_core::diagnostic::{DiagnosticTag, Range, Severity};
        let get_scope_of = |scope| {
            theme
                .find_highlight_exact(scope)
                // get one of the themes below as fallback values
                .or_else(|| theme.find_highlight_exact("diagnostic"))
                .or_else(|| theme.find_highlight_exact("ui.cursor"))
                .or_else(|| theme.find_highlight_exact("ui.selection"))
                .expect(
                    "at least one of the following scopes must be defined in the theme: `diagnostic`, `ui.cursor`, or `ui.selection`",
                )
        };

        // Diagnostic tags
        let unnecessary = theme.find_highlight_exact("diagnostic.unnecessary");
        let deprecated = theme.find_highlight_exact("diagnostic.deprecated");

        let mut default_vec = Vec::new();
        let mut info_vec = Vec::new();
        let mut hint_vec = Vec::new();
        let mut warning_vec = Vec::new();
        let mut error_vec = Vec::new();
        let mut unnecessary_vec = Vec::new();
        let mut deprecated_vec = Vec::new();

        let push_diagnostic = |vec: &mut Vec<ops::Range<usize>>, range: Range| {
            // If any diagnostic overlaps ranges with the prior diagnostic,
            // merge the two together. Otherwise push a new span.
            match vec.last_mut() {
                Some(existing_range) if range.start <= existing_range.end => {
                    // This branch merges overlapping diagnostics, assuming that the current
                    // diagnostic starts on range.start or later. If this assertion fails,
                    // we will discard some part of `diagnostic`. This implies that
                    // `doc.diagnostics()` is not sorted by `diagnostic.range`.
                    debug_assert!(existing_range.start <= range.start);
                    existing_range.end = range.end.max(existing_range.end)
                }
                _ => vec.push(range.start..range.end),
            }
        };

        for diagnostic in diagnostics {
            if diagnostic.range.end <= visible_range.start {
                continue;
            }
            // Separate diagnostics into different Vecs by severity.
            let vec = match diagnostic.severity {
                Some(Severity::Info) => &mut info_vec,
                Some(Severity::Hint) => &mut hint_vec,
                Some(Severity::Warning) => &mut warning_vec,
                Some(Severity::Error) => &mut error_vec,
                _ => &mut default_vec,
            };

            // If the diagnostic has tags and a non-warning/error severity, skip rendering
            // the diagnostic as info/hint/default and only render it as unnecessary/deprecated
            // instead. For warning/error diagnostics, render both the severity highlight and
            // the tag highlight.
            if diagnostic.tags.is_empty()
                || matches!(
                    diagnostic.severity,
                    Some(Severity::Warning | Severity::Error)
                )
            {
                push_diagnostic(vec, diagnostic.range);
            }

            for tag in &diagnostic.tags {
                match tag {
                    DiagnosticTag::Unnecessary => {
                        if unnecessary.is_some() {
                            push_diagnostic(&mut unnecessary_vec, diagnostic.range)
                        }
                    }
                    DiagnosticTag::Deprecated => {
                        if deprecated.is_some() {
                            push_diagnostic(&mut deprecated_vec, diagnostic.range)
                        }
                    }
                }
            }
        }

        if !default_vec.is_empty() {
            overlay_highlights.push(OverlayHighlights::Homogeneous {
                highlight: get_scope_of("diagnostic"),
                ranges: default_vec,
            });
        }
        if let Some(highlight) = unnecessary.filter(|_| !unnecessary_vec.is_empty()) {
            overlay_highlights.push(OverlayHighlights::Homogeneous {
                highlight,
                ranges: unnecessary_vec,
            });
        }
        if let Some(highlight) = deprecated.filter(|_| !deprecated_vec.is_empty()) {
            overlay_highlights.push(OverlayHighlights::Homogeneous {
                highlight,
                ranges: deprecated_vec,
            });
        }
        for (scope, ranges) in [
            ("diagnostic.info", info_vec),
            ("diagnostic.hint", hint_vec),
            ("diagnostic.warning", warning_vec),
            ("diagnostic.error", error_vec),
        ] {
            if !ranges.is_empty() {
                overlay_highlights.push(OverlayHighlights::Homogeneous {
                    highlight: get_scope_of(scope),
                    ranges,
                });
            }
        }
    }

    pub fn doc_document_highlights(
        doc: &Document,
        view: &View,
        theme: &Theme,
    ) -> Option<OverlayHighlights> {
        let ranges = doc.document_highlights(view.id)?;
        if ranges.is_empty() {
            return None;
        }

        let highlight = theme
            .find_highlight_exact("ui.highlight")
            .or_else(|| theme.find_highlight_exact("ui.selection"))
            .or_else(|| theme.find_highlight_exact("ui.cursor"))?;

        Some(OverlayHighlights::Homogeneous {
            highlight,
            ranges: ranges.to_vec(),
        })
    }

    pub fn doc_document_link_highlights(
        doc: &Document,
        theme: &Theme,
        visible_range: ops::Range<usize>,
    ) -> Option<OverlayHighlights> {
        if doc.document_links.is_empty() {
            return None;
        }

        let highlight = theme
            .find_highlight_exact("markup.link.url")
            .or_else(|| theme.find_highlight_exact("markup.link"))?;

        let mut ranges: Vec<ops::Range<usize>> = Vec::new();
        for link in &doc.document_links {
            if link.start >= link.end
                || link.end <= visible_range.start
                || link.start >= visible_range.end
            {
                continue;
            }

            match ranges.last_mut() {
                Some(existing_range) if link.start <= existing_range.end => {
                    existing_range.end = existing_range.end.max(link.end);
                }
                _ => ranges.push(link.start..link.end),
            }
        }

        if ranges.is_empty() {
            return None;
        }

        Some(OverlayHighlights::Homogeneous { highlight, ranges })
    }

    /// Get highlight spans for selections in a document view.
    pub fn doc_selection_highlights(
        mode: Mode,
        doc: &Document,
        view: &View,
        theme: &Theme,
        cursor_shape_config: &CursorShapeConfig,
        is_terminal_focused: bool,
    ) -> OverlayHighlights {
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id);
        let primary_idx = selection.primary_index();

        let cursorkind = cursor_shape_config.from_mode(mode);
        let cursor_is_block = cursorkind == CursorKind::Block;

        let selection_scope = theme
            .find_highlight_exact("ui.selection")
            .expect("could not find `ui.selection` scope in the theme!");
        let primary_selection_scope = theme
            .find_highlight_exact("ui.selection.primary")
            .unwrap_or(selection_scope);

        let base_cursor_scope = theme
            .find_highlight_exact("ui.cursor")
            .unwrap_or(selection_scope);
        let base_primary_cursor_scope = theme
            .find_highlight("ui.cursor.primary")
            .unwrap_or(base_cursor_scope);

        let cursor_scope = match mode {
            Mode::Insert => theme.find_highlight_exact("ui.cursor.insert"),
            Mode::Select => theme.find_highlight_exact("ui.cursor.select"),
            Mode::Normal => theme.find_highlight_exact("ui.cursor.normal"),
        }
        .unwrap_or(base_cursor_scope);

        let primary_cursor_scope = match mode {
            Mode::Insert => theme.find_highlight_exact("ui.cursor.primary.insert"),
            Mode::Select => theme.find_highlight_exact("ui.cursor.primary.select"),
            Mode::Normal => theme.find_highlight_exact("ui.cursor.primary.normal"),
        }
        .unwrap_or(base_primary_cursor_scope);

        let mut spans = Vec::new();
        for (i, range) in selection.iter().enumerate() {
            let selection_is_primary = i == primary_idx;
            let (cursor_scope, selection_scope) = if selection_is_primary {
                (primary_cursor_scope, primary_selection_scope)
            } else {
                (cursor_scope, selection_scope)
            };

            // Special-case: cursor at end of the rope.
            if range.head == range.anchor && range.head == text.len_chars() {
                if !selection_is_primary || (cursor_is_block && is_terminal_focused) {
                    // Bar and underline cursors are drawn by the terminal
                    // BUG: If the editor area loses focus while having a bar or
                    // underline cursor (eg. when a regex prompt has focus) then
                    // the primary cursor will be invisible. This doesn't happen
                    // with block cursors since we manually draw *all* cursors.
                    spans.push((cursor_scope, range.head..range.head + 1));
                }
                continue;
            }

            let range = range.min_width_1(text);
            if range.head > range.anchor {
                // Standard case.
                let cursor_start = prev_grapheme_boundary(text, range.head);
                // non block cursors look like they exclude the cursor
                let selection_end =
                    if selection_is_primary && !cursor_is_block && mode != Mode::Insert {
                        range.head
                    } else {
                        cursor_start
                    };
                spans.push((selection_scope, range.anchor..selection_end));
                // add block cursors
                // skip primary cursor if terminal is unfocused - terminal cursor is used in that case
                if !selection_is_primary || (cursor_is_block && is_terminal_focused) {
                    spans.push((cursor_scope, cursor_start..range.head));
                }
            } else {
                // Reverse case.
                let cursor_end = next_grapheme_boundary(text, range.head);
                // add block cursors
                // skip primary cursor if terminal is unfocused - terminal cursor is used in that case
                if !selection_is_primary || (cursor_is_block && is_terminal_focused) {
                    spans.push((cursor_scope, range.head..cursor_end));
                }
                // non block cursors look like they exclude the cursor
                let selection_start = if selection_is_primary
                    && !cursor_is_block
                    && !(mode == Mode::Insert && cursor_end == range.anchor)
                {
                    range.head
                } else {
                    cursor_end
                };
                spans.push((selection_scope, selection_start..range.anchor));
            }
        }

        OverlayHighlights::Heterogenous { highlights: spans }
    }

    /// Render brace match, etc (meant for the focused view only)
    pub fn highlight_focused_view_elements(
        view: &View,
        doc: &Document,
        theme: &Theme,
    ) -> Option<OverlayHighlights> {
        // Highlight matching braces
        let syntax = doc.syntax()?;
        let highlight = theme.find_highlight_exact("ui.cursor.match")?;
        let text = doc.text().slice(..);
        let pos = doc.selection(view.id).primary().cursor(text);
        let pos = helix_core::match_brackets::find_matching_bracket(syntax, text, pos)?;
        Some(OverlayHighlights::single(highlight, pos..pos + 1))
    }

    pub fn tabstop_highlights(doc: &Document, theme: &Theme) -> Option<OverlayHighlights> {
        let snippet = doc.active_snippet.as_ref()?;
        let highlight = theme.find_highlight_exact("tabstop")?;
        let mut ranges = Vec::new();
        for tabstop in snippet.tabstops() {
            ranges.extend(tabstop.ranges.iter().map(|range| range.start..range.end));
        }
        Some(OverlayHighlights::Homogeneous { highlight, ranges })
    }

    fn refresh_bufferline_labels(&mut self, editor: &Editor) {
        if editor.documents.len() == self.bufferline_labels.len()
            && editor
                .documents()
                .zip(&self.bufferline_labels)
                .all(|(doc, (id, path, _))| doc.id() == *id && doc.path() == path.as_deref())
        {
            return;
        }
        // Group open document paths by basename so only buffers sharing a filename
        // run suffix-component disambiguation, avoiding O(D^2) work per frame.
        let mut by_name: std::collections::HashMap<&std::ffi::OsStr, Vec<&std::path::Path>> =
            std::collections::HashMap::new();
        for doc in editor.documents() {
            if let Some(path) = doc.path() {
                if let Some(name) = path.file_name() {
                    by_name.entry(name).or_default().push(path);
                }
            }
        }
        self.bufferline_labels.clear();
        for doc in editor.documents() {
            let label = match doc.path() {
                None => SCRATCH_BUFFER_NAME.to_owned(),
                Some(path) => {
                    let peers = path.file_name().and_then(|name| by_name.get(name));
                    let components = peers
                        .map(|group| {
                            group
                                .iter()
                                .filter(|&&other| other != path)
                                .map(|other| {
                                    path.components()
                                        .rev()
                                        .zip(other.components().rev())
                                        .take_while(|(left, right)| left == right)
                                        .count()
                                        + 1
                                })
                                .max()
                                .unwrap_or(1)
                        })
                        .unwrap_or(1);
                    if components == 1 {
                        path.file_name()
                            .unwrap_or(path.as_os_str())
                            .to_string_lossy()
                            .into_owned()
                    } else {
                        let total = path.components().count();
                        let label_path: PathBuf = path
                            .components()
                            .skip(total.saturating_sub(components))
                            .collect();
                        label_path.to_string_lossy().into_owned()
                    }
                }
            };
            self.bufferline_labels
                .push((doc.id(), doc.path().map(ToOwned::to_owned), label));
        }
    }

    /// Render bufferline at the top
    pub fn render_bufferline(&mut self, editor: &Editor, viewport: Rect, surface: &mut Surface) {
        self.bufferline_area = viewport;
        self.bufferline_tabs.clear();
        self.refresh_bufferline_labels(editor);
        surface.clear_with(
            viewport,
            editor
                .theme
                .try_get("ui.bufferline.background")
                .unwrap_or_else(|| editor.theme.get("ui.statusline")),
        );

        let bufferline_active = editor
            .theme
            .try_get("ui.bufferline.active")
            .unwrap_or_else(|| editor.theme.get("ui.statusline.active"));

        let bufferline_inactive = editor
            .theme
            .try_get("ui.bufferline")
            .unwrap_or_else(|| editor.theme.get("ui.statusline.inactive"));

        let mut x = viewport.x;
        let current_doc = view!(editor).doc;

        for (doc, (_, _, fname)) in editor.documents().zip(&self.bufferline_labels) {
            let style = if current_doc == doc.id() {
                bufferline_active
            } else {
                bufferline_inactive
            };

            self.bufferline_scratch.clear();
            self.bufferline_scratch.push(' ');
            self.bufferline_scratch.push_str(fname);
            if doc.is_modified() {
                self.bufferline_scratch.push_str("[+]");
            }
            self.bufferline_scratch.push(' ');
            let rem_width = viewport.right().saturating_sub(x);
            let start = x;
            x = surface
                .set_stringn(
                    x,
                    viewport.y,
                    &self.bufferline_scratch,
                    rem_width as usize,
                    style,
                )
                .0;
            self.bufferline_tabs
                .push((Rect::new(start, viewport.y, x - start, 1), doc.id()));

            if x >= viewport.right() {
                break;
            }
        }
    }

    pub fn render_gutter<'d>(
        editor: &'d Editor,
        doc: &'d Document,
        view: &View,
        viewport: Rect,
        theme: &Theme,
        is_focused: bool,
        decoration_manager: &mut DecorationManager<'d>,
    ) {
        let text = doc.text().slice(..);
        let cursors: Rc<[_]> = doc
            .selection(view.id)
            .iter()
            .map(|range| range.cursor_line(text))
            .collect();

        let mut offset = 0;

        let gutter_style = theme.get("ui.gutter");
        let gutter_selected_style = theme.get("ui.gutter.selected");
        let gutter_style_virtual = theme.get("ui.gutter.virtual");
        let gutter_selected_style_virtual = theme.get("ui.gutter.selected.virtual");
        let fold_style = theme
            .try_get_exact("ui.gutter.fold")
            .unwrap_or_else(|| theme.get("ui.text"))
            .add_modifier(Modifier::BOLD);
        let fold_selected_style = theme
            .try_get_exact("ui.gutter.fold.selected")
            .unwrap_or(fold_style)
            .add_modifier(Modifier::BOLD);

        for gutter_type in view.gutters() {
            let has_fold_column = *gutter_type == helix_view::editor::GutterType::LineNumbers;
            let mut gutter = gutter_type.style(editor, doc, view, theme, is_focused);
            let width = gutter_type.width(view, doc);
            // avoid lots of small allocations by reusing a text buffer for each line
            let mut text = String::with_capacity(width);
            let cursors = cursors.clone();
            let gutter_decoration = move |renderer: &mut TextRenderer, pos: LinePos| {
                // TODO handle softwrap in gutters
                let selected = cursors.contains(&pos.doc_line);
                let x = viewport.x + offset;
                let y = pos.visual_line;

                let gutter_style = match (selected, pos.first_visual_line) {
                    (false, true) => gutter_style,
                    (true, true) => gutter_selected_style,
                    (false, false) => gutter_style_virtual,
                    (true, false) => gutter_selected_style_virtual,
                };

                if let Some(style) =
                    gutter(pos.doc_line, selected, pos.first_visual_line, &mut text)
                {
                    renderer.set_stringn(x, y, &text, width, gutter_style.patch(style));
                    if has_fold_column && matches!(text.chars().last(), Some('▶' | '▼')) {
                        let style = if selected && is_focused {
                            fold_selected_style
                        } else {
                            fold_style
                        };
                        renderer.set_style(
                            Rect::new(x + width as u16 - 1, y, 1, 1),
                            gutter_style.patch(style),
                        );
                    }
                } else {
                    renderer.set_style(
                        Rect {
                            x,
                            y,
                            width: width as u16,
                            height: 1,
                        },
                        gutter_style,
                    );
                }
                text.clear();
            };
            decoration_manager.add_decoration(gutter_decoration);

            offset += width as u16;
        }
    }

    pub fn render_diagnostics(
        doc: &Document,
        view: &View,
        viewport: Rect,
        surface: &mut Surface,
        theme: &Theme,
    ) {
        use helix_core::diagnostic::Severity;
        use tui::{
            layout::Alignment,
            text::Text,
            widgets::{Paragraph, Widget, Wrap},
        };

        let cursor = doc
            .selection(view.id)
            .primary()
            .cursor(doc.text().slice(..));

        let diagnostics = doc.diagnostics().iter().filter(|diagnostic| {
            diagnostic.range.start <= cursor && diagnostic.range.end >= cursor
        });

        let warning = theme.get("warning");
        let error = theme.get("error");
        let info = theme.get("info");
        let hint = theme.get("hint");

        let mut lines = Vec::new();
        let background_style = theme.get("ui.background");
        for diagnostic in diagnostics {
            let style = Style::reset()
                .patch(background_style)
                .patch(match diagnostic.severity {
                    Some(Severity::Error) => error,
                    Some(Severity::Warning) | None => warning,
                    Some(Severity::Info) => info,
                    Some(Severity::Hint) => hint,
                });
            let text = Text::styled(&diagnostic.message, style);
            lines.extend(text.lines);
            let code = diagnostic.code.as_ref().map(|x| match x {
                NumberOrString::Number(n) => format!("({n})"),
                NumberOrString::String(s) => format!("({s})"),
            });
            if let Some(code) = code {
                let span = Span::styled(code, style);
                lines.push(span.into());
            }
        }

        let text = Text::from(lines);
        let paragraph = Paragraph::new(&text)
            .alignment(Alignment::Right)
            .wrap(Wrap { trim: true });
        let width = 100.min(viewport.width);
        let height = 15.min(viewport.height);
        paragraph.render(
            Rect::new(viewport.right() - width, viewport.y + 1, width, height),
            surface,
        );
    }

    /// Apply the highlighting on the lines where a cursor is active
    pub fn cursorline(doc: &Document, view: &View, theme: &Theme) -> impl Decoration {
        let text = doc.text().slice(..);
        // TODO only highlight the visual line that contains the cursor instead of the full visual line
        let primary_line = doc.selection(view.id).primary().cursor_line(text);

        // The secondary_lines do contain the primary_line, it doesn't matter
        // as the else-if clause in the loop later won't test for the
        // secondary_lines if primary_line == line.
        // It's used inside a loop so the collect isn't needless:
        // https://github.com/rust-lang/rust-clippy/issues/6164
        #[allow(clippy::needless_collect)]
        let secondary_lines: Vec<_> = doc
            .selection(view.id)
            .iter()
            .map(|range| range.cursor_line(text))
            .collect();

        let primary_style = theme.get("ui.cursorline.primary");
        let secondary_style = theme.get("ui.cursorline.secondary");
        let viewport = view.area;

        move |renderer: &mut TextRenderer, pos: LinePos| {
            let area = Rect::new(viewport.x, pos.visual_line, viewport.width, 1);
            if primary_line == pos.doc_line {
                renderer.set_style(area, primary_style);
            } else if secondary_lines.binary_search(&pos.doc_line).is_ok() {
                renderer.set_style(area, secondary_style);
            }
        }
    }

    /// Apply the highlighting on the columns where a cursor is active
    pub fn highlight_cursorcolumn(
        doc: &Document,
        view: &View,
        surface: &mut Surface,
        theme: &Theme,
        viewport: Rect,
        text_annotations: &TextAnnotations,
    ) {
        let text = doc.text().slice(..);

        // Manual fallback behaviour:
        // ui.cursorcolumn.{p/s} -> ui.cursorcolumn -> ui.cursorline.{p/s}
        let primary_style = theme
            .try_get_exact("ui.cursorcolumn.primary")
            .or_else(|| theme.try_get_exact("ui.cursorcolumn"))
            .unwrap_or_else(|| theme.get("ui.cursorline.primary"));
        let secondary_style = theme
            .try_get_exact("ui.cursorcolumn.secondary")
            .or_else(|| theme.try_get_exact("ui.cursorcolumn"))
            .unwrap_or_else(|| theme.get("ui.cursorline.secondary"));

        let inner_area = view.inner_area(doc);

        let selection = doc.selection(view.id);
        let view_offset = doc.view_offset(view.id);
        let primary = selection.primary();
        let text_format = doc.text_format(viewport.width, None);
        for range in selection.iter() {
            let is_primary = primary == *range;
            let cursor = range.cursor(text);

            let Position { col, .. } =
                visual_offset_from_block(text, cursor, cursor, &text_format, text_annotations).0;

            // if the cursor is horizontally in the view
            if col >= view_offset.horizontal_offset
                && inner_area.width > (col - view_offset.horizontal_offset) as u16
            {
                let area = Rect::new(
                    inner_area.x + (col - view_offset.horizontal_offset) as u16,
                    view.area.y,
                    1,
                    view.area.height,
                );
                if is_primary {
                    surface.set_style(area, primary_style)
                } else {
                    surface.set_style(area, secondary_style)
                }
            }
        }
    }

    /// Handle events by looking them up in `self.keymaps`. Returns None
    /// if event was handled (a command was executed or a subkeymap was
    /// activated). Only KeymapResult::{NotFound, Cancelled} is returned
    /// otherwise.
    fn handle_keymap_event(
        &mut self,
        mode: Mode,
        cxt: &mut commands::Context,
        event: KeyEvent,
    ) -> Option<KeymapResult> {
        let mut last_mode = mode;
        self.pseudo_pending.extend(self.keymaps.pending());
        let key_result = self.keymaps.get(mode, event);
        cxt.editor.autoinfo = self.keymaps.sticky().map(|node| node.infobox());

        let mut execute_command = |command: &commands::MappableCommand| {
            let (view, doc) = current_ref!(cxt.editor);
            if doc.review_focus(view.id).is_some()
                && !matches!(
                    command.name(),
                    "move_visual_line_up"
                        | "move_visual_line_down"
                        | "review_comment"
                        | "comments"
                        | "comments-clear"
                        | "comments-yank"
                        | "command_mode"
                )
            {
                cxt.editor
                    .set_status("Comment selected · Enter to edit · Esc to return to code");
                return;
            }
            command.execute(cxt);
            helix_event::dispatch(PostCommand { command, cx: cxt });

            let current_mode = cxt.editor.mode();
            if current_mode != last_mode {
                helix_event::dispatch(OnModeSwitch {
                    old_mode: last_mode,
                    new_mode: current_mode,
                    cx: cxt,
                });

                // HAXX: if we just entered insert mode from normal, clear key buf
                // and record the command that got us into this mode.
                if current_mode == Mode::Insert {
                    // how we entered insert mode is important, and we should track that so
                    // we can repeat the side effect.
                    self.last_insert.0 = command.clone();
                    self.last_insert.1.clear();
                }
            }

            last_mode = current_mode;
        };

        match &key_result {
            KeymapResult::Matched(command) => {
                execute_command(command);
            }
            KeymapResult::Pending(node) => cxt.editor.autoinfo = Some(node.infobox()),
            KeymapResult::MatchedSequence(commands) => {
                for command in commands {
                    execute_command(command);
                }
            }
            KeymapResult::NotFound | KeymapResult::Cancelled(_) => return Some(key_result),
        }
        None
    }

    fn insert_mode(&mut self, cx: &mut commands::Context, event: KeyEvent) {
        if let Some(keyresult) = self.handle_keymap_event(Mode::Insert, cx, event) {
            match keyresult {
                KeymapResult::NotFound => {
                    if !self.on_next_key(OnKeyCallbackKind::Fallback, cx, event) {
                        if let Some(ch) = event.char() {
                            commands::insert::insert_char(cx, ch)
                        }
                    }
                }
                KeymapResult::Cancelled(pending) => {
                    for ev in pending {
                        match ev.char() {
                            Some(ch) => commands::insert::insert_char(cx, ch),
                            None => {
                                if let KeymapResult::Matched(command) =
                                    self.keymaps.get(Mode::Insert, ev)
                                {
                                    command.execute(cx);
                                }
                            }
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    fn command_mode(&mut self, mode: Mode, cxt: &mut commands::Context, event: KeyEvent) {
        let (view, doc) = current!(cxt.editor);
        if let Some(focus) = doc
            .review_focus(view.id)
            .filter(|_| self.keymaps.pending().is_empty())
        {
            match event {
                key!('d') if focus.row == 0 => {
                    let origin = (view.id, doc.id());
                    cxt.on_next_key(move |cx, key| {
                        let (view, doc) = current!(cx.editor);
                        if matches!(key, key!('d'))
                            && (view.id, doc.id()) == origin
                            && doc.review_focus(view.id) == Some(focus)
                            && doc.remove_review_comment(focus.id)
                        {
                            doc.set_review_focus(view.id, None);
                            cx.editor.set_status("Comment deleted");
                        }
                    });
                    return;
                }
                key!(Enter) | key!('i') | key!('e') => {
                    commands::review_comment(cxt);
                    return;
                }
                key!(Esc) => {
                    doc.set_review_focus(view.id, None);
                    return;
                }
                key!('.') => return,
                _ => (),
            }
        }
        match (event, cxt.editor.count) {
            // If the count is already started and the input is a number, always continue the count.
            (key!(i @ '0'..='9'), Some(count)) => {
                let i = i.to_digit(10).unwrap() as usize;
                let count = count.get() * 10 + i;
                if count > 100_000_000 {
                    return;
                }
                cxt.editor.count = NonZeroUsize::new(count);
            }
            // A non-zero digit will start the count if that number isn't used by a keymap.
            (key!(i @ '1'..='9'), None) if !self.keymaps.contains_key(mode, event) => {
                let i = i.to_digit(10).unwrap() as usize;
                cxt.editor.count = NonZeroUsize::new(i);
            }
            // special handling for repeat operator
            (key!('.'), _) if self.keymaps.pending().is_empty() => {
                for _ in 0..cxt.editor.count.map_or(1, NonZeroUsize::into) {
                    // first execute whatever put us into insert mode
                    self.last_insert.0.execute(cxt);
                    let mut last_savepoint = None;
                    let mut last_request_savepoint = None;
                    // then replay the inputs
                    for key in self.last_insert.1.clone() {
                        match key {
                            InsertEvent::Key(key) => self.insert_mode(cxt, key),
                            InsertEvent::CompletionApply {
                                trigger_offset,
                                changes,
                            } => {
                                let (view, doc) = current!(cxt.editor);

                                if let Some(last_savepoint) = last_savepoint.as_deref() {
                                    doc.restore(view, last_savepoint, true);
                                }

                                let text = doc.text().slice(..);
                                let cursor = doc.selection(view.id).primary().cursor(text);

                                let shift_position = |pos: usize| -> usize {
                                    (pos + cursor).saturating_sub(trigger_offset)
                                };

                                let tx = Transaction::change(
                                    doc.text(),
                                    changes.iter().cloned().map(|(start, end, t)| {
                                        (shift_position(start), shift_position(end), t)
                                    }),
                                );
                                doc.apply(&tx, view.id);
                            }
                            InsertEvent::TriggerCompletion => {
                                last_savepoint = take(&mut last_request_savepoint);
                            }
                            InsertEvent::RequestCompletion => {
                                let (view, doc) = current!(cxt.editor);
                                last_request_savepoint = Some(doc.savepoint(view));
                            }
                        }
                    }
                }
                cxt.editor.count = None;
            }
            _ => {
                // set the count
                cxt.count = cxt.editor.count;
                // TODO: edge case: 0j -> reset to 1
                // if this fails, count was Some(0)
                // debug_assert!(cxt.count != 0);

                // set the register
                cxt.register = cxt.editor.selected_register.take();

                let res = self.handle_keymap_event(mode, cxt, event);
                if matches!(&res, Some(KeymapResult::NotFound)) {
                    self.on_next_key(OnKeyCallbackKind::Fallback, cxt, event);
                }
                if self.keymaps.pending().is_empty() {
                    cxt.editor.count = None
                } else {
                    cxt.editor.selected_register = cxt.register.take();
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_completion(
        &mut self,
        editor: &mut Editor,
        items: Vec<CompletionItem>,
        trigger_offset: usize,
        size: Rect,
    ) -> Option<Rect> {
        let mut completion = Completion::new(editor, items, trigger_offset);

        if completion.is_empty() {
            // skip if we got no completion results
            return None;
        }

        let area = completion.area(size, editor);
        editor.last_completion = Some(CompleteAction::Triggered);
        self.last_insert.1.push(InsertEvent::TriggerCompletion);

        // TODO : propagate required size on resize to completion too
        self.completion = Some(completion);
        Some(area)
    }

    pub fn clear_completion(&mut self, editor: &mut Editor) -> Option<OnKeyCallback> {
        self.completion = None;
        let mut on_next_key: Option<OnKeyCallback> = None;
        editor.handlers.completions.request_controller.restart();
        editor.handlers.completions.active_completions.clear();
        if let Some(last_completion) = editor.last_completion.take() {
            match last_completion {
                CompleteAction::Triggered => (),
                CompleteAction::Applied {
                    trigger_offset,
                    changes,
                    placeholder,
                } => {
                    self.last_insert.1.push(InsertEvent::CompletionApply {
                        trigger_offset,
                        changes,
                    });
                    on_next_key = placeholder.then_some(Box::new(|cx, key| {
                        if let Some(c) = key.unmodified_char() {
                            let (view, doc) = current!(cx.editor);
                            if let Some(snippet) = &doc.active_snippet {
                                doc.apply(&snippet.delete_placeholder(doc.text()), view.id);
                            }
                            commands::insert::insert_char(cx, c);
                        }
                    }))
                }
                CompleteAction::Selected { savepoint } => {
                    let (view, doc) = current!(editor);
                    doc.restore(view, &savepoint, false);
                }
            }
        }
        on_next_key
    }

    fn focus_view(&mut self, editor: &mut Editor, view_id: ViewId) {
        // Clear the completion first: `focus` commits the old view's changes, which
        // invalidates the completion's savepoint.
        if editor.tree.focus != view_id {
            self.clear_completion(editor);
        }
        editor.focus(view_id);
    }

    pub fn handle_idle_timeout(&mut self, cx: &mut commands::Context) -> EventResult {
        self.inline_blame.refresh(cx.editor, cx.jobs);
        commands::compute_inlay_hints_for_all_views(cx.editor, cx.jobs);

        EventResult::Ignored(None)
    }
}

/// Whether the focused doc's workspace is in restricted mode and running `trust` would
/// change something visible at the workspace level.
fn workspace_trust_indicator_visible(editor: &Editor) -> bool {
    let (_, doc) = helix_view::current_ref!(editor);
    editor
        .workspace_trust
        .restricted_for_doc(doc.workspace_root(), doc.servers_to_load())
}

impl EditorView {
    /// must be called whenever the editor processed input that
    /// is not a `KeyEvent`. In these cases any pending keys/on next
    /// key callbacks must be canceled.
    fn handle_non_key_input(&mut self, cxt: &mut commands::Context) {
        cxt.editor.status_msg = None;
        cxt.editor.reset_idle_timer();
        // HACKS: create a fake key event that will never trigger any actual map
        // and therefore simply acts as "dismiss"
        let null_key_event = KeyEvent {
            code: KeyCode::Null,
            modifiers: KeyModifiers::empty(),
        };
        // dismiss any pending keys
        if let Some((on_next_key, _)) = self.on_next_key.take() {
            on_next_key(cxt, null_key_event);
        }
        self.handle_keymap_event(cxt.editor.mode, cxt, null_key_event);
        self.pseudo_pending.clear();
    }

    fn handle_mouse_event(
        &mut self,
        event: &MouseEvent,
        cxt: &mut commands::Context,
    ) -> EventResult {
        if event.kind != MouseEventKind::Moved {
            self.handle_non_key_input(cxt)
        }
        if matches!(
            event.kind,
            MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::Up(MouseButton::Right | MouseButton::Middle)
        ) {
            self.clear_completion(cxt.editor);
        }

        let config = cxt.editor.config();
        let MouseEvent {
            kind,
            row,
            column,
            modifiers,
            ..
        } = *event;

        if (self.bufferline_area.y..self.bufferline_area.bottom()).contains(&row)
            && (self.bufferline_area.x..self.bufferline_area.right()).contains(&column)
        {
            if kind == MouseEventKind::Moved {
                return EventResult::Ignored(None);
            }
            if matches!(
                kind,
                MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
            ) {
                if let Some(&(_, doc)) = self
                    .bufferline_tabs
                    .iter()
                    .find(|(area, _)| (area.x..area.right()).contains(&column))
                {
                    self.clear_completion(cxt.editor);
                    if kind == MouseEventKind::Down(MouseButton::Right) {
                        let menu = Self::buffer_context_menu(
                            Position::new(row.into(), column.into()),
                            doc,
                            cxt.editor,
                        );
                        return EventResult::Consumed(Some(Box::new(move |compositor, _| {
                            compositor.replace_or_push(ContextMenu::ID, menu);
                        })));
                    }
                    if view!(cxt.editor).doc != doc {
                        cxt.editor.switch(doc, Action::Replace);
                    }
                }
            }
            return EventResult::Consumed(None);
        }

        let pos_and_view = |editor: &Editor, row, column, ignore_virtual_text| {
            editor.tree.views().find_map(|(view, _focus)| {
                view.pos_at_screen_coords(
                    &editor.documents[&view.doc],
                    row,
                    column,
                    ignore_virtual_text,
                )
                .map(|pos| (pos, view.id))
            })
        };

        let gutter_coords_and_view = |editor: &Editor, row, column| {
            editor.tree.views().find_map(|(view, _focus)| {
                view.gutter_coords_at_screen_coords(row, column)
                    .map(|coords| (coords, view.id))
            })
        };

        match kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let editor = &mut cxt.editor;
                let hit = editor.tree.views().find_map(|(view, _)| {
                    let doc = &editor.documents[&view.doc];
                    view.review_at_screen_coords(doc, row, column)
                        .map(|focus| (view.id, focus))
                });
                if let Some((view_id, focus)) = hit.filter(|_| editor.mode == Mode::Normal) {
                    self.focus_view(editor, view_id);
                    let (view, doc) = current!(editor);
                    if let Some((anchor, _)) = doc
                        .review_annotations(view.inner_width(doc))
                        .and_then(|notes| notes.position(focus))
                    {
                        doc.set_selection(view.id, Selection::point(anchor));
                        doc.set_review_focus(view.id, Some(focus));
                    }
                    return EventResult::Consumed(None);
                }

                if let Some((pos, view_id)) = pos_and_view(editor, row, column, true) {
                    self.focus_view(editor, view_id);

                    let doc = doc_mut!(editor, &view!(editor, view_id).doc);

                    if modifiers == KeyModifiers::ALT {
                        let selection = doc.selection(view_id).clone();
                        doc.set_selection(view_id, selection.push(Range::point(pos)));
                    } else if editor.mode == Mode::Select {
                        // Discards non-primary selections for consistent UX with normal mode
                        let primary = doc.selection(view_id).primary().put_cursor(
                            doc.text().slice(..),
                            pos,
                            true,
                        );
                        editor.mouse_down_range = Some(primary);
                        doc.set_selection(view_id, Selection::single(primary.anchor, primary.head));
                    } else {
                        doc.set_selection(view_id, Selection::point(pos));
                    }

                    editor.ensure_cursor_in_view(view_id);

                    return EventResult::Consumed(None);
                }

                if let Some((coords, view_id)) = gutter_coords_and_view(editor, row, column) {
                    self.focus_view(editor, view_id);

                    let (view, doc) = current!(cxt.editor);

                    if view.fold_toggle_column(doc) == Some(column) {
                        if let Some(char_idx) =
                            view.pos_at_visual_coords(doc, coords.row as u16, 0, true)
                        {
                            let line = doc.text().char_to_line(char_idx);
                            let start = doc.text().line_to_char(line);
                            let first_visual_line = view
                                .screen_coords_at_pos(doc, doc.text().slice(..), start)
                                .is_some_and(|position| position.row == coords.row);
                            if first_visual_line && !doc.unfold(view.id, start) {
                                if let Some((first, last)) = doc.fold_range_at_line(line) {
                                    doc.fold(view.id, first, last);
                                }
                            }
                        }
                        return EventResult::Consumed(None);
                    }

                    let Some(path) = doc.path().map(ToOwned::to_owned) else {
                        return EventResult::Ignored(None);
                    };

                    if let Some(char_idx) =
                        view.pos_at_visual_coords(doc, coords.row as u16, coords.col as u16, true)
                    {
                        let line = doc.text().char_to_line(char_idx);
                        commands::dap_toggle_breakpoint_impl(cxt, path, line);
                        return EventResult::Consumed(None);
                    }
                }

                EventResult::Ignored(None)
            }

            MouseEventKind::Drag(MouseButton::Left) => {
                let (view, doc) = current!(cxt.editor);

                let pos = match view.pos_at_screen_coords(doc, row, column, true) {
                    Some(pos) => pos,
                    None => return EventResult::Ignored(None),
                };

                let mut selection = doc.selection(view.id).clone();
                let primary = selection.primary_mut();
                *primary = primary.put_cursor(doc.text().slice(..), pos, true);
                doc.set_selection(view.id, selection);
                let view_id = view.id;
                cxt.editor.ensure_cursor_in_view(view_id);
                EventResult::Consumed(None)
            }

            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let current_view = cxt.editor.tree.focus;

                let direction = match event.kind {
                    MouseEventKind::ScrollUp => Direction::Backward,
                    MouseEventKind::ScrollDown => Direction::Forward,
                    _ => unreachable!(),
                };

                // O(1) view rectangle hit-test instead of running DocumentFormatter via pos_and_view.
                let view_id = cxt.editor.tree.views().find_map(|(view, _focus)| {
                    let area = view.area.clip_bottom(1);
                    (row >= area.top()
                        && row < area.bottom()
                        && column >= area.left()
                        && column < area.right())
                    .then_some(view.id)
                });
                match view_id {
                    Some(view_id) => cxt.editor.tree.focus = view_id,
                    None => return EventResult::Ignored(None),
                }

                let offset = config.scroll_lines.unsigned_abs();
                commands::scroll(cxt, offset, direction, false);

                cxt.editor.tree.focus = current_view;
                cxt.editor.ensure_cursor_in_view(current_view);

                EventResult::Consumed(None)
            }

            MouseEventKind::Up(MouseButton::Left) => {
                if !config.middle_click_paste {
                    return EventResult::Ignored(None);
                }

                let (view, doc) = current!(cxt.editor);

                let should_yank = match cxt.editor.mouse_down_range.take() {
                    Some(down_range) => doc.selection(view.id).primary() != down_range,
                    None => {
                        // This should not happen under normal cases. We fall back to the original
                        // behavior of yanking on non-single-char selections.
                        doc.selection(view.id)
                            .primary()
                            .slice(doc.text().slice(..))
                            .len_chars()
                            > 1
                    }
                };

                if should_yank {
                    commands::yank_main_selection_to_register(
                        cxt.editor,
                        config.mouse_yank_register,
                    );
                    EventResult::Consumed(None)
                } else {
                    EventResult::Ignored(None)
                }
            }

            MouseEventKind::Up(MouseButton::Right) => {
                if let Some((pos, view_id)) = gutter_coords_and_view(cxt.editor, row, column) {
                    self.focus_view(cxt.editor, view_id);

                    if let Some((pos, _)) = pos_and_view(cxt.editor, row, column, true) {
                        doc_mut!(cxt.editor).set_selection(view_id, Selection::point(pos));
                    } else {
                        let (view, doc) = current!(cxt.editor);

                        if let Some(pos) = view.pos_at_visual_coords(doc, pos.row as u16, 0, true) {
                            doc.set_selection(view_id, Selection::point(pos));
                            match modifiers {
                                KeyModifiers::ALT => {
                                    commands::MappableCommand::dap_edit_log.execute(cxt)
                                }
                                _ => commands::MappableCommand::dap_edit_condition.execute(cxt),
                            };
                        }
                    }

                    cxt.editor.ensure_cursor_in_view(view_id);
                    return EventResult::Consumed(None);
                }
                EventResult::Ignored(None)
            }

            MouseEventKind::Up(MouseButton::Middle) => {
                let editor = &mut cxt.editor;
                if !config.middle_click_paste {
                    return EventResult::Ignored(None);
                }

                if modifiers == KeyModifiers::ALT {
                    commands::replace_selections_with_register(
                        cxt.editor,
                        config.mouse_yank_register,
                        cxt.count(),
                    );

                    return EventResult::Consumed(None);
                }

                if let Some((pos, view_id)) = pos_and_view(editor, row, column, true) {
                    let doc = doc_mut!(editor, &view!(editor, view_id).doc);
                    doc.set_selection(view_id, Selection::point(pos));
                    self.focus_view(cxt.editor, view_id);

                    commands::paste(
                        cxt.editor,
                        config.mouse_yank_register,
                        commands::Paste::Before,
                        cxt.count(),
                    );

                    return EventResult::Consumed(None);
                }

                EventResult::Ignored(None)
            }

            _ => EventResult::Ignored(None),
        }
    }
    fn on_next_key(
        &mut self,
        kind: OnKeyCallbackKind,
        ctx: &mut commands::Context,
        event: KeyEvent,
    ) -> bool {
        if let Some((on_next_key, kind_)) = self.on_next_key.take() {
            if kind == kind_ {
                on_next_key(ctx, event);
                true
            } else {
                self.on_next_key = Some((on_next_key, kind_));
                false
            }
        } else {
            false
        }
    }
}

impl EditorView {
    fn explorer_context_menu(
        &self,
        position: Position,
        path: PathBuf,
        is_dir: bool,
    ) -> ContextMenu {
        let mut actions = if is_dir {
            vec![
                ("New file", ExplorerMenuAction::Create { directory: false }),
                (
                    "New directory",
                    ExplorerMenuAction::Create { directory: true },
                ),
                ("Rename", ExplorerMenuAction::Rename),
                ("Delete", ExplorerMenuAction::Delete),
                ("Copy path", ExplorerMenuAction::CopyPath),
            ]
        } else {
            vec![
                ("Open", ExplorerMenuAction::Open(Action::Replace)),
                (
                    "Open in horizontal split",
                    ExplorerMenuAction::Open(Action::HorizontalSplit),
                ),
                (
                    "Open in vertical split",
                    ExplorerMenuAction::Open(Action::VerticalSplit),
                ),
                ("Rename", ExplorerMenuAction::Rename),
                ("Delete", ExplorerMenuAction::Delete),
                ("Copy path", ExplorerMenuAction::CopyPath),
            ]
        };
        actions.push(("Open terminal", ExplorerMenuAction::OpenTerminal));
        if self.file_explorer_root() == Some(path.as_path()) {
            actions.retain(|(_, action)| {
                !matches!(
                    action,
                    ExplorerMenuAction::Rename | ExplorerMenuAction::Delete
                )
            });
        }
        let items = actions
            .into_iter()
            .map(|(label, action)| {
                let path = path.clone();
                MenuItem::new(
                    label,
                    Box::new(move |compositor, context| {
                        let outcome = match action {
                            ExplorerMenuAction::Open(action) => {
                                let Some(explorer) = compositor
                                    .find::<EditorView>()
                                    .and_then(|view| view.file_explorer.as_mut())
                                else {
                                    return;
                                };
                                explorer.open_path(&path, context.editor, action)
                            }
                            ExplorerMenuAction::OpenTerminal => {
                                let directory = if is_dir {
                                    path.as_path()
                                } else {
                                    path.parent().unwrap_or(&path)
                                };
                                super::terminal::open_shell(directory, context.editor, compositor);
                                return;
                            }
                            ExplorerMenuAction::Create { directory: true } => {
                                Outcome::CreateDirectory(path)
                            }
                            ExplorerMenuAction::Create { directory: false } => {
                                Outcome::Create(path)
                            }
                            ExplorerMenuAction::Rename => Outcome::Rename(path),
                            ExplorerMenuAction::Delete => Outcome::Delete(path),
                            ExplorerMenuAction::CopyPath => {
                                Self::copy_path(&path, context.editor);
                                return;
                            }
                        };
                        let Some(view) = compositor.find::<EditorView>() else {
                            return;
                        };
                        let mut cx = commands::Context {
                            editor: context.editor,
                            count: None,
                            register: None,
                            callback: Vec::new(),
                            on_next_key_callback: None,
                            jobs: context.jobs,
                        };
                        let result = view.handle_explorer_outcome(outcome, &mut cx);
                        if let EventResult::Consumed(Some(callback)) = result {
                            callback(compositor, context);
                        }
                    }),
                )
            })
            .collect();
        ContextMenu::new(position, items)
    }

    fn buffer_context_menu(position: Position, doc: DocumentId, editor: &Editor) -> ContextMenu {
        let mut actions = vec![
            ("Save", BufferMenuAction::Save),
            ("Close", BufferMenuAction::Close),
            ("Close other buffers", BufferMenuAction::CloseOthers),
        ];
        if editor.document(doc).is_some_and(|doc| doc.path().is_some()) {
            actions.extend([
                ("Reveal in file explorer", BufferMenuAction::Reveal),
                ("Copy path", BufferMenuAction::CopyPath),
                ("Open terminal", BufferMenuAction::OpenTerminal),
            ]);
        }
        let items = actions
            .into_iter()
            .map(|(label, action)| {
                MenuItem::new(
                    label,
                    Box::new(move |compositor, cx| {
                        if !cx.editor.documents.contains_key(&doc) {
                            cx.editor.set_error("Buffer is no longer open");
                            return;
                        }
                        let result = match action {
                            BufferMenuAction::Save => {
                                cx.editor.switch(doc, Action::Replace);
                                commands::typed::write_impl(
                                    cx,
                                    None,
                                    commands::WriteOptions {
                                        force: false,
                                        auto_format: true,
                                        code_actions: true,
                                    },
                                )
                            }
                            BufferMenuAction::Close => {
                                commands::typed::buffer_close_by_ids_impl(cx, &[doc], false)
                            }
                            BufferMenuAction::CloseOthers => {
                                let ids: Vec<_> = cx
                                    .editor
                                    .documents()
                                    .map(Document::id)
                                    .filter(|&id| id != doc)
                                    .collect();
                                commands::typed::buffer_close_by_ids_impl(cx, &ids, false)
                            }
                            BufferMenuAction::Reveal => {
                                cx.editor.switch(doc, Action::Replace);
                                if let Some(view) = compositor.find::<EditorView>() {
                                    view.reveal_file_in_explorer(cx.editor)
                                } else {
                                    Ok(())
                                }
                            }
                            BufferMenuAction::OpenTerminal => {
                                if let Some(directory) = cx
                                    .editor
                                    .document(doc)
                                    .and_then(Document::path)
                                    .and_then(std::path::Path::parent)
                                    .map(ToOwned::to_owned)
                                {
                                    super::terminal::open_shell(&directory, cx.editor, compositor);
                                }
                                Ok(())
                            }
                            BufferMenuAction::CopyPath => {
                                if let Some(path) = cx
                                    .editor
                                    .document(doc)
                                    .and_then(Document::path)
                                    .map(ToOwned::to_owned)
                                {
                                    Self::copy_path(&path, cx.editor);
                                }
                                Ok(())
                            }
                        };
                        if let Err(err) = result {
                            cx.editor.set_error(err.to_string());
                        }
                    }),
                )
            })
            .collect();
        ContextMenu::new(position, items)
    }

    fn copy_path(path: &std::path::Path, editor: &mut Editor) {
        match editor
            .registers
            .write('+', vec![path.to_string_lossy().into_owned()])
        {
            Ok(()) => editor.set_status("Copied path to clipboard"),
            Err(err) => editor.set_error(err.to_string()),
        }
    }

    fn reveal_file_in_explorer(&mut self, editor: &Editor) -> anyhow::Result<()> {
        let Some(path) = helix_view::doc!(editor).path() else {
            return Ok(());
        };
        if !self
            .file_explorer
            .as_ref()
            .is_some_and(|explorer| path.starts_with(explorer.root()))
        {
            let workspace = helix_loader::find_workspace().0;
            let root = if path.starts_with(&workspace) {
                workspace
            } else {
                path.parent().unwrap_or(path).to_path_buf()
            };
            self.file_explorer = Some(FileExplorer::new(root, editor)?);
        }
        if let Some(explorer) = &mut self.file_explorer {
            explorer.focused = true;
            explorer.reveal_current_file(editor)?;
        }
        Ok(())
    }

    fn handle_explorer_outcome(
        &mut self,
        outcome: Outcome,
        cx: &mut commands::Context,
    ) -> EventResult {
        if let Outcome::ContextMenu {
            position,
            path,
            is_dir,
        } = &outcome
        {
            let menu = self.explorer_context_menu(*position, path.clone(), *is_dir);
            cx.callback.push(Box::new(move |compositor, _| {
                compositor.replace_or_push(ContextMenu::ID, menu);
            }));
        }
        if let Outcome::OpenExternal(path) = &outcome {
            cx.jobs.callback(crate::open_external_file_callback(path));
        }
        if let Outcome::Delete(path) = &outcome {
            let path = path.clone();
            super::prompt(
                cx,
                format!("Permanently delete {}? [y/N] ", path.display()).into(),
                None,
                |_, _| Vec::new(),
                move |cx, input, event| {
                    if event != super::PromptEvent::Validate || !matches!(input.trim(), "y" | "yes")
                    {
                        return;
                    }
                    let path = path.clone();
                    cx.jobs.callback(async move {
                        let deleted = path.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            std::fs::symlink_metadata(&deleted).and_then(|metadata| {
                                if metadata.is_dir() {
                                    std::fs::remove_dir_all(&deleted)
                                } else {
                                    std::fs::remove_file(&deleted)
                                }
                            })
                        })
                        .await?;
                        Ok(crate::job::Callback::EditorCompositor(Box::new(
                            move |editor, compositor| match result {
                                Ok(()) => {
                                    if let Some(view) = compositor.find::<EditorView>() {
                                        view.refresh_file_explorer(editor);
                                    }
                                }
                                Err(err) => editor.set_error(format!(
                                    "File explorer: failed to delete {}: {err}",
                                    path.display()
                                )),
                            },
                        )))
                    });
                },
            );
        }
        if let Outcome::Create(parent) | Outcome::CreateDirectory(parent) = &outcome {
            let directory = matches!(outcome, Outcome::CreateDirectory(_));
            let parent = parent.clone();
            super::prompt(
                cx,
                format!(
                    "Create {} in {}{}: ",
                    if directory { "directory" } else { "file" },
                    parent.display(),
                    if directory {
                        ""
                    } else {
                        " (trailing / for directory)"
                    },
                )
                .into(),
                None,
                |_, _| Vec::new(),
                move |_, input, event| {
                    if event != super::PromptEvent::Validate || input.is_empty() {
                        return;
                    }
                    let parent = parent.clone();
                    let name = if directory {
                        format!("{}/", input.trim_end_matches('/'))
                    } else {
                        input.to_owned()
                    };
                    crate::job::dispatch_blocking(move |editor, compositor| {
                        match FileExplorer::create_path(&parent, &name) {
                            Ok(path) => {
                                if let Some(explorer) = compositor
                                    .find::<EditorView>()
                                    .and_then(|view| view.file_explorer.as_mut())
                                {
                                    if let Err(err) = explorer.refresh_after_create(&path, editor) {
                                        editor.set_error(format!("File explorer: {err}"));
                                    }
                                }
                            }
                            Err(err) => editor.set_error(format!(
                                "File explorer: failed to create in {}: {err}",
                                parent.display()
                            )),
                        }
                    });
                },
            );
        }
        if let Outcome::Rename(path) = &outcome {
            let path = path.clone();
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            super::prompt_with_input(
                cx,
                format!("Rename {} to: ", path.display()).into(),
                name,
                None,
                |_, _| Vec::new(),
                move |_, input, event| {
                    if event != super::PromptEvent::Validate || input.is_empty() {
                        return;
                    }
                    let old_path = path.clone();
                    let name = input.to_owned();
                    crate::job::dispatch_blocking(move |editor, compositor| {
                        match FileExplorer::rename_path(&old_path, &name, editor) {
                            Ok(new_path) => {
                                if let Some(explorer) = compositor
                                    .find::<EditorView>()
                                    .and_then(|view| view.file_explorer.as_mut())
                                {
                                    if let Err(err) =
                                        explorer.refresh_after_rename(&old_path, &new_path, editor)
                                    {
                                        editor.set_error(format!("File explorer: {err}"));
                                    }
                                }
                            }
                            Err(err) => editor.set_error(format!(
                                "File explorer: failed to rename {}: {err}",
                                old_path.display()
                            )),
                        }
                    });
                },
            );
        }
        if matches!(outcome, Outcome::Close) {
            self.file_explorer = None;
        }
        let callbacks = take(&mut cx.callback);
        EventResult::Consumed(if callbacks.is_empty() {
            None
        } else {
            Some(Box::new(move |compositor, context| {
                for callback in callbacks {
                    callback(compositor, context);
                }
            }))
        })
    }
}

impl Component for EditorView {
    fn handle_event(
        &mut self,
        event: &Event,
        context: &mut crate::compositor::Context,
    ) -> EventResult {
        let mut cx = commands::Context {
            editor: context.editor,
            count: None,
            register: None,
            callback: Vec::new(),
            on_next_key_callback: None,
            jobs: context.jobs,
        };
        if matches!(event, Event::Mouse(mouse) if mouse.kind != MouseEventKind::Moved
            && mouse.row == self.terminal_statusline.y
            && self.terminal_statusline.height > 0
            && mouse.column >= self.terminal_statusline.x
            && mouse.column < self.terminal_statusline.right())
        {
            return EventResult::Consumed(None);
        }
        if matches!(event, Event::Key(key) if terminal::is_toggle_key(key))
            && (self.terminal_panel.is_focused()
                || self
                    .file_explorer
                    .as_ref()
                    .is_some_and(|explorer| explorer.focused))
        {
            self.handle_non_key_input(&mut cx);
            let area = cx.editor.tree.area();
            if let Err(err) = self.toggle_terminal_panel(area, cx.editor) {
                cx.editor.set_error(err.to_string());
            }
            return EventResult::Consumed(None);
        }
        let panel_result = {
            let mut context = Context {
                editor: cx.editor,
                jobs: cx.jobs,
                scroll: None,
            };
            self.terminal_panel.handle_event(event, &mut context)
        };
        if let EventResult::Consumed(_) = &panel_result {
            if matches!(event, Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::Down(_)))
            {
                self.handle_non_key_input(&mut cx);
                self.clear_completion(cx.editor);
                if self.terminal_panel.is_focused() {
                    if let Some(explorer) = &mut self.file_explorer {
                        explorer.focused = false;
                    }
                }
            }
            return panel_result;
        }
        if let Some(explorer) = &mut self.file_explorer {
            let outcome = if let Event::Key(key) = event {
                let mut key = *key;
                canonicalize_key(&mut key);
                explorer.handle_event(&Event::Key(key), cx.editor)
            } else {
                explorer.handle_event(event, cx.editor)
            };
            if !matches!(outcome, Outcome::Ignored) {
                if matches!(event, Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::Down(_)))
                {
                    self.handle_non_key_input(&mut cx);
                    self.clear_completion(cx.editor);
                }
                return self.handle_explorer_outcome(outcome, &mut cx);
            }
        }

        match event {
            Event::Paste(contents) => {
                let (view, doc) = current_ref!(cx.editor);
                if doc.review_focus(view.id).is_some() {
                    return EventResult::Consumed(None);
                }
                self.handle_non_key_input(&mut cx);
                cx.count = cx.editor.count;
                commands::paste_bracketed_value(&mut cx, contents.clone());
                cx.editor.count = None;

                let config = cx.editor.config();
                let mode = cx.editor.mode();
                let (view, doc) = current!(cx.editor);
                view.ensure_cursor_in_view(doc, config.scrolloff);

                // Store a history state if not in insert mode. Otherwise wait till we exit insert
                // to include any edits to the paste in the history state.
                if mode != Mode::Insert {
                    doc.append_changes_to_history(view);
                }

                EventResult::Consumed(None)
            }
            Event::Resize(_width, _height) => {
                // Ignore this event, we handle resizing just before rendering to screen.
                // Handling it here but not re-rendering will cause flashing
                EventResult::Consumed(None)
            }
            Event::Key(mut key) => {
                cx.editor.reset_idle_timer();
                canonicalize_key(&mut key);

                // clear status
                cx.editor.status_msg = None;

                let mode = cx.editor.mode();

                if !self.on_next_key(OnKeyCallbackKind::PseudoPending, &mut cx, key) {
                    match mode {
                        Mode::Insert => {
                            // let completion swallow the event if necessary
                            let mut consumed = false;
                            if let Some(completion) = &mut self.completion {
                                let res = {
                                    // use a fake context here
                                    let mut cx = Context {
                                        editor: cx.editor,
                                        jobs: cx.jobs,
                                        scroll: None,
                                    };

                                    if let EventResult::Consumed(callback) =
                                        completion.handle_event(event, &mut cx)
                                    {
                                        consumed = true;
                                        Some(callback)
                                    } else if let EventResult::Consumed(callback) =
                                        completion.handle_event(&Event::Key(key!(Enter)), &mut cx)
                                    {
                                        Some(callback)
                                    } else {
                                        None
                                    }
                                };

                                if let Some(callback) = res {
                                    if callback.is_some() {
                                        // assume close_fn
                                        if let Some(cb) = self.clear_completion(cx.editor) {
                                            if consumed {
                                                cx.on_next_key_callback =
                                                    Some((cb, OnKeyCallbackKind::Fallback))
                                            } else {
                                                self.on_next_key =
                                                    Some((cb, OnKeyCallbackKind::Fallback));
                                            }
                                        }
                                    }
                                }
                            }

                            // if completion didn't take the event, we pass it onto commands
                            if !consumed {
                                self.insert_mode(&mut cx, key);

                                // record last_insert key
                                self.last_insert.1.push(InsertEvent::Key(key));
                            }
                        }
                        mode => self.command_mode(mode, &mut cx, key),
                    }
                }

                self.on_next_key = cx.on_next_key_callback.take();
                match self.on_next_key {
                    Some((_, OnKeyCallbackKind::PseudoPending)) => self.pseudo_pending.push(key),
                    _ => self.pseudo_pending.clear(),
                }

                // appease borrowck
                let callbacks = take(&mut cx.callback);

                // if the command consumed the last view, skip the render.
                // on the next loop cycle the Application will then terminate.
                if cx.editor.should_close() {
                    return EventResult::Ignored(None);
                }

                let config = cx.editor.config();
                let mode = cx.editor.mode();
                let (view, doc) = current!(cx.editor);

                view.ensure_cursor_in_view(doc, config.scrolloff);

                // Store a history state if not in insert mode. This also takes care of
                // committing changes when leaving insert mode.
                if mode != Mode::Insert {
                    doc.append_changes_to_history(view);
                }
                let callback = if callbacks.is_empty() {
                    None
                } else {
                    let callback: crate::compositor::Callback = Box::new(move |compositor, cx| {
                        for callback in callbacks {
                            callback(compositor, cx)
                        }
                    });
                    Some(callback)
                };

                EventResult::Consumed(callback)
            }

            Event::Mouse(event) => self.handle_mouse_event(event, &mut cx),
            Event::IdleTimeout => self.handle_idle_timeout(&mut cx),
            Event::FocusGained => {
                self.terminal_focused = true;
                EventResult::Consumed(None)
            }
            Event::FocusLost => {
                if context.editor.config().auto_save.focus_lost {
                    let options = commands::WriteAllOptions {
                        force: false,
                        write_scratch: false,
                        auto_format: false,
                        code_actions: false,
                    };
                    if let Err(e) = commands::typed::write_all_impl(context, options) {
                        context.editor.set_error(format!("{}", e));
                    }
                }
                self.terminal_focused = false;
                EventResult::Consumed(None)
            }
        }
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, cx: &mut Context) {
        // clear with background color
        surface.set_style(area, cx.editor.theme.get("ui.background"));
        let config = cx.editor.config();
        let document_area = if let Some(explorer) = &mut self.file_explorer {
            let document_area = explorer.layout(area, config.file_explorer.sidebar_width);
            explorer.render(surface, cx.editor);
            document_area
        } else {
            area
        };
        let explorer_focused = self
            .file_explorer
            .as_ref()
            .is_some_and(|explorer| explorer.focused);

        // check if bufferline should be rendered
        use helix_view::editor::BufferLine;
        let use_bufferline = match config.bufferline {
            BufferLine::Always => true,
            BufferLine::Multiple if cx.editor.documents.len() > 1 => true,
            _ => false,
        };

        // -1 for commandline and -1 for bufferline
        let mut editor_area = self.terminal_panel.layout(document_area.clip_bottom(1));
        if use_bufferline {
            editor_area = editor_area.clip_top(1);
        }

        // if the terminal size suddenly changed, we need to trigger a resize
        cx.editor.resize(editor_area);

        self.bufferline_area = Rect::default();
        self.bufferline_tabs.clear();
        if use_bufferline {
            self.render_bufferline(cx.editor, document_area.with_height(1), surface);
        }

        for (view, is_focused) in cx.editor.tree.views() {
            let doc = cx.editor.document(view.doc).unwrap();
            self.render_view(
                cx.editor,
                doc,
                view,
                document_area,
                surface,
                is_focused && !explorer_focused && !self.terminal_panel.is_focused(),
            );
        }

        self.terminal_panel.render(area, surface, cx);
        self.terminal_statusline = if self.terminal_panel.is_visible() {
            Rect::new(area.x, area.bottom() - 2, area.width, 1)
        } else {
            Rect::default()
        };
        if self.terminal_panel.is_visible() {
            let style = cx.editor.theme.get(if explorer_focused {
                "ui.statusline.inactive"
            } else {
                "ui.statusline"
            });
            surface.clear_with(self.terminal_statusline, style);
            let (view, doc) = helix_view::current_ref!(cx.editor);
            let mut context = statusline::RenderContext::new(
                cx.editor,
                doc,
                view,
                !explorer_focused,
                &self.spinners,
            );
            statusline::render(&mut context, self.terminal_statusline, surface);
        }

        if config.auto_info {
            if let Some(mut info) = cx.editor.autoinfo.take() {
                info.render(area, surface, cx);
                cx.editor.autoinfo = Some(info)
            }
        }

        let key_width = 15u16; // for showing pending keys
        let mut status_msg_width = 0;

        // render status msg
        if let Some((status_msg, severity)) = &cx.editor.status_msg {
            status_msg_width = status_msg.width();
            use helix_view::editor::Severity;
            let style = if *severity == Severity::Error {
                cx.editor.theme.get("error")
            } else {
                cx.editor.theme.get("ui.text")
            };

            surface.set_string(
                area.x,
                area.y + area.height.saturating_sub(1),
                status_msg,
                style,
            );
        }

        if area.width.saturating_sub(status_msg_width as u16) > key_width {
            let mut disp = String::new();
            if let Some(count) = cx.editor.count {
                disp.push_str(&count.to_string())
            }
            for key in self.keymaps.pending() {
                disp.push_str(&key.key_sequence_format());
            }
            for key in &self.pseudo_pending {
                disp.push_str(&key.key_sequence_format());
            }
            let style = cx.editor.theme.get("ui.text");
            let macro_width = if cx.editor.macro_recording.is_some() {
                3
            } else {
                0
            };
            let restricted = workspace_trust_indicator_visible(cx.editor);
            let trust_width = if restricted { 3 } else { 0 };
            surface.set_string(
                area.x
                    + area
                        .width
                        .saturating_sub(key_width + macro_width + trust_width),
                area.y + area.height.saturating_sub(1),
                disp.get(disp.len().saturating_sub(key_width as usize)..)
                    .unwrap_or(&disp),
                style,
            );
            if restricted {
                let style = style
                    .fg(helix_view::graphics::Color::Yellow)
                    .add_modifier(Modifier::BOLD);
                surface.set_string(
                    area.x
                        .saturating_add(area.width.saturating_sub(3 + macro_width)),
                    area.y + area.height.saturating_sub(1),
                    "[⚠]",
                    style,
                );
            }
            if let Some((reg, _)) = cx.editor.macro_recording {
                let disp = format!("[{}]", reg);
                let style = style
                    .fg(helix_view::graphics::Color::Yellow)
                    .add_modifier(Modifier::BOLD);
                surface.set_string(
                    area.x + area.width.saturating_sub(3),
                    area.y + area.height.saturating_sub(1),
                    &disp,
                    style,
                );
            }
        }

        if let Some(completion) = self.completion.as_mut() {
            completion.render(area, surface, cx);
        }
    }

    fn cursor(&self, _area: Rect, editor: &Editor) -> (Option<Position>, CursorKind) {
        if self
            .file_explorer
            .as_ref()
            .is_some_and(|explorer| explorer.focused)
        {
            return (None, CursorKind::Hidden);
        }
        if self.terminal_panel.is_focused() {
            return self.terminal_panel.cursor(_area, editor);
        }
        match editor.cursor() {
            // all block cursors are drawn manually
            (pos, CursorKind::Block) => {
                if self.terminal_focused {
                    (pos, CursorKind::Hidden)
                } else {
                    // use terminal cursor when terminal loses focus
                    (pos, CursorKind::Underline)
                }
            }
            cursor => cursor,
        }
    }
}

fn canonicalize_key(key: &mut KeyEvent) {
    if let KeyEvent {
        code: KeyCode::Char(_),
        modifiers: _,
    } = key
    {
        key.modifiers.remove(KeyModifiers::SHIFT)
    }
}
