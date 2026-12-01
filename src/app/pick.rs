// Turns a double-clicked value in the input pane into a jq constraint on the query.
//
// The input pane shows `jq .` output, one key per line and indented by two spaces per level, so the path
// to a line is found from the indentation alone: the nearest line above with a smaller indent opens the
// enclosing container.
use crate::ansi::Document;
use std::ops::Range;

// What a double-click on a scalar of the input pane asks for, with full key paths from the record root:
// the value at a path, or, for a value inside an array, that some element of the array satisfies the inner term
// (array indices are dropped, so it reads "any element ...").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term {
    // `path` is `.a.b`, or `.` for the record itself (or the element itself inside an array).
    Eq { path: String, literal: String },
    // `array` is the path to the elements, e.g. `.orders[]`.
    Any { array: String, inner: Box<Term> },
}

impl Term {
    fn render(&self) -> String {
        match self {
            Self::Eq { path, literal } => format!("{path} == {literal}"),
            Self::Any { array, inner } => format!("any({array}; {})", inner.render()),
        }
    }
}

// One step of the path to a line: an object key (as written in the document) or an array element.
enum Seg {
    Key(String),
    Index,
}

struct Parsed {
    indent: usize,
    key: Option<String>,
    // The columns the quoted key and its colon occupy on the line.
    key_cols: Option<Range<usize>>,
    // The value text after the key, without the trailing comma.
    rest: String,
}

