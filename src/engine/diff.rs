//! Line-based unified diff (LCS). The cost follows the number of changed lines,
//! not the length of the file; only texts that are both long and almost entirely
//! different degrade to "replace everything between the common ends".

const CONTEXT: usize = 3;
/// Cells either search may store: 16 MB.
const MAX_CELLS: usize = 4_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Keep,
    Del,
    Add,
}

/// Unified diff of `old` -> `new` with `---`/`+++` headers naming `path`.
/// Empty when the texts are equal. With `mask_removed`, removed lines are
/// replaced by a placeholder (their text may hold secrets nobody can name).
pub fn unified(old: &str, new: &str, path: &str, mask_removed: bool) -> String {
    if old == new {
        return String::new();
    }
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let ops = script(&a, &b);

    // Old/new line number reached before each op.
    let mut pos = Vec::with_capacity(ops.len() + 1);
    let (mut i, mut j) = (0usize, 0usize);
    for (op, _) in &ops {
        pos.push((i, j));
        match op {
            Op::Keep => {
                i += 1;
                j += 1;
            }
            Op::Del => i += 1,
            Op::Add => j += 1,
        }
    }
    pos.push((i, j));

    let changes: Vec<usize> = (0..ops.len()).filter(|&k| ops[k].0 != Op::Keep).collect();
    let mut out = format!("--- a{path}\n+++ b{path}\n");
    if changes.is_empty() {
        // Only line terminators differ.
        out.push_str("@@ line endings changed @@\n");
        return out;
    }
    let mut group_start = 0;
    while group_start < changes.len() {
        let mut group_end = group_start;
        while group_end + 1 < changes.len()
            && changes[group_end + 1] - changes[group_end] <= 2 * CONTEXT + 1
        {
            group_end += 1;
        }
        let start = changes[group_start].saturating_sub(CONTEXT);
        let end = (changes[group_end] + CONTEXT + 1).min(ops.len());
        let (os, ns) = pos[start];
        let (oe, ne) = pos[end];
        let header = |s: usize, len: usize| {
            if len == 0 {
                format!("{s},0")
            } else {
                format!("{},{len}", s + 1)
            }
        };
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            header(os, oe - os),
            header(ns, ne - ns)
        ));
        for (op, line) in &ops[start..end] {
            match op {
                Op::Keep => out.push_str(&format!(" {line}\n")),
                Op::Add => out.push_str(&format!("+{line}\n")),
                Op::Del if mask_removed => {
                    out.push_str("-<removed line hidden: file contains secrets>\n")
                }
                Op::Del => out.push_str(&format!("-{line}\n")),
            }
        }
        group_start = group_end + 1;
    }
    out
}

type Script<'a> = Vec<(Op, &'a str)>;

fn script<'a>(a: &[&'a str], b: &[&'a str]) -> Script<'a> {
    let same = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let mut ops: Script = a[..same].iter().map(|l| (Op::Keep, *l)).collect();
    let (mut a, mut b) = (&a[same..], &b[same..]);
    if let Some(found) = by_distance(a, b) {
        ops.extend(found);
        return ops;
    }
    let mut tail: &[&str] = &[];
    if cells(a, b) > MAX_CELLS {
        // Only now: with repeated lines, trimming the end can pick another
        // (equally short) script than the one smaller files get.
        let ends = a.iter().rev().zip(b.iter().rev());
        let same = ends.take_while(|(x, y)| x == y).count();
        (a, tail) = a.split_at(a.len() - same);
        b = &b[..b.len() - same];
    }
    if cells(a, b) <= MAX_CELLS {
        ops.extend(by_table(a, b));
    } else {
        ops.extend(a.iter().map(|l| (Op::Del, *l)));
        ops.extend(b.iter().map(|l| (Op::Add, *l)));
    }
    ops.extend(tail.iter().map(|l| (Op::Keep, *l)));
    ops
}

fn cells(a: &[&str], b: &[&str]) -> usize {
    (a.len() + 1).saturating_mul(b.len() + 1)
}

/// The shortest script, taking the first line that can go at every difference:
/// `delete(i, j)` says whether removing `a[i]` is still on a shortest path.
fn walk<'a>(
    a: &[&'a str],
    b: &[&'a str],
    mut delete: impl FnMut(usize, usize) -> bool,
) -> Script<'a> {
    let (mut i, mut j) = (0, 0);
    let mut ops = Vec::with_capacity(a.len() + b.len());
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            ops.push((Op::Keep, a[i]));
            i += 1;
            j += 1;
        } else if delete(i, j) {
            ops.push((Op::Del, a[i]));
            i += 1;
        } else {
            ops.push((Op::Add, b[j]));
            j += 1;
        }
    }
    ops.extend(a[i..].iter().map(|l| (Op::Del, *l)));
    ops.extend(b[j..].iter().map(|l| (Op::Add, *l)));
    ops
}

