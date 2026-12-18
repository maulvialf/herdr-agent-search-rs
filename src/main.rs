//! agent-search: drop-in Rust replacement for herdr-agent-search's search.py.
//!
//! Usage: agent-search [--supersede] [--no-history | --history-only] [--history-max N]
//!                     [--history-budget-ms N] <query> [hc path]
//!        agent-search --agents <query> <agents-json>
//!        agent-search --cancel-search [--supersede]
//!        agent-search --version
//!
//! `--supersede` (Unix): SIGTERM the earlier search recorded in a per-user pidfile in the temp dir
//! (after checking that pid is still an agent-search process of this user, started at the time
//! recorded), then record this process. `--cancel-search` only does the kill. A search that gets
//! SIGTERM/SIGINT/SIGHUP kills its own `hc` children, drops its pidfile and dies by that signal.
//! Query: fzf-style terms (see `tokens`/`Query`): `a b` and `a | b` match ANY term, `"a b"` is one
//! literal phrase, `!x` drops sessions containing x, `'x` matches x as a whole word; one-character
//! words are ignored. Each term is a case-insensitive literal substring, as the whole query was.
//! Output JSON is search.py's plus ranking fields, sorted best first:
//!   {"results": [{"address", "count", "score", "terms_matched", "snippets": [{"role", "text", "ts", "terms"}]}],
//!    "skipped": [...], "unreachable": [...]}
//! plus, unless --no-history, the closed Claude Code sessions of this machine that match:
//!   "history": [{"session_id", "cwd", "project", "title", "mtime_ms", "count", "score", "terms_matched",
//!                "snippets", "folder_exists"}],
//!   "history_partial": bool
//!
//! Design: all agents' transcripts are resolved in one pass (one walk of ~/.claude/projects, one
//! query per sqlite DB), every transcript is split into ~1 MiB line-aligned chunks, and chunks are
//! searched in parallel (rayon). Each chunk is read with positional reads (bounded memory, no mmap,
//! so a truncated file cannot SIGBUS), ASCII-lowercased, and scanned with memchr::memmem for a
//! prefilter pattern of any term; only lines that hold a candidate are decoded and JSON-parsed.
//! Per-chunk results (counts, weighted hits per term, best 3 snippets) merge associatively in file
//! order; sessions are then scored (see `Acc::rank`).

use memchr::{memchr, memmem, memrchr};
use rayon::prelude::*;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const MAX_SNIPPETS: usize = 3;
const CHUNK: u64 = 1 << 20;
const HC_TIMEOUT: Duration = Duration::from_secs(15);
const REMOTE_TIMEOUT: Duration = Duration::from_secs(55);

// ============================================================ Python-compatible helpers

/// Python str.isspace()
fn py_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | '\x1c'..='\x1f' | ' ' | '\u{85}' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}')
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map_or(true, |f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python repr(float), close enough (shortest round-trip digits, sci when exp < -4 or >= 16).
fn py_float(f: f64) -> String {
    let s = format!("{:?}", f);
    if let Some(i) = s.find('e') {
        let (m, e) = (&s[..i], &s[i + 1..]);
        let (sign, digits) = if let Some(d) = e.strip_prefix('-') { ('-', d) } else { ('+', e) };
        format!("{}e{}{:0>2}", m, sign, digits)
    } else {
        s
    }
}

fn py_num(n: &serde_json::Number) -> String {
    if n.is_i64() || n.is_u64() {
        n.to_string()
    } else {
        py_float(n.as_f64().unwrap_or(0.0))
    }
}

fn py_repr_str(s: &str, out: &mut String) {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    out.push(q);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(c)
            }
            c if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(q);
}

fn py_repr(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => py_repr_str(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_repr(x, out);
            }
            out.push(']');
        }
        Value::Object(o) => {
            out.push('{');
            for (i, (k, x)) in o.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_repr_str(k, out);
                out.push_str(": ");
                py_repr(x, out);
            }
            out.push('}');
        }
        other => out.push_str(&py_str(Some(other))),
    }
}

/// Python str() of a JSON value (None for a missing key).
fn py_str(v: Option<&Value>) -> Cow<'_, str> {
    match v {
        None | Some(Value::Null) => Cow::Borrowed("None"),
        Some(Value::Bool(true)) => Cow::Borrowed("True"),
        Some(Value::Bool(false)) => Cow::Borrowed("False"),
        Some(Value::Number(n)) => Cow::Owned(py_num(n)),
        Some(Value::String(s)) => Cow::Borrowed(s.as_str()),
        Some(other) => {
            let mut s = String::new();
            py_repr(other, &mut s);
            Cow::Owned(s)
        }
    }
}

/// `strings(v)` from search.py: every string inside a JSON value, in order.
fn strings<'a>(v: Option<&'a Value>, out: &mut Vec<&'a str>) {
    match v {
        Some(Value::String(s)) => out.push(s),
        Some(Value::Array(a)) => a.iter().for_each(|x| strings(Some(x), out)),
        Some(Value::Object(o)) => o.values().for_each(|x| strings(Some(x), out)),
        _ => {}
    }
}

fn joined(v: Option<&Value>, sep: &str) -> String {
    let mut parts = Vec::new();
    strings(v, &mut parts);
    parts.join(sep)
}

/// `x or ""` for a value used as text: Some("") when falsy, the string, or None (the original
/// would raise on .lower() of a non-string; we skip that piece).
fn text_or_empty(v: Option<&Value>) -> Option<&str> {
    match v {
        Some(Value::String(s)) => Some(s),
        None => Some(""),
        Some(x) if !truthy(x) => Some(""),
        _ => None,
    }
}

/// `(x or 0)` as a number; None when Python would raise TypeError.
fn num_or_zero(v: Option<&Value>) -> Option<f64> {
    match v {
        None => Some(0.0),
        Some(x) if !truthy(x) => Some(0.0),
        Some(Value::Bool(true)) => Some(1.0),
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

fn norm_dir(p: &str) -> String {
    let s = p.replace("\\\\?\\", "").replace('\\', "/");
    s.trim_end_matches('/').to_lowercase()
}

/// datetime.fromtimestamp(ms / 1000, utc).isoformat() with +00:00 -> Z
fn iso(ms: f64) -> Option<String> {
    if !ms.is_finite() {
        return None;
    }
    let us = (ms * 1000.0).round_ties_even() as i128;
    let secs = us.div_euclid(1_000_000);
    let micro = us.rem_euclid(1_000_000) as u32;
    let days = secs.div_euclid(86400) as i64;
    let sod = secs.rem_euclid(86400) as u32;
    // civil_from_days (Howard Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    if !(1..=9999).contains(&y) {
        return None;
    }
    let base = format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", y, m, d, sod / 3600, sod / 60 % 60, sod % 60);
    Some(if micro != 0 { format!("{}.{:06}Z", base, micro) } else { format!("{}Z", base) })
}

// ============================================================ needle + prefilter

#[derive(Clone)]
struct Pat {
    f: memmem::Finder<'static>,
    /// for the `\u` pattern: which escapes make a line a candidate
    ucheck: Option<(bool, bool)>, // (needle has 'k', needle has 'i')
}

struct Needle {
    ql: String,
    q_chars: usize,
    finder: memmem::Finder<'static>,
    /// None = parse every line
    pats: Option<Vec<Pat>>,
}

fn pat(b: &[u8]) -> Pat {
    Pat { f: memmem::Finder::new(b).into_owned(), ucheck: None }
}

impl Needle {
    fn new(q: &str) -> Needle {
        let ql = q.to_lowercase();
        let pats = build_prefilter(&ql);
        Needle {
            finder: memmem::Finder::new(ql.as_bytes()).into_owned(),
            q_chars: q.chars().count(),
            ql,
            pats,
        }
    }

    /// The `\u` pattern hit at p (lowered buffer) is a JSON escape that could hide part of the needle.
    fn u_danger(low: &[u8], p: usize, k: bool, i: bool) -> bool {
        let h = match low.get(p + 2..p + 6) {
            Some(h) => h,
            None => return false,
        };
        let mut v = 0u32;
        for &c in h {
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                _ => return false,
            };
            v = v * 16 + d as u32;
        }
        (0x20..0x80).contains(&v) || (i && v == 0x130) || (k && v == 0x212a)
    }

}

/// Next candidate position >= from in the lowered buffer.
fn next_candidate(pats: &[Pat], low: &[u8], from: usize, cache: &mut [Option<usize>]) -> Option<usize> {
    let mut best = usize::MAX;
    for (pi, p) in pats.iter().enumerate() {
        let cur = match cache[pi] {
            Some(c) if c >= from => c,
            _ => {
                let mut at = from;
                let found = loop {
                    match p.f.find(&low[at..]) {
                        None => break usize::MAX,
                        Some(o) => {
                            let hit = at + o;
                            match p.ucheck {
                                Some((k, i)) if !Needle::u_danger(low, hit, k, i) => at = hit + 1,
                                _ => break hit,
                            }
                        }
                    }
                };
                cache[pi] = Some(found);
                found
            }
        };
        best = best.min(cur);
    }
    (best != usize::MAX).then_some(best)
}

/// Patterns (ASCII-lowercased bytes) such that every raw JSON line whose decoded strings could
/// contain the needle (after Python-style lowercasing and the adapters' joins) contains one of
/// them. None means no sound prefilter exists: parse every line.
fn build_prefilter(ql: &str) -> Option<Vec<Pat>> {
    if ql.is_empty() {
        return None;
    }
    // Longest ASCII segment that is written verbatim in raw JSON and cannot span a join
    // separator (" ", ": ", "\n") or a Python repr quote.
    let unsafe_ch = |c: char| !c.is_ascii() || (c as u32) < 0x20 || "\"\\/' :,".contains(c);
    let seg = ql.split(unsafe_ch).max_by_key(|s| s.len()).unwrap_or("");
    // a segment inside "None" can come from a missing tool name, which is not in the raw line
    let seg = if !seg.is_empty() && "none".contains(seg) { "" } else { seg };
    let seg_pats = |seg: &str| {
        let (k, i) = (seg.contains('k'), seg.contains('i'));
        let mut v = vec![pat(seg.as_bytes()), Pat { f: memmem::Finder::new(b"\\u").into_owned(), ucheck: Some((k, i)) }];
        if k {
            v.push(pat("\u{212a}".as_bytes()));
        }
        if i {
            v.push(pat("\u{130}".as_bytes()));
        }
        v
    };
    if seg.len() >= 4 {
        return Some(seg_pats(seg));
    }
    // A non-ASCII needle char c: the raw line must hold some x with c in x.lower(), raw or \u-escaped.
    let wanted: HashSet<char> = ql.chars().filter(|c| !c.is_ascii()).collect();
    let mut best: Option<Vec<char>> = None;
    if !wanted.is_empty() {
        let pre = preimages(&wanted);
        for c in ql.chars().filter(|c| !c.is_ascii()) {
            let p = &pre[&c];
            if best.as_ref().map_or(true, |b| p.len() < b.len()) {
                best = Some(p.clone());
            }
        }
    }
    let char_pats = |xs: &[char]| {
        let mut v = Vec::new();
        for &x in xs {
            let mut b = [0u8; 4];
            v.push(pat(x.encode_utf8(&mut b).as_bytes()));
            let mut u = [0u16; 2];
            let esc: String = x.encode_utf16(&mut u).iter().map(|w| format!("\\u{:04x}", w)).collect();
            v.push(pat(esc.as_bytes()));
        }
        v
    };
    match best {
        Some(b) if b.len() <= 4 => Some(char_pats(&b)),
        _ if !seg.is_empty() => Some(seg_pats(seg)),
        Some(b) if b.len() <= 16 => Some(char_pats(&b)),
        _ => None,
    }
}

