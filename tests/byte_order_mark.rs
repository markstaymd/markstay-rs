// SPEC.md §5.7 (v1.13): one leading byte-order mark is not part of the document.
//
// The conformance vectors reach the rule through whole-document functions, which
// call private bodies, so they cannot catch a public `code_lines` or `fence_state`
// that reads the mark wrongly. These tests call them directly. A document opening
// with two marks is the case that shows a second strip: line 1 is text there, and
// stops being text if the rule runs twice. The claim over the whole corpus, that one
// mark changes nothing but the output's first character, is in conformance.rs.

use std::collections::BTreeSet;

use markstay::{
    adopted_ids, body_hash, build_anchors, code_lines, fence_state, find_markers, lint_diff,
    lint_document, marker_outside_code, parse_document, repair_duplicates, restamp,
    rewrite_markers, segment_blank_line, stamp, strip_markers_outside_code, LineSpan, Minted,
    RestampOptions, StampOptions,
};

const MARK: &str = "\u{feff}";
const MARKS: [&str; 3] = ["", "\u{feff}", "\u{feff}\u{feff}"];

/// Deterministic id factory `n0, n1, ...`.
fn counter() -> impl FnMut() -> String {
    let mut n = 0u32;
    move || {
        let id = format!("n{n}");
        n += 1;
        id
    }
}

fn set(lines: &[usize]) -> BTreeSet<usize> {
    lines.iter().copied().collect()
}

// --- the public masks --------------------------------------------------------

#[test]
fn public_fence_state_opens_a_fence_on_line_1_behind_one_mark_only() {
    for newline in ["\n", "\r\n", "\r"] {
        let fence = "```\nx\n```\n\nBody.\n".replace('\n', newline);
        for mark in ["", MARK] {
            let state = fence_state(&format!("{mark}{fence}"));
            assert_eq!(state.inside, set(&[1, 2, 3]), "{mark:?} {newline:?}");
            assert_eq!(state.open_after, set(&[1, 2]), "{mark:?} {newline:?}");
        }
        // Behind two, line 1 is text, so the closing line opens a fence that runs on.
        let state = fence_state(&format!("{MARK}{MARK}{fence}"));
        assert_eq!(state.inside, set(&[3, 4, 5, 6]), "{newline:?}");
        assert_eq!(state.open_after, set(&[3, 4, 5, 6]), "{newline:?}");
    }
}

#[test]
fn public_code_lines_opens_a_fence_on_line_1_behind_one_mark_only() {
    let fence = "```\n<!-- stay:shown -->\n```\n\nBody.\n";
    assert_eq!(code_lines(fence).fence, set(&[1, 2, 3]));
    assert_eq!(code_lines(&format!("{MARK}{fence}")).fence, set(&[1, 2, 3]));
    assert_eq!(code_lines(&format!("{MARK}{MARK}{fence}")).fence, set(&[3, 4, 5, 6]));
}

#[test]
fn public_code_lines_columns_index_the_text_it_was_given() {
    let line = "Sée `<!-- stay:shown -->` and ``x`` <!-- stay:live -->\nThen `y`.\n";
    for mark in MARKS {
        let text = format!("{mark}{line}");
        let code = code_lines(&text);
        let rows: Vec<&str> = text.split('\n').collect();
        let cut = |n: usize| -> Vec<&str> {
            code.spans[&n].iter().map(|&(start, end)| &rows[n - 1][start..end]).collect()
        };
        assert_eq!(cut(1), ["<!-- stay:shown -->", "x"], "{mark:?}");
        assert_eq!(cut(2), ["y"], "{mark:?}");

        let markers = find_markers(&text, 0);
        let shown = &markers[0];
        assert_eq!(code.spans[&1][0], (shown.column, shown.column + shown.raw.len()), "{mark:?}");
        let live: Vec<bool> = markers.iter().map(|m| marker_outside_code(m, &code)).collect();
        assert_eq!(live, [false, true], "{mark:?}");
    }
}

#[test]
fn an_empty_span_at_the_start_of_line_1_moves_by_the_mark_alone() {
    // The span opens at the first column, so a shift that is one byte out, or is
    // counted in code points, cuts into the mark or into the span.
    for mark in MARKS {
        let text = format!("{mark}`<!-- stay:shown -->`\n");
        let at = mark.len() + 1;
        assert_eq!(code_lines(&text).spans[&1], [(at, at + 19)], "{mark:?}");
        assert_eq!(find_markers(&text, 0)[0].column, at, "{mark:?}");
    }
}

