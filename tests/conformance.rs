// Cross-implementation conformance: run the shared language-neutral corpus
// (conformance/spec/ + conformance/gen/) against the Rust implementation. The
// Python runner (conformance/run_py.py) and the JS runner
// (impl/js/test/conformance.test.js) assert the same vectors against their
// implementations, so the three together are the cross-impl regression sentinel:
// any change that breaks agreement fails one of them.
//
// The contract reproduced here: load spec/ then gen/ (never tree/), unknown
// category is a failure, equality is `approx` (1e-9 float tolerance, identical key
// sets, booleans never coerced through the numeric path).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use markstay::{
    best_match, body_hash, body_score, build_anchors, check_entries, code_lines, context_bonus,
    fence_state, find_markers, lint_diff, lint_document, matching_blocks, mint_id, normalize_body,
    parse_document, preserve_wrap, quote_ratio, ratio, repair_duplicates, resolve, restamp,
    sort_findings, stamp, Block, CommitEntry, Finding, Marker, RestampOptions, Selector,
    StampOptions, Syntax, DEFAULT_ALPHABET, DEFAULT_HASH_LENGTH, DEFAULT_MARGIN, DEFAULT_THRESHOLD,
    PRESERVE_INSTRUCTION, PRESERVE_RETURN_ONLY,
};

const TOL: f64 = 1e-9;

/// Deep equality with a 1e-9 float tolerance, mirroring run_py.py:approx.
/// Booleans compare exactly (never through the numeric path); object key sets
/// must be identical.
fn approx(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Bool(_), _) | (_, Value::Bool(_)) => false,
        (Value::Number(x), Value::Number(y)) => {
            let (xf, yf) = (x.as_f64(), y.as_f64());
            match (xf, yf) {
                (Some(xf), Some(yf)) => (xf - yf).abs() < TOL,
                _ => x == y,
            }
        }
        (Value::Null, Value::Null) => true,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| approx(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.keys().all(|k| y.contains_key(k) && approx(&x[k], &y[k]))
        }
        _ => a == b,
    }
}

// --- canonical shapes (mirror generate.py's *_dict helpers) -----------------

fn marker_value(m: &Marker) -> Value {
    json!({
        "id": m.id,
        "hash": m.hash,
        "raw": m.raw,
        "syntax": m.syntax.as_str(),
        "line": m.line,
        "malformed": m.malformed,
    })
}

fn block_value(b: &Block) -> Value {
    let ids: Vec<Value> = b
        .markers
        .iter()
        .map(|m| match &m.id {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        })
        .collect();
    json!({
        "content": b.content,
        "index": b.index,
        "ids": ids,
        "line": b.line,
        "orphan": b.index == -1,
    })
}

fn finding_value(f: &Finding, with_line: bool) -> Value {
    if with_line {
        json!({ "level": f.level.as_str(), "code": f.code, "id": f.id, "line": f.line })
    } else {
        json!({ "level": f.level.as_str(), "code": f.code, "id": f.id })
    }
}

fn mb_value(blocks: &[(usize, usize, usize)]) -> Value {
    Value::Array(blocks.iter().map(|t| json!([t.0, t.1, t.2])).collect())
}

fn str_field<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_else(|| panic!("vector field {:?} is not a string: {}", k, v))
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("expected array")
        .iter()
        .map(|x| x.as_str().expect("expected string").to_string())
        .collect()
}

// --- per-category verifiers: (vector) -> (got, want) ------------------------

/// Every category `verify` can handle. The corpus must carry vectors for all of
/// them; see the coverage assertion in `corpus()`. Keep in lockstep with the
/// match arms below (an arm without an entry here is an unenforced verifier).
const VERIFIED_CATEGORIES: &[&str] = &[
    "hash", "markers", "parse", "lint", "diff", "seqmatch", "score", "resolve", "stamp", "mint",
    "preserve", "check", "anchors",
];