fn is_ident(key: &str) -> bool {
    let mut chars = key.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn quoted(key: &str) -> String {
    serde_json::to_string(key).unwrap_or_default()
}

fn accessor(key: &str) -> String {
    if is_ident(key) { format!(".{key}") } else { format!(".{}", quoted(key)) }
}

// The byte index of the quote that closes the string `s` starts with.
fn closing_quote(s: &str) -> Option<usize> {
    let mut escaped = false;
    s.char_indices().skip(1).find_map(|(at, c)| {
        let closing = c == '"' && !escaped;
        escaped = c == '\\' && !escaped;
        closing.then_some(at)
    })
}

fn parse_line(text: &str) -> Parsed {
    let trimmed = text.trim_start_matches(' ');
    let indent = text.len() - trimmed.len();
    let (mut key, mut key_cols) = (None, None);
    let mut rest = trimmed;
    if trimmed.starts_with('"')
        && let Some(end) = closing_quote(trimmed)
        && let Some(tail) = trimmed[end + 1..].strip_prefix(": ")
        && let Ok(k) = serde_json::from_str::<String>(&trimmed[..=end])
    {
        key = Some(k);
        key_cols = Some(indent..indent + trimmed[..=end].chars().count() + 1);
        rest = tail;
    }
    Parsed {
        indent,
        key,
        key_cols,
        rest: rest.trim_end().strip_suffix(',').unwrap_or(rest.trim_end()).to_string(),
    }
}

fn is_scalar(value: &str) -> bool {
    value.starts_with(|c: char| c == '"' || c == '-' || c.is_ascii_digit())
        || ["true", "false", "null"].contains(&value)
}

fn segment(p: &Parsed) -> Option<Seg> {
    // The root container (indent 0) is not an element of anything.
    (p.indent > 0).then(|| p.key.clone().map_or(Seg::Index, Seg::Key))
}

// The path from the record root to `clicked`, which is the content of `line` of the pretty-printed `doc`.
fn path_segs(doc: &Document, line: usize, clicked: &Parsed) -> Option<Vec<Seg>> {
    let mut segs: Vec<Seg> = segment(clicked).into_iter().collect();
    let (mut indent, mut at) = (clicked.indent, line);
    while indent > 0 {
        let (j, parent) = (0..at).rev().find_map(|j| {
            let p = parse_line(&doc.plain_line(j)?);
            (p.indent < indent).then_some((j, p))
        })?;
        segs.extend(segment(&parent));
        (indent, at) = (parent.indent, j);
    }
    segs.reverse();
    Some(segs)
}

// Whether column `col` of line `line` of `doc` is on the key (and its colon) rather than on the value.
pub fn on_key(doc: &Document, line: usize, col: usize) -> bool {
    doc.plain_line(line)
        .is_some_and(|text| parse_line(&text).key_cols.is_some_and(|cols| cols.contains(&col)))
}

// The scalar on `line` of the pretty-printed `doc`, or None for containers, closing brackets and
// out-of-range lines.
pub fn pick(doc: &Document, line: usize) -> Option<Term> {
    let clicked = parse_line(&doc.plain_line(line)?);
    if !is_scalar(&clicked.rest) {
        return None;
    }
    let segs = path_segs(doc, line, &clicked)?;
    Some(term(&segs, clicked.rest))
}

fn keys(segs: &[Seg]) -> String {
    segs.iter()
        .map(|s| match s {
            Seg::Key(k) => accessor(k),
            Seg::Index => "[]".to_string(),
        })
        .collect()
}

// Splits the path at each array level: `.a[].b[].c` becomes any(.a[]; any(.b[]; .c == v)).
fn term(segs: &[Seg], literal: String) -> Term {
    match segs.iter().position(|s| matches!(s, Seg::Index)) {
        None => Term::Eq { path: if segs.is_empty() { ".".into() } else { keys(segs) }, literal },
        Some(i) => {
            let base = keys(&segs[..i]);
            let array = format!("{}[]", if base.is_empty() { "." } else { &base });
            Term::Any { array, inner: Box::new(term(&segs[i + 1..], literal)) }
        }
    }
}

// A code character of a jq program with the parenthesis depth around it.
struct Code {
    at: usize,
    ch: char,
    depth: usize,
}

// The characters of `s` that are jq code: string contents (but not `\(...)` interpolations) and comments are
// left out, the quotes and the interpolation parentheses too.
fn code_chars(s: &str) -> Vec<Code> {
    #[derive(PartialEq)]
    enum Frame {
        Str,
        Interp,
        Paren,
    }
    let (mut stack, mut out) = (Vec::new(), Vec::new());
    let mut chars = s.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let depth = stack.iter().filter(|f| **f != Frame::Str).count();
        if stack.last() == Some(&Frame::Str) {
            match ch {
                '\\' if chars.peek().is_some_and(|&(_, n)| n == '(') => {
                    chars.next();
                    stack.push(Frame::Interp);
                }
                '\\' => {
                    chars.next();
                }
                '"' => {
                    stack.pop();
                }
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => stack.push(Frame::Str),
            '(' => {
                out.push(Code { at, ch, depth });
                stack.push(Frame::Paren);
            }
            ')' => {
                if stack.pop() != Some(Frame::Interp) {
                    out.push(Code { at, ch, depth: depth.saturating_sub(1) });
                }
            }
            '#' => while chars.next_if(|&(_, n)| n != '\n').is_some() {},
            _ => out.push(Code { at, ch, depth }),
        }
    }
    out
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.')
}

// Whether `x` binds looser than `and`, so it needs parentheses to be and-ed.
fn needs_parens(x: &str) -> bool {
    let code = code_chars(x);
    code.iter().enumerate().any(|(i, c)| {
        let prev = i.checked_sub(1).map(|p| &code[p]);
        let next = code.get(i + 1);
        let adjacent = |o: Option<&Code>| o.filter(|o| o.at.abs_diff(c.at) == 1).map(|o| o.ch);
        c.depth == 0
            && match c.ch {
                '|' | ',' => true,
                '/' => adjacent(next) == Some('/'),
                '=' => adjacent(next) != Some('=') && !matches!(adjacent(prev), Some('=' | '!' | '<' | '>')),
                'o' => {
                    adjacent(next) == Some('r')
                        && !adjacent(prev).is_some_and(is_word_char)
                        && !x[c.at + 2..].starts_with(is_word_char)
                }
                _ => false,
            }
    })
}

// The index of the `)` that closes the `(` at byte `open`, among the code characters of one text.
fn matching_close(code: &[Code], open: usize) -> Option<usize> {
    let mut opens = Vec::new();
    for c in code {
        if c.ch == '(' {
            opens.push(c.at);
        } else if c.ch == ')' && opens.pop() == Some(open) {
            return Some(c.at);
        }
    }
    None
}

// The text up to the first top-level pipe (`|=` is an update operator, not a pipe).
fn first_stage(query: &str) -> &str {
    let code = code_chars(query);
    let pipe = code.iter().enumerate().find(|(i, c)| {
        let assign = code.get(i + 1).is_some_and(|n| n.at == c.at + 1 && n.ch == '=');
        c.ch == '|' && c.depth == 0 && !assign
    });
    query[..pipe.map_or(query.len(), |(_, c)| c.at)].trim_end()
}

// When `stage` is exactly `select(X)`: X.
fn select_arg(stage: &str) -> Option<&str> {
    let after = stage.strip_prefix("select")?;
    let open = stage.len() - after.trim_start().len();
    after.trim_start().starts_with('(').then_some(())?;
    (matching_close(&code_chars(stage), open)? + 1 == stage.len())
        .then(|| stage[open + 1..stage.len() - 1].trim())
}

// The pieces of `x` between its top-level `and` words (`x` binds no looser than `and`).
fn conjuncts(x: &str) -> Vec<&str> {
    let code = code_chars(x);
    let is_and = |i: usize| {
        let at = code[i].at;
        let word =
            |k: usize| code.get(i + k).is_some_and(|c| c.at == at + k && c.ch == char::from(b"and"[k]));
        code[i].depth == 0
            && word(0)
            && word(1)
            && word(2)
            && !x[..at].ends_with(is_word_char)
            && !x[at + 3..].starts_with(is_word_char)
    };
    let (mut pieces, mut from) = (Vec::new(), 0);
    for i in 0..code.len() {
        if is_and(i) {
            pieces.push(x[from..code[i].at].trim());
            from = code[i].at + 3;
        }
    }
    pieces.push(x[from..].trim());
    pieces
}

// `any(<array>; <inner>)` -> (array, inner).
fn any_parts(piece: &str) -> Option<(&str, &str)> {
    let body = piece.strip_prefix("any(")?.strip_suffix(')')?;
    // The `(` after `any` must be closed by that last `)`, not earlier (`any(a; b) and any(c; d)`).
    (matching_close(&code_chars(piece), 3)? + 1 == piece.len()).then_some(())?;
    let semi = code_chars(body).iter().find(|c| c.ch == ';' && c.depth == 0)?.at;
    Some((body[..semi].trim(), body[semi + 1..].trim()))
}

// `x and term`, folding `term` into the `any(...)` over the same array when there is one, so that both
// conditions hold for the same element.
fn and_term(x: &str, term: &Term) -> String {
    if x.is_empty() {
        return term.render();
    }
    if needs_parens(x) {
        return format!("({x}) and {}", term.render());
    }
    if let Term::Any { array, inner } = term {
        let pieces = conjuncts(x);
        let target = pieces.iter().position(|p| any_parts(p).is_some_and(|(a, _)| a == array));
        if let Some(i) = target {
            let (_, y) = any_parts(pieces[i]).unwrap_or_default();
            let merged = format!("any({array}; {})", and_term(y, inner));
            let joined: Vec<String> = pieces
                .iter()
                .enumerate()
                .map(|(k, p)| if k == i { merged.clone() } else { (*p).to_string() })
                .collect();
            return joined.join(" and ");
        }
    }
    format!("{x} and {}", term.render())
}

// `x` without `term` when `x` has it: as one of its `and` conditions, or for a term on an array element, inside
// the `any(...)` over the same array (which goes away with its last condition). None when `x` does not have it.
// The conditions joined by `and`; a single one needs no parentheses around it (they were put there to and it).
fn join_conditions(pieces: &[&str]) -> String {
    if let [only] = pieces
        && let Some(inner) = only.strip_prefix('(').and_then(|r| r.strip_suffix(')'))
        && matching_close(&code_chars(only), 0) == Some(only.len() - 1)
    {
        return inner.trim().to_string();
    }
    pieces.join(" and ")
}

fn without_term(x: &str, term: &Term) -> Option<String> {
    if x.is_empty() || needs_parens(x) {
        return None;
    }
    let pieces = conjuncts(x);
    let rendered = term.render();
    if let Some(i) = pieces.iter().position(|p| *p == rendered) {
        let kept: Vec<&str> = pieces.iter().enumerate().filter(|(k, _)| *k != i).map(|(_, p)| *p).collect();
        return Some(join_conditions(&kept));
    }
    let Term::Any { array, inner } = term else { return None };
    pieces.iter().enumerate().find_map(|(i, piece)| {
        let (a, y) = any_parts(piece).filter(|(a, _)| a == array)?;
        let rest = without_term(y, inner)?;
        let replaced = if rest.is_empty() { None } else { Some(format!("any({a}; {rest})")) };
        let kept: Vec<&str> = pieces
            .iter()
            .enumerate()
            .filter_map(|(k, p)| if k == i { replaced.as_deref() } else { Some(*p) })
            .collect();
        Some(join_conditions(&kept))
    })
}

// What follows the first stage of `query`, without the pipe between them.
fn after_first_stage(query: &str) -> &str {
    let rest = query[first_stage(query).len()..].trim_start();
    rest.strip_prefix('|').map_or(rest, str::trim_start)
}

// Adds `term` to a query that sees one record: a select that is the first stage takes it as an extra `and`
// condition, otherwise a new select goes in front. When that select has the term already it is taken out
// instead, and the select with it when it was the last condition.
fn constrain(query: &str, term: &Term) -> String {
    if query.is_empty() {
        return format!("select({})", term.render());
    }
    let stage = first_stage(query);
    match select_arg(stage) {
        Some(x) => match without_term(x, term) {
            Some(rest) if rest.is_empty() => after_first_stage(query).to_string(),
            Some(rest) => format!("select({rest}){}", &query[stage.len()..]),
            None => format!("select({}){}", and_term(x, term), &query[stage.len()..]),
        },
        None => format!("select({}) | {query}", term.render()),
    }
}

// The query without a leading `.[] |`.
fn without_iteration(query: &str) -> &str {
    let stage = first_stage(query);
    if stage != ".[]" {
        return query;
    }
    query[stage.len()..].trim_start().strip_prefix('|').map_or("", str::trim_start)
}

// The query with `term` added as a constraint that filters the input before anything else touches it (or taken
// out again, when it is there). When
// the input is an array (a slurped stream), its elements are the records: a leading `.[] |` is kept or added
// and everything after it is treated as for a stream of records.
pub fn add_constraint(query: &str, term: &Term) -> String {
    let query = query.trim();
    match term {
        Term::Any { array, inner } if array == ".[]" => {
            let constrained = constrain(without_iteration(query), inner);
            if constrained.is_empty() { ".[]".to_string() } else { format!(".[] | {constrained}") }
        }
        _ => constrain(query, term),
    }
}

// What a double-click on a key of the input pane asks for: that key's value from every record in the output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Projection {
    // The input is an array whose elements are the records (a slurped stream).
    root_array: bool,
    // The key names from the clicked key up to the record root, array levels left out.
    names: Vec<String>,
    // The value to project: `.a.b`, or `[.a[].b]` when the path runs through arrays.
    expr: String,
}

