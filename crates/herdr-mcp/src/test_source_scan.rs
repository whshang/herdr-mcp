//! Test-only reader for "does *production* source contain X" structural guards.
//!
//! Several structural guards in this crate assert something about production
//! code only (for example: "these modules never load a device credential",
//! "no production file runs a service mutation"). Rust files do not keep the
//! test code at the end: `#[cfg(test)]` items appear in the middle of an
//! `impl` block, a test-only `use` sits at the top of a module, a
//! `#[cfg(test)] struct` test harness precedes production functions. Truncating
//! a file at the first `#[cfg(test)]` therefore hides everything after it.
//!
//! [`production_source`] instead blanks exactly the items annotated with a
//! `cfg` predicate that can never hold in a production build (`cfg(test)`,
//! `cfg(all(test, unix))`, ...) while keeping `cfg(not(test))` and
//! `cfg(any(target_os = "macos", test))` items, which are production code.
//! Item boundaries are found by brace matching over a copy of the source whose
//! comments and string/char literal bodies are blanked, so braces inside a
//! string, a raw string, a comment, or a `'{'` char literal never move the
//! boundary. Line structure is preserved, so reported line numbers stay exact.

use std::collections::BTreeMap;
use std::path::Path;

/// Blank `[from, to)` keeping newlines, so byte offsets and line numbers stay
/// identical to the original source.
fn blank(out: &mut [u8], from: usize, to: usize) {
    let end = to.min(out.len());
    for byte in &mut out[from.min(end)..end] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

/// `text[open]` is an opening delimiter; return the offset just past its
/// matching close, counting nesting of that same delimiter pair.
///
/// Callers pass already-masked text, so delimiters inside comments or literals
/// have been blanked and cannot be miscounted.
fn matching_delimiter(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let (open_byte, close_byte) = match bytes.get(open)? {
        b'[' => (b'[', b']'),
        b'(' => (b'(', b')'),
        b'{' => (b'{', b'}'),
        _ => return None,
    };
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        if bytes[index] == open_byte {
            depth += 1;
        } else if bytes[index] == close_byte {
            depth -= 1;
            if depth == 0 {
                return Some(index + 1);
            }
        }
        index += 1;
    }
    None
}

/// End of a normal (non-raw) string starting at the opening `quote`.
fn quoted_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            byte if byte == bytes[start] => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

/// End of a raw string (`r"..."`, `r#"..."#`, `br#"..."#`) starting at `start`
/// (which points at the `b` of `br`, or at the `r`).
fn raw_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    if bytes.get(index) == Some(&b'b') {
        index += 1;
    }
    if bytes.get(index) != Some(&b'r') {
        return None;
    }
    index += 1;
    let mut hashes = 0usize;
    while bytes.get(index) == Some(&b'#') {
        hashes += 1;
        index += 1;
    }
    if bytes.get(index) != Some(&b'"') {
        return None;
    }
    index += 1;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            let mut look = index + 1;
            let mut seen = 0usize;
            while seen < hashes && bytes.get(look) == Some(&b'#') {
                seen += 1;
                look += 1;
            }
            if seen == hashes {
                return Some(look);
            }
        }
        index += 1;
    }
    None
}

/// End of a char literal (`'a'`, `'\n'`, `'\u{1F600}'`) starting at the `'`.
///
/// Returns `None` for lifetimes and loop labels (`'a`, `'_`, `'outer`), which
/// are identifiers, not literals.
fn char_literal_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start + 1;
    if bytes.get(index) == Some(&b'\\') {
        // Escape sequence: scan a short window for the closing quote.
        index += 2;
        while index < bytes.len() && index <= start + 12 {
            match bytes[index] {
                b'\'' => return Some(index + 1),
                b'\\' => return None,
                b'\n' => return None,
                _ => index += 1,
            }
        }
        return None;
    }
    let rest = std::str::from_utf8(bytes.get(index..)?).ok()?;
    let literal_char = rest.chars().next()?;
    let after_char = index + literal_char.len_utf8();
    if bytes.get(after_char) == Some(&b'\'') {
        return Some(after_char + 1);
    }
    None
}