// Optional profiles a corpus file may declare with a top-level `profile` key.
// Every full runner knows the whole set; each advertises only what it
// implements. A profile this runner has never HEARD of is a failure rather than
// a skip, so a category added to the corpus without touching the runners cannot
// pass as silence.
//
// SPEC.md §16 keeps §5.5 and §5.6 child segmentation OPTIONAL, and only the
// Python reference implements it, so declining `items` and `rows` is
// conforming. Running 613 of the 614 core vectors would not be, which is why the
// core count is asserted rather than left to whatever happens to be on disk.
const KNOWN_PROFILES: &[&str] = &["rows", "items"];
const ADVERTISED_PROFILES: &[&str] = &[];
const CORE_VECTORS: usize = 614;

fn verify(category: &str, v: &Value) -> (Value, Value) {
    match category {
        "hash" => {
            let body = str_field(v, "body");
            let mut trunc = Map::new();
            for (k, _) in v["truncations"].as_object().expect("truncations object") {
                let n: usize = k.parse().expect("truncation key is a number");
                trunc.insert(k.clone(), json!(body_hash(body, Some(n))));
            }
            let got = json!({
                "normalized": normalize_body(body),
                "sha256": body_hash(body, None),
                "truncations": Value::Object(trunc),
            });
            let want = json!({
                "normalized": v["normalized"],
                "sha256": v["sha256"],
                "truncations": v["truncations"],
            });
            (got, want)
        }
        "markers" => {
            let got = Value::Array(
                find_markers(str_field(v, "text"), 0).iter().map(marker_value).collect(),
            );
            (got, v["markers"].clone())
        }
        "parse" => {
            let got =
                Value::Array(parse_document(str_field(v, "doc")).iter().map(block_value).collect());
            (got, v["blocks"].clone())
        }
        "lint" => {
            let (_, findings) = lint_document(str_field(v, "doc"));
            let got = Value::Array(
                sort_findings(&findings).iter().map(|f| finding_value(f, true)).collect(),
            );
            (got, v["findings"].clone())
        }
        "diff" => {
            let findings = lint_diff(str_field(v, "before"), str_field(v, "after"));
            let got = Value::Array(
                sort_findings(&findings).iter().map(|f| finding_value(f, false)).collect(),
            );
            (got, v["findings"].clone())
        }
        "seqmatch" => {
            let (a, b) = (str_field(v, "a"), str_field(v, "b"));
            let got = json!({
                "ratio": ratio(a, b),
                "matching_blocks": mb_value(&matching_blocks(a, b)),
            });
            let want = json!({ "ratio": v["ratio"], "matching_blocks": v["matching_blocks"] });
            (got, want)
        }
        "score" => verify_score(v),
        "resolve" => {
            let anchors = build_anchors(str_field(v, "before"));
            // A vector that OMITS threshold/margin asserts SPEC.md §9's defaults,
            // so the crate's own exported constants are what must reproduce it,
            // and each field defaults independently. A field that is PRESENT is
            // used as given: a null is an error, not a second spelling of absent.
            let threshold = match v.get("threshold") {
                None => DEFAULT_THRESHOLD,
                Some(t) => t.as_f64().expect("threshold"),
            };
            let margin = match v.get("margin") {
                None => DEFAULT_MARGIN,
                Some(m) => m.as_f64().expect("margin"),
            };
            let res = resolve(&anchors, str_field(v, "after"), threshold, margin);
            let mut got = Map::new();
            for r in &res {
                got.insert(
                    r.id.clone(),
                    json!({ "method": r.method, "target": r.target, "score": r.score }),
                );
            }
            (Value::Object(got), v["resolutions"].clone())
        }
        // What `build_anchors` STORES (SPEC.md §9), as opposed to what `resolve`
        // decides. Resolution cannot see this: an implementation storing whole
        // neighbour blocks and one storing the 48-character window resolve
        // identically, because both window at match time.
        "anchors" => {
            let got = Value::Array(
                build_anchors(str_field(v, "document"))
                    .iter()
                    .map(|a| {
                        json!({
                            "id": a.id,
                            "hash": a.hash,
                            "quote": a.selector.quote,
                            "prefix": a.selector.prefix,
                            "suffix": a.selector.suffix,
                        })
                    })
                    .collect(),
            );
            (got, v["anchors"].clone())
        }
        "stamp" => verify_stamp(v),
        "mint" => verify_mint(v),
        "preserve" => verify_preserve(v),
        "check" => verify_check(v),
        other => panic!("unknown category {:?}", other),
    }
}