// The key on `line` of the pretty-printed `doc` (its value may be anything), or None when the line has no key.
pub fn pick_key(doc: &Document, line: usize) -> Option<Projection> {
    let clicked = parse_line(&doc.plain_line(line)?);
    clicked.key.as_ref()?;
    let segs = path_segs(doc, line, &clicked)?;
    let root_array = matches!(segs.first(), Some(Seg::Index));
    let segs = if root_array { &segs[1..] } else { &segs[..] };
    let names = segs
        .iter()
        .rev()
        .filter_map(|s| match s {
            Seg::Key(k) => Some(k.clone()),
            Seg::Index => None,
        })
        .collect();
    let path = keys(segs);
    let path = if path.starts_with('[') { format!(".{path}") } else { path };
    let expr = if segs.iter().any(|s| matches!(s, Seg::Index)) { format!("[{path}]") } else { path };
    Some(Projection { root_array, names, expr })
}

// Between the key names of a path in a projection's name: `a.b.c.order`.
const NAME_SEP: &str = ".";

// The index just after the last top-level pipe of `query`, or 0.
fn last_stage_start(query: &str) -> usize {
    let code = code_chars(query);
    let (mut nest, mut start) = (0_usize, 0);
    for (i, c) in code.iter().enumerate() {
        match c.ch {
            '(' | '[' | '{' => nest += 1,
            ')' | ']' | '}' => nest = nest.saturating_sub(1),
            '|' if nest == 0 && !code.get(i + 1).is_some_and(|n| n.at == c.at + 1 && n.ch == '=') => {
                start = c.at + 1;
            }
            _ => {}
        }
    }
    start
}