#[test]
fn public_code_lines_sees_an_html_block_on_line_1_behind_one_mark_only() {
    let md = "<pre>\n\n`<!-- stay:live -->`\n";
    assert!(code_lines(md).is_empty());
    assert!(code_lines(&format!("{MARK}{md}")).is_empty());
    assert_eq!(code_lines(&format!("{MARK}{MARK}{md}")).spans[&3], [(1, 19)]);
}

#[test]
fn a_mark_and_nothing_else_masks_nothing() {
    for text in [MARK, "\u{feff}\n", "\u{feff}\r\n"] {
        assert!(code_lines(text).is_empty(), "{text:?}");
        assert_eq!(fence_state(text), fence_state(""), "{text:?}");
        assert!(parse_document(text).is_empty(), "{text:?}");
    }
}

#[test]
fn the_public_mask_drives_the_public_marker_surgery_on_the_same_text() {
    let line = "See `<!-- stay:shown -->` and <!-- stay:live -->\n";
    for mark in MARKS {
        let text = format!("{mark}{line}");
        let code = code_lines(&text);
        assert_eq!(
            strip_markers_outside_code(&text, &code, 0),
            format!("{mark}See `<!-- stay:shown -->` and \n")
        );
        assert_eq!(
            rewrite_markers(&text, |_| Some("X".to_string()), Some(&code)),
            format!("{mark}See `<!-- stay:shown -->` and X\n")
        );
    }
}

// --- parsing -----------------------------------------------------------------

#[test]
fn a_parsed_column_on_line_1_counts_the_mark_and_a_later_one_does_not() {
    let md = "One. <!-- stay:a --> <!-- stay:b -->\n<!-- stay:c -->\n";
    for mark in MARKS {
        for newline in ["\n", "\r\n"] {
            let text = format!("{mark}{md}").replace('\n', newline);
            let blocks = parse_document(&text);
            let parsed: Vec<_> =
                blocks[0].markers.iter().map(|m| (m.line, m.column, m.raw.clone())).collect();
            let found: Vec<_> =
                find_markers(&text, 0).into_iter().map(|m| (m.line, m.column, m.raw)).collect();
            assert_eq!(parsed, found, "{text:?}");
            assert_eq!(parsed[0].1, mark.len() + 5, "{text:?}");
            assert_eq!(parsed[2].1, 0, "{text:?}");
        }
    }
}

#[test]
fn an_orphan_on_line_1_has_the_column_of_the_text_it_came_from() {
    let blocks = parse_document("\u{feff}<!-- stay:o -->\n\nBody.\n");
    assert_eq!((blocks[0].index, blocks[0].markers[0].column), (-1, 3));
}

#[test]
fn the_blank_line_segmenter_reads_a_mark_as_text() {
    let chunks = segment_blank_line("\u{feff}\nOne.\n");
    assert_eq!(chunks, [(1, "\u{feff}\nOne.".to_string())]);
}

// --- the writers ---------------------------------------------------------------

#[test]
fn every_writer_keeps_the_marks_it_was_given_and_adds_none() {
    // No block, one untouched block, CRLF, a lone CR, frontmatter alone, a refused span, a
    // refused fence, and a duplicate: every early return and every rewrite.
    let docs = [
        "",
        "\n",
        "Body.\n<!-- stay:a -->\n",
        "Body.\r\n\r\nMore.\r\n",
        "Body.\r\rMore.\r",
        "---\nt: v\n---\n",
        "---\nt: v\n\ns: w\n---\n",
        "```\nopen\n",
        "One.\n<!-- stay:a hash=sha256:00 -->\n\nTwo.\n<!-- stay:a -->\n",
    ];
    for doc in docs {
        let marked = format!("{MARK}{doc}");
        let add = RestampOptions { hash_length: None, add_missing: true };
        let pairs = [
            (
                stamp(doc, &StampOptions::default(), counter()).text,
                stamp(&marked, &StampOptions::default(), counter()).text,
            ),
            (restamp(doc, &add).text, restamp(&marked, &add).text),
            (repair_duplicates(doc, counter()).text, repair_duplicates(&marked, counter()).text),
        ];
        for (plain, kept) in pairs {
            assert!(!plain.starts_with(MARK), "{doc:?}");
            assert_eq!(kept, format!("{MARK}{plain}"), "{doc:?}");
        }
    }
}

