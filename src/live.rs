//! Live Preview: the formatted document, edited where it stands.
//!
//! The preview renders the whole document. The paragraph, heading, list
//! item or table cell holding the caret is drawn by an editor of its own
//! ([`LiveEditor`]) in the place it renders in, formatted the same way, with
//! its Markdown marks showing only around the caret. Other blocks (code,
//! callouts, HTML) are edited as written. The document's own editor stays
//! the source of truth: each change is applied to it, so saving, undo,
//! recovery and the outline work as ever.

use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use gpui_kit::{
    AnyElement, App, Entity, EntityId, Global, Hsla, IntoElement, ParentElement as _, Pixels,
    SharedString, Styled as _, WeakEntity, Window,
    base::{TextViewState, text::editor_host::parse_markdown},
    component::{
        ActiveTheme as _,
        text::{
            MarkdownExtensions, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
            markdown_ast::Node,
        },
    },
    div, px,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    analysis::preview_parse_options,
    html_block::{PreviewEnv, nested_view},
    live_editor::Frame,
    live_editor::LiveEditor,
    live_inline::Mode,
    live_table,
};

fn blocks_in(root: &Node, source: &str) -> Vec<Range<usize>> {
    let Node::Root(root) = root else {
        return Vec::new();
    };
    root.children
        .iter()
        .filter_map(|node| {
            let position = node.position()?;
            let text = &source[position.start.offset..position.end.offset];
            let end = position.start.offset + text.trim_end_matches(['\n', '\r']).len();
            Some(position.start.offset..end)
        })
        .collect()
}

/// The top-level blocks of `source`, as byte ranges, without the line
/// break a list followed by a blank line ends in.
pub fn blocks(source: &str) -> Vec<Range<usize>> {
    let Ok(root) = markdown::to_mdast(source, &preview_parse_options()) else {
        return Vec::new();
    };
    blocks_in(&root, source)
}

fn lists_in(root: &Node, source: &str) -> Vec<Range<usize>> {
    let Node::Root(root) = root else {
        return Vec::new();
    };
    root.children
        .iter()
        .filter(|node| matches!(node, Node::List(_)))
        .filter_map(|node| {
            let position = node.position()?;
            let text = &source[position.start.offset..position.end.offset];
            let end = position.start.offset + text.trim_end_matches(['\n', '\r']).len();
            Some(position.start.offset..end)
        })
        .collect()
}

/// Top-level blocks and editable parts of `source`, computed from a single
/// markdown parse.
#[cfg(test)]
pub fn blocks_and_editables(source: &str) -> (Vec<Range<usize>>, Vec<Editable>) {
    let (blocks, _, editables) = blocks_lists_and_editables(source);
    (blocks, editables)
}

/// Top-level blocks, top-level list ranges, and editable parts of `source`,
/// extracted from an already-parsed markdown AST.
pub fn blocks_lists_and_editables_from_ast(
    root: &Node,
    source: &str,
) -> (Vec<Range<usize>>, Vec<Range<usize>>, Vec<Editable>) {
    let blocks = blocks_in(root, source);
    let lists = lists_in(root, source);
    let mut editables = Vec::new();
    collect(root, source, &mut editables, 0);
    (blocks, lists, editables)
}

/// Top-level blocks, top-level list ranges, and editable parts of `source`,
/// computed from a single markdown parse.
pub fn blocks_lists_and_editables(
    source: &str,
) -> (Vec<Range<usize>>, Vec<Range<usize>>, Vec<Editable>) {
    let Ok(root) = markdown::to_mdast(source, &preview_parse_options()) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    blocks_lists_and_editables_from_ast(&root, source)
}

/// Return the top-level list block containing `offset`, if any.
pub fn list_block_for(lists: &[Range<usize>], offset: usize) -> Option<Range<usize>> {
    lists
        .iter()
        .find(|range| range.start <= offset && offset <= range.end)
        .cloned()
}

fn is_object_editable(source: &str, editable: &Editable) -> bool {
    let Some(slice) = source.get(editable.range.clone()) else {
        return false;
    };
    match editable.target {
        Target::Paragraph => {
            crate::live_inline::analyze(slice, Mode::Prose).objects
                || crate::preview_ext::display_math_source(slice).is_some()
        }
        Target::Raw { code: true } => crate::preview_ext::display_math_source(slice).is_some(),
        _ => false,
    }
}

/// Clamp `head` so a cross-item list selection never crosses a table inside
/// `block`. Shared by both mouse drag and Shift+Arrow navigation.
pub fn clamp_list_selection_head(
    source: &str,
    block: &Range<usize>,
    editables: &[Editable],
    anchor: usize,
    head: usize,
) -> usize {
    let start = floor_boundary(source, block.start);
    let end = floor_boundary(source, block.end);
    let anchor = floor_boundary(source, anchor.clamp(start, end));
    let mut head = floor_boundary(source, head.clamp(start, end));
    if head == anchor {
        return head;
    }
    if head > anchor {
        let mut barrier: Option<usize> = None;
        for editable in editables {
            if let Target::Cell { table, .. } = &editable.target
                && table.start >= start
                && table.end <= end
                && table.start >= anchor
                && table.start < head
            {
                barrier = Some(barrier.map_or(table.start, |b| b.min(table.start)));
            }
        }
        if let Some(table_start) = barrier {
            head = editables
                .iter()
                .rev()
                .find(|e| {
                    e.range.start >= start
                        && e.range.end <= table_start
                        && !matches!(e.target, Target::Cell { .. })
                })
                .map_or(table_start, |e| e.range.end.max(anchor));
        }
    } else {
        let mut barrier: Option<usize> = None;
        for editable in editables {
            if let Target::Cell { table, .. } = &editable.target
                && table.start >= start
                && table.end <= end
                && table.end <= anchor
                && table.end > head
            {
                barrier = Some(barrier.map_or(table.end, |b| b.max(table.end)));
            }
        }
        if let Some(table_end) = barrier {
            head = editables
                .iter()
                .find(|e| {
                    e.range.start >= table_end
                        && e.range.end <= end
                        && !matches!(e.target, Target::Cell { .. })
                })
                .map_or(table_end, |e| e.range.start.min(anchor));
        }
    }
    floor_boundary(source, head.clamp(start, end))
}

fn next_grapheme_end(text: &str, offset: usize) -> usize {
    let offset = floor_boundary(text, offset);
    text[offset..]
        .graphemes(true)
        .next()
        .map_or(offset, |g| offset + g.len())
}

fn prev_grapheme_start(text: &str, offset: usize) -> usize {
    let offset = floor_boundary(text, offset);
    text[..offset]
        .graphemes(true)
        .next_back()
        .map_or(offset, |g| offset - g.len())
}