// One `name: value` entry of an object construction.
struct Entry<'a> {
    raw: &'a str,
    name: String,
    value: &'a str,
}

fn entry(piece: &str) -> Option<Entry<'_>> {
    let raw = piece.trim();
    let (name, rest) = if raw.starts_with('"') {
        let end = closing_quote(raw)?;
        (serde_json::from_str::<String>(&raw[..=end]).ok()?, &raw[end + 1..])
    } else {
        let end = raw.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
        (raw[..end].to_string(), &raw[end..])
    };
    let value = rest.trim_start().strip_prefix(':')?.trim();
    (!name.is_empty() && !value.is_empty()).then_some(Entry { raw, name, value })
}

// The entries of `stage` when it is exactly an object construction `{name: value, ...}` of plain entries.
fn object_entries(stage: &str) -> Option<Vec<Entry<'_>>> {
    let code = code_chars(stage);
    let mut nest = 0_usize;
    let closes_last = code.iter().enumerate().find_map(|(i, c)| {
        match c.ch {
            '(' | '[' | '{' => nest += 1,
            ')' | ']' | '}' => nest = nest.saturating_sub(1),
            _ => {}
        }
        (nest == 0).then_some(i == code.len() - 1 && c.ch == '}' && c.at == stage.len() - 1)
    })?;
    if !closes_last || !stage.starts_with('{') {
        return None;
    }
    let body = &stage[1..stage.len() - 1];
    if body.trim().is_empty() {
        return Some(Vec::new());
    }
    let (mut nest, mut from, mut pieces) = (0_usize, 0, Vec::new());
    for c in code_chars(body) {
        match c.ch {
            '(' | '[' | '{' => nest += 1,
            ')' | ']' | '}' => nest = nest.saturating_sub(1),
            ',' if nest == 0 => {
                pieces.push(&body[from..c.at]);
                from = c.at + 1;
            }
            _ => {}
        }
    }
    pieces.push(&body[from..]);
    pieces.into_iter().map(entry).collect()
}

// `name` as an object key: bare when it is an identifier, quoted otherwise.
fn key_text(name: &str) -> String {
    if is_ident(name) { name.to_string() } else { quoted(name) }
}

// The name for a projected key that no entry in `used` has: the key itself, or when that is taken, the key
// behind its ancestors' abbreviated names (`c.order`, `b.c.order`, `a.b.c.order`), with one letter each first
// and then more.
fn free_name(names: &[String], used: &[&str]) -> String {
    let free = |n: &str| !used.contains(&n);
    let leaf = names.first().map_or("", String::as_str);
    if free(leaf) {
        return leaf.to_string();
    }
    let ancestors = names.get(1..).unwrap_or_default();
    let longest = ancestors.iter().map(|a| a.chars().count()).max().unwrap_or(0);
    for letters in 1..=longest {
        for depth in 1..=ancestors.len() {
            let mut parts: Vec<String> =
                ancestors[..depth].iter().rev().map(|a| a.chars().take(letters).collect()).collect();
            parts.push(leaf.to_string());
            let name = parts.join(NAME_SEP);
            if free(&name) {
                return name;
            }
        }
    }
    // At most `used.len()` suffixes are taken, so one of the first `used.len() + 1` is free.
    (2..=used.len() + 2).map(|k| format!("{leaf}_{k}")).find(|n| free(n)).unwrap_or_default()
}

// `query` with the projection added to its last stage when that is an object construction of plain entries
// (or removed from it when it is there already), else as a new last stage `| {name: value}`.
fn project(query: &str, p: &Projection) -> String {
    let tail = &query[last_stage_start(query)..];
    let head = &query[..query.len() - tail.trim_start().len()];
    let stage = tail.trim();
    let new_entry = |used: &[&str]| format!("{}: {}", key_text(&free_name(&p.names, used)), p.expr);
    let Some(entries) = object_entries(stage) else {
        let new = format!("{{{}}}", new_entry(&[]));
        return if query.is_empty() {
            new
        } else if stage.is_empty() {
            format!("{query} {new}")
        } else {
            format!("{query} | {new}")
        };
    };
    if let Some(at) = entries.iter().position(|e| e.value == p.expr) {
        let kept: Vec<&str> =
            entries.iter().enumerate().filter(|(i, _)| *i != at).map(|(_, e)| e.raw).collect();
        if kept.is_empty() {
            return head.trim_end().strip_suffix('|').unwrap_or(head).trim_end().to_string();
        }
        return format!("{head}{{{}}}", kept.join(", "));
    }
    let used: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    let body = stage[1..stage.len() - 1].trim_end();
    let separator = if entries.is_empty() { "" } else { ", " };
    format!("{head}{{{}{separator}{}}}", body.trim_start(), new_entry(&used))
}