/// For each wanted char c: every char x whose full lowercase mapping contains c.
fn preimages(wanted: &HashSet<char>) -> HashMap<char, Vec<char>> {
    let found: Vec<(char, char)> = (0u32..0x110000)
        .into_par_iter()
        .with_min_len(4096)
        .filter_map(char::from_u32)
        .flat_map_iter(|x| {
            let mut v = Vec::new();
            if wanted.contains(&x) {
                v.push((x, x));
            }
            for y in x.to_lowercase() {
                if y != x && wanted.contains(&y) {
                    v.push((y, x));
                }
            }
            v
        })
        .collect();
    let mut m: HashMap<char, Vec<char>> = wanted.iter().map(|&c| (c, Vec::new())).collect();
    for (c, x) in found {
        let e = m.get_mut(&c).unwrap();
        if !e.contains(&x) {
            e.push(x);
        }
    }
    // final-sigma context: 'Σ' lowers to 'ς' at the end of a word
    if let Some(e) = m.get_mut(&'ς') {
        if !e.contains(&'Σ') {
            e.push('Σ');
        }
    }
    m
}

// ============================================================ query (fzf-style terms)

/// At most this many positive (and, separately, negative) terms are used; extra terms are ignored.
const MAX_TERMS: usize = 16;

/// One search term: a case-insensitive literal substring, or a whole word when `exact`.
struct Term {
    /// as typed, without its operators (reported in `terms_matched` and snippet `terms`)
    text: String,
    n: Needle,
    /// `'term`: whole words only (word boundaries: non-alphanumeric chars, start, end)
    exact: bool,
}

/// The parsed query: a line/session matches if it holds ANY positive term (OR), and a session
/// is dropped if any negative (`!term`) term occurs anywhere in its searched fields.
struct Query {
    pos: Vec<Term>,
    neg: Vec<Term>,
    /// union of every term's prefilter (positive and negative); None = parse every line
    pats: Option<Vec<Pat>>,
}

/// Split a query into (text, quoted, exact, negated) tokens. Whitespace separates tokens;
/// `!` and then `'` prefix a token; a token that starts with `"` runs to the next `"` that is
/// followed by whitespace or the end of the query (so it may contain spaces and quotes). A `"`
/// without such a closing quote, or anywhere else in a token, is a literal character.
fn tokens(q: &str) -> Vec<(String, bool, bool, bool)> {
    let cs: Vec<char> = q.chars().collect();
    let word = |i: usize| i < cs.len() && !py_space(cs[i]);
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        if py_space(cs[i]) {
            i += 1;
            continue;
        }
        let (mut neg, mut exact) = (false, false);
        if cs[i] == '!' && word(i + 1) {
            neg = true;
            i += 1;
        }
        if cs[i] == '\'' && word(i + 1) {
            exact = true;
            i += 1;
        }
        if cs[i] == '"' {
            if let Some(j) = (i + 1..cs.len()).find(|&j| cs[j] == '"' && !word(j + 1)) {
                out.push((cs[i + 1..j].iter().collect(), true, exact, neg));
                i = j + 1;
                continue;
            }
        }
        let st = i;
        while word(i) {
            i += 1;
        }
        out.push((cs[st..i].iter().collect(), false, exact, neg));
    }
    out
}

impl Query {
    fn new(q: &str) -> Query {
        let mut pos: Vec<Term> = Vec::new();
        let mut neg: Vec<Term> = Vec::new();
        for (text, quoted, exact, negated) in tokens(q) {
            let plain = !quoted && !exact;
            // `a | b` is the same as `a b`; one-character words are too common to be useful
            if text.is_empty() || (plain && (text == "|" || text.chars().count() < 2)) {
                continue;
            }
            let list = if negated { &mut neg } else { &mut pos };
            let n = Needle::new(&text);
            if list.len() >= MAX_TERMS || list.iter().any(|t| t.n.ql == n.ql && t.exact == exact) {
                continue;
            }
            list.push(Term { text, n, exact });
        }
        if pos.is_empty() && neg.is_empty() {
            // nothing usable (empty, or only one-character words): the whole query is one
            // literal term, which is what every query was before multi-term search
            pos.push(Term { text: q.to_string(), n: Needle::new(q), exact: false });
        }
        let mut pats = Some(Vec::new());
        for t in pos.iter().chain(&neg) {
            match (&mut pats, &t.n.pats) {
                (Some(all), Some(p)) => all.extend(p.iter().cloned()),
                _ => pats = None,
            }
        }
        Query { pos, neg, pats }
    }

    fn row_is_candidate(&self, low: &[u8]) -> bool {
        match &self.pats {
            None => true,
            Some(pats) => {
                let mut cache = vec![None; pats.len()];
                next_candidate(pats, low, 0, &mut cache).is_some()
            }
        }
    }

    fn term_texts(&self, mask: u32) -> Vec<&str> {
        self.pos.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, t)| t.text.as_str()).collect()
    }

    /// `collect()` for one piece: count every positive term, note exclusions, keep a snippet.
    fn piece(&self, acc: &mut Acc, role: &'static str, text: &str, ts: &Value) {
        if acc.excluded {
            return; // the session is dropped anyway
        }
        let low = text.to_lowercase();
        if self.neg.iter().any(|t| t.scan(&low, 0.0).0 > 0) {
            acc.excluded = true;
            return;
        }
        let rw = role_weight(role);
        let (mut mask, mut first, mut first_chars) = (0u32, usize::MAX, 0);
        for (ti, t) in self.pos.iter().enumerate() {
            let (h, w, at) = t.scan(&low, rw);
            if h == 0 {
                continue;
            }
            acc.count += h;
            acc.w[ti] += w;
            mask |= 1 << ti;
            if at < first {
                first = at;
                first_chars = t.n.q_chars;
            }
        }
        if mask == 0 {
            return;
        }
        if let Some(ms) = ts.as_str().and_then(iso_ms) {
            acc.newest_ms = acc.newest_ms.max(ms);
        }
        acc.push(Snip { role, text: snippet(text, &low, first, first_chars), ts: ts.clone(), terms: mask });
    }

    /// A session title (title records, and the final title of a history hit): terms found count
    /// toward coverage with the title weight, once per term; hit counts are not changed.
    fn title(&self, acc: &mut Acc, text: &str) {
        let low = text.to_lowercase();
        if self.neg.iter().any(|t| t.scan(&low, 0.0).0 > 0) {
            acc.excluded = true;
            return;
        }
        for (ti, t) in self.pos.iter().enumerate() {
            let (h, w, _) = t.scan(&low, W_TITLE);
            if h > 0 {
                acc.tw[ti] = acc.tw[ti].max(w);
            }
        }
    }
}

// ============================================================ scoring

/// Hit weights by where the hit is: the person's own messages and the session title weigh most,
/// then the agent's text, then tool input and output.
const W_TITLE: f64 = 3.0;
fn role_weight(role: &str) -> f64 {
    match role {
        "you" => 3.0,
        "tool" | "result" => 1.0,
        _ => 2.0,
    }
}
/// Hit weights by word boundaries: whole word, word start, inside a word.
const W_WHOLE: f64 = 2.0;
const W_START: f64 = 1.0;
const W_MID: f64 = 0.25;
/// score = coverage * COVERAGE + min(Σ_terms QUALITY * ln(1 + weighted hits), QUALITY_CAP)
///         + RECENCY * 0.5^(age_days / HALF_LIFE_DAYS)
const COVERAGE: f64 = 10000.0;
const QUALITY: f64 = 100.0;
const QUALITY_CAP: f64 = 9000.0;
const RECENCY: f64 = 10.0;
const HALF_LIFE_DAYS: f64 = 7.0;

/// Is the hit at bytes [s, e) of `low` at a word start / word end?
fn bounds(low: &str, s: usize, e: usize) -> (bool, bool) {
    let start = low[..s].chars().next_back().is_none_or(|c| !c.is_alphanumeric());
    let end = low[e..].chars().next().is_none_or(|c| !c.is_alphanumeric());
    (start, end)
}

impl Term {
    /// (hits, weighted hits, byte offset of the first hit) of this term in lowered text.
    /// Hits are non-overlapping, left to right, like str.count().
    fn scan(&self, low: &str, rw: f64) -> (u64, f64, usize) {
        let ql = &self.n.ql;
        if ql.is_empty() {
            let h = low.chars().count() as u64 + 1;
            return (h, h as f64 * rw * W_MID, 0);
        }
        let b = low.as_bytes();
        let (mut hits, mut w, mut first) = (0u64, 0.0, usize::MAX);
        let mut at = 0;
        while let Some(o) = self.n.finder.find(&b[at..]) {
            let s = at + o;
            let e = s + ql.len();
            let (ws, we) = bounds(low, s, e);
            if self.exact && !(ws && we) {
                at = s + low[s..].chars().next().map_or(1, char::len_utf8);
                continue;
            }
            hits += 1;
            w += rw * if ws && we { W_WHOLE } else if ws { W_START } else { W_MID };
            first = first.min(s);
            at = e;
        }
        (hits, w, first)
    }
}

fn now_ms() -> f64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// Milliseconds since the epoch of an ISO 8601 timestamp such as "2026-12-18T01:02:03.000Z".
fn iso_ms(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let num = |a: usize, z: usize| -> Option<i64> {
        let t = s.get(a..z)?;
        t.bytes().all(|c| c.is_ascii_digit()).then(|| t.parse().ok()).flatten()
    };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let mut i = 19;
    let mut frac = 0.0;
    if b.get(i) == Some(&b'.') {
        let st = i;
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        frac = s[st..i].parse::<f64>().unwrap_or(0.0);
    }
    let off = match b.get(i) {
        Some(b'+') => num(i + 1, i + 3)? * 60 + num(i + 4, i + 6)?,
        Some(b'-') => -(num(i + 1, i + 3)? * 60 + num(i + 4, i + 6)?),
        _ => 0,
    };
    // days_from_civil (Howard Hinnant)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 86400 + h * 3600 + mi * 60 + se - off * 60) as f64 + frac) * 1000.0)
}