/// Myers' O(ND) search, run from the end of both texts so that `walk` can take
/// the same path as with `by_table`. `None` once it would store more than the
/// table does (or than `MAX_CELLS`): the texts have too little in common.
fn by_distance<'a>(a: &[&'a str], b: &[&'a str]) -> Option<Script<'a>> {
    let (n, m) = (a.len(), b.len());
    let limit = cells(a, b).min(MAX_CELLS);
    // Row `d` has `d + 1` cells, one per diagonal reachable with `d` changes.
    // Saturating: `usize` has 32 bits in WebAssembly.
    let row = |d: usize| d.saturating_mul(d + 1) / 2;
    if row(n.abs_diff(m).min(MAX_CELLS)) > limit {
        return None;
    }
    // reach[row(d) + r] = most lines of `a`, counted from its end, matched up
    // with `d` changes on the diagonal where `x - y == 2 * r - d`.
    let mut reach: Vec<u32> = Vec::new();
    let mut d = 0;
    'search: loop {
        if row(d + 1) > limit {
            return None;
        }
        for r in 0..=d {
            let deleted = (r > 0).then(|| reach[row(d - 1) + r - 1] + 1);
            let added = (r < d).then(|| reach[row(d - 1) + r]);
            let mut x = deleted.max(added).unwrap_or(0) as usize;
            let mut y = x + d - 2 * r;
            while x < n && y < m && a[n - 1 - x] == b[m - 1 - y] {
                x += 1;
                y += 1;
            }
            if x >= n && y >= m {
                break 'search;
            }
            reach.push(x as u32);
        }
        d += 1;
    }
    Some(walk(a, b, |i, j| {
        d -= 1;
        let (x, y) = (n - i - 1, m - j);
        x + d >= y && reach[row(d) + (x + d - y) / 2] as usize >= x
    }))
}

fn by_table<'a>(a: &[&'a str], b: &[&'a str]) -> Script<'a> {
    let (n, m) = (a.len(), b.len());
    // lcs[i][j] = LCS length of a[i..] and b[j..].
    let width = m + 1;
    let mut lcs = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * width + j] = if a[i] == b[j] {
                lcs[(i + 1) * width + j + 1] + 1
            } else {
                lcs[(i + 1) * width + j].max(lcs[i * width + j + 1])
            };
        }
    }
    walk(a, b, |i, j| {
        lcs[(i + 1) * width + j] >= lcs[i * width + j + 1]
    })
}

/// Diff of a private (secret-bearing) file: names the change, never shows any
/// line, so neither context nor additions can leak a value nobody can name.
pub fn private_placeholder(old: Option<&str>, new: Option<&str>, path: &str) -> String {
    if old == new {
        return String::new();
    }
    let what = match (old, new) {
        (None, _) => "added",
        (_, None) => "removed",
        _ => "modified",
    };
    format!("--- a{path}\n+++ b{path}\n<private file {what}>\n")
}

#[cfg(test)]
mod tests {
    use super::{by_distance, by_table, private_placeholder, script, unified};
    use proptest::prelude::*;

    /// `old` with the hunks of `diff` applied, checking every line and line
    /// number they name. Line by line: a diff does not show line terminators.
    fn apply<'a>(old: &'a str, diff: &'a str) -> Vec<&'a str> {
        let old: Vec<&str> = old.lines().collect();
        let start = |range: &str| {
            let (start, len) = range[1..].split_once(',').unwrap();
            start.parse::<usize>().unwrap() - usize::from(len != "0")
        };
        let mut new = Vec::new();
        let mut i = 0;
        let body = diff.strip_suffix('\n').unwrap_or(diff);
        for line in body.split('\n').skip(2) {
            if line == "@@ line endings changed @@" {
                continue;
            }
            let (kind, text) = line.split_at(1);
            match kind {
                "@" => {
                    let mut ranges = line.split(' ').skip(1);
                    let at = start(ranges.next().unwrap());
                    new.extend(&old[i..at]);
                    i = at;
                    assert_eq!(new.len(), start(ranges.next().unwrap()));
                }
                "+" => new.push(text),
                _ => {
                    assert_eq!(old[i], text);
                    i += 1;
                    if kind == " " {
                        new.push(text);
                    }
                }
            }
        }
        new.extend(&old[i..]);
        new
    }