/// Step `offset` one grapheme cluster left/right within `block`, jumping
/// directly between adjacent editable items so Shift+Left/Right doesn't stall
/// on list markers, treating object segments atomically, and stopping at tables.
pub fn step_in_list(
    source: &str,
    block: &Range<usize>,
    editables: &[Editable],
    offset: usize,
    forward: bool,
) -> usize {
    let start = floor_boundary(source, block.start);
    let end = floor_boundary(source, block.end);
    let offset = floor_boundary(source, offset.clamp(start, end));
    let in_block = editables
        .iter()
        .filter(|editable| start <= editable.range.start && editable.range.end <= end);
    if forward {
        if let Some(current) = editables.iter().find(|editable| {
            start <= editable.range.start
                && editable.range.end <= end
                && editable.range.start <= offset
                && offset < editable.range.end
        }) {
            if matches!(current.target, Target::Cell { .. }) {
                return offset;
            }
            if is_object_editable(source, current) {
                return current.range.end.min(end);
            }
            return next_grapheme_end(source, offset)
                .min(current.range.end)
                .min(end);
        }
        if let Some(next_item) = in_block
            .filter(|editable| editable.range.start > offset)
            .next()
        {
            if matches!(next_item.target, Target::Cell { .. }) {
                return offset;
            }
            if is_object_editable(source, next_item) {
                return next_item.range.end.min(end);
            }
            return next_item.range.start;
        }
        offset
    } else {
        if let Some(current) = editables.iter().find(|editable| {
            start <= editable.range.start
                && editable.range.end <= end
                && editable.range.start < offset
                && offset <= editable.range.end
        }) {
            if matches!(current.target, Target::Cell { .. }) {
                return offset;
            }
            if is_object_editable(source, current) {
                return current.range.start.max(start);
            }
            return prev_grapheme_start(source, offset)
                .max(current.range.start)
                .max(start);
        }
        if let Some(prev_item) = in_block.rev().find(|editable| editable.range.end < offset) {
            if matches!(prev_item.target, Target::Cell { .. }) {
                return offset;
            }
            if is_object_editable(source, prev_item) {
                return prev_item.range.start.max(start);
            }
            return prev_item.range.end;
        }
        offset
    }
}

/// Neighbor editable strictly inside the same top-level list `block` (stopping
/// at tables).
pub fn neighbor_in_list(
    editables: &[Editable],
    block: &Range<usize>,
    current: &Editable,
    direction: Direction,
) -> Option<Editable> {
    if matches!(current.target, Target::Cell { .. }) {
        return None;
    }
    let next = neighbor_in(editables, current, direction)?;
    if matches!(next.target, Target::Cell { .. }) {
        return None;
    }
    (block.start <= next.range.start && next.range.end <= block.end).then_some(next)
}

/// Which of the top-level blocks `old` (of `old_source`) an edit replaced,
/// and how many of the blocks `new` (of `new_source`) took their place:
/// those before and after it are the same text in the same place.
pub fn changed_blocks(
    old_source: &str,
    old: &[Range<usize>],
    new_source: &str,
    new: &[Range<usize>],
) -> (Range<usize>, usize) {
    fn text<'a>(source: &'a str, range: &Range<usize>) -> &'a str {
        source.get(range.clone()).unwrap_or_default()
    }
    let before = old
        .iter()
        .zip(new)
        .take_while(|(a, b)| a == b && text(old_source, a) == text(new_source, b))
        .count();
    let shift = new_source.len() as isize - old_source.len() as isize;
    let after = old[before..]
        .iter()
        .rev()
        .zip(new[before..].iter().rev())
        .take_while(|(a, b)| {
            a.start as isize + shift == b.start as isize
                && text(old_source, a) == text(new_source, b)
        })
        .count();
    (before..old.len() - after, new.len() - before - after)
}

// -------------------------------------------------------------------------
// What can be edited

/// What the editor stands in for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A paragraph, at the top level or in a list item or quote.
    Paragraph,
    Heading(u8),
    /// A table cell: the table, and the cell's row (the header is 0) and
    /// column.
    Cell {
        table: Range<usize>,
        row: usize,
        col: usize,
    },
    /// A block edited as written: code, a callout, HTML, math.
    Raw {
        code: bool,
    },
    /// A place with nothing in it yet inside `block`, a list (an empty
    /// item) or a quote (an empty line).
    Empty {
        block: Range<usize>,
    },
    /// A blank line, after (or, at the top, before) `block`.
    Blank {
        block: Range<usize>,
        after: bool,
    },
}

/// A part of the document the editor can stand in for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editable {
    /// The source it edits.
    pub range: Range<usize>,
    pub target: Target,
    /// What its continuation lines start with: a list item's indentation,
    /// a quote's `> `.
    pub line_prefix: String,
}

impl Editable {
    pub fn mode(&self) -> Mode {
        match &self.target {
            Target::Heading(level) => Mode::Heading(*level),
            Target::Raw { code } => Mode::Raw { code: *code },
            _ => Mode::Prose,
        }
    }