// ============================================================ accumulation

#[derive(Clone)]
struct Snip {
    role: &'static str,
    text: String,
    ts: Value,
    /// bit i: positive term i occurs in the message this snippet comes from
    terms: u32,
}

#[derive(Default, Clone)]
struct Acc {
    /// total hits of all positive terms
    count: u64,
    /// the best MAX_SNIPPETS snippets by (distinct terms, file order), kept in file order
    snips: Vec<Snip>,
    /// weighted hits per positive term (messages)
    w: [f64; MAX_TERMS],
    /// title weight per positive term (history only)
    tw: [f64; MAX_TERMS],
    /// newest matching message (ms since the epoch; 0 = unknown)
    newest_ms: f64,
    /// a negative term occurs: the session is dropped
    excluded: bool,
    /// set by `rank`
    score: f64,
    matched: u32,
}

impl Acc {
    /// `s` is newer than every kept snippet. It replaces the oldest of those with the fewest
    /// terms if it has at least as many, so the kept set is the top MAX_SNIPPETS by
    /// (term count, position); merging chunk results in file order gives the same set.
    fn push(&mut self, s: Snip) {
        if self.snips.len() == MAX_SNIPPETS {
            let worst = (0..self.snips.len()).min_by_key(|&i| self.snips[i].terms.count_ones()).unwrap();
            if s.terms.count_ones() < self.snips[worst].terms.count_ones() {
                return;
            }
            self.snips.remove(worst);
        }
        self.snips.push(s);
    }
    fn merge(&mut self, other: Acc) {
        self.count += other.count;
        self.excluded |= other.excluded;
        self.newest_ms = self.newest_ms.max(other.newest_ms);
        for i in 0..MAX_TERMS {
            self.w[i] += other.w[i];
            self.tw[i] = self.tw[i].max(other.tw[i]);
        }
        for s in other.snips {
            self.push(s);
        }
    }
    fn title_hit(&self) -> bool {
        self.tw.iter().any(|&w| w > 0.0)
    }
    /// Set `score` and `matched` (see the constants above). `title`: count title hits.
    fn rank(&mut self, title: bool, recency_ms: f64, now: f64) {
        let (mut mask, mut q) = (0u32, 0.0);
        for i in 0..MAX_TERMS {
            let w = self.w[i] + if title { self.tw[i] } else { 0.0 };
            if w > 0.0 {
                mask |= 1 << i;
                q += QUALITY * (1.0 + w).ln();
            }
        }
        let rec = if recency_ms > 0.0 {
            RECENCY * 0.5f64.powf(((now - recency_ms) / 86_400_000.0).max(0.0) / HALF_LIFE_DAYS)
        } else {
            0.0
        };
        self.matched = mask;
        self.score = mask.count_ones() as f64 * COVERAGE + q.min(QUALITY_CAP) + rec;
    }
    /// Snippets best first: most terms, then newest.
    fn best_snips(&self) -> impl Iterator<Item = &Snip> {
        let mut v: Vec<(usize, &Snip)> = self.snips.iter().enumerate().collect();
        v.sort_by(|a, b| b.1.terms.count_ones().cmp(&a.1.terms.count_ones()).then(b.0.cmp(&a.0)));
        v.into_iter().map(|(_, s)| s)
    }
}

fn snippet(text: &str, low: &str, at_byte: usize, n: usize) -> String {
    let ascii = text.is_ascii() && low.len() == text.len();
    let at = if ascii { at_byte } else { low[..at_byte].chars().count() };
    let total = if ascii { text.len() } else { text.chars().count() };
    let a = at.saturating_sub(70);
    let b = total.min(at + n + 110);
    let seg = if a >= b {
        ""
    } else if ascii {
        &text[a..b]
    } else {
        let mut ba = text.len();
        let mut bb = text.len();
        for (ci, (bi, _)) in text.char_indices().enumerate() {
            if ci == a {
                ba = bi;
            }
            if ci == b {
                bb = bi;
                break;
            }
        }
        &text[ba..bb]
    };
    let mut out = String::with_capacity(seg.len() + 8);
    if a > 0 {
        out.push('…');
    }
    let mut first = true;
    for w in seg.split(py_space).filter(|w| !w.is_empty()) {
        if !first {
            out.push(' ');
        }
        out.push_str(w);
        first = false;
    }
    if b < total {
        out.push('…');
    }
    out
}

// ============================================================ adapters

#[derive(Clone, Copy)]
enum Kind {
    Claude,
    Codex,
}

fn claude_record(n: &Query, acc: &mut Acc, rec: &Map<String, Value>) {
    let who = match rec.get("type").and_then(Value::as_str) {
        Some("user") => "you",
        Some("assistant") => "claude",
        // title records (custom-title, ai-title, old-style summary): title hits, no counts
        ty => {
            let t = rec.get("customTitle").or_else(|| rec.get("aiTitle")).or_else(|| if ty == Some("summary") { rec.get("summary") } else { None });
            if let Some(t) = t.and_then(Value::as_str) {
                n.title(acc, t);
            }
            return;
        }
    };
    let ts = rec.get("timestamp").cloned().unwrap_or(Value::Null);
    let content = match rec.get("message") {
        Some(Value::Object(m)) => m.get("content"),
        _ => None,
    };
    match content {
        Some(Value::String(s)) => n.piece(acc, who, s, &ts),
        Some(Value::Array(blocks)) => {
            for b in blocks {
                let b = match b {
                    Value::Object(b) => b,
                    _ => continue,
                };
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = text_or_empty(b.get("text")) {
                            n.piece(acc, who, t, &ts)
                        }
                    }
                    Some("tool_use") => {
                        let mut parts = Vec::new();
                        strings(b.get("input"), &mut parts);
                        let t = format!("{}: {}", py_str(b.get("name")), parts.join(" "));
                        n.piece(acc, "tool", &t, &ts)
                    }
                    Some("tool_result") => n.piece(acc, "result", &joined(b.get("content"), "\n"), &ts),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn codex_record(n: &Query, acc: &mut Acc, rec: &Map<String, Value>) {
    if rec.get("type").and_then(Value::as_str) != Some("response_item") {
        return;
    }
    let p = match rec.get("payload") {
        Some(Value::Object(p)) => p,
        _ => return,
    };
    let ts = rec.get("timestamp").cloned().unwrap_or(Value::Null);
    match p.get("type").and_then(Value::as_str) {
        Some("message") => {
            let who = match p.get("role").and_then(Value::as_str) {
                Some("user") => "you",
                Some("assistant") => "codex",
                _ => return,
            };
            if let Some(Value::Array(cs)) = p.get("content") {
                for c in cs {
                    if let Some(Value::String(t)) = c.as_object().and_then(|c| c.get("text")) {
                        if !t.is_empty() && !t.starts_with("<environment_context>") {
                            n.piece(acc, who, t, &ts)
                        }
                    }
                }
            }
        }
        Some("function_call") | Some("custom_tool_call") => {
            let arg = [p.get("arguments"), p.get("input")].into_iter().flatten().find(|v| truthy(v));
            let a = match arg {
                Some(v) => py_str(Some(v)),
                None => Cow::Borrowed(""),
            };
            let t = format!("{}: {}", py_str(p.get("name")), a);
            n.piece(acc, "tool", &t, &ts)
        }
        Some("function_call_output") | Some("custom_tool_call_output") => {
            n.piece(acc, "result", &joined(p.get("output"), "\n"), &ts)
        }
        _ => {}
    }
}

fn process_line(n: &Query, kind: Kind, acc: &mut Acc, line: &[u8]) {
    let text = String::from_utf8_lossy(line);
    if let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(&text) {
        match kind {
            Kind::Claude => claude_record(n, acc, &rec),
            Kind::Codex => codex_record(n, acc, &rec),
        }
    }
}

// ============================================================ chunked file search

fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(f, buf, off)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(f, buf, off)
    }
}

/// Append up to `want` bytes read at `off`; returns bytes read (0 at EOF).
fn read_more(f: &File, buf: &mut Vec<u8>, off: u64, want: usize) -> std::io::Result<usize> {
    let old = buf.len();
    buf.resize(old + want, 0);
    let mut got = 0;
    while got < want {
        match read_at(f, &mut buf[old + got..], off + got as u64) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf.truncate(old + got);
    Ok(got)
}

/// Search the complete lines in `data` (every line ends at '\n' or at the end of `data`).
fn search_lines(n: &Query, kind: Kind, acc: &mut Acc, data: &[u8]) {
    match &n.pats {
        None => {
            for line in data.split(|&b| b == b'\n') {
                process_line(n, kind, acc, line);
            }
        }
        Some(pats) => {
            let low = data.to_ascii_lowercase();
            let mut cache = vec![None; pats.len()];
            let mut pos = 0;
            while pos < data.len() {
                let p = match next_candidate(pats, &low, pos, &mut cache) {
                    Some(p) => p,
                    None => break,
                };
                let ls = memrchr(b'\n', &data[pos..p]).map_or(pos, |i| pos + i + 1);
                let le = memchr(b'\n', &data[p..]).map_or(data.len(), |i| p + i);
                process_line(n, kind, acc, &data[ls..le]);
                pos = le + 1;
            }
        }
    }
}

/// The line starting at `off` runs past its chunk. Stream it through the prefilter without
/// holding it; returns (is candidate, end offset of the line, excluding '\n').
fn scan_tail(n: &Query, f: &File, off: u64) -> std::io::Result<(bool, u64)> {
    const W: usize = 1 << 20;
    let pats = match &n.pats {
        None => return Ok((true, find_line_end(f, off)?)),
        Some(p) => p,
    };
    let keep = pats.iter().map(|p| p.f.needle().len()).max().unwrap_or(0) + 6;
    let mut scan: Vec<u8> = Vec::with_capacity(W + keep);
    let mut win = Vec::with_capacity(W);
    let mut at = off;
    let mut cand = false;
    loop {
        win.clear();
        let k = read_more(f, &mut win, at, W)?;
        if k == 0 {
            return Ok((cand, at));
        }
        let nl = memchr(b'\n', &win);
        let part = &win[..nl.unwrap_or(k)];
        if !cand {
            // carry the last `keep` bytes so patterns spanning windows are seen
            let carry = scan.len().saturating_sub(keep);
            scan.drain(..carry);
            scan.extend(part.iter().map(|b| b.to_ascii_lowercase()));
            let mut cache = vec![None; pats.len()];
            cand = next_candidate(pats, &scan, 0, &mut cache).is_some();
        }
        match nl {
            Some(i) => return Ok((cand, at + i as u64)),
            None => at += k as u64,
        }
    }
}

fn find_line_end(f: &File, mut at: u64) -> std::io::Result<u64> {
    let mut win = Vec::with_capacity(1 << 20);
    loop {
        win.clear();
        let k = read_more(f, &mut win, at, 1 << 20)?;
        match memchr(b'\n', &win) {
            Some(i) => return Ok(at + i as u64),
            None if k == 0 => return Ok(at),
            None => at += k as u64,
        }
    }
}

/// Search the lines that start in [s, e) of the file.
fn search_chunk(n: &Query, kind: Kind, path: &Path, s: u64, e: u64) -> std::io::Result<Acc> {
    let mut acc = Acc::default();
    let f = File::open(path)?;
    let s0 = s.saturating_sub(1);
    let want = (e - s0) as usize;
    let mut buf = Vec::new();
    let got = read_more(&f, &mut buf, s0, want)?;
    let start = if s == 0 {
        0
    } else {
        match memchr(b'\n', &buf) {
            Some(i) => i + 1,
            None => return Ok(acc),
        }
    };
    if start >= got {
        return Ok(acc); // no line starts inside this chunk
    }
    // The last line runs past e unless the chunk ends with '\n' or the file ended early.
    let tail = if got == want && buf[got - 1] != b'\n' {
        Some(memrchr(b'\n', &buf[start..]).map_or(start, |i| start + i + 1))
    } else {
        None
    };
    search_lines(n, kind, &mut acc, &buf[start..tail.unwrap_or(got)]);
    if let Some(t) = tail {
        let off = s0 + t as u64;
        drop(buf);
        let (cand, end) = scan_tail(n, &f, off)?;
        if cand {
            let mut line = Vec::new();
            read_more(&f, &mut line, off, (end - off) as usize)?;
            process_line(n, kind, &mut acc, &line);
        }
    }
    Ok(acc)
}

// ============================================================ OpenCode

fn open_ro(path: &Path) -> rusqlite::Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let c = rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI,
    )?;
    c.busy_timeout(Duration::from_secs(2))?;
    Ok(c)
}

