// The write path (SPEC.md §3 / §4 / §6 / §7 / §8): mint ids, serialize markers,
// stamp an unmarked corpus, refresh drifted hashes, and repair duplicate ids.
// Port of impl/js/src/stamp.js (and the Python reference
// impl/py/src/markstay/stamp.py); the three are gated by the shared conformance
// corpus.
//
// String-level and parser-free like the rest of the core (no Markdown parser), so
// it stays dependency-free and `no_std` + `alloc` (the marker surgery below reuses
// the hand-rolled scanner in markers.rs rather than a regex). Every operation is
// idempotent in the obvious sense: stamping an already-stamped document is a
// no-op, restamping an undrifted document is a no-op, and repairing a document
// with no duplicates is a no-op.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::code::{
    code_lines_after_mark, fence_state_after_mark, marker_outside_code, strip_markers_outside_code,
    CodeMask,
};
use crate::hash::{body_hash, normalize_newlines};
use crate::id::is_id_charset;
use crate::markers::{
    find_hash_hex_span, find_markers, find_stay_span, is_id_byte, rewrite_markers, Marker, Syntax,
};
use crate::parse::parse_after_mark;
use crate::segment::{blank_frontmatter, frontmatter_write_refusal, segment_blank_line};
use crate::text::{ascii_trim, split_mark};

/// Default truncation for a freshly written hash (§8 permits any prefix). 12 hex =
/// 48 bits, enough to make an accidental same-prefix collision within one document
/// negligible, while staying lighter than the full 64-char digest.
pub const DEFAULT_HASH_LENGTH: usize = 12;

fn contains_host_closer(body: &str, syntax: Syntax) -> bool {
    match syntax {
        Syntax::Html => body.contains("-->") || body.contains("--!>"),
        Syntax::Mdx => body.contains("*/"),
    }
}