/// End of any literal whose first byte is `r`, `b`, or `c` at `start`.
fn literal_end(bytes: &[u8], start: usize) -> Option<usize> {
    match bytes.get(start)? {
        b'r' => raw_string_end(bytes, start),
        b'b' => match bytes.get(start + 1)? {
            b'"' => quoted_end(bytes, start + 1),
            b'\'' => char_literal_end(bytes, start + 1),
            b'r' => raw_string_end(bytes, start + 1),
            _ => None,
        },
        b'c' => match bytes.get(start + 1)? {
            b'"' => quoted_end(bytes, start + 1),
            _ => None,
        },
        _ => None,
    }
}

/// Copy of `source` with every comment and every string/char literal body
/// replaced by spaces (newlines kept).
fn masked(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = bytes.to_vec();
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                let start = index;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                blank(&mut out, start, index);
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                let start = index;
                let mut depth = 0usize;
                while index < bytes.len() {
                    if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
                        depth += 1;
                        index += 2;
                    } else if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                        index += 2;
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            break;
                        }
                    } else {
                        index += 1;
                    }
                }
                blank(&mut out, start, index);
            }
            b'"' => match quoted_end(bytes, index) {
                Some(end) => {
                    blank(&mut out, index, end);
                    index = end;
                }
                None => index += 1,
            },
            b'\'' => match char_literal_end(bytes, index) {
                Some(end) => {
                    blank(&mut out, index, end);
                    index = end;
                }
                None => index += 1,
            },
            b'r' | b'b' | b'c' => match literal_end(bytes, index) {
                Some(end) => {
                    blank(&mut out, index, end);
                    index = end;
                }
                None => index += 1,
            },
            _ => index += 1,
        }
    }
    String::from_utf8(out).expect("blanking with ASCII spaces keeps the source valid UTF-8")
}

/// Whether a `cfg` predicate holds in a production build.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Truth {
    /// Holds for every production build.
    Always,
    /// Never holds once `test` is false.
    Never,
    /// Depends on target/platform/features: assume it is production code.
    Unknown,
}

fn and(left: Truth, right: Truth) -> Truth {
    match (left, right) {
        (Truth::Never, _) | (_, Truth::Never) => Truth::Never,
        (Truth::Unknown, _) | (_, Truth::Unknown) => Truth::Unknown,
        (Truth::Always, Truth::Always) => Truth::Always,
    }
}

fn or(left: Truth, right: Truth) -> Truth {
    match (left, right) {
        (Truth::Always, _) | (_, Truth::Always) => Truth::Always,
        (Truth::Unknown, _) | (_, Truth::Unknown) => Truth::Unknown,
        (Truth::Never, Truth::Never) => Truth::Never,
    }
}

fn not(value: Truth) -> Truth {
    match value {
        Truth::Always => Truth::Never,
        Truth::Never => Truth::Always,
        Truth::Unknown => Truth::Unknown,
    }
}

/// Tiny recursive-descent evaluator for the `cfg` predicate grammar.
///
/// `test` is false (production), `not`/`all`/`any` combine, and every other
/// leaf (`unix`, `windows`, `target_os = "..."`, `feature = "..."`) is
/// unknown, i.e. kept as production code.
struct PredicateParser<'a> {
    source: &'a str,
    index: usize,
}

impl<'a> PredicateParser<'a> {
    fn new(source: &'a str) -> Self {
        Self { source, index: 0 }
    }

    fn skip_whitespace(&mut self) {
        while let Some(byte) = self.source.as_bytes().get(self.index) {
            if byte.is_ascii_whitespace() {
                self.index += 1;
            } else {
                break;
            }
        }
    }