fn opencode_session(n: &Query, conn: &rusqlite::Connection, sid: &str) -> rusqlite::Result<Acc> {
    let mut acc = Acc::default();
    let mut st = conn.prepare_cached(
        "SELECT time_created, 'message', type, data FROM session_message WHERE session_id = ? AND type = 'user' \
         UNION ALL SELECT time_created, 'part', type, data FROM session_part WHERE session_id = ? \
         ORDER BY 1",
    )?;
    let mut rows = st.query([sid, sid])?;
    let mut low = Vec::new();
    while let Some(r) = rows.next()? {
        use rusqlite::types::ValueRef;
        let raw: &[u8] = match r.get_ref(3)? {
            ValueRef::Text(t) | ValueRef::Blob(t) => t,
            _ => continue,
        };
        if n.pats.is_some() {
            low.clear();
            low.extend(raw.iter().map(|b| b.to_ascii_lowercase()));
            if !n.row_is_candidate(&low) {
                continue;
            }
        }
        let ms = match r.get_ref(0)? {
            ValueRef::Integer(i) => i as f64,
            ValueRef::Real(f) => f,
            _ => continue,
        };
        let table_is_msg = matches!(r.get_ref(1)?, ValueRef::Text(b"message"));
        let kind: Option<&[u8]> = match r.get_ref(2)? {
            ValueRef::Text(t) => Some(t),
            _ => None,
        };
        let text = String::from_utf8_lossy(raw);
        let d = match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(d)) => d,
            _ => continue,
        };
        let ts = match iso(ms) {
            Some(s) => Value::String(s),
            None => continue,
        };
        if table_is_msg {
            if let Some(t) = text_or_empty(d.get("text")) {
                n.piece(&mut acc, "you", t, &ts)
            }
        } else if kind == Some(b"text") {
            if let Some(t) = text_or_empty(d.get("text")) {
                n.piece(&mut acc, "opencode", t, &ts)
            }
        } else if kind == Some(b"tool") {
            let state = match d.get("state") {
                Some(Value::Object(s)) => Some(s),
                Some(x) if truthy(x) => continue,
                _ => None,
            };
            let mut parts = Vec::new();
            strings(state.and_then(|s| s.get("input")), &mut parts);
            let t = format!("{}: {}", py_str(d.get("name")), parts.join(" "));
            n.piece(&mut acc, "tool", &t, &ts);
            n.piece(&mut acc, "result", &joined(state.and_then(|s| s.get("output")), "\n"), &ts);
        }
    }
    Ok(acc)
}

// ============================================================ resolution (one pass per store)

enum Plan {
    Skip,
    /// transcript file: (path, length at plan time)
    File(Kind, PathBuf, u64),
    OpenCode(String),
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn env_dir(var: &str, default: PathBuf) -> PathBuf {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or(default)
}

fn mtime(m: &fs::Metadata) -> SystemTime {
    m.modified().unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Resolves the Claude agents' transcripts; returns their session ids (for the history dedupe).
fn resolve_claude(home: &Path, agents: &[(&String, &Value)], plans: &mut [Plan]) -> HashSet<String> {
    let idx: Vec<usize> = (0..agents.len()).filter(|&i| agents[i].1.get("kind").and_then(Value::as_str) == Some("claude")).collect();
    if idx.is_empty() {
        return HashSet::new();
    }
    let sess = home.join(".claude").join("sessions");
    let sids: Vec<(usize, Option<String>)> = idx
        .par_iter()
        .map(|&i| {
            let a = agents[i].1;
            let pid = match a.get("pid") {
                Some(p) => py_str(Some(p)),
                None => return (i, None),
            };
            let sid = fs::read(sess.join(format!("{}.json", pid)))
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("sessionId").filter(|x| truthy(x)).map(|x| py_str(Some(x)).into_owned()));
            (i, sid)
        })
        .collect();
    let wanted: HashSet<String> = sids.iter().filter_map(|(_, s)| s.as_ref().map(|s| format!("{}.jsonl", s))).collect();
    let mut best: HashMap<String, (PathBuf, fs::Metadata)> = HashMap::new();
    if !wanted.is_empty() {
        let projects = home.join(".claude").join("projects");
        let dirs: Vec<PathBuf> = fs::read_dir(&projects)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default();
        let hits: Vec<Vec<(String, PathBuf, fs::Metadata)>> = dirs
            .par_iter()
            .map(|d| {
                let mut v = Vec::new();
                if let Ok(rd) = fs::read_dir(d) {
                    for e in rd.flatten() {
                        let name = e.file_name();
                        let name = name.to_string_lossy();
                        if name.ends_with(".jsonl") && wanted.contains(name.as_ref()) {
                            let p = e.path();
                            if let Ok(m) = fs::metadata(&p) {
                                v.push((name.into_owned(), p, m));
                            }
                        }
                    }
                }
                v
            })
            .collect();
        for (name, p, m) in hits.into_iter().flatten() {
            match best.get(&name) {
                Some((_, bm)) if mtime(bm) >= mtime(&m) => {}
                _ => {
                    best.insert(name, (p, m));
                }
            }
        }
    }
    let mut live = HashSet::new();
    for (i, sid) in sids {
        if let Some(s) = &sid {
            live.insert(s.clone());
        }
        plans[i] = match sid.and_then(|s| best.get(&format!("{}.jsonl", s))) {
            Some((p, m)) if m.is_file() => Plan::File(Kind::Claude, p.clone(), m.len()),
            _ => Plan::Skip,
        };
    }
    live
}

/// Per-agent pick of "newest row with this folder, updated since the terminal started".
/// rows: (dir, key, updated). Returns None to skip the agent.
fn pick<'a>(rows: &'a [(Option<String>, Option<String>, Option<f64>)], agent: &Value, since: f64) -> Option<Option<&'a str>> {
    let cwd = match agent.get("cwd")? {
        Value::String(s) => norm_dir(s),
        Value::Null => String::new(),
        _ => return None,
    };
    let mut best: Option<(f64, Option<&str>)> = None;
    for (dir, key, upd) in rows {
        if norm_dir(dir.as_deref().unwrap_or("")) != cwd {
            continue;
        }
        let u = (*upd)?; // the original raises on a NULL/text timestamp of a matching row
        if u >= since && best.map_or(true, |(b, _)| u > b) {
            best = Some((u, key.as_deref()));
        }
    }
    best.map(|(_, k)| k)
}

fn sql_rows(conn: &rusqlite::Connection, sql: &str) -> rusqlite::Result<Vec<(Option<String>, Option<String>, Option<f64>)>> {
    use rusqlite::types::ValueRef;
    let mut st = conn.prepare(sql)?;
    let mut rows = st.query([])?;
    let mut out = Vec::new();
    let txt = |v: ValueRef| match v {
        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Real(f) => Some(py_float(f)),
        _ => None,
    };
    while let Some(r) = rows.next()? {
        let upd = match r.get_ref(2)? {
            ValueRef::Integer(i) => Some(i as f64),
            ValueRef::Real(f) => Some(f),
            _ => None,
        };
        out.push((txt(r.get_ref(0)?), txt(r.get_ref(1)?), upd));
    }
    Ok(out)
}

fn resolve_codex(home: &Path, agents: &[(&String, &Value)], plans: &mut [Plan]) {
    let idx: Vec<usize> = (0..agents.len()).filter(|&i| agents[i].1.get("kind").and_then(Value::as_str) == Some("codex")).collect();
    if idx.is_empty() {
        return;
    }
    let chome = env_dir("CODEX_HOME", home.join(".codex"));
    // newest state_*.sqlite by mtime (the original takes the lexicographically last name)
    let db = fs::read_dir(&chome).ok().and_then(|rd| {
        rd.flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                (n.starts_with("state_") && n.ends_with(".sqlite") && n.len() >= 13).then(|| {
                    let p = e.path();
                    let m = fs::metadata(&p).map(|m| mtime(&m)).unwrap_or(SystemTime::UNIX_EPOCH);
                    (m, n, p)
                })
            })
            .max()
            .map(|(_, _, p)| p)
    });
    let rows = match db.and_then(|p| open_ro(&p).ok()).and_then(|c| {
        sql_rows(&c, "SELECT cwd, rollout_path, updated_at FROM threads WHERE archived = 0").ok()
    }) {
        Some(r) => r,
        None => return, // plans stay Skip
    };
    let picked: Vec<(usize, Plan)> = idx
        .par_iter()
        .map(|&i| {
            let a = agents[i].1;
            let plan = (|| {
                let since = num_or_zero(a.get("since"))? / 1000.0 - 60.0;
                let path = pick(&rows, a, since)??.replace("\\\\?\\", "");
                let m = fs::metadata(&path).ok()?;
                m.is_file().then(|| Plan::File(Kind::Codex, PathBuf::from(path), m.len()))
            })();
            (i, plan.unwrap_or(Plan::Skip))
        })
        .collect();
    for (i, p) in picked {
        plans[i] = p;
    }
}