    /// Whether `other` is the same thing, as text is typed into this one.
    pub fn same_place(&self, other: &Editable) -> bool {
        self.range.start == other.range.start
            && match (&self.target, &other.target) {
                (Target::Cell { row, col, .. }, Target::Cell { row: r, col: c, .. }) => {
                    row == r && col == c
                }
                (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
            }
    }
}

fn span(node: &Node) -> Option<Range<usize>> {
    let position = node.position()?;
    Some(position.start.offset..position.end.offset)
}

fn line_start(source: &str, offset: usize) -> usize {
    source[..offset].rfind('\n').map_or(0, |ix| ix + 1)
}

fn line_end(source: &str, offset: usize) -> usize {
    source[offset..]
        .find('\n')
        .map_or(source.len(), |ix| offset + ix)
}

/// `range` taken on to the end of its last line when only spaces follow,
/// so a space typed at the end of a paragraph stays in it.
fn to_line_end(source: &str, range: Range<usize>) -> Range<usize> {
    let end = line_end(source, range.end);
    if source[range.end..end].trim().is_empty() {
        range.start..end
    } else {
        range
    }
}

/// What lines continuing the text at `start` begin with: the line's `>`
/// marks, and spaces for the rest (a list marker's width).
pub(crate) fn line_prefix(source: &str, start: usize) -> String {
    source[line_start(source, start)..start]
        .chars()
        .map(|ch| if ch == '>' { '>' } else { ' ' })
        .collect()
}

/// Whether a quote is a GitHub alert, drawn by its own plugin.
fn is_alert(source: &str, range: &Range<usize>) -> bool {
    let first = &source[range.start..line_end(source, range.start)];
    first.trim_start_matches(['>', ' ']).starts_with("[!")
}

/// The parts of `source` the editor can stand in for, in order.
#[cfg(test)]
pub fn editables(source: &str) -> Vec<Editable> {
    let mut out = Vec::new();
    if let Ok(root) = markdown::to_mdast(source, &preview_parse_options()) {
        collect(&root, source, &mut out, 0);
    }
    out
}

fn collect(node: &Node, source: &str, out: &mut Vec<Editable>, depth: usize) {
    if depth >= crate::analysis::MAX_AST_DEPTH {
        return;
    }
    let Some(range) = span(node) else {
        if let Node::Root(root) = node {
            for child in &root.children {
                collect(child, source, out, depth + 1);
            }
        }
        return;
    };
    match node {
        Node::Root(root) => {
            for child in &root.children {
                collect(child, source, out, depth + 1);
            }
        }
        Node::Paragraph(_) => out.push(Editable {
            range: to_line_end(source, range.clone()),
            target: Target::Paragraph,
            line_prefix: line_prefix(source, range.start),
        }),
        Node::Heading(heading) => out.push(Editable {
            range: to_line_end(source, range),
            target: Target::Heading(heading.depth),
            line_prefix: String::new(),
        }),
        Node::List(list) => {
            for item in &list.children {
                match item {
                    Node::ListItem(item_node) if item_node.children.is_empty() => {
                        if let Some(item_range) = span(item) {
                            let at = empty_item_text(source, &item_range);
                            out.push(Editable {
                                range: at..at,
                                target: Target::Empty {
                                    block: range.clone(),
                                },
                                line_prefix: line_prefix(source, at),
                            });
                        }
                    }
                    Node::ListItem(item_node) => {
                        // A task box with nothing after it yet reads as
                        // text; it's an empty task item, the text to come
                        // after the box.
                        if let [paragraph @ Node::Paragraph(_)] = item_node.children.as_slice()
                            && let Some(text) = span(paragraph)
                            && matches!(source[text.clone()].trim(), "[ ]" | "[x]" | "[X]")
                        {
                            let at = line_end(source, text.start);
                            out.push(Editable {
                                range: at..at,
                                target: Target::Empty {
                                    block: range.clone(),
                                },
                                line_prefix: line_prefix(source, text.start),
                            });
                            continue;
                        }
                        for child in &item_node.children {
                            collect(child, source, out, depth + 1);
                        }
                    }
                    _ => {}
                }
            }
        }
        Node::Blockquote(quote) if !is_alert(source, &range) => {
            for child in &quote.children {
                collect(child, source, out, depth + 1);
            }
        }
        Node::Table(table) => {
            for (row_ix, row) in table.children.iter().enumerate() {
                let Some(cells) = row.children() else {
                    continue;
                };
                for (col, cell) in cells.iter().enumerate() {
                    out.push(Editable {
                        range: cell_range(source, cell),
                        target: Target::Cell {
                            table: range.clone(),
                            row: row_ix,
                            col,
                        },
                        line_prefix: String::new(),
                    });
                }
            }
        }
        _ => out.push(Editable {
            range: range.clone(),
            target: Target::Raw {
                code: matches!(
                    node,
                    Node::Code(_) | Node::Math(_) | Node::Yaml(_) | Node::Toml(_)
                ),
            },
            line_prefix: line_prefix(source, range.start),
        }),
    }
}

/// Where an empty list item's text goes: after its marker, the space after
/// it and any task box.
fn empty_item_text(source: &str, item: &Range<usize>) -> usize {
    let end = line_end(source, item.start);
    let text = &source[item.start..end];
    let bytes = text.as_bytes();
    let mut ix = match bytes.first() {
        Some(b'-' | b'*' | b'+') => 1,
        _ => {
            let digits = bytes
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            digits + usize::from(matches!(bytes.get(digits), Some(b'.' | b')')))
        }
    };
    if matches!(bytes.get(ix), Some(b' ' | b'\t')) {
        ix += 1;
    }
    for task in ["[ ] ", "[x] ", "[X] "] {
        if text[ix..].starts_with(task) {
            ix += task.len();
        }
    }
    item.start + ix.min(text.len())
}

/// The text of a table cell: between its pipes, less the space padding
/// them. An empty cell's place is just inside its first pipe and space.
pub fn cell_range(source: &str, cell: &Node) -> Range<usize> {
    let Some(range) = span(cell) else {
        return 0..0;
    };
    if let Some(children) = cell.children()
        && let (Some(first), Some(last)) = (
            children.first().and_then(span),
            children.last().and_then(span),
        )
    {
        return first.start..last.end;
    }
    let text = &source[range.clone()];
    let start = range.start + usize::from(text.starts_with('|'));
    let inner_end = range.end - usize::from(text.len() > 1 && text.ends_with('|'));
    let at = (start + 1).min(inner_end.max(start));
    at..at
}

/// The part of `source` to edit for a caret at `offset`.
#[cfg(test)]
pub fn editable_at(source: &str, offset: usize) -> Editable {
    let (blocks, all) = blocks_and_editables(source);
    editable_at_in(source, &blocks, &all, offset)
}

/// The part of `source` to edit for a caret at `offset`, using precomputed
/// `blocks` and `all` editables.
pub fn editable_at_in(
    source: &str,
    blocks: &[Range<usize>],
    all: &[Editable],
    offset: usize,
) -> Editable {
    let offset = offset.min(source.len());
    if let Some(editable) = all
        .iter()
        .find(|editable| editable.range.start <= offset && offset <= editable.range.end)
    {
        return editable.clone();
    }
    if let Some(block) = blocks
        .iter()
        .find(|block| block.start <= offset && offset <= block.end)
    {
        // An empty line in a quote: a paragraph to come.
        let line = line_start(source, offset)..line_end(source, offset);
        if source[block.clone()].starts_with('>')
            && !is_alert(source, block)
            && source[line.clone()]
                .trim_matches(['>', ' ', '\t'])
                .is_empty()
        {
            return Editable {
                range: line.end..line.end,
                target: Target::Empty {
                    block: block.clone(),
                },
                line_prefix: line_prefix(source, line.end),
            };
        }
        // Among a block's marks (a list marker, a table's pipes, a quote's
        // `>`): the nearest part of it.
        let distance = |range: &Range<usize>| {
            if offset < range.start {
                range.start - offset
            } else {
                offset.saturating_sub(range.end)
            }
        };
        if let Some(editable) = all
            .iter()
            .filter(|editable| {
                block.start <= editable.range.start && editable.range.end <= block.end
            })
            .min_by_key(|editable| distance(&editable.range))
        {
            return editable.clone();
        }
    }
    // A blank line, between blocks or around them.
    let line = line_start(source, offset)..line_end(source, offset);
    let before = blocks.iter().rev().find(|block| block.end <= line.start);
    let after = blocks.iter().find(|block| block.start >= line.end);
    let (range, target) = match (before, after) {
        (Some(block), _) => (
            line,
            Target::Blank {
                block: block.clone(),
                after: true,
            },
        ),
        (None, Some(block)) => (
            line,
            Target::Blank {
                block: block.clone(),
                after: false,
            },
        ),
        // Nothing written yet.
        (None, None) => (
            0..source.len(),
            Target::Blank {
                block: 0..0,
                after: true,
            },
        ),
    };
    Editable {
        range,
        target,
        line_prefix: String::new(),
    }
}

/// What the editor draws around `editable`'s text.
pub fn frame_for(source: &str, editable: &Editable) -> Frame {
    match &editable.target {
        Target::Heading(level) => Frame::Heading {
            level: *level,
            before: neighbors(source, editable.range.start).0,
        },
        Target::Raw { code: true }
            if source
                .get(editable.range.clone())
                .is_some_and(|raw| crate::preview_ext::display_math_source(raw).is_some()) =>
        {
            Frame::Math
        }
        Target::Raw { code: true } => Frame::Code,
        Target::Cell { .. } => {
            live_table::model_at(source, editable).map_or(Frame::Text, Frame::Table)
        }
        _ => Frame::Text,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// The part to edit next, moving from `current` by an arrow key past its
/// edge.
#[cfg(test)]
pub fn neighbor(source: &str, current: &Editable, direction: Direction) -> Option<Editable> {
    let all = editables(source);
    neighbor_in(&all, current, direction)
}

/// The part to edit next, moving from `current` by an arrow key past its
/// edge, using precomputed `all` editables.
pub fn neighbor_in(all: &[Editable], current: &Editable, direction: Direction) -> Option<Editable> {
    if let Target::Cell { table, row, col } = &current.target
        && matches!(direction, Direction::Up | Direction::Down)
    {
        // Up and down a table's column, then out of the table.
        let row = match direction {
            Direction::Up => row.checked_sub(1),
            _ => Some(row + 1),
        };
        let in_column = row.and_then(|row| {
            all.iter().find(|editable| {
                matches!(&editable.target, Target::Cell { table: other, row: r, col: c }
                    if other.start == table.start && *r == row && c == col)
            })
        });
        if let Some(editable) = in_column {
            return Some(editable.clone());
        }
        return match direction {
            Direction::Up => all
                .iter()
                .rev()
                .find(|editable| editable.range.end <= table.start)
                .cloned(),
            _ => all
                .iter()
                .find(|editable| editable.range.start >= table.end)
                .cloned(),
        };
    }
    match direction {
        Direction::Up | Direction::Left => all
            .iter()
            .rev()
            .find(|editable| {
                editable.range.end <= current.range.start && editable.range != current.range
            })
            .cloned(),
        Direction::Down | Direction::Right => all
            .iter()
            .find(|editable| {
                editable.range.start >= current.range.end && editable.range != current.range
            })
            .cloned(),
    }
}

/// The smallest replacement turning `old` into `new`: the range of `old`
/// to replace, and what replaces it.
pub fn diff<'a>(old: &str, new: &'a str) -> (Range<usize>, &'a str) {
    let prefix = old
        .char_indices()
        .zip(new.chars())
        .find(|((_, a), b)| a != b)
        .map_or(old.len().min(new.len()), |((ix, _), _)| ix);
    let prefix = floor_boundary(new, floor_boundary(old, prefix));
    let max_suffix = (old.len() - prefix).min(new.len() - prefix);
    let mut suffix = 0;
    for (a, b) in old.bytes().rev().zip(new.bytes().rev()).take(max_suffix) {
        if a != b {
            break;
        }
        suffix += 1;
    }
    // Back off to a character boundary in both.
    while suffix > 0
        && (!old.is_char_boundary(old.len() - suffix) || !new.is_char_boundary(new.len() - suffix))
    {
        suffix -= 1;
    }
    (prefix..old.len() - suffix, &new[prefix..new.len() - suffix])
}

fn floor_boundary(text: &str, mut ix: usize) -> usize {
    ix = ix.min(text.len());
    while !text.is_char_boundary(ix) {
        ix -= 1;
    }
    ix
}

/// A byte range of `text` in UTF-16 code units, as platform text input
/// counts.
pub fn utf16_range(text: &str, range: &Range<usize>) -> Range<usize> {
    let start = text[..range.start].encode_utf16().count();
    start..start + text[range.clone()].encode_utf16().count()
}

// -------------------------------------------------------------------------
// The preview plugin

/// What the preview needs to know of a Live Preview session: the part of
/// the document being edited.
#[derive(Default)]
pub struct LiveState {
    editable: Mutex<Option<Editable>>,
    /// The top-level block holding it, whose other paragraphs are drawn
    /// so clicks on them can be placed.
    focus: Mutex<Option<Range<usize>>>,
    /// Bumped each time a target opens so stale probes still on screen
    /// before a reparse finishes cannot overwrite the new target's click map.
    generation: AtomicU64,
    /// Cross-item selection range (source UTF-8 bytes) inside the active list,
    /// read at render time so drag/Shift+Arrow updates never reparse markdown.
    list_selection: Mutex<Option<Range<usize>>>,
}

impl LiveState {
    pub fn set(&self, editable: Option<Editable>) {
        *self.editable.lock().expect("live state poisoned") = editable;
    }

    pub fn set_focus(&self, focus: Option<Range<usize>>) {
        *self.focus.lock().expect("live state poisoned") = focus;
    }

    pub fn focus(&self) -> Option<Range<usize>> {
        self.focus.lock().expect("live state poisoned").clone()
    }

    pub fn get(&self) -> Option<Editable> {
        self.editable.lock().expect("live state poisoned").clone()
    }

    pub fn set_list_selection(&self, selection: Option<Range<usize>>) {
        *self.list_selection.lock().expect("live state poisoned") = selection;
    }

    pub fn list_selection(&self) -> Option<Range<usize>> {
        self.list_selection
            .lock()
            .expect("live state poisoned")
            .clone()
    }

    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

/// The editors of the previews showing Live Preview, by preview. Plugins
/// render on the main thread, where the editor entity lives.
#[derive(Default)]
pub struct LiveEditors(HashMap<EntityId, WeakEntity<LiveEditor>>);

impl Global for LiveEditors {}

pub fn register_editor(preview: EntityId, editor: &Entity<LiveEditor>, cx: &mut App) {
    let editors = &mut cx.default_global::<LiveEditors>().0;
    // Forget the editors of documents since closed.
    editors.retain(|_, editor| editor.upgrade().is_some());
    editors.insert(preview, editor.downgrade());
}

fn editor_for(preview: &WeakEntity<TextViewState>, cx: &App) -> Option<Entity<LiveEditor>> {
    let preview = preview.upgrade()?;
    cx.try_global::<LiveEditors>()?
        .0
        .get(&preview.entity_id())?
        .upgrade()
}

/// The block before or after a heading, which sets the space around it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Neighbor {
    None,
    Heading(u8),
    Rule,
    Other,
}

/// What the plugin keeps on a node it draws.
#[derive(Debug, Clone)]
enum Part {
    /// The editor, standing in for the block: a paragraph, a heading (of
    /// this level, between blocks of these kinds), a table or a block as
    /// written. `start` is where what the editor edits starts.
    Editor {
        start: usize,
        heading: Option<(u8, Neighbor, Neighbor)>,
    },
    /// Another paragraph of the list or quote being edited, starting at
    /// `start`, drawn the same way so a click on it can be placed.
    Companion { start: usize, generation: u64 },
    /// Another paragraph (or display-math block) of the list or quote being
    /// edited that holds objects (inline math, images, HTML): kept rendered
    /// with the preview plugins while its bounds remain clickable.
    ObjectCompanion {
        start: usize,
        end: usize,
        markdown: SharedString,
        generation: u64,
    },
    /// A block drawn by a view of its own with an empty paragraph the editor
    /// stands in for: an empty list item, or a blank line after the block.
    Nested { markdown: SharedString, key: usize },
}

/// Leaf keys of companion paragraphs start here, past the editor's own.
const COMPANION_LEAF: u64 = 1 << 40;

/// A paragraph holding only this is where the editor goes in a nested view.
pub const PLACEHOLDER: &str = "\u{200B}";

pub struct LiveBlockPlugin {
    state: Arc<LiveState>,
    preview: WeakEntity<TextViewState>,
    /// The extensions a nested view renders with.
    nested: Weak<OnceLock<MarkdownExtensions>>,
    env: Arc<PreviewEnv>,
}

impl LiveBlockPlugin {
    pub fn new(
        state: Arc<LiveState>,
        preview: WeakEntity<TextViewState>,
        nested: Weak<OnceLock<MarkdownExtensions>>,
        env: Arc<PreviewEnv>,
    ) -> Self {
        Self {
            state,
            preview,
            nested,
            env,
        }
    }
}

fn neighbor_kind(node: Option<&Node>) -> Neighbor {
    match node {
        None => Neighbor::None,
        Some(Node::Heading(heading)) => Neighbor::Heading(heading.depth),
        Some(Node::ThematicBreak(_)) => Neighbor::Rule,
        Some(_) => Neighbor::Other,
    }
}

/// The blocks before and after the top-level block at `start`.
pub fn neighbors(source: &str, start: usize) -> (Neighbor, Neighbor) {
    let Ok(Node::Root(root)) = markdown::to_mdast(source, &preview_parse_options()) else {
        return (Neighbor::None, Neighbor::None);
    };
    let Some(ix) = root
        .children
        .iter()
        .position(|node| span(node).is_some_and(|range| range.start == start))
    else {
        return (Neighbor::Other, Neighbor::Other);
    };
    (
        neighbor_kind(ix.checked_sub(1).and_then(|ix| root.children.get(ix))),
        neighbor_kind(root.children.get(ix + 1)),
    )
}

/// `markdown` with `text` put in at `at` (rebased to `base`), and the
/// lines dedented by the first's indentation, so a nested list reads as a
/// list on its own.
fn with_placeholder(source: &str, block: &Range<usize>, at: usize) -> String {
    let indent = block.start - line_start(source, block.start);
    let mut text = String::new();
    text.push_str(&source[block.start..at]);
    // A marker typed without its space yet (`-`) needs one to be a marker.
    if !text.ends_with([' ', '\t', '\n']) {
        text.push(' ');
    }
    text.push_str(PLACEHOLDER);
    text.push_str(&source[at..block.end]);
    let pad = " ".repeat(indent);
    text.lines()
        .map(|line| line.strip_prefix(pad.as_str()).unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

impl MarkdownPlugin for LiveBlockPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "live-block"
    }

    fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let editable = self.state.get()?;
        let position = node.position()?;
        let range = cx.offset() + position.start.offset..cx.offset() + position.end.offset;
        let source = cx.source();
        let local = |range: &Range<usize>| -> Option<Range<usize>> {
            Some(range.start.checked_sub(cx.offset())?..range.end.checked_sub(cx.offset())?)
        };
        let overlaps = range.start <= editable.range.end && range.end >= editable.range.start;
        let container = matches!(node, Node::Root(_) | Node::List(_) | Node::ListItem(_));
        let start = editable.range.start;
        let part = match (&editable.target, node) {
            (Target::Paragraph, Node::Paragraph(_)) if overlaps => Part::Editor {
                start,
                heading: None,
            },
            (Target::Heading(level), Node::Heading(_)) if overlaps => {
                let (before, after) = neighbors(source, range.start - cx.offset());
                Part::Editor {
                    start,
                    heading: Some((*level, before, after)),
                }
            }
            (Target::Raw { .. }, _) if range.start == editable.range.start && !container => {
                Part::Editor {
                    start,
                    heading: None,
                }
            }
            (Target::Cell { table, .. }, Node::Table(_)) if range.start == table.start => {
                Part::Editor {
                    start,
                    heading: None,
                }
            }
            (Target::Empty { block: list }, Node::List(_) | Node::Blockquote(_))
                if range.start == list.start =>
            {
                let block = local(&range)?;
                let at = editable.range.start.checked_sub(cx.offset())?;
                Part::Nested {
                    markdown: with_placeholder(source, &block, at).into(),
                    key: range.start,
                }
            }
            (Target::Blank { block, after }, _)
                if range.start == block.start && !matches!(node, Node::Root(_)) =>
            {
                let block = local(&range)?;
                let text = source.get(block.clone())?.trim_end();
                let markdown = if *after {
                    format!("{text}\n\n{PLACEHOLDER}")
                } else {
                    format!("{PLACEHOLDER}\n\n{text}")
                };
                Part::Nested {
                    markdown: markdown.into(),
                    key: range.start,
                }
            }
            (_, Node::Paragraph(_))
                if !overlaps
                    && self.state.focus().is_some_and(|focus| {
                        focus.start <= range.start && range.end <= focus.end
                    }) =>
            {
                let generation = self.state.generation();
                let node_source = cx.node_source(node).unwrap_or_default();
                let is_object = crate::live_inline::analyze(node_source, Mode::Prose).objects
                    || crate::preview_ext::display_math_source(node_source).is_some();
                if is_object {
                    let prefix = line_prefix(source, position.start.offset);
                    let in_quote = prefix.contains('>');
                    let indent = position.start.column.saturating_sub(1);
                    Part::ObjectCompanion {
                        start: range.start,
                        end: range.end,
                        markdown: clean_companion_markdown(node_source, indent, in_quote).into(),
                        generation,
                    }
                } else {
                    Part::Companion {
                        start: range.start,
                        generation,
                    }
                }
            }
            (_, Node::Math(_))
                if !overlaps
                    && self.state.focus().is_some_and(|focus| {
                        focus.start <= range.start && range.end <= focus.end
                    }) =>
            {
                let generation = self.state.generation();
                let node_source = cx.node_source(node).unwrap_or_default();
                let prefix = line_prefix(source, position.start.offset);
                let in_quote = prefix.contains('>');
                let indent = position.start.column.saturating_sub(1);
                Part::ObjectCompanion {
                    start: range.start,
                    end: range.end,
                    markdown: clean_companion_markdown(node_source, indent, in_quote).into(),
                    generation,
                }
            }
            _ => return None,
        };
        let text = cx.node_source(node).unwrap_or_default().to_string();
        Some(
            MarkdownNode::new("live-block", part)
                .text(text.trim().to_string())
                .markdown(text),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (Some(part), Some(editor)) = (node.data::<Part>(), editor_for(&self.preview, cx))
        else {
            return div().into_any_element();
        };
        match part {
            Part::Editor { start, heading } => {
                // Until the preview has parsed the document with the editor
                // where it now is, a block it still stands in for here is
                // drawn as the preview draws it, so nothing changes shape.
                let content = if editor.read(cx).origin() == *start {
                    editor.into_any_element()
                } else {
                    let before = heading.map_or(Neighbor::None, |(_, before, _)| before);
                    self.as_preview(node.as_markdown(), before, window, cx)
                };
                match heading {
                    Some((level, _, after)) => {
                        spaced_heading(content, *level, *after, window).into_any_element()
                    }
                    None => div().w_full().child(content).into_any_element(),
                }
            }
            Part::Companion { start, generation } => {
                let source = node.as_markdown();
                let analysis = crate::live_inline::analyze(source, Mode::Prose);
                let display = crate::live_inline::Display::new(source, &analysis, None);
                let key = COMPANION_LEAF + *start as u64;
                let theme = cx.theme();
                let highlight = theme.warning.opacity(0.3);
                let selection_color = theme.selection;
                let colors = crate::live_editor::math_colors(cx);
                let paragraph = crate::live_editor::paragraph(&display, key, highlight, colors);
                let source_len = source.len();
                let mut decorations: HashMap<u64, Vec<(Range<usize>, Hsla)>> = HashMap::new();
                if let Some(sel) = self.state.list_selection() {
                    let end = *start + source_len;
                    let lo = sel.start.max(*start);
                    let hi = sel.end.min(end);
                    if lo < hi {
                        let local_lo = floor_boundary(source, lo - *start);
                        let local_hi = floor_boundary(source, hi - *start);
                        let disp_lo = display.to_display(local_lo);
                        let disp_hi = display.to_display(local_hi);
                        if disp_lo < disp_hi {
                            decorations.insert(key, vec![(disp_lo..disp_hi, selection_color)]);
                        }
                    }
                }
                let nested = self.nested.upgrade().and_then(|lock| lock.get().cloned());
                let render = crate::live_editor::render_context_with(window, cx, nested.as_ref());
                let block = gpui_kit::base::text::editor_host::BlockNode::Paragraph(paragraph);
                let element =
                    crate::live_editor::render_after(&block, Neighbor::None, &render, window, cx);
                let (start, generation) = (*start, *generation);
                let editor = editor.downgrade();
                div()
                    .w_full()
                    .child(
                        crate::live_editor::LeafProbe::new(element, move |mut leaves, cx| {
                            if let Some(geometry) = leaves.remove(&key) {
                                _ = editor.update(cx, |editor, _| {
                                    editor.companion_drawn(
                                        generation,
                                        start,
                                        start + source_len,
                                        geometry,
                                        display,
                                    )
                                });
                            }
                        })
                        .with_decorations(decorations),
                    )
                    .into_any_element()
            }
            Part::ObjectCompanion {
                start,
                end,
                markdown,
                generation,
            } => {
                let Some(extensions) = self.nested.upgrade().and_then(|lock| lock.get().cloned())
                else {
                    return div().into_any_element();
                };
                let selected = self
                    .state
                    .list_selection()
                    .is_some_and(|sel| sel.start < *end && *start < sel.end);
                let selection_bg = selected.then(|| cx.theme().selection);
                let mut wrapper = div().w_full().rounded(px(2.));
                if let Some(bg) = selection_bg {
                    wrapper = wrapper.bg(bg);
                }
                let content = wrapper
                    .child(
                        nested_view(
                            ("live-object", *start),
                            markdown.clone(),
                            extensions,
                            &self.env,
                        )
                        .selectable(false),
                    )
                    .into_any_element();
                let (start, end, generation) = (*start, *end, *generation);
                let editor = editor.downgrade();
                crate::live_editor::BoundsProbe::new(content, move |bounds, cx| {
                    _ = editor.update(cx, |editor, _| {
                        editor.object_companion_drawn(generation, start, end, bounds);
                    });
                })
                .into_any_element()
            }
            Part::Nested { markdown, key } => {
                let Some(extensions) = self.nested.upgrade().and_then(|lock| lock.get().cloned())
                else {
                    return div().into_any_element();
                };
                nested_view(
                    ("live-nested", *key),
                    markdown.clone(),
                    extensions,
                    &self.env,
                )
                .selectable(false)
                .into_any_element()
            }
        }
    }
}

/// Strip blockquote markers or list continuation indentation from lines after
/// the first so a sibling node extracted from a list or quote parses cleanly
/// in a nested preview view.
pub(crate) fn clean_companion_markdown(source: &str, indent: usize, in_quote: bool) -> String {
    let mut out = String::with_capacity(source.len());
    for (ix, line) in source.split_inclusive('\n').enumerate() {
        if ix == 0 {
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        if in_quote {
            while let Some(after) = rest.trim_start_matches([' ', '\t']).strip_prefix('>') {
                rest = after.strip_prefix(' ').unwrap_or(after);
            }
        } else {
            let mut stripped = 0usize;
            for (byte_ix, ch) in rest.char_indices() {
                if ch == ' ' && stripped < indent {
                    stripped += 1;
                } else {
                    rest = &rest[byte_ix..];
                    break;
                }
                if stripped == indent {
                    rest = &rest[byte_ix + ch.len_utf8()..];
                    break;
                }
            }
        }
        out.push_str(rest);
    }
    out
}

/// A heading's size, line height and the gap above it, relative to the
/// text, as GPUI Kit sets them.
fn heading_metrics(level: u8) -> (f32, f32, f32) {
    match level {
        1 => (1.8, 1.25, 1.1),
        2 => (4. / 3., 1.35, 1.6),
        3 => (17. / 15., 1.35, 1.4),
        4 => (1., 1.35, 1.4),
        5 => (14. / 15., 1.35, 1.4),
        _ => (13. / 15., 1.35, 1.4),
    }
}

/// A heading drawn here (it gives itself the space above it), spaced
/// below as GPUI Kit spaces a heading. The preview takes it for a block of
/// another kind, so the space it leaves after it is taken back.
fn spaced_heading(
    content: AnyElement,
    level: u8,
    after: Neighbor,
    window: &Window,
) -> impl IntoElement {
    let body = window.text_style().font_size.to_pixels(window.rem_size());
    // GPUI Kit's paragraph gap.
    let gap = window.rem_size() * 0.75;
    let rule = body * 1.6;
    let (scale, _, _) = heading_metrics(level);
    let size = body * scale;
    let last = after == Neighbor::None;
    let bottom = if last { px(0.) } else { size * 0.35 };
    let given: Pixels = if last { px(0.) } else { gap };
    // What the block after adds above itself, following a heading rather
    // than another block.
    let extra = match after {
        Neighbor::Heading(next) => {
            let (scale, _, section) = heading_metrics(next);
            let next_size = body * scale;
            (next_size * section - gap).max(px(0.)) - next_size * 0.25
        }
        Neighbor::Rule => (rule - gap).max(px(0.)) - (rule - size * 0.35).max(px(0.)),
        _ => px(0.),
    };
    div().w_full().mb(bottom - given - extra).child(content)
}

impl LiveBlockPlugin {
    /// `markdown` drawn as the preview draws it, after a block of the kind
    /// `before`.
    fn as_preview(
        &self,
        markdown: &str,
        before: Neighbor,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let nested = self.nested.upgrade().and_then(|lock| lock.get().cloned());
        let render = crate::live_editor::render_context_with(window, cx, nested.as_ref());
        // Drawn as the editor draws a table: what's rendered here goes
        // without plugins, and a table can be one of theirs.
        if let Some(model) = live_table::shown_in(markdown) {
            let highlight = gpui_kit::component::ActiveTheme::theme(cx)
                .warning
                .opacity(0.3);
            let colors = crate::live_editor::math_colors(cx);
            let block = crate::live_editor::table(&model, highlight, colors);
            return div()
                .w_full()
                .child(crate::live_editor::render_after(
                    &block, before, &render, window, cx,
                ))
                .into_any_element();
        }
        let extensions = Arc::new(nested.unwrap_or_default());
        let Ok(blocks) = parse_markdown(markdown, extensions) else {
            return div().into_any_element();
        };
        div()
            .w_full()
            .children(
                blocks.iter().map(|block| {
                    crate::live_editor::render_after(block, before, &render, window, cx)
                }),
            )
            .into_any_element()
    }
}

/// In Live Preview, draws a table with a row of empty cells as the editor
/// draws a table, where an empty cell still takes a line, so the row keeps
/// its height whether or not the table is being edited.
pub struct TablePlugin {
    state: Arc<LiveState>,
    nested: Weak<OnceLock<MarkdownExtensions>>,
}

impl TablePlugin {
    pub fn new(state: Arc<LiveState>, nested: Weak<OnceLock<MarkdownExtensions>>) -> Self {
        Self { state, nested }
    }
}

/// Cheap check matching `TableModel::has_empty_row()` directly on the AST
/// without allocating a full `TableModel`.
fn table_has_empty_row(node: &Node, source: &str) -> bool {
    let Node::Table(table) = node else {
        return false;
    };
    table.children.iter().any(|row| {
        row.children().is_none_or(|cells| {
            cells.iter().all(|cell| {
                let range = cell_range(source, cell);
                source.get(range).unwrap_or_default().trim().is_empty()
            })
        })
    })
}

impl MarkdownPlugin for TablePlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "live-table"
    }

    fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        self.state.get()?;
        if !table_has_empty_row(node, cx.source()) {
            return None;
        }
        let model = live_table::shown(node, cx.source(), cx.offset())?;
        let text = cx.node_source(node).unwrap_or_default().to_string();
        Some(MarkdownNode::new("live-table", model).markdown(text))
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(model) = node.data::<live_table::TableModel>() else {
            return div().into_any_element();
        };
        let highlight = gpui_kit::component::ActiveTheme::theme(cx)
            .warning
            .opacity(0.3);
        let colors = crate::live_editor::math_colors(cx);
        let block = crate::live_editor::table(model, highlight, colors);
        let nested = self.nested.upgrade().and_then(|lock| lock.get().cloned());
        let render = crate::live_editor::render_context_with(window, cx, nested.as_ref());
        div()
            .w_full()
            .child(crate::live_editor::render_after(
                &block,
                Neighbor::None,
                &render,
                window,
                cx,
            ))
            .into_any_element()
    }
}