/// A marker serialization error (SPEC.md §3 / §4). Mirrors the JS `throw` /
/// Python `raise`: a malformed id, a non-hex hash, a malformed attribute key, a
/// value outside the printable-ASCII set allowed by the one-line writer contract,
/// or a value that would close the marker early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatError {
    /// `id` does not match the §6 charset `[A-Za-z0-9_-]+`.
    InvalidId(String),
    /// `hash` is not a non-empty hex string.
    NonHexHash(String),
    /// An attribute key does not match the §4 grammar `[A-Za-z][A-Za-z0-9_-]*`.
    InvalidKey(String),
    /// A value contains a character outside the one-line writer set.
    ///
    /// The historical variant name is retained for source compatibility. The §4
    /// reader grammar admits normalized LF as `qchar` inside a quoted value, but
    /// §3.3 requires writers to emit markers on one line.
    NonQchar(String),
    /// A serialized value contains a host-comment closing sequence.
    Terminator(Syntax),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Minted {
    pub id: String,
    /// 1-based line of the inserted marker.
    pub line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renamed {
    pub from: String,
    pub to: String,
}

/// A leading span of 1-based lines, `start..=end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug)]
pub struct StampResult {
    pub text: String,
    pub minted: Vec<Minted>,
    /// The leading frontmatter-shaped span this run declined to write into
    /// (SPEC.md §5.3): line 1 opens with `---`, the first later `---` or `...`
    /// closes on line `end`, and recognition rejected the span only because its
    /// YAML payload holds a blank line. `Some` only when the span withheld a stay
    /// that would otherwise have been minted. The rest of the document is stamped
    /// as usual.
    pub refused_frontmatter: Option<LineSpan>,
}

#[derive(Clone, Debug)]
pub struct RestampResult {
    pub text: String,
    pub refreshed: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct RepairResult {
    pub text: String,
    pub renamed: Vec<Renamed>,
}

/// Options for [`stamp`]. `Default` is `{ html, hash: true, hash_length: 12 }`.
#[derive(Clone, Debug)]
pub struct StampOptions {
    pub syntax: Syntax,
    pub hash: bool,
    pub hash_length: usize,
}

impl Default for StampOptions {
    fn default() -> Self {
        StampOptions { syntax: Syntax::Html, hash: true, hash_length: DEFAULT_HASH_LENGTH }
    }
}

/// Options for [`restamp`]. `hash_length = None` preserves each marker's stored
/// precision; `add_missing` injects a hash into hashless markers.
#[derive(Clone, Debug, Default)]
pub struct RestampOptions {
    pub hash_length: Option<usize>,
    pub add_missing: bool,
}

/// §4 attribute key grammar `^[A-Za-z][A-Za-z0-9_-]*$`.
fn is_valid_key(k: &str) -> bool {
    let mut bytes = k.bytes();
    match bytes.next() {
        Some(b) if b.is_ascii_alphabetic() => {}
        _ => return false,
    }
    bytes.all(is_id_byte)
}

/// Serialize one attribute value (SPEC.md §4): a bare token when it is non-empty,
/// has no whitespace or double quote, and is all printable ASCII; otherwise a
/// double-quoted string with `\` and `"` escaped.
///
/// Readers admit normalized LF inside quotes, but §3.3 requires writers to emit
/// markers on one line. This writer subset is printable ASCII 0x20-0x7E.
pub fn format_attr_value(value: &str) -> Result<String, FormatError> {
    // §3.3's one-line writer subset of §4 values: printable ASCII only.
    if !value.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err(FormatError::NonQchar(value.to_string()));
    }
    // Bare token iff non-empty, all printable-non-space ASCII, and no `"`.
    if !value.is_empty()
        && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
        && !value.contains('"')
    {
        return Ok(value.to_string());
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

/// Serialize a marker (SPEC.md §3 / §4).
///
/// * `id`     required, matches the §6 charset `[A-Za-z0-9_-]+`
/// * `hash`   optional hex; emitted as `hash=sha256:<hex>` (folded lowercase)
/// * `attrs`  extra `(key, value)` attributes; keys must satisfy the §4 key
///   grammar (callers namespace extensions with `x-` themselves)
/// * `syntax` `Html` (`<!-- ... -->`) or `Mdx` (`{/* ... */}`)
///
/// Errors if the id/hash/keys are malformed, or if a serialized value would
/// contain the syntax's closing delimiter (which would break the marker).
pub fn format_marker(
    id: &str,
    hash: Option<&str>,
    attrs: &[(&str, &str)],
    syntax: Syntax,
) -> Result<String, FormatError> {
    if !is_id_charset(id) {
        return Err(FormatError::InvalidId(id.to_string()));
    }
    let mut body = String::from("stay:");
    body.push_str(id);
    if let Some(h) = hash {
        if h.is_empty() || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(FormatError::NonHexHash(h.to_string()));
        }
        body.push_str(" hash=sha256:");
        body.push_str(&h.to_ascii_lowercase());
    }
    for &(k, v) in attrs {
        if !is_valid_key(k) {
            return Err(FormatError::InvalidKey(k.to_string()));
        }
        body.push(' ');
        body.push_str(k);
        body.push('=');
        body.push_str(&format_attr_value(v)?);
    }
    if contains_host_closer(&body, syntax) {
        return Err(FormatError::Terminator(syntax));
    }
    Ok(match syntax {
        Syntax::Mdx => {
            let mut s = String::from("{/* ");
            s.push_str(&body);
            s.push_str(" */}");
            s
        }
        Syntax::Html => {
            let mut s = String::from("<!-- ");
            s.push_str(&body);
            s.push_str(" -->");
            s
        }
    })
}

/// Mint an id from `new_id` that is not already present in `used`; record it.
fn mint_unique(used: &mut BTreeSet<String>, new_id: &mut dyn FnMut() -> String) -> String {
    loop {
        let id = new_id();
        if !used.contains(&id) {
            used.insert(id.clone());
            return id;
        }
    }
}

/// A writer's output with the byte-order mark it set aside back in front (SPEC.md
/// §5.7): kept when the input had one, never added.
fn with_mark(mark: &str, mut text: String) -> String {
    text.insert_str(0, mark);
    text
}

struct PendingBlock {
    /// 1-based first line.
    start: usize,
    last_line0: usize,
    content: String,
    has_id: bool,
    /// SPEC.md §3.3 writer rule: this block's span lies inside a listing, or a
    /// marker written after it would.
    in_fence: bool,
}

/// Stamp every unmarked content block (SPEC.md §5/§6): for each block with no
/// well-formed id, mint one (via `new_id`, deduped against existing ids) and
/// append its marker on a new line directly after the block (the §3.1 trailing
/// form, no blank line, so it binds to that block). Blocks that already carry a
/// well-formed id are left untouched, and block bodies are never modified.
///
/// Returns [`StampResult`] with LF-normalized `text` and `minted` `[{id, line}]`.
/// A leading byte-order mark is no part of any block and stays the first character
/// of `text` (§5.7).
pub fn stamp(md: &str, opts: &StampOptions, new_id: impl FnMut() -> String) -> StampResult {
    let (mark, rest) = split_mark(md);
    let result = stamp_after_mark(rest, opts, new_id);
    StampResult { text: with_mark(mark, result.text), ..result }
}

fn stamp_after_mark(
    md: &str,
    opts: &StampOptions,
    mut new_id: impl FnMut() -> String,
) -> StampResult {
    let norm = normalize_newlines(md);
    let blanked = blank_frontmatter(&norm).into_owned();
    // SPEC.md §5.3 (v1.11): lines 1 to `frontmatter_end` are YAML to a frontmatter
    // reader even though recognition rejected them, so nothing is inserted there.
    let frontmatter_end = frontmatter_write_refusal(&norm);
    // SPEC.md §3.3, computed on the blanked text so it agrees line-for-line with
    // what `parse_after_mark` sees. `open_after` is the writer's half of the rule: a
    // marker appended after a line a fence is still open on lands *inside the
    // listing*, which is how this project's own §4 grammar block acquired a real
    // marker in the middle of its ABNF.
    let fences = fence_state_after_mark(&blanked);
    // §3.5: the closed inline code spans join the fence lines in the reader's
    // mask, so a block quoting an example inline is unstamped like a fence.
    let code = CodeMask::from_fence(&blanked, fences.inside.clone());

    // Existing ids across the whole document, so a minted id can't collide. The raw
    // scan is deliberate: an id shown in a fenced example is not an id, but minting
    // the same token beside it would read as one to every human.
    let mut used: BTreeSet<String> = BTreeSet::new();
    for mk in find_markers(&norm, 0) {
        if !mk.malformed {
            if let Some(id) = mk.id {
                used.insert(id);
            }
        }
    }

    // Walk blank-line chunks, mirroring parse.rs attachment, but keep each content
    // block's last source line so a marker can be inserted right after it. Leading
    // frontmatter is blanked first, exactly as parse.rs does it, so the write
    // path never mints an id for document metadata: a marker stamped there would
    // have no block to attach to and lint would (correctly) call it an orphan.
    // Blanking is line-for-line, so the insertion points below still index `norm`.
    let mut needs_stamp: Vec<PendingBlock> = Vec::new();
    let mut current: Option<usize> = None;
    for (start, chunk) in segment_blank_line(&blanked) {
        let stripped = strip_markers_outside_code(&chunk, &code, start - 1);
        let content = ascii_trim(&stripped).to_string();
        // SPEC.md §16: a marker carrying `subhash` addresses a list item, so it never
        // makes the block around it stamped. Unconditional, like the guard in
        // `restamp`: a tool that cannot see children still has to leave the container
        // stampable, or a child-stamped list never gets a stay of its own.
        let has_id = find_markers(&chunk, start - 1).iter().any(|mk| {
            mk.id.is_some()
                && mk.is_block_stay()
                // §3.3, §3.5: an example never stamps its block.
                && marker_outside_code(mk, &code)
        });
        if !content.is_empty() {
            let n_lines = chunk.split('\n').count();
            // `start` is the chunk's 1-based first line (segment_blank_line), and the
            // chunk holds only its non-blank lines, so its 0-based last line is
            // (start - 1) + (n_lines - 1) = start + n_lines - 2.
            // §3.3 writer rule, in the two halves it actually has. A block is
            // refused when a fence was already open *before* its first line (its
            // span lies inside a listing), or when one is still open after its last
            // (the marker would be written into the listing). Both are needed and
            // neither implies the other: the baseline segmenter splits a blank-line
            // fence into halves, and the second half starts inside the fence while
            // ending on the closing line, where an insertion-point test alone would
            // happily stamp half a listing. "Before its first line" rather than "its
            // first line is code" is what keeps a complete fence stampable under
            // §5.2, where the block *is* the fence and takes its stay after the
            // closing line in the ordinary way.
            let in_fence = fences.open_after.contains(&(start - 1))
                || fences.open_after.contains(&(start + n_lines - 1));
            needs_stamp.push(PendingBlock {
                start,
                last_line0: start + n_lines - 2,
                content,
                has_id,
                in_fence,
            });
            current = Some(needs_stamp.len() - 1);
        } else if let Some(idx) = current {
            // marker-only chunk: its id (if any) identifies the preceding block
            if has_id {
                needs_stamp[idx].has_id = true;
            }
        }
    }

    let mut insert_after: BTreeMap<usize, String> = BTreeMap::new();
    let mut minted: Vec<Minted> = Vec::new();
    let mut frontmatter_withheld = false;
    for blk in &needs_stamp {
        if blk.has_id || blk.in_fence {
            continue;
        }
        if frontmatter_end.is_some_and(|end| blk.start <= end) {
            // SPEC.md §5.3: a block that starts in the span gets no minted stay,
            // even a chunk that runs on past the closer into the body: a marker
            // after it would bind to a block whose body is half YAML.
            frontmatter_withheld = true;
            continue;
        }
        let id = mint_unique(&mut used, &mut new_id);
        let hex =
            if opts.hash { Some(body_hash(&blk.content, Some(opts.hash_length))) } else { None };
        let marker = format_marker(&id, hex.as_deref(), &[], opts.syntax)
            .expect("format_marker: a minted id and computed hash are well-formed");
        insert_after.insert(blk.last_line0, marker);
        minted.push(Minted { id, line: blk.last_line0 + 1 });
    }

    let refused_frontmatter =
        frontmatter_end.filter(|_| frontmatter_withheld).map(|end| LineSpan { start: 1, end });
    if insert_after.is_empty() {
        return StampResult { text: norm, minted: Vec::new(), refused_frontmatter };
    }

    let mut out = String::with_capacity(norm.len());
    for (i, line) in norm.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
        if let Some(marker) = insert_after.get(&i) {
            out.push('\n');
            out.push_str(marker);
        }
    }
    StampResult { text: out, minted, refused_frontmatter }
}

/// Refresh hashes that no longer match their block (SPEC.md §8): the deliberate
/// "I edited this block on purpose, accept the new content" operation. For each
/// well-formed marker whose stored `hash` differs from the current body hash (at
/// the stored precision, or `opts.hash_length` if given), rewrite it to the
/// current value. With `opts.add_missing`, markers carrying no hash gain one.
///
/// Returns [`RestampResult`] with LF-normalized `text` and the `refreshed` ids. A
/// leading byte-order mark is in no hash and stays the first character of `text`
/// (§5.7).
pub fn restamp(md: &str, opts: &RestampOptions) -> RestampResult {
    let (mark, rest) = split_mark(md);
    let result = restamp_after_mark(rest, opts);
    RestampResult { text: with_mark(mark, result.text), ..result }
}

fn restamp_after_mark(md: &str, opts: &RestampOptions) -> RestampResult {
    let norm = normalize_newlines(md);

    // id -> the block body it identifies (first occurrence wins; a duplicate id is
    // a separate lint error and is left for repair_duplicates).
    let mut content_by_id: BTreeMap<String, String> = BTreeMap::new();
    for b in parse_after_mark(&norm) {
        if b.index < 0 {
            continue;
        }
        for mk in &b.markers {
            if !mk.is_block_stay() {
                continue;
            }
            if let Some(id) = &mk.id {
                content_by_id.entry(id.clone()).or_insert_with(|| b.content.clone());
            }
        }
    }

    let mut refreshed: Vec<String> = Vec::new();
    // §3.3: an illustrative marker in a fence is not this document's marker, and
    // rewriting its `hash=` to the digest of the fence around it is the defect that
    // opened the rule.
    let code = code_lines_after_mark(&blank_frontmatter(&norm));
    let text = rewrite_markers(
        &norm,
        |mk: &Marker| {
            if !mk.is_block_stay() {
                return None;
            }
            let id = mk.id.as_ref()?;
            let content = content_by_id.get(id)?;
            if let Some(stored) = &mk.hash {
                let len = opts.hash_length.unwrap_or(stored.len());
                let now = body_hash(content, Some(len));
                if &now == stored {
                    return None; // unchanged at this precision
                }
                refreshed.push(id.clone());
                Some(replace_first_hash(&mk.raw, &now))
            } else if opts.add_missing {
                let now = body_hash(content, Some(opts.hash_length.unwrap_or(DEFAULT_HASH_LENGTH)));
                refreshed.push(id.clone());
                Some(insert_hash_after_stay(&mk.raw, &now))
            } else {
                None
            }
        },
        Some(&code),
    );
    RestampResult { text, refreshed }
}

/// Repair duplicate ids (SPEC.md §7: a copy mints a new stay). The first block to
/// carry a duplicated id keeps it; every later marker carrying that id is given a
/// fresh, collision-free id (via `new_id`). A copied block's content is unchanged,
/// so its hash stays valid and is left as-is.
///
/// Returns [`RepairResult`] with LF-normalized `text` and `renamed` `[{from, to}]`.
/// A leading byte-order mark stays the first character of `text` (§5.7).
pub fn repair_duplicates(md: &str, new_id: impl FnMut() -> String) -> RepairResult {
    let (mark, rest) = split_mark(md);
    let result = repair_after_mark(rest, new_id);
    RepairResult { text: with_mark(mark, result.text), ..result }
}

fn repair_after_mark(md: &str, mut new_id: impl FnMut() -> String) -> RepairResult {
    let norm = normalize_newlines(md);
    let blocks = parse_after_mark(&norm);

    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut count: BTreeMap<String, usize> = BTreeMap::new();
    for b in &blocks {
        if b.index < 0 {
            continue;
        }
        for mk in &b.markers {
            if mk.malformed {
                continue;
            }
            if let Some(id) = &mk.id {
                used.insert(id.clone());
                *count.entry(id.clone()).or_insert(0) += 1;
            }
        }
    }
    // A duplicate is any id on more than one marker, so two markers sharing an id
    // on the *same* block (which lint_document also flags) are repaired, not just
    // the copy-across-blocks case.
    let dup: BTreeSet<String> =
        count.into_iter().filter(|(_, c)| *c > 1).map(|(id, _)| id).collect();
    if dup.is_empty() {
        return RepairResult { text: norm, renamed: Vec::new() };
    }

    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut renamed: Vec<Renamed> = Vec::new();
    // §3.3: an id shown in a fenced example is an example, not a second use of
    // that id, so it is never renamed.
    let code = code_lines_after_mark(&blank_frontmatter(&norm));
    let text = rewrite_markers(
        &norm,
        |mk: &Marker| {
            let id = mk.id.as_ref()?;
            if !dup.contains(id) {
                return None;
            }
            let c = seen.entry(id.clone()).or_insert(0);
            *c += 1;
            if *c == 1 {
                return None; // first occurrence keeps the id
            }
            let fresh = mint_unique(&mut used, &mut new_id);
            renamed.push(Renamed { from: id.clone(), to: fresh.clone() });
            Some(replace_stay_id(&mk.raw, &fresh))
        },
        Some(&code),
    );
    RepairResult { text, renamed }
}

// --- parsed-span marker surgery ---
//
// All three edits reuse spans retained by the §4 scanner. This keeps attribute
// text inside quoted extension values opaque to the writer.

/// Replace the first `hash=sha256:<hex>` attribute in `raw` with
/// `hash=sha256:{now}` (mirrors `re.sub(..., count=1)`). The skip of a `hash` inside
/// a longer §4 custom key (`rehash`, `x-hash`) lives in the shared
/// `find_hash_hex_span`, so this and the read path cannot drift.
fn replace_first_hash(raw: &str, now: &str) -> String {
    match find_hash_hex_span(raw) {
        Some((key_start, _, hex_end)) => {
            let mut out = String::with_capacity(raw.len() + now.len());
            out.push_str(&raw[..key_start]);
            out.push_str("hash=sha256:");
            out.push_str(now);
            out.push_str(&raw[hex_end..]);
            out
        }
        None => raw.to_string(),
    }
}

/// Insert ` hash=sha256:{now}` immediately after the first `stay:<id>` token.
fn insert_hash_after_stay(raw: &str, now: &str) -> String {
    match find_stay_span(raw) {
        Some((_, end)) => {
            let mut out = String::with_capacity(raw.len() + now.len() + 16);
            out.push_str(&raw[..end]);
            out.push_str(" hash=sha256:");
            out.push_str(now);
            out.push_str(&raw[end..]);
            out
        }
        None => raw.to_string(),
    }
}

/// Replace the first `stay:\s*<id>` token with `stay:{fresh}` (whitespace between
/// `stay:` and the id is collapsed, matching the JS/Python substitution).
fn replace_stay_id(raw: &str, fresh: &str) -> String {
    match find_stay_span(raw) {
        Some((start, end)) => {
            let mut out = String::with_capacity(raw.len() + fresh.len());
            out.push_str(&raw[..start]);
            out.push_str("stay:");
            out.push_str(fresh);
            out.push_str(&raw[end..]);
            out
        }
        None => raw.to_string(),
    }
}
