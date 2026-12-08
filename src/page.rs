//! The rendered page (Markdown, prose, wrapped text): keeping its state,
//! jumping to a line, double-click to edit at the clicked paragraph,
//! clickable checklist boxes, and word counts.

use super::*;
use gpui_kit::component::text::TextViewState;

/// Link target of a checklist box in the rendered page: `leaf-task:<line>`.
const TASK_SCHEME: &str = "leaf-task:";

/// `- [ ] text` / `* [x] text` (any indent) → (byte offset of the check char, checked).
pub(super) fn task_marker(line: &str) -> Option<(usize, bool)> {
    let body = line.trim_start();
    let indent = line.len() - body.len();
    let rest = body.strip_prefix("- [").or_else(|| body.strip_prefix("* [")).or_else(|| body.strip_prefix("+ ["))?;
    let mut chars = rest.chars();
    let check = chars.next()?;
    if !matches!(check, ' ' | 'x' | 'X') || !chars.as_str().starts_with("] ") {
        return None;
    }
    Some((indent + 3, check != ' '))
}

/// Turns checklist boxes into links Leaf handles (`[☐](leaf-task:12)`), so a
/// click ticks the item in the file. Line count is unchanged.
pub(super) fn taskify(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len() + 64);
    let mut in_fence = false;
    for (ix, line) in markdown.split('\n').enumerate() {
        if ix > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        }
        match task_marker(line).filter(|_| !in_fence) {
            Some((at, checked)) => {
                let glyph = if checked { "☑" } else { "☐" };
                out.push_str(&line[..at - 1]); // "- "
                out.push_str(&format!("[{glyph}]({TASK_SCHEME}{ix}) "));
                out.push_str(&line[at + 3..]); // after "x] "
            }
            None => out.push_str(line),
        }
    }
    out
}

/// Byte ranges of the top-level blocks of Markdown `text`: the rows of the
/// page's list. Parsed with the options the page uses (GFM and math).
fn block_spans(text: &str) -> Vec<Range<usize>> {
    let mut options = markdown::ParseOptions::gfm();
    options.constructs.math_text = true;
    options.constructs.math_flow = true;
    let Ok(markdown::mdast::Node::Root(root)) = markdown::to_mdast(text, &options) else { return Vec::new() };
    let mut end = 0;
    root.children
        .iter()
        .map(|node| {
            let span = node.position().map_or(end..end, |p| p.start.offset..p.end.offset);
            end = span.end;
            span
        })
        .collect()
}

/// The 0-based line that byte `offset` of `text` is on.
fn line_of(text: &str, offset: usize) -> usize {
    memchr::memchr_iter(b'\n', &text.as_bytes()[..offset.min(text.len())]).count()
}

/// Words in `text`, for the toolbar.
pub(super) fn count_words(text: &str) -> usize {
    text.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count()
}

impl Viewer {
    /// The page's view state for `text`, created once and updated in place.
    pub(super) fn page_state(&mut self, text: &SharedString, cx: &mut Context<Self>) -> Entity<TextViewState> {
        match &self.page_state {
            Some((shown, state)) if shown == text => state.clone(),
            Some((_, state)) => {
                let state = state.clone();
                state.update(cx, |state, cx| state.set_text(text, cx));
                self.page_state = Some((text.clone(), state.clone()));
                state
            }
            None => {
                let state = cx.new(|cx| {
                    TextViewState::markdown(text, cx).selectable(true).selection_format(SelectionFormat::Plain).scrollable(true)
                });
                self.page_state = Some((text.clone(), state.clone()));
                state
            }
        }
    }

    /// Lines in the page and in the file match one to one, except that a
    /// note gets a blank line after the title it is given.
    fn note_title_shift(&self) -> Option<usize> {
        if !self.note || self.rich != Some(RichKind::Markdown) {
            return None;
        }
        let text = self.doc.text(0..self.doc.len().min(64 * 1024));
        let (title, line) = text.lines().enumerate().find(|(_, l)| !l.trim().is_empty())?;
        (!line.trim_start().starts_with('#')).then_some(title)
    }

    fn page_line_to_source(&self, page_line: usize) -> usize {
        match self.note_title_shift() {
            Some(title) if page_line > title + 1 => page_line - 1,
            Some(title) if page_line > title => title,
            _ => page_line,
        }
    }

