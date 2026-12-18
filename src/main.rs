//! agent-search: drop-in Rust replacement for herdr-agent-search's search.py.
//!
//! Usage: agent-search [--supersede] <query> [hc path]
//!        agent-search --agents <query> <agents-json>
//!        agent-search --cancel-search [--supersede]
//!        agent-search --version
//!
//! `--supersede` (Unix): SIGTERM the earlier search recorded in a per-user pidfile in the temp dir
//! (after checking that pid is still an agent-search process of this user, started at the time
//! recorded), then record this process. `--cancel-search` only does the kill. A search that gets
//! SIGTERM/SIGINT/SIGHUP kills its own `hc` children, drops its pidfile and dies by that signal.
//! Output JSON is the same as search.py:
//!   {"results": [{"address", "count", "snippets": [{"role", "text", "ts"}]}], "skipped": [...], "unreachable": [...]}
//!
//! Design: all agents' transcripts are resolved in one pass (one walk of ~/.claude/projects, one
//! query per sqlite DB), every transcript is split into ~1 MiB line-aligned chunks, and chunks are
//! searched in parallel (rayon). Each chunk is read with positional reads (bounded memory, no mmap,
//! so a truncated file cannot SIGBUS), ASCII-lowercased, and scanned with memchr::memmem for a
//! prefilter pattern; only lines that hold a candidate are decoded and JSON-parsed. Per-chunk
//! results (count + newest 3 snippets) merge associatively in file order.