// The query with the key's value added to the output as `{name: value}`, which is the last stage; a
// projection that is there already is removed instead. When the input is an array its elements are the records:
// a leading `.[] |` is kept or added, as for a constraint.
pub fn add_projection(query: &str, p: &Projection) -> String {
    let query = query.trim();
    if !p.root_array {
        return project(query, p);
    }
    let projected = project(without_iteration(query), p);
    if projected.is_empty() { ".[]".to_string() } else { format!(".[] | {projected}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRETTY: &str = r#"{
  "users": [
    {
      "name": "bob",
      "tags": [
        "a",
        "b"
      ],
      "odd key": 1,
      "nested": {
        "ok": true
      }
    }
  ],
  "count": 2
}"#;

    const RECORDS: &str = r#"{
  "name": "ann",
  "age": 31,
  "addr": {
    "city": "Gent"
  }
}
{
  "name": "bob",
  "age": 27,
  "addr": {
    "city": "Brugge"
  }
}"#;

    // The constraint for the first line containing `needle`, as jq text.
    fn picked(text: &str, needle: &str) -> Option<String> {
        term_at(text, needle).map(|t| t.render())
    }

    fn term_at(text: &str, needle: &str) -> Option<Term> {
        let doc = Document::plain(text);
        let line = text.lines().position(|l| l.contains(needle)).unwrap();
        pick(&doc, line)
    }

    fn eq(path: &str, literal: &str) -> Term {
        Term::Eq { path: path.into(), literal: literal.into() }
    }

    fn any(array: &str, inner: Term) -> Term {
        Term::Any { array: array.into(), inner: Box::new(inner) }
    }

    fn add(query: &str, term: &Term) -> String {
        add_constraint(query, term)
    }

    #[test]
    fn keys_are_full_paths_from_the_record_root() {
        assert_eq!(picked(RECORDS, "Gent").as_deref(), Some(".addr.city == \"Gent\""));
        assert_eq!(picked(RECORDS, "\"age\": 27").as_deref(), Some(".age == 27"));
    }

    #[test]
    fn each_record_of_a_stream_is_its_own_root() {
        let second = RECORDS.lines().position(|l| l.contains("Brugge")).unwrap();
        let doc = Document::plain(RECORDS);
        assert_eq!(pick(&doc, second).unwrap(), eq(".addr.city", "\"Brugge\""));
        assert_eq!(pick(&doc, 1).unwrap(), eq(".name", "\"ann\""));
    }

    #[test]
    fn odd_keys_are_quoted() {
        let t = term_at("{\n  \"odd key\": 1\n}", "odd").unwrap();
        assert_eq!(t, eq(".\"odd key\"", "1"));
    }

    #[test]
    fn values_inside_arrays_become_any() {
        assert_eq!(picked(PRETTY, "\"name\"").as_deref(), Some("any(.users[]; .name == \"bob\")"));
        assert_eq!(picked(PRETTY, "\"ok\"").as_deref(), Some("any(.users[]; .nested.ok == true)"));
        assert_eq!(picked(PRETTY, "\"odd key\"").as_deref(), Some("any(.users[]; .\"odd key\" == 1)"));
    }

    #[test]
    fn scalar_array_elements_and_nested_arrays() {
        assert_eq!(picked(PRETTY, "\"b\"").as_deref(), Some("any(.users[]; any(.tags[]; . == \"b\"))"));
        assert_eq!(
            picked("{\n  \"tags\": [\n    \"a\"\n  ]\n}", "\"a\"").as_deref(),
            Some("any(.tags[]; . == \"a\")")
        );
        assert_eq!(picked(PRETTY, "\"count\"").as_deref(), Some(".count == 2"));
    }

    #[test]
    fn bare_scalars_and_root_arrays() {
        assert_eq!(picked("5", "5").as_deref(), Some(". == 5"));
        assert_eq!(picked("[\n  1,\n  2\n]", "2").as_deref(), Some("any(.[]; . == 2)"));
        assert_eq!(
            picked("[\n  {\n    \"a\": null\n  }\n]", "\"a\"").as_deref(),
            Some("any(.[]; .a == null)")
        );
    }

    #[test]
    fn containers_and_closing_lines_are_not_values() {
        assert_eq!(picked(PRETTY, "\"users\""), None);
        assert_eq!(picked(PRETTY, "\"tags\""), None);
        assert_eq!(picked(PRETTY, "  ],"), None);
        assert_eq!(pick(&Document::plain(PRETTY), 99), None);
    }

    #[test]
    fn keys_with_escapes_and_colons_are_read_whole() {
        let text = "{\n  \"a\\\": b\": \"x: y\"\n}";
        assert_eq!(term_at(text, "x: y").unwrap(), eq(".\"a\\\": b\"", "\"x: y\""));
    }

    #[test]
    fn an_empty_query_becomes_a_select() {
        assert_eq!(add("", &eq(".addr.city", "\"Brugge\"")), "select(.addr.city == \"Brugge\")");
        assert_eq!(add("  ", &eq(".age", "27")), "select(.age == 27)");
    }

    #[test]
    fn a_new_select_goes_in_front_of_the_query() {
        let age = eq(".age", "27");
        assert_eq!(add(".name", &age), "select(.age == 27) | .name");
        assert_eq!(add(".users[] | .name", &age), "select(.age == 27) | .users[] | .name");
        assert_eq!(
            add(".name | select(. != \"x\")", &age),
            "select(.age == 27) | .name | select(. != \"x\")"
        );
    }

    #[test]
    fn a_first_select_takes_an_extra_and() {
        let age = eq(".age", "27");
        assert_eq!(
            add("select(.addr.city == \"Brugge\") | .name", &age),
            "select(.addr.city == \"Brugge\" and .age == 27) | .name"
        );
        assert_eq!(add("select(.a == 1)", &age), "select(.a == 1 and .age == 27)");
        assert_eq!(add("select (.a == 1) | .x", &age), "select(.a == 1 and .age == 27) | .x");
        assert_eq!(add("select(.a) | select(.b) | .x", &age), "select(.a and .age == 27) | select(.b) | .x");
    }

    #[test]
    fn a_select_that_binds_looser_than_and_is_parenthesised() {
        let age = eq(".age", "27");
        assert_eq!(add("select(.a or .b) | .name", &age), "select((.a or .b) and .age == 27) | .name");
        assert_eq!(add("select(.a // .c)", &age), "select((.a // .c) and .age == 27)");
        assert_eq!(add("select(.a | f)", &age), "select((.a | f) and .age == 27)");
        assert_eq!(
            add("select(.a != 1 and .c >= 3 and .d == 4)", &age),
            "select(.a != 1 and .c >= 3 and .d == 4 and .age == 27)"
        );
        assert_eq!(add("select(.color == \"or\")", &age), "select(.color == \"or\" and .age == 27)");
    }

    #[test]
    fn strings_parentheses_and_update_operators_do_not_confuse_the_scan() {
        let age = eq(".age", "27");
        assert_eq!(add("select(.a == \")\")", &age), "select(.a == \")\" and .age == 27)");
        assert_eq!(add("select(.a == \"x and y\")", &age), "select(.a == \"x and y\" and .age == 27)");
        assert_eq!(add("select(.a | test(\"x(\"))", &age), "select((.a | test(\"x(\")) and .age == 27)");
        assert_eq!(add("select(.a == \"\\(.x)\")", &age), "select(.a == \"\\(.x)\" and .age == 27)");
        assert_eq!(add("select(.a) |= 1", &age), "select(.age == 27) | select(.a) |= 1");
        assert_eq!(add(".a |= 1 | .b", &age), "select(.age == 27) | .a |= 1 | .b");
        assert_eq!(add("myselect(.a)", &age), "select(.age == 27) | myselect(.a)");
        assert_eq!(add("map(select(.a))", &age), "select(.age == 27) | map(select(.a))");
        assert_eq!(add("select(.a) + 1", &age), "select(.age == 27) | select(.a) + 1");
    }

    #[test]
    fn a_condition_on_the_same_array_is_merged_into_its_any() {
        let id = any(".orders[]", eq(".id", "2"));
        assert_eq!(
            add("select(any(.orders[]; .total == 9)) | .id", &id),
            "select(any(.orders[]; .total == 9 and .id == 2)) | .id"
        );
        assert_eq!(
            add("select(.name == \"x\" and any(.orders[]; .total == 9))", &id),
            "select(.name == \"x\" and any(.orders[]; .total == 9 and .id == 2))"
        );
        let d = any(".a[]", any(".b[]", eq(".d", "2")));
        assert_eq!(
            add("select(any(.a[]; any(.b[]; .c == 1)))", &d),
            "select(any(.a[]; any(.b[]; .c == 1 and .d == 2)))"
        );
    }

    #[test]
    fn a_condition_on_another_array_or_a_looser_select_is_and_ed_on() {
        let tag = any(".tags[]", eq(".", "\"b\""));
        assert_eq!(
            add("select(any(.orders[]; .total == 9))", &tag),
            "select(any(.orders[]; .total == 9) and any(.tags[]; . == \"b\"))"
        );
        let id = any(".orders[]", eq(".id", "2"));
        assert_eq!(
            add("select(.a or any(.orders[]; .total == 9))", &id),
            "select((.a or any(.orders[]; .total == 9)) and any(.orders[]; .id == 2))"
        );
        assert_eq!(
            add("select(any(.orders[]; .total == 9) and any(.tags[]; . == \"b\"))", &id),
            "select(any(.orders[]; .total == 9 and .id == 2) and any(.tags[]; . == \"b\"))"
        );
        assert_eq!(
            add("select(any(.x[]; .a) and any(.orders[]; .b))", &eq(".c", "1")),
            "select(any(.x[]; .a) and any(.orders[]; .b) and .c == 1)"
        );
    }

    #[test]
    fn the_elements_of_a_root_array_are_the_records() {
        let age = any(".[]", eq(".age", "27"));
        assert_eq!(add("", &age), ".[] | select(.age == 27)");
        assert_eq!(add(".[]", &age), ".[] | select(.age == 27)");
        assert_eq!(add(".[] | .name", &age), ".[] | select(.age == 27) | .name");
        assert_eq!(
            add(".[] | select(.name == \"bob\") | .name", &age),
            ".[] | select(.name == \"bob\" and .age == 27) | .name"
        );
        assert_eq!(
            add(".[] | .name | select(. != \"x\")", &age),
            ".[] | select(.age == 27) | .name | select(. != \"x\")"
        );
        assert_eq!(add(".[] |= 1", &age), ".[] | select(.age == 27) | .[] |= 1");
        // A query for the whole array is prefixed as well.
        assert_eq!(add("map(.name)", &age), ".[] | select(.age == 27) | map(.name)");
    }

    #[test]
    fn root_array_elements_can_be_scalars_or_hold_arrays() {
        assert_eq!(add("", &any(".[]", eq(".", "2"))), ".[] | select(. == 2)");
        let id = any(".[]", any(".orders[]", eq(".id", "2")));
        assert_eq!(
            add(".[] | select(any(.orders[]; .total == 9)) | .id", &id),
            ".[] | select(any(.orders[]; .total == 9 and .id == 2)) | .id"
        );
        assert_eq!(add("", &id), ".[] | select(any(.orders[]; .id == 2))");
    }

    fn project_at(text: &str, needle: &str) -> Projection {
        let doc = Document::plain(text);
        let line = text.lines().position(|l| l.contains(needle)).unwrap();
        pick_key(&doc, line).unwrap()
    }

    fn proj(query: &str, text: &str, needle: &str) -> String {
        add_projection(query, &project_at(text, needle))
    }

    const NESTED: &str = r#"{
  "id": 1,
  "user": {
    "id": 7,
    "name": "x"
  },
  "order": {
    "id": 9
  },
  "orders": [
    {
      "id": 2,
      "lines": [
        {
          "sku": "s"
        }
      ]
    }
  ]
}"#;

    #[test]
    fn a_key_is_projected_by_its_full_path() {
        assert_eq!(proj("", NESTED, "\"name\""), "{name: .user.name}");
        assert_eq!(proj("", NESTED, "\"user\""), "{user: .user}");
        assert_eq!(proj("", "{\n  \"odd key\": 1\n}", "odd"), "{\"odd key\": .\"odd key\"}");
    }

    #[test]
    fn keys_inside_arrays_are_collected() {
        assert_eq!(proj("", NESTED, "\"sku\""), "{sku: [.orders[].lines[].sku]}");
        assert_eq!(proj("", NESTED, "\"orders\""), "{orders: .orders}");
    }

    #[test]
    fn a_projection_goes_last_and_is_extended() {
        assert_eq!(proj("select(.a == 1)", NESTED, "\"name\""), "select(.a == 1) | {name: .user.name}");
        assert_eq!(
            proj("select(.a == 1) | {name: .user.name}", NESTED, "\"sku\""),
            "select(.a == 1) | {name: .user.name, sku: [.orders[].lines[].sku]}"
        );
        assert_eq!(proj("{name: .user.name}", NESTED, "\"user\""), "{name: .user.name, user: .user}");
    }

    #[test]
    fn a_projection_that_is_there_is_taken_out() {
        let q = "select(.a == 1) | {name: .user.name, user: .user}";
        assert_eq!(proj(q, NESTED, "\"name\""), "select(.a == 1) | {user: .user}");
        assert_eq!(proj("select(.a == 1) | {name: .user.name}", NESTED, "\"name\""), "select(.a == 1)");
        assert_eq!(proj("{name: .user.name}", NESTED, "\"name\""), "");
    }

    #[test]
    fn a_stage_that_is_not_plain_entries_gets_a_new_stage() {
        assert_eq!(proj(".users[] | .name", NESTED, "\"name\""), ".users[] | .name | {name: .user.name}");
        assert_eq!(proj("{id}", NESTED, "\"name\""), "{id} | {name: .user.name}");
        assert_eq!(proj("{a: 1}.a", NESTED, "\"name\""), "{a: 1}.a | {name: .user.name}");
        assert_eq!(proj("select(.a)|", NESTED, "\"name\""), "select(.a)| {name: .user.name}");
    }

    #[test]
    fn pipes_and_commas_inside_entries_do_not_split_them() {
        assert_eq!(
            proj("{a: (.x | f), b: [1, 2]}", NESTED, "\"name\""),
            "{a: (.x | f), b: [1, 2], name: .user.name}"
        );
        assert_eq!(proj("{\"a,b\": \"|\"}", NESTED, "\"name\""), "{\"a,b\": \"|\", name: .user.name}");
    }

    #[test]
    fn a_name_in_use_gets_its_ancestors_abbreviated() {
        let q = proj("", NESTED, "\"id\": 7");
        assert_eq!(q, "{id: .user.id}");
        let q = proj(&q, NESTED, "\"id\": 9");
        assert_eq!(q, "{id: .user.id, \"o.id\": .order.id}");
        let q = proj(&q, NESTED, "\"id\": 2");
        assert_eq!(q, "{id: .user.id, \"o.id\": .order.id, \"or.id\": [.orders[].id]}");
    }

    #[test]
    fn abbreviations_grow_when_they_clash() {
        let text = "{\n  \"ab\": {\n    \"id\": 1\n  },\n  \"ac\": {\n    \"id\": 2\n  },\n  \"id\": 3\n}";
        let q = proj("{id: .id}", text, "\"id\": 1");
        assert_eq!(q, "{id: .id, \"a.id\": .ab.id}");
        let q = proj(&q, text, "\"id\": 2");
        assert_eq!(q, "{id: .id, \"a.id\": .ab.id, \"ac.id\": .ac.id}");
    }

    #[test]
    fn a_root_array_projects_its_elements() {
        let text = "[\n  {\n    \"a\": 1\n  }\n]";
        assert_eq!(proj("", text, "\"a\""), ".[] | {a: .a}");
        assert_eq!(proj(".[] | select(.a == 1)", text, "\"a\""), ".[] | select(.a == 1) | {a: .a}");
        assert_eq!(proj(".[] | {a: .a}", text, "\"a\""), ".[]");
        let text = "[\n  [\n    {\n      \"a\": 1\n    }\n  ]\n]";
        assert_eq!(proj("", text, "\"a\""), ".[] | {a: [.[].a]}");
    }

    #[test]
    fn a_constraint_after_a_projection_goes_in_front() {
        let q = proj("", NESTED, "\"name\"");
        assert_eq!(add(&q, &eq(".id", "1")), "select(.id == 1) | {name: .user.name}");
    }

    #[test]
    fn only_keys_are_projected() {
        let doc = Document::plain(NESTED);
        assert!(pick_key(&doc, 0).is_none(), "the root brace has no key");
        assert!(pick_key(&doc, 99).is_none());
        let text = "[\n  1\n]";
        assert!(pick_key(&Document::plain(text), 1).is_none(), "array elements have no key");
    }

    #[test]
    fn the_key_ends_at_its_colon() {
        let doc = Document::plain(NESTED);
        // Line 4 is `    "name": "x"`: the key and colon are columns 4..=10.
        let hit = |col| on_key(&doc, 4, col);
        assert!(!hit(3) && hit(4) && hit(10) && !hit(11) && !hit(14) && !hit(40));
        assert!(!on_key(&doc, 0, 0), "the root brace");
        assert!(on_key(&doc, 2, 2), "a container key counts too");
    }

    #[test]
    fn a_condition_that_is_there_is_taken_out() {
        let name = eq(".name", "\"bob\"");
        assert_eq!(add("select(.name == \"bob\" and .age == 27) | .x", &name), "select(.age == 27) | .x");
        assert_eq!(
            add("select(.age == 27 and .name == \"bob\" and .a == 1)", &name),
            "select(.age == 27 and .a == 1)"
        );
        // The last condition takes the select with it.
        assert_eq!(add("select(.name == \"bob\") | .x | .y", &name), ".x | .y");
        assert_eq!(add("select(.name == \"bob\")", &name), "");
        // Only a condition of the first select counts, and only a whole one.
        assert_eq!(
            add(".x | select(.name == \"bob\")", &name),
            "select(.name == \"bob\") | .x | select(.name == \"bob\")"
        );
        assert_eq!(
            add("select(.name == \"bobby\")", &name),
            "select(.name == \"bobby\" and .name == \"bob\")"
        );
    }

    #[test]
    fn a_condition_inside_an_any_is_taken_out_of_it() {
        let a = any(".orders[]", eq(".id", "2"));
        let both = "select(any(.orders[]; .total == 9 and .id == 2) and .n == 1)";
        assert_eq!(add(both, &a), "select(any(.orders[]; .total == 9) and .n == 1)");
        assert_eq!(add("select(any(.orders[]; .id == 2) and .n == 1)", &a), "select(.n == 1)");
        assert_eq!(add("select(any(.orders[]; .id == 2))", &a), "");
        let nested = any(".a[]", any(".b[]", eq(".c", "1")));
        assert_eq!(
            add("select(any(.a[]; any(.b[]; .c == 1 and .d == 2)))", &nested),
            "select(any(.a[]; any(.b[]; .d == 2)))"
        );
        // Another array's any() is left alone.
        assert_eq!(
            add("select(any(.other[]; .id == 2))", &a),
            "select(any(.other[]; .id == 2) and any(.orders[]; .id == 2))"
        );
    }

    #[test]
    fn a_condition_is_taken_out_of_a_select_that_needed_parentheses_once() {
        let age = eq(".age", "27");
        let q = add("select(.a == 1 or .b == 2)", &age);
        assert_eq!(q, "select((.a == 1 or .b == 2) and .age == 27)");
        assert_eq!(add(&q, &age), "select(.a == 1 or .b == 2)");
    }

    #[test]
    fn taking_the_last_condition_out_of_a_root_array_query_keeps_the_iteration() {
        let t = any(".[]", eq(".a", "1"));
        assert_eq!(add(".[] | select(.a == 1 and .b == 2) | .x", &t), ".[] | select(.b == 2) | .x");
        assert_eq!(add(".[] | select(.a == 1) | .x", &t), ".[] | .x");
        assert_eq!(add(".[] | select(.a == 1)", &t), ".[]");
    }
}