    fn source_line_to_page(&self, line: usize) -> usize {
        match self.note_title_shift() {
            Some(title) if line > title => line + 1,
            _ => line,
        }
    }

    /// The page's top-level blocks (the rows of its list) as byte ranges of
    /// its text, parsed the way the page parses it. Cached per text.
    fn page_blocks(&self) -> Option<Rc<Vec<Range<usize>>>> {
        let (text, _) = self.page_state.as_ref()?;
        let mut cache = self.page_blocks.borrow_mut();
        if let Some((cached, blocks)) = cache.as_ref()
            && cached == text
        {
            return Some(blocks.clone());
        }
        let blocks = Rc::new(block_spans(text));
        *cache = Some((text.clone(), blocks.clone()));
        Some(blocks)
    }

    /// The page's list and blocks, once the page shows its current text.
    fn page_layout(&self, cx: &App) -> Option<(SharedString, ListState, Rc<Vec<Range<usize>>>)> {
        let (text, state) = self.page_state.as_ref()?;
        let state = state.read(cx);
        if state.rendered_text().source() != text.as_ref() {
            return None; // still parsing
        }
        let blocks = self.page_blocks()?;
        let list = state.list_state().clone();
        (!blocks.is_empty() && list.item_count() == blocks.len()).then(|| (text.clone(), list, blocks))
    }

    /// The source line at the top of the page, or `None` before it has laid out.
    pub(super) fn page_top_line(&self, cx: &App) -> Option<usize> {
        let (text, list, blocks) = self.page_layout(cx)?;
        let top = list.logical_scroll_top();
        let ix = top.item_ix.min(blocks.len() - 1);
        let span = &blocks[ix];
        let first = line_of(&text, span.start);
        let last = line_of(&text, span.end.saturating_sub(1).max(span.start));
        let mut line = first;
        // Part way down a long block (a list, a code block): estimate the line.
        if top.item_ix == ix && top.offset_in_item > px(0.) && last > first {
            if let Some(bounds) = list.bounds_for_item(ix).filter(|b| b.size.height > px(0.)) {
                let fraction = (top.offset_in_item / bounds.size.height).clamp(0., 1.);
                line = (first + ((last - first + 1) as f32 * fraction) as usize).min(last);
            }
        }
        Some(self.page_line_to_source(line))
    }

    /// The offset in the page's rendered text of the block at its top.
    pub(super) fn page_top_rendered_offset(&self, cx: &App) -> usize {
        let Some((_, list, blocks)) = self.page_layout(cx) else { return 0 };
        let Some((_, state)) = &self.page_state else { return 0 };
        let rendered = state.read(cx).rendered_text();
        // Blocks that render no text (a rule) have no range; use the next one.
        let ix = list.logical_scroll_top().item_ix;
        blocks[ix.min(blocks.len())..]
            .iter()
            .find_map(|span| rendered.range_for_source(span.clone()))
            .map_or(0, |range| range.start)
    }

    /// Scrolls the page so the text of source `line` is at its top. Returns
    /// false while the page isn't laid out yet: call again on a later frame.
    pub(super) fn reveal_in_page(&mut self, line: usize, cx: &mut Context<Self>) -> bool {
        let Some((text, list, blocks)) = self.page_layout(cx) else { return false };
        let page_line = self.source_line_to_page(line);
        let offset = text.split('\n').take(page_line).map(|l| l.len() + 1).sum::<usize>().min(text.len());
        // The block holding the line, or the next one (blank lines between blocks).
        let ix = blocks.partition_point(|b| b.end <= offset).min(blocks.len() - 1);
        let span = &blocks[ix];
        let first = line_of(&text, span.start);
        let last = line_of(&text, span.end.saturating_sub(1).max(span.start));
        if page_line <= first || last <= first {
            list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
            return true;
        }
        // Inside a long block: its height is known once it has been laid out.
        let laid_out = (list.logical_scroll_top().item_ix == ix)
            .then(|| list.bounds_for_item(ix))
            .flatten()
            .filter(|b| b.size.height > px(0.));
        match laid_out {
            Some(bounds) => {
                let fraction = (page_line - first) as f32 / (last - first + 1) as f32;
                list.scroll_to(ListOffset { item_ix: ix, offset_in_item: bounds.size.height * fraction });
                true
            }
            None => {
                list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
                false
            }
        }
    }

