//! Pure Markdown syntax span scanning for coloring the plain editor.
//!
//! Runs off the UI thread (or on settings change) using the same `markdown`
//! AST options as the preview so headings, inline/block math, emphasis and
//! code spans agree across both panes.

use std::ops::Range;

use markdown::mdast::Node;

/// Which configurable color applies to a Markdown span in the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxKind {
    Heading(u8),
    InlineMath,
    BlockMath,
    Bold,
    Italic,
    InlineCode,
    CodeBlock,
}

/// A highlighted source byte range, emitted outer-to-inner so nested spans
/// (such as inline math or bold inside a heading) keep their inner color.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxSpan {
    pub range: Range<usize>,
    pub kind: SyntaxKind,
}

/// Collect syntax highlight spans from a pre-parsed Markdown AST and its `source`.
pub fn scan_ast(root: &Node, source: &str) -> Vec<SyntaxSpan> {
    let mut out = Vec::new();
    collect(root, source, &mut out, 0);
    out
}

/// Collect syntax highlight spans from `source`.
#[cfg(test)]
pub fn scan(source: &str) -> Vec<SyntaxSpan> {
    let Ok(root) = markdown::to_mdast(source, &crate::analysis::preview_parse_options()) else {
        return Vec::new();
    };
    scan_ast(&root, source)
}

fn span_of(node: &Node) -> Option<Range<usize>> {
    let pos = node.position()?;
    (pos.start.offset < pos.end.offset).then_some(pos.start.offset..pos.end.offset)
}

fn collect(node: &Node, source: &str, out: &mut Vec<SyntaxSpan>, depth: usize) {
    if depth >= crate::analysis::MAX_AST_DEPTH {
        return;
    }
    match node {
        Node::Heading(heading) => {
            if let Some(range) = span_of(node) {
                out.push(SyntaxSpan {
                    range,
                    kind: SyntaxKind::Heading(heading.depth.clamp(1, 6)),
                });
            }
            for child in &heading.children {
                collect(child, source, out, depth + 1);
            }
        }
        Node::Math(_) => {
            if let Some(range) = span_of(node) {
                out.push(SyntaxSpan {
                    range,
                    kind: SyntaxKind::BlockMath,
                });
            }
        }
        Node::InlineMath(math) => {
            if let Some(range) = span_of(node) {
                let raw = source.get(range.clone()).unwrap_or_default();
                let following = source.get(range.end..).and_then(|rest| rest.chars().next());
                if crate::preview_ext::is_double_dollar(raw) {
                    out.push(SyntaxSpan {
                        range,
                        kind: SyntaxKind::BlockMath,
                    });
                } else if crate::preview_ext::is_inline_math(&math.value, following) {
                    out.push(SyntaxSpan {
                        range,
                        kind: SyntaxKind::InlineMath,
                    });
                }
            }
        }
        Node::Strong(strong) => {
            if let Some(range) = span_of(node) {
                out.push(SyntaxSpan {
                    range,
                    kind: SyntaxKind::Bold,
                });
            }
            for child in &strong.children {
                collect(child, source, out, depth + 1);
            }
        }
        Node::Emphasis(emphasis) => {
            if let Some(range) = span_of(node) {
                out.push(SyntaxSpan {
                    range,
                    kind: SyntaxKind::Italic,
                });
            }
            for child in &emphasis.children {
                collect(child, source, out, depth + 1);
            }
        }
        Node::InlineCode(_) => {
            if let Some(range) = span_of(node) {
                out.push(SyntaxSpan {
                    range,
                    kind: SyntaxKind::InlineCode,
                });
            }
        }
        Node::Code(_) => {
            if let Some(range) = span_of(node) {
                out.push(SyntaxSpan {
                    range,
                    kind: SyntaxKind::CodeBlock,
                });
            }
        }
        Node::Paragraph(_) => {
            if let Some(range) = span_of(node)
                && let Some(raw) = source.get(range.clone())
                && crate::preview_ext::display_math_source(raw).is_some()
            {
                out.push(SyntaxSpan {
                    range,
                    kind: SyntaxKind::BlockMath,
                });
                return;
            }
            if let Some(children) = node.children() {
                for child in children {
                    collect(child, source, out, depth + 1);
                }
            }
        }
        _ => {
            if let Some(children) = node.children() {
                for child in children {
                    collect(child, source, out, depth + 1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_headings_math_emphasis_and_code() {
        let doc = concat!(
            "# H1\n\n",
            "## H2 with **bold** and *italic* and `code` and $x^2$\n\n",
            "Text ：$$a + b$$ tail\n\n",
            "$$\nc = d\n$$\n\n",
            "```rs\nlet n = 1;\n```\n\n",
            "Price $5 and $10\n",
        );
        let spans = scan(doc);
        let has = |needle: &str, kind: SyntaxKind| {
            let start = doc.find(needle).unwrap();
            let range = start..start + needle.len();
            spans.iter().any(|s| s.range == range && s.kind == kind)
        };
        assert!(has("# H1", SyntaxKind::Heading(1)));
        assert!(has(
            "## H2 with **bold** and *italic* and `code` and $x^2$",
            SyntaxKind::Heading(2)
        ));
        assert!(has("**bold**", SyntaxKind::Bold));
        assert!(has("*italic*", SyntaxKind::Italic));
        assert!(has("`code`", SyntaxKind::InlineCode));
        assert!(has("$x^2$", SyntaxKind::InlineMath));
        assert!(has("$$a + b$$", SyntaxKind::BlockMath));
        assert!(has("$$\nc = d\n$$", SyntaxKind::BlockMath));
        assert!(has("```rs\nlet n = 1;\n```", SyntaxKind::CodeBlock));
        assert!(!spans.iter().any(|s| {
            doc[s.range.clone()].contains("$5")
                && matches!(s.kind, SyntaxKind::InlineMath | SyntaxKind::BlockMath)
        }));
    }

    #[test]
    fn scan_ast_stops_at_max_ast_depth() {
        let pos = || Some(markdown::unist::Position::new(1, 1, 0, 1, 5, 4));
        let mut node = Node::Text(markdown::mdast::Text {
            value: "leaf".into(),
            position: pos(),
        });
        for ix in 0..160 {
            node = if ix % 2 == 0 {
                Node::Strong(markdown::mdast::Strong {
                    children: vec![node],
                    position: pos(),
                })
            } else {
                Node::Emphasis(markdown::mdast::Emphasis {
                    children: vec![node],
                    position: pos(),
                })
            };
        }

        let spans = scan_ast(&node, "abcd");
        assert_eq!(spans.len(), crate::analysis::MAX_AST_DEPTH);
    }
}
