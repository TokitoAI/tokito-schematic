//! S-expression reader for KiCad-family interchange files.
//!
//! One grammar serves everything in the tree that reads this format:
//! `.tokito_sym` / `.kicad_sym` symbol libraries (see `super::lib_file`) and
//! `.kicad_sch` schematics in the app. There is deliberately no second reader
//! anywhere — a divergent tokenizer is how a file that opens in one code path
//! starts failing in another.
//!
//! # Every node carries its byte span
//!
//! [`Node::span`] is the range the node occupied in the source text, and it is
//! load-bearing rather than a diagnostics nicety. It is what lets a caller
//! store a sub-expression as the **verbatim** source slice ([`Node::text`])
//! instead of re-printing it through a model. A re-print silently discards
//! whatever the model does not represent — DeMorgan body styles, units past
//! the first, unknown sub-lists — and for a `.kicad_sch`'s embedded
//! `lib_symbols` section, that block *is* the copy a design falls back on when
//! the installed library is gone. It must not be lossy. Spans also give
//! [`ParseError`] and downstream diagnostics a real offset to point at.
//!
//! # Grammar notes
//!
//! Quoted atoms are collected as raw bytes with escapes resolved and decoded
//! as UTF-8 **once** — byte-at-a-time `as char` mangles multi-byte characters,
//! and µ, Ω and CJK part descriptions all appear in real KiCad libraries.
//! `parse` reads exactly one top-level expression: trailing non-whitespace is
//! an error, so a truncated or concatenated file is rejected rather than
//! half-read.

use std::ops::Range;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Atom(String),
    List(Vec<Node>),
}

/// One S-expression node plus the byte range it occupied in the source.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub value: Value,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    /// Byte offset in the source this error points at. `None` for failures
    /// that never reached the tokenizer — an unreadable file, or a structural
    /// complaint about an expression that parsed fine.
    pub offset: Option<usize>,
}

impl ParseError {
    /// A failure with no source position (I/O, or a structural complaint).
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            offset: None,
        }
    }

    fn at(message: impl Into<String>, offset: usize) -> Self {
        Self {
            message: message.into(),
            offset: Some(offset),
        }
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.offset {
            Some(offset) => write!(f, "{} (at byte {offset})", self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parse one top-level expression. Trailing non-whitespace is an error, so a
/// truncated or concatenated file is rejected rather than half-read.
pub fn parse(input: &str) -> Result<Node, ParseError> {
    let tokens = tokenize(input)?;
    let mut parser = Parser {
        tokens,
        pos: 0,
        end: input.len(),
    };
    let node = parser.parse_node()?;
    if let Some(tok) = parser.tokens.get(parser.pos) {
        return Err(ParseError::at(
            "trailing tokens after the top-level expression",
            tok.span.start,
        ));
    }
    Ok(node)
}

#[derive(Clone, Debug)]
enum Kind {
    LParen,
    RParen,
    Atom(String),
}

#[derive(Clone, Debug)]
struct Token {
    kind: Kind,
    span: Range<usize>,
}

fn tokenize(input: &str) -> Result<Vec<Token>, ParseError> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match c {
            b'(' => {
                tokens.push(Token {
                    kind: Kind::LParen,
                    span: i..i + 1,
                });
                i += 1;
            }
            b')' => {
                tokens.push(Token {
                    kind: Kind::RParen,
                    span: i..i + 1,
                });
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                // Collect raw bytes (resolving escapes), then decode UTF-8 once
                // — byte-at-a-time `as char` mangles multi-byte characters (µ,
                // Ω, CJK part descriptions all appear in real KiCad libraries).
                let mut raw: Vec<u8> = Vec::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        match bytes[i] {
                            b'n' => raw.push(b'\n'),
                            b't' => raw.push(b'\t'),
                            b'r' => raw.push(b'\r'),
                            other => raw.push(other),
                        }
                        i += 1;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        closed = true;
                        break;
                    } else {
                        raw.push(bytes[i]);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(ParseError::at("unterminated quoted string", start));
                }
                let text = String::from_utf8(raw)
                    .map_err(|_| ParseError::at("invalid utf-8 in quoted string", start))?;
                tokens.push(Token {
                    kind: Kind::Atom(text),
                    span: start..i,
                });
            }
            _ => {
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && bytes[i] != b'('
                    && bytes[i] != b')'
                {
                    i += 1;
                }
                let atom = std::str::from_utf8(&bytes[start..i])
                    .map_err(|_| ParseError::at("invalid utf-8 in atom", start))?
                    .to_string();
                tokens.push(Token {
                    kind: Kind::Atom(atom),
                    span: start..i,
                });
            }
        }
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    end: usize,
}

impl Parser {
    fn parse_node(&mut self) -> Result<Node, ParseError> {
        let Some(token) = self.tokens.get(self.pos).cloned() else {
            return Err(ParseError::at("unexpected end of input", self.end));
        };
        match token.kind {
            Kind::Atom(atom) => {
                self.pos += 1;
                Ok(Node {
                    value: Value::Atom(atom),
                    span: token.span,
                })
            }
            Kind::LParen => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    match self.tokens.get(self.pos).map(|t| &t.kind) {
                        Some(Kind::RParen) => break,
                        None => return Err(ParseError::at("unclosed list", token.span.start)),
                        _ => items.push(self.parse_node()?),
                    }
                }
                let close = self.tokens[self.pos].span.clone();
                self.pos += 1;
                Ok(Node {
                    value: Value::List(items),
                    span: token.span.start..close.end,
                })
            }
            Kind::RParen => Err(ParseError::at("unexpected ')'", token.span.start)),
        }
    }
}

