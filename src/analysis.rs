//! Document analysis that runs off the UI thread.
//!
//! One pass over the source produces everything the chrome needs besides the
//! rendered preview: word/character statistics for the status bar, the line
//! where every top-level block starts (so the preview can follow the editor),
//! the heading outline, and a content hash used to detect when an edit has
//! returned the document to its saved state.

use std::{
    hash::{Hash as _, Hasher as _},
    ops::Range,
};

use markdown::{ParseOptions, mdast::Node};

/// Maximum AST traversal depth before recursion stops to avoid stack overflow.
pub const MAX_AST_DEPTH: usize = 100;

/// Words per minute used for the reading-time estimate.
const READING_WORDS_PER_MINUTE: usize = 230;

/// Status bar statistics for a document.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub words: usize,
    pub characters: usize,
    pub lines: usize,
}

impl Stats {
    /// Count words, characters and lines in `source`.
    ///
    /// A word is a run of letters, digits, apostrophes or connecting
    /// punctuation. Ideographic scripts do not separate words with spaces, so
    /// every CJK, Hiragana, Katakana or Hangul syllable counts as one word,
    /// which matches how those languages are usually measured.
    pub fn of(source: &str) -> Self {
        let mut words = 0;
        let mut characters = 0;
        let mut in_word = false;

        for ch in source.chars() {
            characters += 1;
            if is_ideograph(ch) {
                words += 1;
                in_word = false;
            } else if ch.is_alphanumeric() || (in_word && matches!(ch, '\'' | '’' | '_' | '-')) {
                if !in_word {
                    words += 1;
                    in_word = true;
                }
            } else {
                in_word = false;
            }
        }

        let lines = if source.is_empty() {
            1
        } else {
            source.lines().count() + usize::from(source.ends_with('\n'))
        };

        Self {
            words,
            characters,
            lines,
        }
    }

    /// Estimated reading time in whole minutes; at least one for any text.
    pub fn reading_minutes(&self) -> usize {
        if self.words == 0 {
            0
        } else {
            self.words.div_ceil(READING_WORDS_PER_MINUTE)
        }
    }
}

fn is_ideograph(ch: char) -> bool {
    matches!(ch as u32,
        0x3040..=0x30FF   // Hiragana, Katakana
        | 0x3400..=0x4DBF // CJK Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x2FA1F)
}

/// A heading in the document outline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    pub level: u8,
    pub text: String,
    /// Zero-based source line of the heading.
    pub line: usize,
}

/// Maps between editor lines and preview blocks.
///
/// The preview renders every top-level Markdown block as one row of a
/// virtual list, so the start line of each block is enough to translate a
/// scroll position in either direction.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BlockIndex {
    /// Zero-based start line of every top-level block, ascending.
    starts: Vec<usize>,
    /// Total number of lines in the document.
    line_count: usize,
}

impl BlockIndex {
    pub fn new(starts: Vec<usize>, line_count: usize) -> Self {
        debug_assert!(starts.windows(2).all(|pair| pair[0] <= pair[1]));
        Self {
            starts,
            line_count: line_count.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.starts.len()
    }

    /// The block containing `line`, and how far through it `line` is (0..1).
    pub fn block_at_line(&self, line: f32) -> Option<(usize, f32)> {
        if self.starts.is_empty() {
            return None;
        }
        let ix = self
            .starts
            .partition_point(|start| *start as f32 <= line)
            .saturating_sub(1);
        let start = self.starts[ix] as f32;
        let end = self.block_end(ix) as f32;
        let fraction = if end > start {
            ((line - start) / (end - start)).clamp(0., 1.)
        } else {
            0.
        };
        Some((ix, fraction))
    }

    /// The source line `fraction` of the way through block `ix`.
    pub fn line_at_block(&self, ix: usize, fraction: f32) -> Option<f32> {
        let start = *self.starts.get(ix)? as f32;
        let end = self.block_end(ix) as f32;
        Some(start + (end - start) * fraction.clamp(0., 1.))
    }

    /// The first line after block `ix`: where the next block starts, or the
    /// end of the document for the last block.
    fn block_end(&self, ix: usize) -> usize {
        self.starts
            .get(ix + 1)
            .copied()
            .unwrap_or(self.line_count)
            .max(self.starts[ix] + 1)
    }
}

/// Everything computed from one version of the source.
#[derive(Debug, Clone, Default)]
pub struct Analysis {
    pub stats: Stats,
    pub blocks: BlockIndex,
    pub outline: Vec<Heading>,
    pub syntax_spans: Vec<crate::editor_highlight::SyntaxSpan>,
    pub content_hash: u64,
}

/// Top-level blocks, top-level list ranges, and editable parts extracted
/// from a parsed AST.
pub type LiveParts = (
    Vec<Range<usize>>,
    Vec<Range<usize>>,
    Vec<crate::live::Editable>,
);

impl Analysis {
    #[cfg(test)]
    pub fn of(source: &str) -> Self {
        Self::of_with_options(source, true)
    }