    /// After a double-click on the page: edit at the paragraph that was clicked.
    pub(super) fn edit_at_page_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((text, state)) = self.page_state.clone() else {
            self.request_edit(None, window, cx);
            return;
        };
        let at = state.read(cx).selected_source_range().map(|range| {
            let offset = range.start.min(text.len());
            let page_line = text[..offset].matches('\n').count();
            let line = self.page_line_to_source(page_line);
            // Same text in page and file (plain Markdown): keep the column too.
            let col = if self.rich == Some(RichKind::Markdown) && !self.note && !self.wrap {
                offset - text[..offset].rfind('\n').map_or(0, |p| p + 1)
            } else {
                0
            };
            Pos { line, col }
        });
        self.request_edit(at, window, cx);
    }

    /// A checklist box was clicked: tick or untick that line in the file.
    pub(super) fn toggle_task(&mut self, page_line: usize, cx: &mut Context<Self>) {
        if self.doc.lossy || self.doc.as_slice().is_none() || self.raw.is_some() {
            return;
        }
        let line = self.page_line_to_source(page_line);
        let range = self.doc.line_range(line);
        let text = self.doc.text(range.clone()).into_owned();
        let Some((at, checked)) = task_marker(&text) else { return };
        let mut all = self.doc.text(0..self.doc.len()).into_owned();
        all.replace_range(range.start + at..range.start + at + 1, if checked { " " } else { "x" });
        self.doc = Arc::new(Document::new(Bytes::Owned(all.into_bytes()), false));
        self.preview = self.build_preview();
        cx.emit(BoardEdited); // the workspace saves the file
        cx.notify();
    }

    /// `leaf-task:12` links from [`taskify`].
    pub(super) fn task_link(target: &str) -> Option<usize> {
        target.strip_prefix(TASK_SCHEME)?.parse().ok()
    }

    /// "1,204 words · 5 min", or the selection's count, for Markdown and text.
    pub(super) fn word_status(&self, cx: &App) -> Option<String> {
        if !matches!(self.rich, Some(RichKind::Markdown | RichKind::Prose)) || self.doc.len() > 4 * 1024 * 1024 {
            return None;
        }
        if let Some((_, state)) = &self.page_state {
            let selected = state.read(cx).selected_text();
            if !selected.trim().is_empty() {
                return Some(format!("{} words selected", count_words(&selected)));
            }
        }
        let key = Arc::as_ptr(&self.doc) as usize;
        let words = match self.word_cache.get() {
            Some((cached, words)) if cached == key => words,
            _ => {
                let words = count_words(&self.doc.text(0..self.doc.len()));
                self.word_cache.set(Some((key, words)));
                words
            }
        };
        let minutes = words.div_ceil(230).max(1);
        Some(format!("{words} words · {minutes} min read"))
    }
}

#[cfg(test)]
mod tests {
    use super::{block_spans, count_words, line_of, task_marker, taskify};

    #[test]
    fn checklist_boxes_become_links() {
        assert_eq!(task_marker("  - [x] done"), Some((5, true)));
        assert_eq!(task_marker("- [ ] todo"), Some((3, false)));
        assert_eq!(task_marker("- [link](x)"), None);
        let md = "# T\n- [ ] a\n```\n- [ ] code\n```\n  * [x] b";
        let out = taskify(md);
        assert_eq!(out.lines().count(), md.lines().count());
        assert!(out.contains("- [☐](leaf-task:1) a"));
        assert!(out.contains("- [ ] code"));
        assert!(out.contains("  * [☑](leaf-task:5) b"));
        assert_eq!(count_words("Hello, world — 42 times."), 4);
    }

    #[test]
    fn blocks_map_to_lines() {
        let md = "# Title\n\nPara one\nstill one\n\n- a\n- b\n\n```\ncode\n\nmore\n```\n";
        let blocks = block_spans(md);
        let lines: Vec<_> = blocks.iter().map(|b| (line_of(md, b.start), line_of(md, b.end - 1))).collect();
        assert_eq!(lines, [(0, 0), (2, 3), (5, 6), (8, 12)]);
    }
}