fn resolve_opencode(home: &Path, agents: &[(&String, &Value)], plans: &mut [Plan]) -> Option<PathBuf> {
    let idx: Vec<usize> = (0..agents.len()).filter(|&i| agents[i].1.get("kind").and_then(Value::as_str) == Some("opencode")).collect();
    if idx.is_empty() {
        return None;
    }
    let path = env_dir("XDG_DATA_HOME", home.join(".local").join("share")).join("opencode").join("opencode.db");
    if !path.exists() {
        return None;
    }
    let rows = open_ro(&path)
        .ok()
        .and_then(|c| sql_rows(&c, "SELECT directory, id, time_updated FROM session_v2 WHERE parent_id IS NULL").ok())?;
    for i in idx {
        let a = agents[i].1;
        plans[i] = (|| {
            let since = num_or_zero(a.get("since"))? - 60000.0;
            Some(Plan::OpenCode(pick(&rows, a, since)??.to_string()))
        })()
        .unwrap_or(Plan::Skip);
    }
    Some(path)
}

enum Task {
    File(Kind, usize, PathBuf, u64, u64),
    OpenCode(usize, String),
}

/// {address: agent} -> (results [(address, Acc)], skipped addresses, live Claude session ids)
fn search_agents(n: &Query, agents: &Map<String, Value>) -> (Vec<(String, Acc)>, Vec<String>, HashSet<String>) {
    let home = home_dir();
    let list: Vec<(&String, &Value)> = agents.iter().collect();
    let mut plans: Vec<Plan> = (0..list.len()).map(|_| Plan::Skip).collect();
    let live_sids = resolve_claude(&home, &list, &mut plans);
    resolve_codex(&home, &list, &mut plans);
    let ocdb = resolve_opencode(&home, &list, &mut plans);

    let mut tasks = Vec::new();
    for (i, p) in plans.iter().enumerate() {
        match p {
            Plan::Skip => {}
            Plan::File(k, path, len) => {
                let mut s = 0;
                while s < *len {
                    let e = (s + CHUNK).min(*len);
                    tasks.push(Task::File(*k, i, path.clone(), s, e));
                    s = e;
                }
            }
            Plan::OpenCode(sid) => tasks.push(Task::OpenCode(i, sid.clone())),
        }
    }
    let outs: Vec<(usize, Option<Acc>)> = tasks
        .par_iter()
        .map_init(
            || None::<rusqlite::Connection>,
            |conn, t| match t {
                Task::File(k, i, path, s, e) => (*i, search_chunk(n, *k, path, *s, *e).ok()),
                Task::OpenCode(i, sid) => {
                    if conn.is_none() {
                        *conn = ocdb.as_deref().and_then(|p| open_ro(p).ok());
                    }
                    (*i, conn.as_ref().and_then(|c| opencode_session(n, c, sid).ok()))
                }
            },
        )
        .collect();

    let mut accs: Vec<Option<Acc>> = plans.iter().map(|p| (!matches!(p, Plan::Skip)).then(Acc::default)).collect();
    for (i, o) in outs {
        match (o, &mut accs[i]) {
            (Some(o), Some(acc)) => acc.merge(o),
            (None, slot) => *slot = None,
            _ => {}
        }
    }
    let mut results = Vec::new();
    let mut skipped = Vec::new();
    let now = now_ms();
    for ((addr, _), acc) in list.iter().zip(accs) {
        match acc {
            None => skipped.push((*addr).clone()),
            Some(mut a) if a.count > 0 && !a.excluded => {
                a.rank(false, a.newest_ms, now);
                results.push(((*addr).clone(), a))
            }
            Some(_) => {}
        }
    }
    // best first; ties: newest matching message, then address
    results.sort_by(|(xa, x), (ya, y)| y.score.total_cmp(&x.score).then(y.newest_ms.total_cmp(&x.newest_ms)).then(xa.cmp(ya)));
    (results, skipped, live_sids)
}

// ============================================================ history (closed Claude sessions)

/// Options for the search of closed Claude Code sessions on this machine.
#[derive(Clone, Copy)]
struct HistOpts {
    /// at most this many sessions are returned
    max: usize,
    /// time allowed for the transcript scan, from process start
    budget: Duration,
}

const HISTORY_MAX: usize = 50;
const HISTORY_BUDGET_MS: u64 = 1500;
const TITLE_CHARS: usize = 80;

/// One top-level transcript: ~/.claude/projects/<encoded cwd>/<session id>.jsonl
struct HistFile {
    sid: String,
    path: PathBuf,
    len: u64,
    mtime_ms: u64,
}

struct HistHit {
    sid: String,
    cwd: String,
    project: String,
    title: String,
    mtime_ms: u64,
    acc: Acc,
    folder_exists: bool,
}

/// Top-level session transcripts (depth 2 only: never `<uuid>/subagents/...`), newest first.
/// A session id found in two project folders keeps its newest file.
fn history_files(home: &Path) -> Vec<HistFile> {
    let projects = home.join(".claude").join("projects");
    let dirs: Vec<PathBuf> = fs::read_dir(&projects)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    let found: Vec<Vec<HistFile>> = dirs
        .par_iter()
        .map(|d| {
            let mut v = Vec::new();
            let Ok(rd) = fs::read_dir(d) else { return v };
            for e in rd.flatten() {
                let name = e.file_name();
                let Some(sid) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) else { continue };
                if sid.is_empty() || sid.starts_with('.') {
                    continue;
                }
                // DirEntry metadata does not follow symlinks: only regular files
                let Ok(m) = e.metadata() else { continue };
                if !m.is_file() {
                    continue;
                }
                let mtime_ms = mtime(&m).duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
                v.push(HistFile { sid: sid.to_string(), path: e.path(), len: m.len(), mtime_ms });
            }
            v
        })
        .collect();
    let mut files: Vec<HistFile> = found.into_iter().flatten().collect();
    files.sort_by(|a, b| b.mtime_ms.cmp(&a.mtime_ms).then_with(|| a.sid.cmp(&b.sid)));
    let mut seen = HashSet::new();
    files.retain(|f| seen.insert(f.sid.clone()));
    files
}

/// (running, stale): session ids in ~/.claude/sessions/<pid>.json whose pid is alive (a running
/// session must not be resumed a second time), and how many entries name a dead pid.
fn running_claude_sids(home: &Path) -> (HashSet<String>, usize) {
    let mut out = HashSet::new();
    let mut stale = 0;
    let Ok(rd) = fs::read_dir(home.join(".claude").join("sessions")) else { return (out, 0) };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_suffix(".json")).and_then(|p| p.parse::<i32>().ok()) else {
            continue;
        };
        if !pid_alive(pid) {
            stale += 1;
            continue;
        }
        let sid = fs::read(e.path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.get("sessionId").and_then(Value::as_str).map(String::from));
        if let Some(s) = sid {
            out.insert(s);
        }
    }
    (out, stale)
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_alive(_pid: i32) -> bool {
    false
}