    #[cfg(test)]
    pub fn of_with_options(source: &str, include_syntax: bool) -> Self {
        Self::of_and_live(source, include_syntax, false).0
    }

    pub fn from_ast(source: &str, root_node: &Node, include_syntax: bool) -> Self {
        let stats = Stats::of(source);
        let mut starts = Vec::new();
        let mut outline = Vec::new();

        if let Node::Root(root) = root_node {
            for node in &root.children {
                let Some(position) = node.position() else {
                    continue;
                };
                let line = position.start.line.saturating_sub(1);
                starts.push(line);
                if let Node::Heading(heading) = node {
                    let text = plain_text(&heading.children, 0);
                    if !text.is_empty() {
                        outline.push(Heading {
                            level: heading.depth,
                            text,
                            line,
                        });
                    }
                }
            }
        }

        let syntax_spans = if include_syntax {
            crate::editor_highlight::scan_ast(root_node, source)
        } else {
            Vec::new()
        };

        Self {
            stats,
            blocks: BlockIndex::new(starts, stats.lines),
            outline,
            syntax_spans,
            content_hash: content_hash(source),
        }
    }

    /// Fast linear analysis for very large documents without building an AST.
    pub fn of_large(source: &str) -> Self {
        let stats = Stats::of(source);
        let mut starts = Vec::new();
        let mut outline = Vec::new();
        let mut active_fence: Option<(char, usize)> = None;
        let mut in_block = false;

        for (line_ix, line) in source.lines().enumerate() {
            if let Some((fence_ch, fence_len)) = active_fence {
                if let Some((ch, len, info)) = fence_marker(line)
                    && ch == fence_ch
                    && len >= fence_len
                    && info.trim().is_empty()
                {
                    active_fence = None;
                }
                continue;
            }

            if line.trim().is_empty() {
                in_block = false;
                continue;
            }

            if !in_block {
                starts.push(line_ix);
                in_block = true;
            }

            if let Some((ch, len, info)) = fence_marker(line)
                && (ch == '~' || !info.contains('`'))
            {
                active_fence = Some((ch, len));
                continue;
            }

            if let Some((level, text)) = parse_atx_heading(line)
                && !text.is_empty()
            {
                outline.push(Heading {
                    level,
                    text,
                    line: line_ix,
                });
            }
        }

        Self {
            stats,
            blocks: BlockIndex::new(starts, stats.lines),
            outline,
            syntax_spans: Vec::new(),
            content_hash: content_hash(source),
        }
    }

    pub fn of_and_live(
        source: &str,
        include_syntax: bool,
        include_live: bool,
    ) -> (Self, Option<LiveParts>) {
        if let Ok(root_node) = markdown::to_mdast(source, &preview_parse_options()) {
            let analysis = Self::from_ast(source, &root_node, include_syntax);
            let live = include_live
                .then(|| crate::live::blocks_lists_and_editables_from_ast(&root_node, source));
            (analysis, live)
        } else {
            let stats = Stats::of(source);
            let analysis = Self {
                stats,
                blocks: BlockIndex::new(Vec::new(), stats.lines),
                outline: Vec::new(),
                syntax_spans: Vec::new(),
                content_hash: content_hash(source),
            };
            (analysis, None)
        }
    }
}

/// The parse options the preview uses, so block boundaries agree with the
/// rows the preview renders.
pub fn preview_parse_options() -> ParseOptions {
    let mut options = ParseOptions::gfm();
    options.constructs.frontmatter = true;
    options.constructs.math_text = true;
    options.constructs.math_flow = true;
    options
}

/// A fast, non-cryptographic hash of the document text.
pub fn content_hash(source: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut hasher);
    hasher.finish()
}