/// §11 preservation-instruction vectors. The instruction text ships as a `const`
/// in this crate (an installed crate has no corpus on disk), so this is what
/// holds that copy byte-identical to the Python and JS ones.
fn verify_preserve(v: &Value) -> (Value, Value) {
    let got = match str_field(v, "fn") {
        "instruction" => PRESERVE_INSTRUCTION.to_string(),
        "return_only" => PRESERVE_RETURN_ONLY.to_string(),
        "wrap" => preserve_wrap(str_field(v, "doc"), v["task"].as_str()),
        other => panic!("unknown preserve fn {:?}", other),
    };
    (json!(got), v["expected"].clone())
}

/// Commit-shaped baseline pairing and findings, with Git already materialized.
fn verify_check(v: &Value) -> (Value, Value) {
    let entries: Vec<CommitEntry<'_>> = v["entries"]
        .as_array()
        .expect("check entries array")
        .iter()
        .map(|entry| CommitEntry {
            status: str_field(entry, "status").chars().next().expect("status char"),
            source: str_field(entry, "src"),
            destination: str_field(entry, "dst"),
            before: entry.get("before").and_then(Value::as_str),
            after: entry.get("after").and_then(Value::as_str),
        })
        .collect();
    let scope = v.get("scope").map(strings).unwrap_or_default();
    let result = check_entries(&entries, &scope);
    let pairings: Vec<Value> = result
        .pairings
        .iter()
        .map(|pairing| json!({ "path": pairing.path, "baseline": pairing.baseline }))
        .collect();
    let reports: Vec<Value> = result
        .reports
        .iter()
        .map(|report| {
            let findings: Vec<Value> = sort_findings(&report.findings)
                .iter()
                .map(|finding| finding_value(finding, true))
                .collect();
            json!({ "label": report.label, "findings": findings })
        })
        .collect();
    let got = json!({
        "pairings": pairings,
        "reports": reports,
        "notes": result.notes,
        "hasErrors": result.has_errors(),
    });
    (got, v["expected"].clone())
}

/// Id-minting vectors (§6). A fixed byte array is the injected source, consumed
/// in order across the rejection loop's `random(n)` draws, so the rejection
/// sampling is exercised identically in all three impls (a forced-rejection
/// vector is the proof the Rust port matches JS/Python byte-for-byte).
fn verify_mint(v: &Value) -> (Value, Value) {
    let length = v["length"].as_u64().expect("mint vector needs a length") as usize;
    let alphabet = v["alphabet"].as_str().unwrap_or(DEFAULT_ALPHABET).to_string();
    let bytes: Vec<u8> = v["bytes"]
        .as_array()
        .expect("mint vector needs a bytes array")
        .iter()
        .map(|x| x.as_u64().expect("byte is an integer") as u8)
        .collect();
    let mut cursor = 0usize;
    let random = |n: usize| {
        let out = bytes[cursor..cursor + n].to_vec();
        cursor += n;
        out
    };
    (json!(mint_id(length, &alphabet, random)), v["expected"].clone())
}

/// A deterministic id factory yielding `ids[0], ids[1], ...` (mirrors the JS
/// `seqFactory`): the write helpers' collision-avoidance wraps this, so the mint
/// path itself is never exercised by these vectors.
fn seq_minter(ids: Vec<String>) -> impl FnMut() -> String {
    let mut i = 0usize;
    move || {
        let s = ids[i].clone();
        i += 1;
        s
    }
}