impl Node {
    pub fn as_atom(&self) -> Option<&str> {
        match &self.value {
            Value::Atom(atom) => Some(atom.as_str()),
            Value::List(_) => None,
        }
    }

    /// Child nodes of a list; empty for an atom.
    pub fn items(&self) -> &[Node] {
        match &self.value {
            Value::List(items) => items,
            Value::Atom(_) => &[],
        }
    }

    /// `(head tail...)` — the leading atom and everything after it. `None` for
    /// an atom, or for a list whose first element is itself a list.
    pub fn head(&self) -> Option<(&str, &[Node])> {
        let items = match &self.value {
            Value::List(items) => items,
            Value::Atom(_) => return None,
        };
        let head = items.first()?.as_atom()?;
        Some((head, &items[1..]))
    }

    /// The leading atom alone, or `""` for anything without one. Keeps match
    /// arms flat at the call site.
    pub fn head_name(&self) -> &str {
        self.head().map(|(head, _)| head).unwrap_or("")
    }

    /// First child list whose head atom is `head`.
    pub fn child(&self, head: &str) -> Option<&Node> {
        self.items().iter().find(|item| item.head_name() == head)
    }

    /// Every child list whose head atom is `head`.
    pub fn children<'a>(&'a self, head: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.items().iter().filter(move |i| i.head_name() == head)
    }

    /// Tail atom `index` of this list — `(at 10 20 90).tail_atom(1)` is `"20"`.
    pub fn tail_atom(&self, index: usize) -> Option<&str> {
        self.head()?.1.get(index)?.as_atom()
    }

    /// Tail atom `index` parsed as `f64`.
    pub fn tail_f64(&self, index: usize) -> Option<f64> {
        self.tail_atom(index)?.parse().ok()
    }

    /// The first two tail atoms as a point — `(start -2.54 0)` → `[-2.54, 0]`.
    pub fn as_point(&self) -> Option<[f64; 2]> {
        Some([self.tail_f64(0)?, self.tail_f64(1)?])
    }

    /// The verbatim source text this node occupied.
    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        source.get(self.span.clone()).unwrap_or("")
    }
}

/// Escape a string for embedding in a quoted s-expression atom.
pub fn quote_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_lists_and_records_spans() {
        let src = "(kicad_sch (version 20231120))";
        let root = parse(src).unwrap();
        assert_eq!(root.head_name(), "kicad_sch");
        let version = root.child("version").unwrap();
        assert_eq!(version.tail_atom(0), Some("20231120"));
        assert_eq!(version.text(src), "(version 20231120)");
        assert_eq!(root.text(src), src);
    }

    #[test]
    fn quoted_atoms_keep_utf8_and_escapes() {
        let root = parse(r#"(property "Value" "10 µF \"tol\" Ω 抵抗")"#).unwrap();
        assert_eq!(root.tail_atom(1), Some(r#"10 µF "tol" Ω 抵抗"#));

        let root = parse(r#"(d "a \"quoted\" word\nnext")"#).unwrap();
        assert_eq!(root.tail_atom(0), Some("a \"quoted\" word\nnext"));
    }

    #[test]
    fn spans_of_multibyte_atoms_slice_on_char_boundaries() {
        // A span that split a UTF-8 sequence would make `text` silently return
        // "" — the verbatim-copy path would then store nothing.
        let src = r#"(symbol "Ω_load" (property "Value" "抵抗"))"#;
        let root = parse(src).unwrap();
        let property = root.child("property").unwrap();
        assert_eq!(property.text(src), r#"(property "Value" "抵抗")"#);
    }

    #[test]
    fn quote_string_round_trips() {
        let original = "5V \"rail\" Ω\\path";
        let quoted = quote_string(original);
        let root = parse(&format!("(x {quoted})")).unwrap();
        assert_eq!(root.tail_atom(0), Some(original));
    }

    #[test]
    fn parens_inside_quotes_do_not_nest() {
        let root = parse(r#"(text "a (b) c")"#).unwrap();
        assert_eq!(root.tail_atom(0), Some("a (b) c"));
        assert_eq!(root.items().len(), 2);
    }

    #[test]
    fn truncated_and_trailing_input_are_errors() {
        assert!(parse("(kicad_sch (version 1)").is_err());
        assert!(parse("(a) (b)").is_err());
        assert!(parse(r#"(a "unterminated)"#).is_err());
        assert!(parse(")").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn errors_carry_an_offset_and_render_it() {
        let err = parse("(a) (b)").unwrap_err();
        assert_eq!(err.offset, Some(4));
        assert!(err.to_string().ends_with("(at byte 4)"), "{err}");
        // Positionless failures render without the byte suffix.
        assert_eq!(
            ParseError::message("read x: nope").to_string(),
            "read x: nope"
        );
    }

    #[test]
    fn children_and_tail_f64_read_repeated_lists() {
        let root = parse("(pts (xy 1 2) (xy 3.5 -4.5))").unwrap();
        let pts: Vec<_> = root.children("xy").collect();
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[1].tail_f64(0), Some(3.5));
        assert_eq!(pts[1].as_point(), Some([3.5, -4.5]));
    }
}