/// Claude's project folder name for a cwd: every char that is not ASCII alphanumeric becomes '-'.
fn encode_project(cwd: &str) -> String {
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Whitespace collapsed, cut to TITLE_CHARS chars with an ellipsis.
fn short_title(s: &str) -> String {
    let mut out = String::new();
    let mut n = 0;
    for w in s.split(py_space).filter(|w| !w.is_empty()) {
        for c in (if out.is_empty() { "" } else { " " }).chars().chain(w.chars()) {
            if n == TITLE_CHARS {
                out.push('…');
                return out;
            }
            out.push(c);
            n += 1;
        }
    }
    out
}

/// Text of a user record that a person typed (not a meta record, tool result or <command> tag).
fn user_text(rec: &Map<String, Value>) -> Option<String> {
    if rec.get("type").and_then(Value::as_str) != Some("user") || rec.get("isMeta").is_some_and(truthy) || rec.get("isCompactSummary").is_some_and(truthy) {
        return None;
    }
    let content = rec.get("message")?.as_object()?.get("content")?;
    let text = match content {
        Value::String(s) => s.as_str(),
        Value::Array(blocks) => blocks.iter().find_map(|b| {
            let b = b.as_object()?;
            (b.get("type").and_then(Value::as_str) == Some("text")).then(|| b.get("text").and_then(Value::as_str)).flatten()
        })?,
        _ => return None,
    };
    let t = text.trim_start();
    (!t.is_empty() && !t.starts_with('<')).then(|| short_title(t))
}

/// Complete JSON objects on the lines of `buf` that contain `key` (last occurrence first).
fn title_in(buf: &[u8]) -> Option<String> {
    // custom title (set by the person) wins over the AI title, then an old-style summary
    for (key, field) in [(&b"\"customTitle\":"[..], "customTitle"), (b"\"aiTitle\":", "aiTitle"), (b"\"type\":\"summary\"", "summary")] {
        let hits: Vec<usize> = memmem::find_iter(buf, key).collect();
        for &p in hits.iter().rev() {
            let ls = memrchr(b'\n', &buf[..p]).map_or(0, |i| i + 1);
            let le = memchr(b'\n', &buf[p..]).map_or(buf.len(), |i| p + i);
            if let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(&buf[ls..le]) {
                if let Some(t) = rec.get(field).and_then(Value::as_str).map(short_title).filter(|t| !t.is_empty()) {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// (cwd, title) of a transcript, from bounded reads: the first 1 MiB (cwd, first user message,
/// title) and up to the last 2 MiB, newest window first (title records are appended over time).
fn history_meta(f: &HistFile) -> (String, String) {
    const HEAD: usize = 1 << 20;
    const TAIL_WINDOWS: u64 = 2;
    let fallback = || f.sid.chars().take(8).collect::<String>();
    let Ok(file) = File::open(&f.path) else { return (String::new(), fallback()) };
    let mut head = Vec::new();
    let _ = read_more(&file, &mut head, 0, HEAD);
    // tail windows (skipped when the head already covers the file)
    let mut title = None;
    let mut end = f.len;
    for _ in 0..TAIL_WINDOWS {
        if end <= head.len() as u64 {
            break;
        }
        let s = end.saturating_sub(CHUNK).max(head.len() as u64);
        let mut win = Vec::new();
        if read_more(&file, &mut win, s, (end - s) as usize).is_err() {
            break;
        }
        title = title_in(&win);
        if title.is_some() {
            break;
        }
        end = s;
    }
    if title.is_none() {
        title = title_in(&head);
    }
    // cwd candidates and the first typed user message, from the head's complete lines
    let complete = if head.len() < HEAD { head.len() } else { memrchr(b'\n', &head).unwrap_or(0) };
    let dir_name = f.path.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut cwds: Vec<String> = Vec::new();
    let mut first_user = None;
    for line in head[..complete].split(|&b| b == b'\n') {
        let cheap_cwd = memmem::find(line, b"\"cwd\":").is_some() || memmem::find(line, b"\"relocatedCwd\":").is_some();
        let cheap_user = first_user.is_none() && memmem::find(line, b"\"type\":\"user\"").is_some();
        if !cheap_cwd && !cheap_user {
            continue;
        }
        let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(line) else { continue };
        for k in ["cwd", "relocatedCwd"] {
            if let Some(c) = rec.get(k).and_then(Value::as_str).filter(|c| !c.is_empty()) {
                if cwds.len() < 16 && !cwds.iter().any(|x| x == c) {
                    cwds.push(c.to_string());
                }
            }
        }
        if first_user.is_none() {
            first_user = user_text(&rec);
        }
        if first_user.is_some() && cwds.iter().any(|c| encode_project(c) == dir_name) {
            break;
        }
    }
    // Long sessions can open with many title/snapshot records, pushing the first cwd past the head:
    // look further, cheaply (memmem per chunk, parse only the line that has it).
    if cwds.is_empty() && head.len() as u64 >= HEAD as u64 {
        if let Some(c) = cwd_beyond(&file, complete as u64, f.len) {
            cwds.push(c);
        }
    }
    // Claude finds a session by the folder it was started in: prefer the cwd that encodes to the
    // transcript's project folder.
    let cwd = cwds.iter().find(|c| encode_project(c) == dir_name).or(cwds.first()).cloned().unwrap_or_default();
    (cwd, title.or(first_user).unwrap_or_else(fallback))
}

/// The first non-empty `cwd` at or after byte `from`, scanning at most 64 MiB in 4 MiB windows.
/// Windows overlap by 64 KiB so a key split across a boundary is still found; the line holding a
/// hit is read whole (bounded at 8 MiB) and parsed.
fn cwd_beyond(file: &File, from: u64, len: u64) -> Option<String> {
    const WIN: u64 = 4 << 20;
    const OVERLAP: u64 = 64 << 10;
    const LIMIT: u64 = 64 << 20;
    const MAX_LINE: u64 = 8 << 20;
    let stop = len.min(from.saturating_add(LIMIT));
    let mut pos = from;
    while pos < stop {
        let n = WIN.min(stop - pos);
        let mut buf = Vec::new();
        read_more(file, &mut buf, pos, n as usize).ok()?;
        if buf.is_empty() {
            return None;
        }
        let mut off = 0;
        while let Some(i) = memmem::find(&buf[off..], b"\"cwd\":") {
            let hit = off + i;
            // line bounds: back to the previous '\n' in this window, forward from the file
            let ls = memrchr(b'\n', &buf[..hit]).map_or(pos, |j| pos + j as u64 + 1);
            let mut line = Vec::new();
            read_more(file, &mut line, ls, MAX_LINE.min(len - ls) as usize).ok()?;
            if let Some(e) = memchr::memchr(b'\n', &line) {
                line.truncate(e);
            }
            if let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(&line) {
                if let Some(c) = rec.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()) {
                    return Some(c.to_string());
                }
            }
            off = hit + 6;
        }
        if pos + n >= stop {
            break;
        }
        pos += n - OVERLAP.min(n);
    }
    None
}

/// A matching history session, ordered by (score, mtime, newer file) for the bounded heap.
struct Ranked {
    fi: usize,
    mtime_ms: u64,
    acc: Acc,
}

impl Ranked {
    fn key(&self) -> (f64, u64, std::cmp::Reverse<usize>) {
        (self.acc.score, self.mtime_ms, std::cmp::Reverse(self.fi))
    }
}
impl PartialEq for Ranked {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == std::cmp::Ordering::Equal
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Ranked {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        let (a, b) = (self.key(), o.key());
        a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2))
    }
}

/// Search the closed Claude sessions of this machine: read every top-level transcript, newest
/// first, until all are read or the time budget runs out (then partial), and keep the best
/// `opts.max` sessions by score in a bounded heap. Sessions in `exclude`, and sessions of running
/// Claude processes, are left out.
fn search_history(n: &Query, opts: HistOpts, start: Instant, exclude: &HashSet<String>) -> (Vec<HistHit>, bool) {
    use std::cmp::Reverse;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::Mutex;
    let deadline = start + opts.budget;
    let home = home_dir();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|i| format!("history-{}", i)).build() else {
        return (vec![], false);
    };
    let (mut skip, stale) = running_claude_sids(&home);
    skip.extend(exclude.iter().cloned());
    // the caller drops live agents' sessions afterwards; those come from ~/.claude/sessions
    // entries, so keep one more per entry whose pid looked dead, then cut to opts.max
    let max = opts.max.saturating_add(stale.min(64));
    let mut files = pool.install(|| history_files(&home));
    files.retain(|f| !skip.contains(&f.sid));
    if max == 0 || files.is_empty() {
        return (vec![], false);
    }
    // chunk tasks in file order (newest file first)
    let mut tasks: Vec<(usize, u64, u64)> = Vec::new();
    let mut first_task = Vec::with_capacity(files.len() + 1);
    for (fi, f) in files.iter().enumerate() {
        first_task.push(tasks.len());
        let mut s = 0;
        while s < f.len {
            let e = (s + CHUNK).min(f.len);
            tasks.push((fi, s, e));
            s = e;
        }
    }
    first_task.push(tasks.len());
    let remaining: Vec<AtomicUsize> = (0..files.len()).map(|fi| AtomicUsize::new(first_task[fi + 1] - first_task[fi])).collect();
    let failed: Vec<AtomicBool> = (0..files.len()).map(|_| AtomicBool::new(false)).collect();
    let excluded: Vec<AtomicBool> = (0..files.len()).map(|_| AtomicBool::new(false)).collect();
    // per-chunk results, taken (merged) as soon as their file is complete
    let results: Vec<Mutex<Option<Acc>>> = (0..tasks.len()).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let timed_out = AtomicBool::new(false);
    let now = now_ms();
    let heap: Mutex<BinaryHeap<Reverse<Ranked>>> = Mutex::new(BinaryHeap::with_capacity(max + 1));
    let offer = |fi: usize| {
        if failed[fi].load(SeqCst) || excluded[fi].load(SeqCst) {
            return;
        }
        let mut acc = Acc::default();
        for slot in &results[first_task[fi]..first_task[fi + 1]] {
            if let Some(a) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                acc.merge(a);
            }
        }
        if acc.excluded || (acc.count == 0 && !acc.title_hit()) {
            return;
        }
        let mtime_ms = files[fi].mtime_ms;
        acc.rank(true, mtime_ms as f64, now);
        let mut h = heap.lock().unwrap_or_else(|e| e.into_inner());
        h.push(Reverse(Ranked { fi, mtime_ms, acc }));
        if h.len() > max {
            h.pop();
        }
    };
    // called from this thread, which is not a worker of `pool`
    pool.broadcast(|_| loop {
        let t = next.fetch_add(1, SeqCst);
        if t >= tasks.len() {
            break;
        }
        if Instant::now() >= deadline {
            timed_out.store(true, SeqCst);
            break;
        }
        let (fi, s, e) = tasks[t];
        // a session already excluded by a `!term`, or unreadable, needs no more chunks read
        if !excluded[fi].load(SeqCst) && !failed[fi].load(SeqCst) {
            match search_chunk(n, Kind::Claude, &files[fi].path, s, e) {
                Ok(acc) if acc.excluded => excluded[fi].store(true, SeqCst),
                Ok(acc) if acc.count > 0 || acc.title_hit() => *results[t].lock().unwrap_or_else(|e| e.into_inner()) = Some(acc),
                Ok(_) => {}
                Err(_) => failed[fi].store(true, SeqCst),
            }
        }
        if remaining[fi].fetch_sub(1, SeqCst) == 1 {
            offer(fi);
        }
    });
    let partial = timed_out.load(SeqCst);
    if partial {
        // files cut off by the budget keep what was read
        for (fi, left) in remaining.iter().enumerate() {
            if left.load(SeqCst) > 0 {
                offer(fi);
            }
        }
    }
    let picked = heap.into_inner().unwrap_or_else(|e| e.into_inner()).into_vec();
    let mut hits: Vec<HistHit> = pool.install(|| {
        picked
            .into_par_iter()
            .filter_map(|Reverse(r)| {
                let f = &files[r.fi];
                let (cwd, title) = history_meta(f);
                // title bonus from the title shown (the scan saw only title records with a term)
                let mut acc = r.acc;
                acc.tw = [0.0; MAX_TERMS];
                n.title(&mut acc, &title);
                if acc.excluded || (acc.count == 0 && !acc.title_hit()) {
                    return None;
                }
                acc.rank(true, f.mtime_ms as f64, now);
                let project = Path::new(&cwd)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| if cwd.is_empty() { "?".into() } else { cwd.clone() });
                let folder_exists = !cwd.is_empty() && Path::new(&cwd).is_dir();
                Some(HistHit { sid: f.sid.clone(), cwd, project, title, mtime_ms: f.mtime_ms, acc, folder_exists })
            })
            .collect()
    });
    hits.sort_by(|a, b| b.acc.score.total_cmp(&a.acc.score).then(b.mtime_ms.cmp(&a.mtime_ms)).then(a.sid.cmp(&b.sid)));
    (hits, partial)
}

fn w_history(out: &mut String, hits: &[HistHit], partial: bool, n: &Query) {
    out.push_str(", \"history\": [");
    for (i, h) in hits.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str("{\"session_id\": ");
        w_str(out, &h.sid);
        out.push_str(", \"cwd\": ");
        w_str(out, &h.cwd);
        out.push_str(", \"project\": ");
        w_str(out, &h.project);
        out.push_str(", \"title\": ");
        w_str(out, &h.title);
        out.push_str(&format!(", \"mtime_ms\": {}, \"count\": {}", h.mtime_ms, h.acc.count));
        w_rank(out, &h.acc, n);
        out.push_str(", \"snippets\": ");
        w_snips(out, &h.acc, n);
        out.push_str(&format!(", \"folder_exists\": {}}}", h.folder_exists));
    }
    out.push_str(&format!("], \"history_partial\": {}", partial));
}

// ============================================================ JSON output (json.dump(ensure_ascii=False) style)

fn w_str(out: &mut String, s: &str) {
    out.push_str(&serde_json::to_string(s).unwrap());
}

fn w_val(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&py_num(n)),
        Value::String(s) => w_str(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                w_val(out, x);
            }
            out.push(']');
        }
        Value::Object(o) => {
            out.push('{');
            for (i, (k, x)) in o.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                w_str(out, k);
                out.push_str(": ");
                w_val(out, x);
            }
            out.push('}');
        }
    }
}