fn fence_marker(line: &str) -> Option<(char, usize, &str)> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let ch = rest.chars().next()?;
    if !matches!(ch, '`' | '~') {
        return None;
    }
    let marker_byte = ch as u8;
    let count = rest.bytes().take_while(|&b| b == marker_byte).count();
    if count < 3 {
        return None;
    }
    Some((ch, count, &rest[count..]))
}

fn parse_atx_heading(line: &str) -> Option<(u8, String)> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let level = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let after_hashes = &rest[level..];
    if !after_hashes.is_empty() && !after_hashes.starts_with([' ', '\t']) {
        return None;
    }
    let mut content = after_hashes.trim();
    let trimmed_end = content.trim_end_matches('#');
    if trimmed_end.len() < content.len()
        && (trimmed_end.is_empty() || trimmed_end.ends_with([' ', '\t']))
    {
        content = trimmed_end.trim_end();
    }
    Some((level as u8, content.to_string()))
}

fn plain_text(nodes: &[Node], depth: usize) -> String {
    let mut out = String::new();
    plain_text_inner(nodes, depth, &mut out);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plain_text_inner(nodes: &[Node], depth: usize, out: &mut String) {
    if depth >= MAX_AST_DEPTH {
        return;
    }
    for node in nodes {
        match node {
            Node::Text(text) => out.push_str(&text.value),
            Node::InlineCode(code) => out.push_str(&code.value),
            Node::InlineMath(math) => out.push_str(&math.value),
            other => {
                if let Some(children) = other.children() {
                    plain_text_inner(children, depth + 1, out);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_words_across_scripts() {
        let stats = Stats::of("Hello, world! It's a **bold** move.\n");
        assert_eq!(stats.words, 6);
        assert_eq!(stats.lines, 2);

        // Each ideograph counts as one word; Latin runs still count once.
        assert_eq!(Stats::of("你好世界 GPUI").words, 5);
        assert_eq!(Stats::of("").words, 0);
        assert_eq!(Stats::of("").lines, 1);
    }

    #[test]
    fn reading_time_rounds_up() {
        assert_eq!(Stats::default().reading_minutes(), 0);
        let stats = Stats {
            words: 231,
            ..Default::default()
        };
        assert_eq!(stats.reading_minutes(), 2);
    }

    #[test]
    fn indexes_top_level_blocks_and_headings() {
        let source = "# Title\n\nFirst paragraph\nstill first.\n\n## Section `code`\n\n- a\n- b\n";
        let analysis = Analysis::of(source);
        assert_eq!(analysis.blocks.starts, vec![0, 2, 5, 7]);
        assert_eq!(
            analysis.outline,
            vec![
                Heading {
                    level: 1,
                    text: "Title".into(),
                    line: 0
                },
                Heading {
                    level: 2,
                    text: "Section code".into(),
                    line: 5
                },
            ]
        );
    }

    #[test]
    fn maps_lines_to_blocks_and_back() {
        let index = BlockIndex::new(vec![0, 2, 10], 20);
        assert_eq!(index.block_at_line(0.), Some((0, 0.)));
        assert_eq!(index.block_at_line(6.), Some((1, 0.5)));
        assert_eq!(index.block_at_line(15.), Some((2, 0.5)));
        assert_eq!(index.line_at_block(1, 0.5), Some(6.));
        assert_eq!(index.line_at_block(3, 0.), None);
        assert_eq!(BlockIndex::default().block_at_line(3.), None);
    }

    #[test]
    fn hash_tracks_content() {
        assert_eq!(content_hash("a"), content_hash("a"));
        assert_ne!(content_hash("a"), content_hash("b"));
    }

    #[test]
    fn of_with_options_skips_syntax_only() {
        let source = "# Title\n\nParagraph with **bold** and `code`.\n\n- item\n";
        let full = Analysis::of(source);
        let no_syntax = Analysis::of_with_options(source, false);

        assert_eq!(no_syntax.stats, full.stats);
        assert_eq!(no_syntax.blocks, full.blocks);
        assert_eq!(no_syntax.outline, full.outline);
        assert_eq!(no_syntax.content_hash, full.content_hash);
        assert!(!full.syntax_spans.is_empty());
        assert!(no_syntax.syntax_spans.is_empty());
    }

    #[test]
    fn from_ast_and_of_and_live_match_separate_calls() {
        let source = "# Heading\n\nText with *em*.\n\n- one\n- two\n";
        let root = markdown::to_mdast(source, &preview_parse_options()).unwrap();
        let from_ast = Analysis::from_ast(source, &root, true);
        let (combined, live) = Analysis::of_and_live(source, true, true);
        let (combined_no_live, no_live) = Analysis::of_and_live(source, false, false);
        let expected = Analysis::of(source);

        assert_eq!(from_ast.stats, expected.stats);
        assert_eq!(from_ast.blocks, expected.blocks);
        assert_eq!(from_ast.outline, expected.outline);
        assert_eq!(from_ast.syntax_spans, expected.syntax_spans);
        assert_eq!(from_ast.content_hash, expected.content_hash);

        assert_eq!(combined.stats, expected.stats);
        assert_eq!(combined.blocks, expected.blocks);
        assert_eq!(combined.outline, expected.outline);
        assert_eq!(combined.syntax_spans, expected.syntax_spans);
        assert_eq!(combined.content_hash, expected.content_hash);
        assert_eq!(live, Some(crate::live::blocks_lists_and_editables(source)));

        assert_eq!(combined_no_live.stats, expected.stats);
        assert_eq!(combined_no_live.blocks, expected.blocks);
        assert_eq!(combined_no_live.outline, expected.outline);
        assert_eq!(combined_no_live.content_hash, expected.content_hash);
        assert!(combined_no_live.syntax_spans.is_empty());
        assert!(no_live.is_none());
    }

    #[test]
    fn of_large_extracts_atx_headings_and_skips_fences() {
        let source = concat!(
            "# Title ###\n",
            "\n",
            "Paragraph text\n",
            "continues here.\n",
            "\n",
            "````markdown\n",
            "# Not a heading\n",
            "```\n",
            "## Still inside fence\n",
            "````\n",
            "\n",
            "~~~python\n",
            "### Comment inside tilde fence\n",
            "\n",
            "#### Blank line still inside fence\n",
            "~~~\n",
            "\n",
            "## C# and Heading###\n",
            "###\tTabbed\t##\n",
            "####### Seven hashes\n",
            "#NoSpace\n",
            "######   \n",
            "    # Indented four spaces\n",
        );

        let analysis = Analysis::of_large(source);
        assert_eq!(analysis.stats, Stats::of(source));
        assert_eq!(analysis.content_hash, content_hash(source));
        assert!(analysis.syntax_spans.is_empty());
        assert_eq!(analysis.blocks.starts, vec![0, 2, 5, 11, 17]);
        assert_eq!(
            analysis.outline,
            vec![
                Heading {
                    level: 1,
                    text: "Title".into(),
                    line: 0,
                },
                Heading {
                    level: 2,
                    text: "C# and Heading###".into(),
                    line: 17,
                },
                Heading {
                    level: 3,
                    text: "Tabbed".into(),
                    line: 18,
                },
            ]
        );
    }

    #[test]
    fn plain_text_stops_at_max_ast_depth() {
        let wrap = |levels: usize, label: &str| {
            let mut node = Node::Text(markdown::mdast::Text {
                value: label.into(),
                position: None,
            });
            for _ in 0..levels {
                node = Node::Emphasis(markdown::mdast::Emphasis {
                    children: vec![node],
                    position: None,
                });
            }
            node
        };

        let shallow = wrap(50, "shallow");
        assert_eq!(plain_text(&[shallow], 0), "shallow");

        let deep = wrap(160, "deep");
        assert_eq!(plain_text(&[deep], 0), "");
    }
}