    fn eat(&mut self, expected: u8) -> bool {
        self.skip_whitespace();
        if self.source.as_bytes().get(self.index) == Some(&expected) {
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn ident(&mut self) -> Option<String> {
        self.skip_whitespace();
        let bytes = self.source.as_bytes();
        let start = self.index;
        while let Some(byte) = bytes.get(self.index) {
            if byte.is_ascii_alphanumeric() || *byte == b'_' {
                self.index += 1;
            } else {
                break;
            }
        }
        if self.index == start {
            // Unknown syntax: consume one byte so callers always make progress.
            if self.index < bytes.len() {
                self.index += 1;
            }
            None
        } else {
            Some(self.source[start..self.index].to_owned())
        }
    }

    /// Skip `= "value"` after a plain leaf such as `target_os`.
    fn skip_leaf_value(&mut self) {
        self.skip_whitespace();
        if self.eat(b'=') {
            self.skip_whitespace();
            if self.source.as_bytes().get(self.index) == Some(&b'"') {
                self.index += 1;
                while let Some(byte) = self.source.as_bytes().get(self.index) {
                    self.index += 1;
                    if *byte == b'"' {
                        break;
                    }
                }
            }
        }
    }

    fn group(&mut self) -> Truth {
        if !self.eat(b'(') {
            return Truth::Unknown;
        }
        let truth = self.predicate();
        self.eat(b')');
        truth
    }

    fn list(&mut self, is_all: bool) -> Truth {
        if !self.eat(b'(') {
            return Truth::Unknown;
        }
        let mut truth = if is_all { Truth::Always } else { Truth::Never };
        loop {
            let item = self.predicate();
            truth = if is_all {
                and(truth, item)
            } else {
                or(truth, item)
            };
            if self.eat(b',') {
                continue;
            }
            self.eat(b')');
            return truth;
        }
    }

    fn predicate(&mut self) -> Truth {
        match self.ident().as_deref() {
            Some("test") => Truth::Never,
            Some("all") => self.list(true),
            Some("any") => self.list(false),
            Some("not") => {
                let inner = self.group();
                not(inner)
            }
            Some(_) => {
                self.skip_leaf_value();
                Truth::Unknown
            }
            None => {
                // Consume the rest of the enclosing group so the caller can
                // find its `)`/`,` and keep making progress.
                while let Some(byte) = self.source.as_bytes().get(self.index) {
                    if *byte == b',' || *byte == b')' {
                        break;
                    }
                    self.index += 1;
                }
                Truth::Unknown
            }
        }
    }
}

/// Whether the attribute text (for example `#[cfg(all(test, unix))]`) annotates
/// an item that only compiles in tests.
fn attribute_is_test_only(attribute: &str) -> bool {
    let Some(inner) = attribute
        .trim()
        .strip_prefix("#[")
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return false;
    };
    let inner = inner.trim();
    let Some(rest) = inner.strip_prefix("cfg") else {
        return false;
    };
    let rest = rest.trim_start();
    if !rest.starts_with('(') {
        // `cfg_attr(...)` and friends are not a `cfg` gate.
        return false;
    }
    let predicate = &rest[1..];
    let mut parser = PredicateParser::new(predicate);
    parser.predicate() == Truth::Never
}

/// Offset just past the item that follows the attribute ending at `from`.
///
/// The item is delimited by brace matching: the first `;` (a `use`, `const`,
/// `mod x;`, trait declaration) or the body `{ ... }` (a `fn`, `mod`, `impl`,
/// `struct`, `enum`) at nesting depth zero.
fn item_end(masked: &str, from: usize) -> Option<usize> {
    let bytes = masked.as_bytes();
    let mut index = from;
    loop {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) == Some(&b'#') && bytes.get(index + 1) == Some(&b'[') {
            index = matching_delimiter(masked, index + 1)?;
            continue;
        }
        break;
    }
    while index < bytes.len() {
        match bytes[index] {
            b'(' | b'[' => index = matching_delimiter(masked, index)?,
            b'{' => return matching_delimiter(masked, index),
            b';' => return Some(index + 1),
            b'}' => return None,
            _ => index += 1,
        }
    }
    None
}

/// `source` with every `#[cfg(...)]`-annotated test-only item blanked out.
///
/// Line structure and byte offsets are preserved, so a line number in the
/// result is the same line number in the original file. Comments and literal
/// bodies are blanked too, so a mention inside a comment or a string is never
/// read as a call.
pub(crate) fn production_source(source: &str) -> String {
    let masked = masked(source);
    let masked_bytes = masked.as_bytes();
    let mut out = masked_bytes.to_vec();
    let mut index = 0usize;
    while index < masked_bytes.len() {
        if masked_bytes[index] == b'#' && masked_bytes.get(index + 1) == Some(&b'[') {
            let Some(attribute_end) = matching_delimiter(&masked, index + 1) else {
                index += 1;
                continue;
            };
            // Read the attribute from the original source so `cfg` string
            // values (`target_os = "macos"`) stay visible to the parser.
            if attribute_is_test_only(&source[index..attribute_end])
                && let Some(end) = item_end(&masked, attribute_end)
            {
                blank(&mut out, index, end);
                index = end;
                continue;
            }
            index = attribute_end;
            continue;
        }
        index += 1;
    }
    String::from_utf8(out).expect("blanking with ASCII spaces keeps the source valid UTF-8")
}