fn w_results(out: &mut String, results: &[(String, Acc)], n: &Query) {
    out.push('[');
    for (i, (addr, acc)) in results.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str("{\"address\": ");
        w_str(out, addr);
        out.push_str(&format!(", \"count\": {}", acc.count));
        w_rank(out, acc, n);
        out.push_str(", \"snippets\": ");
        w_snips(out, acc, n);
        out.push('}');
    }
    out.push(']');
}

/// `, "score": 12345.678, "terms_matched": [...]`
fn w_rank(out: &mut String, acc: &Acc, n: &Query) {
    out.push_str(&format!(", \"score\": {:.3}, \"terms_matched\": ", acc.score));
    w_terms(out, &n.term_texts(acc.matched));
}

fn w_terms(out: &mut String, xs: &[&str]) {
    out.push('[');
    for (i, x) in xs.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        w_str(out, x);
    }
    out.push(']');
}

/// `[{"role", "text", "ts", "terms"}, ...]`, most terms first, then newest first.
fn w_snips(out: &mut String, acc: &Acc, n: &Query) {
    out.push('[');
    for (j, s) in acc.best_snips().enumerate() {
        if j > 0 {
            out.push_str(", ");
        }
        out.push_str("{\"role\": ");
        w_str(out, s.role);
        out.push_str(", \"text\": ");
        w_str(out, &s.text);
        out.push_str(", \"ts\": ");
        w_val(out, &s.ts);
        out.push_str(", \"terms\": ");
        w_terms(out, &n.term_texts(s.terms));
        out.push('}');
    }
    out.push(']');
}

fn w_list(out: &mut String, xs: &[String]) {
    out.push('[');
    for (i, x) in xs.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        w_str(out, x);
    }
    out.push(']');
}

// ============================================================ process control (children, supersede)

/// Pids of live `hc` children. A child is registered while this lock is held across spawn, and
/// unregistered under the lock in the same step that reaps it, so the signal thread never kills a
/// pid that was already reaped (and possibly recycled) and no child is spawned after it ran.
static CHILDREN: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

fn children() -> std::sync::MutexGuard<'static, Vec<u32>> {
    CHILDREN.lock().unwrap_or_else(|e| e.into_inner())
}

fn forget_child(g: &mut Vec<u32>, pid: u32) {
    g.retain(|&p| p != pid);
}

#[cfg(unix)]
mod supersede {
    use super::children;
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime};

    /// A pidfile older than this cannot belong to a running search (the host times out at 60 s).
    const STALE: Duration = Duration::from_secs(90);
    static OWNED: Mutex<Option<PathBuf>> = Mutex::new(None);

    fn uid() -> u32 {
        unsafe { libc::getuid() }
    }

    fn pidfile() -> PathBuf {
        std::env::temp_dir().join(format!("herdr-agent-search-{}.pid", uid()))
    }

    /// (uid, start time token, executable path) of a live process.
    #[cfg(target_os = "macos")]
    fn ident(pid: i32) -> Option<(u32, String, PathBuf)> {
        use std::os::unix::ffi::OsStrExt;
        unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size);
            if n != size {
                return None;
            }
            let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            let n = libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32);
            if n <= 0 {
                return None;
            }
            buf.truncate(n as usize);
            let exe = PathBuf::from(std::ffi::OsStr::from_bytes(&buf));
            Some((info.pbi_uid, format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec), exe))
        }
    }

    #[cfg(target_os = "linux")]
    fn ident(pid: i32) -> Option<(u32, String, PathBuf)> {
        let dir = format!("/proc/{}", pid);
        let uid = fs::metadata(&dir).ok()?.uid();
        let stat = fs::read_to_string(format!("{}/stat", dir)).ok()?;
        // fields after "(comm)": state is field 3, starttime is field 22
        let start = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.to_string();
        let exe = fs::read_link(format!("{}/exe", dir)).ok()?;
        let exe = PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"));
        Some((uid, start, exe))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn ident(_pid: i32) -> Option<(u32, String, PathBuf)> {
        None // no way to verify a pid here: never signal one
    }

    /// The pidfile's (pid, start token), if it is a fresh regular file owned by us.
    fn read_pidfile(path: &PathBuf) -> Option<(i32, String)> {
        let m = fs::symlink_metadata(path).ok()?;
        if !m.file_type().is_file() || m.uid() != uid() {
            return None;
        }
        if SystemTime::now().duration_since(m.modified().ok()?).is_ok_and(|age| age > STALE) {
            return None;
        }
        let mut s = String::new();
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .ok()?
            .take(128)
            .read_to_string(&mut s)
            .ok()?;
        let mut it = s.split_whitespace();
        let pid: i32 = it.next()?.parse().ok()?;
        Some((pid, it.next()?.to_string()))
    }

    /// SIGTERM the search recorded in the pidfile, if it is still that agent-search process.
    pub fn kill_previous() {
        let path = pidfile();
        let Some((pid, start)) = read_pidfile(&path) else { return };
        if pid <= 1 || pid as u32 == std::process::id() {
            return;
        }
        let Some((puid, pstart, exe)) = ident(pid) else { return };
        let named = exe.file_name().and_then(|n| n.to_str()).is_some_and(|n| n == "agent-search");
        if puid != uid() || pstart != start || !named {
            return; // exited, recycled, or not ours
        }
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        if read_pidfile(&path).is_some_and(|(p, _)| p == pid) {
            let _ = fs::remove_file(&path);
        }
    }

    /// Record this process as the in-flight search (written to a fresh 0600 file, then renamed).
    pub fn claim() {
        let me = std::process::id() as i32;
        let Some((_, start, _)) = ident(me) else { return };
        let path = pidfile();
        let tmp = path.with_extension(format!("pid.{}.tmp", me));
        let _ = fs::remove_file(&tmp);
        let ok = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(format!("{} {}\n", me, start).as_bytes()))
            .and_then(|_| fs::rename(&tmp, &path));
        if ok.is_err() {
            let _ = fs::remove_file(&tmp);
            return;
        }
        *OWNED.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
    }

    /// Remove the pidfile if it still names this process.
    pub fn release() {
        let owned = OWNED.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(path) = owned {
            if read_pidfile(&path).is_some_and(|(p, _)| p as u32 == std::process::id()) {
                let _ = fs::remove_file(&path);
            }
        }
    }

    /// Block SIGTERM/SIGINT/SIGHUP in every thread (call before any thread exists) and handle them
    /// on one thread: kill the `hc` children, drop the pidfile, then die by the same signal.
    /// Children start with an empty signal mask (std resets it on spawn).
    pub fn install_signal_thread() {
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::sigaddset(&mut set, s);
            }
            if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
                return;
            }
            let set_copy = set;
            let spawned = std::thread::Builder::new().name("signals".into()).spawn(move || loop {
                let mut sig: libc::c_int = 0;
                if libc::sigwait(&set_copy, &mut sig) != 0 {
                    continue;
                }
                let g = children(); // held until exit: no new child can start
                for &pid in g.iter() {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
                release();
                libc::signal(sig, libc::SIG_DFL);
                let mut one: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut one);
                libc::sigaddset(&mut one, sig);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &one, std::ptr::null_mut());
                libc::raise(sig);
                libc::_exit(128 + sig);
            });
            if spawned.is_err() {
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            }
        }
    }
}

#[cfg(not(unix))]
mod supersede {
    pub fn kill_previous() {}
    pub fn claim() {}
    pub fn release() {}
    pub fn install_signal_thread() {}
}

// ============================================================ herdr driver (hc)

fn run_cmd(args: &[String], timeout: Duration) -> Option<(i32, String)> {
    run_cmd_full(args, timeout, false).map(|(c, o, _)| (c, o))
}

/// Run argv (never through a shell) with a deadline; (exit code, stdout, stderr if captured).
fn run_cmd_full(args: &[String], timeout: Duration, capture_err: bool) -> Option<(i32, String, String)> {
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if capture_err { Stdio::piped() } else { Stdio::null() });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = {
        let mut g = children();
        let c = cmd.spawn().ok()?;
        g.push(c.id());
        c
    };
    let pid = child.id();
    let drain = |p: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut p) = p {
                let _ = p.read_to_end(&mut v);
            }
            v
        })
    };
    let reader = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let ereader = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    let status = loop {
        let mut g = children();
        match child.try_wait() {
            Ok(Some(st)) => {
                forget_child(&mut g, pid);
                break st;
            }
            Ok(None) if Instant::now() < deadline => {
                drop(g);
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                forget_child(&mut g, pid);
                return None;
            }
        }
    };
    let out = reader.join().ok()?;
    let err = ereader.join().ok()?;
    Some((
        status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    ))
}

fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or(".EXE;.CMD;.BAT".into()).split(';').map(|s| s.to_string()).collect()
    } else {
        vec![String::new()]
    };
    for d in std::env::split_paths(&path) {
        for e in &exts {
            let p = d.join(format!("{}{}", name, e));
            if p.is_file() {
                return Some(p.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn kind_of(term: &Value) -> Option<&'static str> {
    let app = term.pointer("/status/app").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let fg = term.get("foreground");
    let mut prog = vec![fg.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or("").to_string()];
    if let Some(Value::Array(argv)) = fg.and_then(|f| f.get("argv")) {
        prog.extend(argv.iter().take(2).map(|a| py_str(Some(a)).into_owned()));
    }
    let prog = prog.join(" ").to_lowercase();
    ["claude", "codex", "opencode"].into_iter().find(|k| app.contains(k) || prog.contains(k))
}

fn describe(hc: &str, address: &str) -> Option<Value> {
    let (rc, out) = run_cmd(&[hc.into(), "get".into(), address.into(), "--json".into()], HC_TIMEOUT)?;
    if rc != 0 {
        return None;
    }
    let term: Value = serde_json::from_str(&out).ok()?;
    let kind = kind_of(&term)?;
    let fg = term.get("foreground").cloned().unwrap_or(Value::Null);
    let cwd = fg.get("cwd").filter(|v| truthy(v)).or_else(|| term.get("cwd")).cloned().unwrap_or(Value::Null);
    let mut m = Map::new();
    m.insert("kind".into(), Value::String(kind.into()));
    m.insert("pid".into(), fg.get("pid").cloned().unwrap_or(Value::Null));
    m.insert("cwd".into(), cwd);
    m.insert("since".into(), term.get("created_ms").cloned().unwrap_or(Value::Null));
    Some(Value::Object(m))
}

/// Programs tried on a remote machine, in order. `hc exec --on` runs argv directly (no shell) with
/// the remote home as the working directory, so the relative path is ~/.local/bin/agent-search
/// there: the place the installer puts it, and often not on the PATH of a non-login process.
const REMOTE_PROGRAMS: [&str; 2] = ["agent-search", ".local/bin/agent-search"];

/// Remote machines: run `agent-search --agents` there through `hc exec`. The query travels as one
/// argv element; no shell string is ever built. Returns (results, skipped, unreachable).
fn search_remote(hc: &str, machine: &str, q: &str, agents: &Map<String, Value>) -> (Vec<Value>, Vec<String>, Vec<String>) {
    let js = serde_json::to_string(agents).unwrap();
    let deadline = Instant::now() + REMOTE_TIMEOUT;
    for prog in REMOTE_PROGRAMS {
        let args: Vec<String> =
            [hc, "exec", "--on", machine, "--", prog, "--agents", q, js.as_str()].iter().map(|s| s.to_string()).collect();
        let left = deadline.saturating_duration_since(Instant::now());
        match run_cmd_full(&args, left, true) {
            Some((0, out, _)) => {
                if let Ok(d) = serde_json::from_str::<Value>(&out) {
                    let res = d.get("results").and_then(Value::as_array).cloned().unwrap_or_default();
                    let skip = d
                        .get("skipped")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    return (res, skip, vec![]);
                }
                break;
            }
            // not installed under this name: hc reports spawn_failed (exit 1), a shell 127
            Some((rc, _, err)) if rc == 127 || err.contains("spawn_failed") => continue,
            _ => break,
        }
    }
    (vec![], vec![], agents.keys().cloned().collect())
}

/// hc: PATH, then the usual install places (GUI apps on macOS get a minimal PATH), then Windows.
fn find_hc() -> String {
    if let Some(p) = which("hc") {
        return p;
    }
    let mut cands = vec![home_dir().join(".local").join("bin").join("hc")];
    cands.push(PathBuf::from("/opt/homebrew/bin/hc"));
    cands.push(PathBuf::from("/usr/local/bin/hc"));
    if let Some(p) = cands.into_iter().find(|p| p.is_file()) {
        return p.to_string_lossy().into_owned();
    }
    let base = std::env::var("LOCALAPPDATA").unwrap_or_default();
    Path::new(&base).join("Programs").join("herdr-core").join("hc.exe").to_string_lossy().into_owned()
}

fn acc_to_value(addr: &str, acc: &Acc, n: &Query) -> Value {
    let mut s = String::new();
    w_results(&mut s, &[(addr.to_string(), acc.clone())], n);
    let mut v: Vec<Value> = serde_json::from_str(&s).unwrap();
    v.pop().unwrap()
}

fn main_hc(q: &str, hc_arg: Option<&str>, hist: Option<HistOpts>, start: Instant) -> i32 {
    // closed sessions are searched on their own threads, alongside the live search
    let hist_max = hist.map_or(0, |o| o.max);
    let n = std::sync::Arc::new(Query::new(q));
    let hist = hist.map(|o| {
        let n = n.clone();
        std::thread::spawn(move || search_history(&n, o, start, &HashSet::new()))
    });
    let hc = hc_arg.map(String::from).unwrap_or_else(find_hc);
    let ls: Value = match run_cmd(&[hc.clone(), "ls".into(), "--json".into()], HC_TIMEOUT).and_then(|(_, o)| serde_json::from_str(&o).ok()) {
        Some(v) => v,
        None => {
            eprintln!("agent-search: `{} ls --json` failed", hc);
            return 1;
        }
    };
    let live: Vec<String> = ls
        .get("terminals")
        .and_then(Value::as_array)
        .map(|ts| {
            ts.iter()
                .filter(|t| t.get("state").and_then(Value::as_str) == Some("live"))
                .filter_map(|t| t.get("address").map(|a| py_str(Some(a)).into_owned()))
                .collect()
        })
        .unwrap_or_default();
    let pool8 = rayon::ThreadPoolBuilder::new().num_threads(8).build().unwrap();
    let described: Vec<Option<Value>> = pool8.install(|| live.par_iter().map(|a| describe(&hc, a)).collect());
    let mut skipped: Vec<String> = live.iter().zip(&described).filter(|(_, d)| d.is_none()).map(|(a, _)| a.clone()).collect();
    let mut groups: Vec<(String, Map<String, Value>)> = Vec::new();
    for (a, d) in live.iter().zip(described) {
        if let Some(d) = d {
            let (machine, local) = match a.rfind('/') {
                Some(i) => (a[..i].to_string(), a[i + 1..].to_string()),
                None => (String::new(), a.clone()),
            };
            let key = if machine.is_empty() { a.clone() } else { local };
            match groups.iter_mut().find(|(m, _)| *m == machine) {
                Some((_, g)) => {
                    g.insert(key, d);
                }
                None => {
                    let mut g = Map::new();
                    g.insert(key, d);
                    groups.push((machine, g));
                }
            }
        }
    }
    /// per machine: (results, skipped, unreachable, live Claude session ids)
    type GroupOut = (Vec<Value>, Vec<String>, Vec<String>, HashSet<String>);
    let outs: Vec<GroupOut> = groups
        .par_iter()
        .map(|(machine, g)| {
            if machine.is_empty() {
                let (res, skip, sids) = search_agents(&n, g);
                (res.iter().map(|(a, acc)| acc_to_value(a, acc, &n)).collect(), skip, vec![], sids)
            } else {
                let (mut res, skip, down) = search_remote(&hc, machine, q, g);
                let fix = |a: &str| format!("{}/{}", machine, a);
                for r in &mut res {
                    if let Some(Value::String(a)) = r.get_mut("address") {
                        *a = fix(a);
                    }
                }
                (res, skip.iter().map(|a| fix(a)).collect(), down.iter().map(|a| fix(a)).collect(), HashSet::new())
            }
        })
        .collect();
    let mut results = Vec::new();
    let mut unreachable = Vec::new();
    let mut live_sids = HashSet::new();
    for (r, s, u, l) in outs {
        results.extend(r);
        skipped.extend(s);
        unreachable.extend(u);
        live_sids.extend(l);
    }
    // best first (a remote agent-search older than ranking sends no score: 0); ties: newest
    // matching message, then address
    let score = |r: &Value| r.get("score").and_then(Value::as_f64).unwrap_or(0.0);
    let key = |r: &Value| -> String {
        r.get("snippets")
            .and_then(Value::as_array)
            .map(|ss| ss.iter().filter_map(|s| s.get("ts").and_then(Value::as_str)).max().unwrap_or("").to_string())
            .unwrap_or_default()
    };
    let addr = |r: &Value| r.get("address").and_then(Value::as_str).unwrap_or("").to_string();
    results.sort_by(|a, b| score(b).total_cmp(&score(a)).then_with(|| key(b).cmp(&key(a))).then_with(|| addr(a).cmp(&addr(b))));
    let mut out = String::from("{\"results\": ");
    w_val(&mut out, &Value::Array(results));
    out.push_str(", \"skipped\": ");
    w_list(&mut out, &skipped);
    out.push_str(", \"unreachable\": ");
    w_list(&mut out, &unreachable);
    if let Some(h) = hist {
        let (mut hits, partial) = h.join().unwrap_or_else(|_| (vec![], true));
        hits.retain(|x| !live_sids.contains(&x.sid)); // live agents show above, not as history
        hits.truncate(hist_max);
        w_history(&mut out, &hits, partial, &n);
    }
    out.push('}');
    emit(&out)
}

/// `--history-only`: no hc, no live agents; the output has the same shape.
fn main_history_only(q: &str, opts: HistOpts, start: Instant) -> i32 {
    let n = Query::new(q);
    let (mut hits, partial) = search_history(&n, opts, start, &HashSet::new());
    hits.truncate(opts.max);
    let mut out = String::from("{\"results\": [], \"skipped\": [], \"unreachable\": []");
    w_history(&mut out, &hits, partial, &n);
    out.push('}');
    emit(&out)
}

fn emit(s: &str) -> i32 {
    let mut so = std::io::stdout().lock();
    if so.write_all(s.as_bytes()).and_then(|_| so.flush()).is_err() {
        return 1;
    }
    0
}

fn main() {
    let start = Instant::now();
    supersede::install_signal_thread(); // before any other thread exists
    let mut args: Vec<String> = std::env::args().collect();
    let flags: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    match flags.as_slice() {
        ["--version"] => {
            println!("agent-search {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        ["--cancel-search"] | ["--cancel-search", "--supersede"] | ["--supersede", "--cancel-search"] => {
            supersede::kill_previous();
            std::process::exit(0);
        }
        _ => {}
    }
    // Leading flags, each only when a query still follows it (a lone `--supersede` is a query, as
    // in search.py): --supersede, --no-history, --history-only, --history-max N,
    // --history-budget-ms N.
    let mut supersede = false;
    let mut history = true;
    let mut history_only = false;
    let mut hopts = HistOpts { max: HISTORY_MAX, budget: Duration::from_millis(HISTORY_BUDGET_MS) };
    loop {
        let num = |i: usize| args.get(i).and_then(|v| v.parse::<u64>().ok());
        match args.get(1).map(String::as_str) {
            Some("--supersede") if args.len() >= 3 => supersede = true,
            Some("--no-history") if args.len() >= 3 => history = false,
            Some("--history-only") if args.len() >= 3 => history_only = true,
            Some("--history-max") if args.len() >= 4 && num(2).is_some() => {
                hopts.max = num(2).unwrap() as usize;
                args.remove(1);
            }
            Some("--history-budget-ms") if args.len() >= 4 && num(2).is_some() => {
                hopts.budget = Duration::from_millis(num(2).unwrap());
                args.remove(1);
            }
            _ => break,
        }
        args.remove(1);
    }
    if supersede {
        supersede::kill_previous();
        supersede::claim();
    }
    let code = match args.get(1).map(String::as_str) {
        Some("--agents") if args.len() >= 4 => {
            let agents: Map<String, Value> = match serde_json::from_str(&args[3]) {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("agent-search: bad agents JSON: {}", e);
                    std::process::exit(1);
                }
            };
            let n = Query::new(&args[2]);
            let (results, skipped, _) = search_agents(&n, &agents);
            let mut out = String::from("{\"results\": ");
            w_results(&mut out, &results, &n);
            out.push_str(", \"skipped\": ");
            w_list(&mut out, &skipped);
            out.push('}');
            emit(&out)
        }
        Some(q) if q != "--agents" && history_only => main_history_only(q, hopts, start),
        Some(q) if q != "--agents" => main_hc(q, args.get(2).map(String::as_str), history.then_some(hopts), start),
        _ => {
            eprintln!(
                "usage: agent-search [--supersede] [--no-history | --history-only] [--history-max N] [--history-budget-ms N] <query> [hc path]\n       agent-search --agents <query> <agents-json>\n       agent-search --cancel-search [--supersede]\n       agent-search --version"
            );
            2
        }
    };
    supersede::release();
    std::process::exit(code);
}