/// Write-path vectors (§3/§4/§6/§7/§8), dispatched by the per-vector `op`. The id
/// sequence is injected so minting is deterministic; `expected` is the frozen
/// oracle shared with the JS and Python runners.
fn verify_stamp(v: &Value) -> (Value, Value) {
    let input = str_field(v, "input");
    let o = &v["options"];
    let got = match str_field(v, "op") {
        "stamp" => {
            let opts = StampOptions {
                syntax: match o["syntax"].as_str() {
                    Some("mdx") => Syntax::Mdx,
                    _ => Syntax::Html,
                },
                hash: o["hash"].as_bool().unwrap_or(true),
                hash_length: o["hashLength"]
                    .as_u64()
                    .map(|n| n as usize)
                    .unwrap_or(DEFAULT_HASH_LENGTH),
            };
            let r = stamp(input, &opts, seq_minter(strings(&v["ids"])));
            let minted: Vec<Value> =
                r.minted.iter().map(|m| json!({ "id": m.id, "line": m.line })).collect();
            json!({ "text": r.text, "minted": minted })
        }
        "restamp" => {
            let opts = RestampOptions {
                hash_length: o["hashLength"].as_u64().map(|n| n as usize),
                add_missing: o["addMissing"].as_bool().unwrap_or(false),
            };
            let r = restamp(input, &opts);
            json!({ "text": r.text, "refreshed": r.refreshed })
        }
        "repair" => {
            let r = repair_duplicates(input, seq_minter(strings(&v["ids"])));
            let renamed: Vec<Value> =
                r.renamed.iter().map(|x| json!({ "from": x.from, "to": x.to })).collect();
            json!({ "text": r.text, "renamed": renamed })
        }
        other => panic!("unknown stamp op {:?}", other),
    };
    (got, v["expected"].clone())
}

fn verify_score(v: &Value) -> (Value, Value) {
    match str_field(v, "fn") {
        "ratio" => (json!(quote_ratio(str_field(v, "a"), str_field(v, "b"))), v["score"].clone()),
        "body_score" => {
            let sel = Selector { quote: str_field(v, "quote").to_string(), ..Default::default() };
            (json!(body_score(&sel, str_field(v, "candidate"))), v["score"].clone())
        }
        "context_bonus" => {
            let sel = Selector {
                quote: "q".to_string(),
                prefix: str_field(v, "prefix").to_string(),
                suffix: str_field(v, "suffix").to_string(),
            };
            (
                json!(context_bonus(&sel, str_field(v, "prev"), str_field(v, "next"))),
                v["bonus"].clone(),
            )
        }
        "best_match" => {
            let sel = Selector {
                quote: str_field(v, "quote").to_string(),
                prefix: str_field(v, "prefix").to_string(),
                suffix: str_field(v, "suffix").to_string(),
            };
            let cands = strings(&v["candidates"]);
            let bm = best_match(&sel, &cands);
            let got = json!({ "index": bm.index, "score": bm.score, "runner_up": bm.runner_up });
            let want = json!({
                "index": v["index"],
                "score": v["score"],
                "runner_up": v["runner_up"],
            });
            (got, want)
        }
        other => panic!("unknown score fn {:?}", other),
    }
}

fn corpus_dir() -> PathBuf {
    // The shared conformance corpus. In the umbrella crate (impl/rs) it is the
    // tree two levels up; the published mirror vendors its own copy and the sync
    // script rewrites the join target so `cargo test` runs standalone after a
    // plain `git clone`.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("conformance")
        .canonicalize()
        .expect("conformance dir resolves")
}

fn corpus_files(tiers: &[&str]) -> Vec<(String, PathBuf)> {
    let root = corpus_dir();
    let mut files = Vec::new();
    for &tier in tiers {
        let dir = root.join(tier);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            // `spec` and `gen` are mandatory; an optional profile tier that has
            // not been synced yet is not an error here, because the core-count
            // and declared-profile assertions below are what hold the corpus to
            // its shape.
            Err(e) if tier != "spec" && tier != "gen" => {
                let _ = e;
                continue;
            }
            Err(e) => panic!("read_dir {}: {}", dir.display(), e),
        };
        let mut names: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|x| x == "json").unwrap_or(false))
            .collect();
        names.sort();
        for p in names {
            files.push((tier.to_string(), p));
        }
    }
    files
}