#[test]
fn a_refused_span_behind_a_mark_is_reported_on_the_same_lines() {
    let res =
        stamp("\u{feff}---\nt: v\n\ns: w\n---\n\nBody.\n", &StampOptions::default(), counter());
    assert_eq!(res.refused_frontmatter, Some(LineSpan { start: 1, end: 5 }));
    assert_eq!(res.minted, [Minted { id: "n0".to_string(), line: 7 }]);
}

#[test]
fn a_second_mark_is_text_to_every_writer() {
    let doc = "\u{feff}\u{feff}---\nt: v\n---\n\nBody.\n";
    let stamped = stamp(doc, &StampOptions::default(), counter());
    // Line 1 is no frontmatter behind two marks, so its block is stamped as well.
    assert_eq!(stamped.minted.iter().map(|m| m.line).collect::<Vec<_>>(), [3, 5]);
    assert!(stamped.text.starts_with("\u{feff}\u{feff}---\nt: v\n---\n<!-- stay:n0"));
    let blocks = parse_document(&stamped.text);
    assert_eq!(blocks[0].content, "\u{feff}---\nt: v\n---");
    assert_eq!(
        blocks[0].markers[0].hash.as_deref(),
        Some(body_hash("\u{feff}---\nt: v\n---", Some(12)).as_str())
    );
    assert_eq!(restamp(&stamped.text, &RestampOptions::default()).text, stamped.text);
    assert_eq!(repair_duplicates(&stamped.text, counter()).text, stamped.text);
    assert!(lint_document(&stamped.text).1.is_empty());
}

// --- comparing two versions ------------------------------------------------------

#[test]
fn adoption_reads_line_1_after_the_mark_in_either_version() {
    let before = "- alpha <!-- stay:i1 -->\n- beta\n";
    let after = "- alpha <!-- stay:i1 subhash=sha256:1122 -->\n- beta\n";
    let ids = ["i1".to_string()];
    for (x, y, kept) in [
        ("", "", true),
        (MARK, "", true),
        ("", MARK, true),
        (MARK, MARK, true),
        // The second mark is text, so line 1 opens no list item.
        ("\u{feff}\u{feff}", "\u{feff}\u{feff}", false),
    ] {
        let (b, a) = (format!("{x}{before}"), format!("{y}{after}"));
        assert_eq!(adopted_ids(&b, &a, &ids).contains("i1"), kept, "{x:?} {y:?}");
        let code = if kept { "ADOPTED_ID" } else { "DROPPED_ID" };
        let codes: Vec<&str> = lint_diff(&b, &a).iter().map(|f| f.code).collect();
        assert_eq!(codes, [code], "{x:?} {y:?}");
    }
}

#[test]
fn adoption_reads_no_fence_on_line_1_behind_two_marks() {
    // Behind one mark line 1 opens a fence and both stays are content. Behind two it
    // is text, and the list below it adopts its stay.
    let before = "```\n\n- alpha <!-- stay:i1 -->\n- beta\n";
    let after = "```\n\n- alpha <!-- stay:i1 subhash=sha256:1122 -->\n- beta\n";
    let ids = ["i1".to_string()];
    for (mark, kept) in [("", false), (MARK, false), ("\u{feff}\u{feff}", true)] {
        let out = adopted_ids(&format!("{mark}{before}"), &format!("{mark}{after}"), &ids);
        assert_eq!(out.contains("i1"), kept, "{mark:?}");
    }
}

#[test]
fn a_stored_anchor_covers_the_second_mark_and_not_the_first() {
    let doc = "Body.\n<!-- stay:a -->\n";
    let hash = |mark: &str| build_anchors(&format!("{mark}{doc}"))[0].hash.clone();
    assert_eq!(hash(MARK), hash(""));
    assert_eq!(hash("\u{feff}\u{feff}"), body_hash("\u{feff}Body.", None));
}