/// Draws the editor in the empty paragraph of a nested view.
pub struct PlaceholderPlugin {
    preview: WeakEntity<TextViewState>,
}

impl PlaceholderPlugin {
    pub fn new(preview: WeakEntity<TextViewState>) -> Self {
        Self { preview }
    }
}

impl MarkdownPlugin for PlaceholderPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "live-placeholder"
    }

    fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let Node::Paragraph(_) = node else {
            return None;
        };
        let text = cx.node_source(node)?;
        (text.trim() == PLACEHOLDER).then(|| MarkdownNode::new("live-placeholder", ()))
    }

    fn render(&self, _: &MarkdownNode, _: &mut Window, cx: &mut App) -> impl IntoElement {
        match editor_for(&self.preview, cx) {
            Some(editor) => div().w_full().child(editor).into_any_element(),
            None => div().into_any_element(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "# Title\n\nFirst paragraph\nstill first.\n\n- a **b**\n- [ ] task\n  more\n-\n\n| A | B |\n|---|---|\n| x |   |\n\n```\ncode\n```\n";

    fn text_at(offset: usize) -> (String, Target) {
        let editable = editable_at(DOC, offset);
        (DOC[editable.range.clone()].to_string(), editable.target)
    }

    #[test]
    fn finds_changed_blocks() {
        let changed = |old: &str, new: &str| changed_blocks(old, &blocks(old), new, &blocks(new));
        // Typing on a blank line adds a paragraph between the two.
        assert_eq!(changed("A\n\n\n\nB\n", "A\n\nx\n\nB\n"), (1..1, 1));
        // Typing in a paragraph changes only it.
        assert_eq!(changed("A\n\nB\n\nC\n", "A\n\nBx\n\nC\n"), (1..2, 1));
        // Splitting a paragraph.
        assert_eq!(changed("A\n\nBC\n\nD\n", "A\n\nB\n\nC\n\nD\n"), (1..2, 2));
        // Joining the last two.
        assert_eq!(changed("A\n\nB\n\nC", "A\n\nBC"), (1..3, 1));
        assert_eq!(changed("", "x"), (0..0, 1));
    }

    #[test]
    fn finds_what_to_edit() {
        assert_eq!(text_at(3), ("# Title".into(), Target::Heading(1)));
        assert_eq!(
            text_at(DOC.find("still").unwrap()).0,
            "First paragraph\nstill first."
        );
        // A list item's own text, not the whole list.
        assert_eq!(text_at(DOC.find("a **b**").unwrap() + 1).0, "a **b**");
        assert_eq!(text_at(DOC.find("task").unwrap()).0, "task\n  more");
        // On a list marker: the item's text.
        assert_eq!(text_at(DOC.find("- a").unwrap()).0, "a **b**");
        // An empty item: its place after the marker.
        let empty = DOC.find("\n-\n").unwrap() + 2;
        let (text, target) = text_at(empty);
        assert_eq!(text, "");
        assert!(matches!(target, Target::Empty { .. }));
        // Table cells, an empty one just inside its pipe.
        let (text, target) = text_at(DOC.find("| x").unwrap() + 2);
        assert_eq!(text, "x");
        assert!(matches!(target, Target::Cell { row: 1, col: 0, .. }));
        let empty_cell = editable_at(DOC, DOC.find("|   |").unwrap() + 2);
        assert!(matches!(
            empty_cell.target,
            Target::Cell { row: 1, col: 1, .. }
        ));
        assert!(empty_cell.range.is_empty());
        // Code as written.
        assert_eq!(
            text_at(DOC.find("code").unwrap()),
            ("```\ncode\n```".into(), Target::Raw { code: true })
        );
        // A blank line after a block.
        let (text, target) = text_at(DOC.find("\n\nFirst").unwrap() + 1);
        assert_eq!(text, "");
        assert!(matches!(target, Target::Blank { after: true, .. }));
    }

    #[test]
    fn moves_between_parts() {
        let item = editable_at(DOC, DOC.find("a **b**").unwrap());
        let next = neighbor(DOC, &item, Direction::Down).unwrap();
        assert_eq!(&DOC[next.range.clone()], "task\n  more");
        let previous = neighbor(DOC, &item, Direction::Up).unwrap();
        assert_eq!(
            &DOC[previous.range.clone()],
            "First paragraph\nstill first."
        );
        // Down a table's column, then out of it.
        let header = editable_at(DOC, DOC.find("| B").unwrap() + 2);
        let below = neighbor(DOC, &header, Direction::Down).unwrap();
        assert!(matches!(below.target, Target::Cell { row: 1, col: 1, .. }));
        let out = neighbor(DOC, &below, Direction::Down).unwrap();
        assert_eq!(out.target, Target::Raw { code: true });
        let left = neighbor(DOC, &header, Direction::Left).unwrap();
        assert!(matches!(left.target, Target::Cell { row: 0, col: 0, .. }));
    }

    #[test]
    fn finds_empty_quote_lines() {
        let quoted = "> one\n>\n> \n\nafter";
        let editable = editable_at(quoted, quoted.find("> \n").unwrap() + 2);
        assert!(matches!(editable.target, Target::Empty { .. }));
        assert_eq!(editable.range, 10..10);
    }

    #[test]
    fn prefixes_continuation_lines() {
        let quoted = "> quoted *text*\n> more";
        let editable = editable_at(quoted, 4);
        assert_eq!(editable.line_prefix, "> ");
        let listed = "1. item\n   more";
        assert_eq!(editable_at(listed, 4).line_prefix, "   ");
    }

    #[test]
    fn puts_placeholders_in_nested_lists() {
        let source = "- a\n  - b\n  - \n";
        let list = source.find("  - b").unwrap() + 2..source.len() - 1;
        let at = source.len() - 1;
        assert_eq!(with_placeholder(source, &list, at), "- b\n- \u{200B}");
        assert_eq!(with_placeholder("-", &(0..1), 1), "- \u{200B}");
    }

    #[test]
    fn diffs_minimally() {
        assert_eq!(diff("hello world", "hello brave world"), (6..6, "brave "));
        assert_eq!(diff("abc", "ac"), (1..2, ""));
        assert_eq!(diff("same", "same"), (4..4, ""));
        assert_eq!(diff("", "new"), (0..0, "new"));
        assert_eq!(diff("aaa", "aaaa"), (3..3, "a"));
        assert_eq!(diff("café", "cafés"), (5..5, "s"));
        assert_eq!(diff("naïve", "naive"), (2..4, "i"));
        assert_eq!(utf16_range("a😀b", &(1..5)), 1..3);
    }

    #[test]
    fn cleans_object_companion_markdown() {
        assert_eq!(
            clean_companion_markdown("item $a + b$", 2, false),
            "item $a + b$"
        );
        assert_eq!(
            clean_companion_markdown("first $a$\n   second $b$", 3, false),
            "first $a$\nsecond $b$"
        );
        assert_eq!(
            clean_companion_markdown("quote $a$\n> more $b$", 2, true),
            "quote $a$\nmore $b$"
        );
        assert_eq!(
            clean_companion_markdown("$$\n> x^2\n> $$", 2, true),
            "$$\nx^2\n$$"
        );
    }

    #[test]
    fn blocks_and_editables_matches_separate_calls() {
        let (combined_blocks, combined_lists, combined_editables) = blocks_lists_and_editables(DOC);
        assert_eq!(combined_blocks, blocks(DOC));
        assert_eq!(combined_editables, editables(DOC));
        assert!(combined_lists.iter().all(|list| {
            DOC.get(list.clone())
                .is_some_and(|s| s.starts_with(['-', '*', '1']))
        }));
    }

    #[test]
    fn blocks_lists_and_editables_from_ast_matches_parse() {
        let root = markdown::to_mdast(DOC, &preview_parse_options()).unwrap();
        assert_eq!(
            blocks_lists_and_editables_from_ast(&root, DOC),
            blocks_lists_and_editables(DOC)
        );
    }

    #[test]
    fn steps_and_navigates_within_list_block() {
        let source = "Intro\n\n1. 第一项 😀\n   - 子项\n2. 第二项\n\nAfter";
        let (_, lists, editables) = blocks_lists_and_editables(source);
        let list = list_block_for(&lists, source.find("第一项").unwrap()).unwrap();
        assert_eq!(list_block_for(&lists, 0), None);
        let first_end = source.find("第一项 😀").unwrap() + "第一项 😀".len();
        let sub_start = source.find("子项").unwrap();
        let sub_end = sub_start + "子项".len();
        let second_start = source.find("第二项").unwrap();
        assert_eq!(
            step_in_list(source, &list, &editables, first_end, true),
            sub_start
        );
        assert_eq!(
            step_in_list(source, &list, &editables, sub_start, false),
            first_end
        );
        let emoji = source.find('😀').unwrap();
        assert_eq!(
            step_in_list(source, &list, &editables, emoji, true),
            emoji + '😀'.len_utf8()
        );
        let first_ed = editables.iter().find(|e| e.range.end == first_end).unwrap();
        assert!(neighbor_in_list(&editables, &list, first_ed, Direction::Up).is_none());
        let last_ed = editables
            .iter()
            .find(|e| e.range.start == second_start)
            .unwrap();
        assert!(neighbor_in_list(&editables, &list, last_ed, Direction::Down).is_none());
        let sub_ed = editables
            .iter()
            .find(|e| e.range.start == sub_start)
            .unwrap();
        assert_eq!(
            neighbor_in_list(&editables, &list, sub_ed, Direction::Down)
                .unwrap()
                .range
                .start,
            second_start
        );
        assert_eq!(
            step_in_list(source, &list, &editables, sub_end, true),
            second_start
        );
    }

    #[test]
    fn list_selection_stops_at_tables_keeps_graphemes_and_atoms_whole() {
        // Multi-codepoint ZWJ family emoji stays intact.
        let emoji_src = "- a 👨‍👩‍👧‍👦 b\n- c";
        let (_, lists, editables) = blocks_lists_and_editables(emoji_src);
        let list = &lists[0];
        let fam = emoji_src.find("👨‍👩‍👧‍👦").unwrap();
        let fam_end = fam + "👨‍👩‍👧‍👦".len();
        assert_eq!(
            step_in_list(emoji_src, list, &editables, fam, true),
            fam_end
        );
        assert_eq!(
            step_in_list(emoji_src, list, &editables, fam_end, false),
            fam
        );

        // Table inside a list is a hard barrier for both keyboard and mouse.
        let table_src = "- before\n\n  | A | B |\n  |---|---|\n  | 1 | 2 |\n\n- after";
        let (_, lists, editables) = blocks_lists_and_editables(table_src);
        let list = &lists[0];
        let before_end = table_src.find("before").unwrap() + "before".len();
        let after_start = table_src.find("after").unwrap();
        assert_eq!(
            step_in_list(table_src, list, &editables, before_end, true),
            before_end
        );
        assert_eq!(
            step_in_list(table_src, list, &editables, after_start, false),
            after_start
        );
        assert_eq!(
            clamp_list_selection_head(table_src, list, &editables, before_end, after_start),
            before_end
        );
        assert_eq!(
            clamp_list_selection_head(table_src, list, &editables, after_start, before_end),
            after_start
        );

        // Object segment (math formula) is stepped atomically.
        let math_src = "- plain\n- value $x^2$\n- end";
        let (_, lists, editables) = blocks_lists_and_editables(math_src);
        let list = &lists[0];
        let plain_end = math_src.find("plain").unwrap() + "plain".len();
        let math_start = math_src.find("value $x^2$").unwrap();
        let math_end = math_start + "value $x^2$".len();
        assert_eq!(
            step_in_list(math_src, list, &editables, plain_end, true),
            math_end
        );
        assert_eq!(
            step_in_list(math_src, list, &editables, math_end, false),
            math_start
        );
    }

    #[test]
    fn table_empty_row_matches_model() {
        let cases = [
            "| A | B |\n|---|---|\n| x |   |\n",
            "| A | B |\n|---|---|\n|   |   |\n",
            "|   |   |\n|---|---|\n| x | y |\n",
            "| A | B |\n|---|---|\n|   | y |\n",
            "| A | B |\n|---|---|\n| \t |   |\n",
            "Not a table.\n",
        ];
        for source in cases {
            let Ok(Node::Root(root)) = markdown::to_mdast(source, &preview_parse_options()) else {
                panic!("failed to parse {source:?}");
            };
            for node in &root.children {
                let expected =
                    live_table::shown(node, source, 0).is_some_and(|model| model.has_empty_row());
                assert_eq!(table_has_empty_row(node, source), expected, "{source:?}");
            }
        }
    }

    #[test]
    fn collect_stops_at_max_ast_depth() {
        let pos = || Some(markdown::unist::Position::new(1, 1, 0, 1, 2, 1));
        let mut node = Node::Paragraph(markdown::mdast::Paragraph {
            children: Vec::new(),
            position: pos(),
        });
        for _ in 0..160 {
            node = Node::Blockquote(markdown::mdast::Blockquote {
                children: vec![node],
                position: pos(),
            });
        }

        let mut out = Vec::new();
        collect(&node, "a", &mut out, 0);
        assert!(out.is_empty());
    }
}