#[test]
fn corpus() {
    let files = corpus_files(&["spec", "gen", "rows"]);
    assert!(!files.is_empty(), "no corpus files found under conformance/spec or conformance/gen");

    let mut total = 0usize;
    let mut failures: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut declined: Vec<String> = Vec::new();

    for (tier, path) in &files {
        let data: Value =
            serde_json::from_str(&fs::read_to_string(path).expect("read corpus file"))
                .expect("parse corpus json");
        let category = data["category"].as_str().expect("category string");
        if let Some(profile) = data["profile"].as_str() {
            assert!(
                KNOWN_PROFILES.contains(&profile),
                "corpus file {} declares profile {:?}, which this runner has never \
                 heard of: add it to KNOWN_PROFILES, then advertise it or decline it \
                 deliberately",
                path.display(),
                profile
            );
            if !ADVERTISED_PROFILES.contains(&profile) {
                declined.push(format!(
                    "{}:{}",
                    profile,
                    data["vectors"].as_array().expect("vectors array").len()
                ));
                continue;
            }
        }
        if !seen.iter().any(|c| c == category) {
            seen.push(category.to_string());
        }
        for v in data["vectors"].as_array().expect("vectors array") {
            total += 1;
            let name = v["name"].as_str().unwrap_or("?");
            let (got, want) = verify(category, v);
            if !approx(&got, &want) {
                failures.push(format!(
                    "FAIL {}/{}:{}\n     got  = {}\n     want = {}",
                    tier, category, name, got, want
                ));
            }
        }
    }

    // A verifier with no vectors is a check that silently is not running, and the
    // hundreds of unrelated vectors keep the suite green while it does nothing.
    // That is the failure class this project exists to catch, so a category
    // missing from the corpus fails here rather than passing quietly.
    let missing: Vec<&str> =
        VERIFIED_CATEGORIES.iter().copied().filter(|c| !seen.iter().any(|s| s == c)).collect();
    assert!(missing.is_empty(), "verifiers with no vectors in the corpus: {:?}", missing);

    assert_eq!(total, CORE_VECTORS, "core corpus vector count");
    assert_eq!(
        declined,
        vec!["items:9".to_string(), "rows:34".to_string()],
        "declined optional profiles"
    );

    let passed = total - failures.len();
    println!("\n{}/{} core corpus vectors pass ({} files)", passed, total, files.len());
    assert!(
        failures.is_empty(),
        "{} of {} vectors failed:\n{}",
        failures.len(),
        total,
        failures.join("\n")
    );
}

// --- a leading byte-order mark (SPEC.md §5.7, v1.13) -------------------------
//
// The rule's own claim, over every document the corpus holds: one mark in front of
// a document that does not already open with one changes nothing but the output's
// first character. Here rather than in byte_order_mark.rs because this file is the
// one that knows where the corpus lives.

const MARK: &str = "\u{feff}";

/// Every distinct document in the corpus that does not itself open with the mark.
/// `tree/` holds documents too; it is read when it is there, and only its text is
/// used, so what this core declines about the tier does not matter.
fn corpus_documents() -> Vec<String> {
    let mut docs: BTreeSet<String> = BTreeSet::new();
    let mut take = |holder: &Value| {
        for field in ["doc", "text", "input", "before", "after", "document"] {
            if let Some(doc) = holder[field].as_str() {
                docs.insert(doc.to_string());
            }
        }
    };
    for (_, path) in corpus_files(&["spec", "gen", "rows", "tree"]) {
        let data: Value =
            serde_json::from_str(&fs::read_to_string(path).expect("read corpus file"))
                .expect("parse corpus json");
        for v in data["vectors"].as_array().expect("vectors array") {
            take(v);
            v["entries"].as_array().into_iter().flatten().for_each(&mut take);
        }
    }
    docs.into_iter().filter(|doc| !doc.starts_with(MARK)).collect()
}

/// All a block says about itself, a column on line 1 counting `mark`.
fn shape(blocks: &[Block], mark: &str) -> Vec<String> {
    blocks
        .iter()
        .map(|b| {
            let markers: Vec<_> = b
                .markers
                .iter()
                .map(|m| {
                    let column = m.column - if m.line == 1 { mark.len() } else { 0 };
                    (marker_value(m), m.subhash.clone(), m.has_subhash, column)
                })
                .collect();
            let hash = body_hash(&b.content, None);
            format!("{:?}", (&b.content, hash, b.line, b.index, markers))
        })
        .collect()
}

fn findings_shape(findings: &[Finding]) -> Vec<String> {
    findings.iter().map(|f| format!("{f:?}")).collect()
}