/// 1-based line numbers where `marker` occurs in the *production* code of
/// `source`.
pub(crate) fn marker_lines(source: &str, marker: &str) -> Vec<usize> {
    production_source(source)
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains(marker))
        .map(|(index, _)| index + 1)
        .collect()
}

/// Recursively collect every `.rs` file under `dir` whose production code
/// contains `marker`, keyed by path relative to `base`.
pub(crate) fn scan_rs_tree(base: &Path, dir: &Path, marker: &str) -> BTreeMap<String, Vec<usize>> {
    let mut out = BTreeMap::new();
    collect_marker_callers(base, dir, marker, &mut out);
    out
}

fn collect_marker_callers(
    base: &Path,
    dir: &Path,
    marker: &str,
    out: &mut BTreeMap<String, Vec<usize>>,
) {
    for entry in std::fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("read source entry").path();
        if path.is_dir() {
            collect_marker_callers(base, &path, marker, out);
            continue;
        }
        if path.extension().and_then(|extension| extension.to_str()) != Some("rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("read Rust source");
        let lines = marker_lines(&source, marker);
        if !lines.is_empty() {
            let relative = path
                .strip_prefix(base)
                .expect("source path under base")
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(relative, lines);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: &str = "credential_store::load";

    #[test]
    fn production_scan_continues_after_a_cfg_test_item() {
        let source = "fn production_prelude() {}\n\
\n\
#[cfg(test)]\n\
fn test_only_helper() { let brace = '{'; }\n\
\n\
fn production_handler() {\n\
    let secret = crate::credential_store::load(&service, &account);\n\
}\n\
";
        assert_eq!(marker_lines(source, MARKER), vec![7]);
    }

    #[test]
    fn braces_in_strings_comments_and_char_literals_do_not_move_item_bounds() {
        let source = r#####"
#[cfg(test)]
mod helpers {
    // A `}` in a line comment must not end the test module early.
    /* Nested /* block */ comment with } and { */
    const RAW: &str = r#"a } brace"#;
    fn braced() -> char { '{' }
    fn after_brace_literal() -> char { let _ = '}'; 'x' }
    fn escaped() -> &'static str { "a \"quoted } brace\"" }
}

fn production_handler() {
    let _ = crate::credential_store::load(&service, &account);
}
"#####;
        assert_eq!(marker_lines(source, MARKER), vec![13]);
    }

    #[test]
    fn production_cfg_forms_are_kept_and_test_only_forms_are_dropped() {
        // `#[cfg(not(test))]` and `#[cfg(any(target_os = "macos", test))]` are
        // production code: a marker inside them must still be reported.
        let source = "#[cfg(not(test))]\n\
fn not_test() { let _ = crate::credential_store::load(&a, &b); }\n\
\n\
#[cfg(any(target_os = \"macos\", test))]\n\
fn macos_only() { let _ = crate::credential_store::load(&a, &b); }\n\
\n\
#[cfg(all(test, unix))]\n\
fn test_unix() { let _ = crate::credential_store::load(&a, &b); }\n\
\n\
#[cfg(all(unix, not(test)))]\n\
fn production_unix() { let _ = crate::credential_store::load(&a, &b); }\n\
";
        assert_eq!(marker_lines(source, MARKER), vec![2, 5, 11]);
    }

    #[test]
    fn comments_and_strings_are_not_read_as_calls() {
        let source = "// crate::credential_store::load is forbidden here\n\
/// See `crate::credential_store::load`.\n\
const DOC: &str = \"crate::credential_store::load\";\n\
fn production_prelude() {}\n\
";
        assert_eq!(marker_lines(source, MARKER), Vec::<usize>::new());
    }

    #[test]
    fn this_file_is_scanned_cleanly_by_the_shared_helper() {
        // The helper is itself inside `src`, so the structural guards read it.
        let source = include_str!("test_source_scan.rs");
        assert!(
            marker_lines(source, MARKER).is_empty(),
            "the helper must not look like a credential caller to itself"
        );
    }
}