use memchr::{memchr, memmem, memrchr};
use rayon::prelude::*;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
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

    /// Next candidate position >= from in the lowered buffer.
    fn next_candidate(&self, pats: &[Pat], low: &[u8], from: usize, cache: &mut [Option<usize>]) -> Option<usize> {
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
                                    Some((k, i)) if !Self::u_danger(low, hit, k, i) => at = hit + 1,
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

    fn row_is_candidate(&self, low: &[u8]) -> bool {
        match &self.pats {
            None => true,
            Some(pats) => {
                let mut cache = vec![None; pats.len()];
                self.next_candidate(pats, low, 0, &mut cache).is_some()
            }
        }
    }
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

// ============================================================ accumulation

#[derive(Clone)]
struct Snip {
    role: &'static str,
    text: String,
    ts: Value,
}

#[derive(Default)]
struct Acc {
    count: u64,
    snips: VecDeque<Snip>,
}

impl Acc {
    fn push(&mut self, s: Snip) {
        if self.snips.len() == MAX_SNIPPETS {
            self.snips.pop_front();
        }
        self.snips.push_back(s);
    }
    fn merge(&mut self, other: Acc) {
        self.count += other.count;
        for s in other.snips {
            self.push(s);
        }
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

impl Needle {
    /// `collect()` for one piece.
    fn piece(&self, acc: &mut Acc, role: &'static str, text: &str, ts: &Value) {
        let low = text.to_lowercase();
        let (at, count) = if self.ql.is_empty() {
            (0, low.chars().count() as u64 + 1)
        } else {
            match self.finder.find(low.as_bytes()) {
                None => return,
                Some(at) => (at, self.finder.find_iter(low.as_bytes()).count() as u64),
            }
        };
        acc.count += count;
        acc.push(Snip { role, text: snippet(text, &low, at, self.q_chars), ts: ts.clone() });
    }
}

// ============================================================ adapters

#[derive(Clone, Copy)]
enum Kind {
    Claude,
    Codex,
}

fn claude_record(n: &Needle, acc: &mut Acc, rec: &Map<String, Value>) {
    let who = match rec.get("type").and_then(Value::as_str) {
        Some("user") => "you",
        Some("assistant") => "claude",
        _ => return,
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

fn codex_record(n: &Needle, acc: &mut Acc, rec: &Map<String, Value>) {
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

fn process_line(n: &Needle, kind: Kind, acc: &mut Acc, line: &[u8]) {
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
fn search_lines(n: &Needle, kind: Kind, acc: &mut Acc, data: &[u8]) {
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
                let p = match n.next_candidate(pats, &low, pos, &mut cache) {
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
fn scan_tail(n: &Needle, f: &File, off: u64) -> std::io::Result<(bool, u64)> {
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
            cand = n.next_candidate(pats, &scan, 0, &mut cache).is_some();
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
fn search_chunk(n: &Needle, kind: Kind, path: &Path, s: u64, e: u64) -> std::io::Result<Acc> {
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

fn opencode_session(n: &Needle, conn: &rusqlite::Connection, sid: &str) -> rusqlite::Result<Acc> {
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

fn resolve_claude(home: &Path, agents: &[(&String, &Value)], plans: &mut [Plan]) {
    let idx: Vec<usize> = (0..agents.len()).filter(|&i| agents[i].1.get("kind").and_then(Value::as_str) == Some("claude")).collect();
    if idx.is_empty() {
        return;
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
    for (i, sid) in sids {
        plans[i] = match sid.and_then(|s| best.get(&format!("{}.jsonl", s))) {
            Some((p, m)) if m.is_file() => Plan::File(Kind::Claude, p.clone(), m.len()),
            _ => Plan::Skip,
        };
    }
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

/// {address: agent} -> (results [(address, Acc)], skipped addresses)
fn search_agents(q: &str, agents: &Map<String, Value>) -> (Vec<(String, Acc)>, Vec<String>) {
    let n = Needle::new(q);
    let home = home_dir();
    let list: Vec<(&String, &Value)> = agents.iter().collect();
    let mut plans: Vec<Plan> = (0..list.len()).map(|_| Plan::Skip).collect();
    resolve_claude(&home, &list, &mut plans);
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
                Task::File(k, i, path, s, e) => (*i, search_chunk(&n, *k, path, *s, *e).ok()),
                Task::OpenCode(i, sid) => {
                    if conn.is_none() {
                        *conn = ocdb.as_deref().and_then(|p| open_ro(p).ok());
                    }
                    (*i, conn.as_ref().and_then(|c| opencode_session(&n, c, sid).ok()))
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
    for ((addr, _), acc) in list.iter().zip(accs) {
        match acc {
            None => skipped.push((*addr).clone()),
            Some(a) if a.count > 0 => results.push(((*addr).clone(), a)),
            Some(_) => {}
        }
    }
    (results, skipped)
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

fn w_results(out: &mut String, results: &[(String, Acc)]) {
    out.push('[');
    for (i, (addr, acc)) in results.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str("{\"address\": ");
        w_str(out, addr);
        out.push_str(&format!(", \"count\": {}, \"snippets\": [", acc.count));
        for (j, s) in acc.snips.iter().rev().enumerate() {
            if j > 0 {
                out.push_str(", ");
            }
            out.push_str("{\"role\": ");
            w_str(out, s.role);
            out.push_str(", \"text\": ");
            w_str(out, &s.text);
            out.push_str(", \"ts\": ");
            w_val(out, &s.ts);
            out.push('}');
        }
        out.push_str("]}");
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

fn acc_to_value(addr: &str, acc: &Acc) -> Value {
    let mut s = String::new();
    w_results(&mut s, &[(addr.to_string(), Acc { count: acc.count, snips: acc.snips.clone() })]);
    let mut v: Vec<Value> = serde_json::from_str(&s).unwrap();
    v.pop().unwrap()
}

fn main_hc(q: &str, hc_arg: Option<&str>) -> i32 {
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
    let outs: Vec<(Vec<Value>, Vec<String>, Vec<String>)> = groups
        .par_iter()
        .map(|(machine, g)| {
            if machine.is_empty() {
                let (res, skip) = search_agents(q, g);
                (res.iter().map(|(a, acc)| acc_to_value(a, acc)).collect(), skip, vec![])
            } else {
                let (mut res, skip, down) = search_remote(&hc, machine, q, g);
                let fix = |a: &str| format!("{}/{}", machine, a);
                for r in &mut res {
                    if let Some(Value::String(a)) = r.get_mut("address") {
                        *a = fix(a);
                    }
                }
                (res, skip.iter().map(|a| fix(a)).collect(), down.iter().map(|a| fix(a)).collect())
            }
        })
        .collect();
    let mut results = Vec::new();
    let mut unreachable = Vec::new();
    for (r, s, u) in outs {
        results.extend(r);
        skipped.extend(s);
        unreachable.extend(u);
    }
    let key = |r: &Value| -> String {
        r.get("snippets")
            .and_then(Value::as_array)
            .map(|ss| ss.iter().filter_map(|s| s.get("ts").and_then(Value::as_str)).max().unwrap_or("").to_string())
            .unwrap_or_default()
    };
    results.sort_by(|a, b| key(b).cmp(&key(a)));
    let mut out = String::from("{\"results\": ");
    w_val(&mut out, &Value::Array(results));
    out.push_str(", \"skipped\": ");
    w_list(&mut out, &skipped);
    out.push_str(", \"unreachable\": ");
    w_list(&mut out, &unreachable);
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
    // `--supersede <query> [hc]`; a lone `--supersede` is a query, as in search.py
    if args.len() >= 3 && args[1] == "--supersede" {
        args.remove(1);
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
            let (results, skipped) = search_agents(&args[2], &agents);
            let mut out = String::from("{\"results\": ");
            w_results(&mut out, &results);
            out.push_str(", \"skipped\": ");
            w_list(&mut out, &skipped);
            out.push('}');
            emit(&out)
        }
        Some(q) if q != "--agents" => main_hc(q, args.get(2).map(String::as_str)),
        _ => {
            eprintln!(
                "usage: agent-search [--supersede] <query> [hc path]\n       agent-search --agents <query> <agents-json>\n       agent-search --cancel-search [--supersede]\n       agent-search --version"
            );
            2
        }
    };
    supersede::release();
    std::process::exit(code);
}