#[test]
fn one_mark_changes_no_block_line_hash_or_finding() {
    let docs = corpus_documents();
    assert!(docs.len() > 450, "only {} corpus documents", docs.len());
    println!("\n{} corpus documents compared with one mark in front", docs.len());
    for doc in &docs {
        let marked = format!("{MARK}{doc}");
        let (blocks, findings) = lint_document(doc);
        let (marked_blocks, marked_findings) = lint_document(&marked);
        assert_eq!(shape(&marked_blocks, MARK), shape(&blocks, ""), "{doc:?}");
        assert_eq!(shape(&parse_document(&marked), MARK), shape(&blocks, ""), "{doc:?}");
        assert_eq!(findings_shape(&marked_findings), findings_shape(&findings), "{doc:?}");

        let same = findings_shape(&lint_diff(doc, doc));
        for (before, after) in [(doc, &marked), (&marked, doc), (&marked, &marked)] {
            assert_eq!(findings_shape(&lint_diff(before, after)), same, "{doc:?}");
        }

        assert_eq!(fence_state(&marked), fence_state(doc), "{doc:?}");
        let mut code = code_lines(&marked);
        for (start, end) in code.spans.get_mut(&1).into_iter().flatten() {
            *start -= MARK.len();
            *end -= MARK.len();
        }
        assert_eq!(code, code_lines(doc), "{doc:?}");

        let anchors = build_anchors(doc);
        let marked_anchors = build_anchors(&marked);
        assert_eq!(format!("{marked_anchors:?}"), format!("{anchors:?}"), "{doc:?}");
        let land = |after: &str| {
            format!("{:?}", resolve(&anchors, after, DEFAULT_THRESHOLD, DEFAULT_MARGIN))
        };
        assert_eq!(land(&marked), land(doc), "{doc:?}");
    }
}

/// The documents above are each compared with themselves. These are the corpus's own
/// edits, so drops, drift, relocations, adoptions and every resolution tier are
/// reached with a mark on either side.
#[test]
fn one_mark_on_either_side_of_an_edit_changes_no_finding_or_resolution() {
    let mut pairs = 0usize;
    for (_, path) in corpus_files(&["spec", "gen", "rows"]) {
        let data: Value =
            serde_json::from_str(&fs::read_to_string(path).expect("read corpus file"))
                .expect("parse corpus json");
        for v in data["vectors"].as_array().expect("vectors array") {
            let (Some(before), Some(after)) = (v["before"].as_str(), v["after"].as_str()) else {
                continue;
            };
            if before.starts_with(MARK) || after.starts_with(MARK) {
                continue;
            }
            pairs += 1;
            let outcome = |before: &str, after: &str| {
                let landed =
                    resolve(&build_anchors(before), after, DEFAULT_THRESHOLD, DEFAULT_MARGIN);
                (findings_shape(&lint_diff(before, after)), format!("{landed:?}"))
            };
            let want = outcome(before, after);
            for (x, y) in [(MARK, ""), ("", MARK), (MARK, MARK)] {
                let got = outcome(&format!("{x}{before}"), &format!("{y}{after}"));
                assert_eq!(got, want, "{} {x:?} {y:?}", v["name"]);
            }
        }
    }
    assert!(pairs > 100, "only {pairs} corpus edits");
    println!("\n{pairs} corpus edits compared with a mark on either side");
}

#[test]
fn every_writer_keeps_one_mark_and_adds_none() {
    let minter = || {
        let mut n = 0usize;
        move || {
            n += 1;
            format!("new{n}")
        }
    };
    let add = RestampOptions { hash_length: None, add_missing: true };
    for doc in &corpus_documents() {
        let marked = format!("{MARK}{doc}");
        let mut plain = stamp(doc, &StampOptions::default(), minter());
        assert!(!plain.text.starts_with(MARK), "{doc:?}");
        plain.text.insert_str(0, MARK);
        let kept = stamp(&marked, &StampOptions::default(), minter());
        assert_eq!(format!("{kept:?}"), format!("{plain:?}"), "{doc:?}");

        let mut plain = restamp(doc, &add);
        assert!(!plain.text.starts_with(MARK), "{doc:?}");
        plain.text.insert_str(0, MARK);
        assert_eq!(format!("{:?}", restamp(&marked, &add)), format!("{plain:?}"), "{doc:?}");

        let mut plain = repair_duplicates(doc, minter());
        assert!(!plain.text.starts_with(MARK), "{doc:?}");
        plain.text.insert_str(0, MARK);
        let kept = repair_duplicates(&marked, minter());
        assert_eq!(format!("{kept:?}"), format!("{plain:?}"), "{doc:?}");
    }
}