    /// Texts that share many lines: repeated, blank, CRLF, that look like diff
    /// syntax, or that redaction left equal; with or without a final newline.
    fn text() -> impl Strategy<Value = String> {
        let line = prop::sample::select(vec!["", "a", "b", "-", "+a", "@@ x", "<redacted>"]);
        let ending = prop::sample::select(vec!["\n", "\n", "\r\n"]);
        (prop::collection::vec((line, ending), 0..24), any::<bool>()).prop_map(|(lines, cut)| {
            let mut text: String = lines.into_iter().flat_map(|(l, e)| [l, e]).collect();
            if cut && text.ends_with('\n') {
                text.pop();
            }
            text
        })
    }

    fn numbered(lines: usize) -> Vec<String> {
        (0..lines).map(|i| format!("line {i}")).collect()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        #[test]
        fn a_diff_applied_to_the_old_text_gives_the_new_one(old in text(), new in text()) {
            let diff = unified(&old, &new, "/f", false);
            prop_assert_eq!(apply(&old, &diff), new.lines().collect::<Vec<_>>());
        }

        /// With repeated lines there are several shortest scripts. Both
        /// searches must pick the same one, so the output of a file does not
        /// depend on which of them ran.
        #[test]
        fn both_searches_find_the_same_script(old in text(), new in text()) {
            let (a, b): (Vec<_>, Vec<_>) = (old.lines().collect(), new.lines().collect());
            let table = by_table(&a, &b);
            prop_assert!(script(&a, &b) == table);
            if let Some(found) = by_distance(&a, &b) {
                prop_assert!(found == table);
            }
        }
    }

    #[test]
    fn a_small_edit_in_a_long_file_stays_a_small_diff() {
        for lines in [2_000, 10_000, 100_000] {
            let old = numbered(lines);
            let mut new = old.clone();
            new[lines / 2] = "changed".into();
            let (old, one) = (old.join("\n"), new.join("\n"));
            new[0] = "first".into();
            new[lines - 1] = "last".into();
            let ends = new.join("\n");
            for (new, hunks) in [(one, 1), (ends, 3)] {
                let diff = unified(&old, &new, "/f", false);
                assert_eq!(diff.matches("@@ -").count(), hunks, "{lines} lines");
                assert!(diff.len() < 600, "{lines} lines: {} bytes", diff.len());
                assert_eq!(apply(&old, &diff), new.lines().collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn long_texts_with_nothing_in_common_replace_only_what_differs() {
        let old = numbered(10_000);
        let mut new = old.clone();
        for line in &mut new[10..9_990] {
            line.insert(0, '*');
        }
        let (old, new) = (old.join("\n"), new.join("\n"));
        let diff = unified(&old, &new, "/f", false);
        assert!(diff.contains("@@ -8,9986 +8,9986 @@"));
        assert_eq!(apply(&old, &diff), new.lines().collect::<Vec<_>>());
        let masked = unified(&old, &new, "/f", true);
        assert!(!masked.contains("\n-line"));
    }

    #[test]
    fn private_files_never_show_lines() {
        let added = private_placeholder(None, Some("token = \"hunter2\"\n"), "/f");
        assert!(added.contains("<private file added>") && !added.contains("hunter2"));
        let modified =
            private_placeholder(Some("a=old-secret\n"), Some("a=new-secret\nb=1\n"), "/f");
        assert!(modified.contains("<private file modified>"));
        assert!(!modified.contains("secret") && !modified.contains("b=1"));
        assert!(private_placeholder(Some("x"), None, "/f").contains("<private file removed>"));
        assert_eq!(private_placeholder(Some("x"), Some("x"), "/f"), "");
    }

    #[test]
    fn equal_texts_have_no_diff() {
        assert_eq!(unified("a\nb\n", "a\nb\n", "/f", false), "");
    }

    #[test]
    fn addition_from_nothing_is_one_hunk() {
        assert_eq!(
            unified("", "x\ny\n", "/f", false),
            "--- a/f\n+++ b/f\n@@ -0,0 +1,2 @@\n+x\n+y\n"
        );
    }

    #[test]
    fn change_in_the_middle_keeps_three_lines_of_context() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let new = "1\n2\n3\n4\nFIVE\n6\n7\n8\n9\n";
        assert_eq!(
            unified(old, new, "/f", false),
            "--- a/f\n+++ b/f\n@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+FIVE\n 6\n 7\n 8\n"
        );
    }

    #[test]
    fn masked_removals_hide_the_old_text() {
        let diff = unified("token=old\n", "token=new\n", "/f", true);
        assert!(!diff.contains("old"), "{diff}");
        assert!(diff.contains("+token=new"));
    }
}
