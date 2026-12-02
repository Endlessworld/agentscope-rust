//! Minimal unified-diff rendering for ACP `rawOutput.metadata.files`.
//!
//! The filesystem tools already report `acp_diffs: [{path, old_text?, new_text}]`; a client that
//! renders a patch view (rather than the structured `Diff` content) needs the same change as a
//! unified diff plus line counts. Rendering it here keeps patch text out of the harness result
//! and puts the presentation format where the ACP conversion lives.

/// Largest LCS table that is built. Above it a change is reported as a whole-file replacement:
/// the counts stay correct without risking an `O(n * m)` allocation.
const MAX_LCS_CELLS: usize = 4_000_000;

/// Largest patch text handed to a client. A tool-call update is one frame, so an oversized
/// change is cut on a line boundary and flagged with `truncated`.
const MAX_PATCH_BYTES: usize = 256 * 1024;

/// Lines of context kept on each side of a change.
const CONTEXT: usize = 3;

/// One file change rendered as a unified patch plus its line counts.
pub(crate) struct Patch {
    pub text: String,
    pub additions: usize,
    pub deletions: usize,
    /// The body was cut at [`MAX_PATCH_BYTES`]; the counts still describe the whole change.
    pub truncated: bool,
}

impl Patch {
    fn empty() -> Self {
        Self {
            text: String::new(),
            additions: 0,
            deletions: 0,
            truncated: false,
        }
    }
}

/// Renders `old -> new` for `path`. `old == None` means the file did not exist.
///
/// Returns an empty patch when the content is unchanged, so the caller can skip the file.
pub(crate) fn unified(path: &str, old: Option<&str>, new: &str) -> Patch {
    let before = lines(old.unwrap_or_default());
    let after = lines(new);
    if old.is_some() && before == after {
        return Patch::empty();
    }

    let (body, additions, deletions) = if before.is_empty() && after.is_empty() {
        (String::new(), 0, 0)
    } else if before
        .len()
        .saturating_add(1)
        .saturating_mul(after.len().saturating_add(1))
        > MAX_LCS_CELLS
    {
        whole_file(&before, &after)
    } else {
        lcs_hunk(&before, &after)
    };
    if body.is_empty() {
        return Patch::empty();
    }

    let mut text = String::new();
    text.push_str(&format!("Index: {path}\n"));
    text.push_str(&"=".repeat(67));
    text.push('\n');
    text.push_str(&format!(
        "--- {}\n",
        if old.is_some() { path } else { "/dev/null" }
    ));
    text.push_str(&format!("+++ {path}\n"));
    text.push_str(&body);
    let truncated = truncate(&mut text);
    Patch {
        text,
        additions,
        deletions,
        truncated,
    }
}

/// Cuts `text` down to [`MAX_PATCH_BYTES`] on a character and line boundary.
///
/// Returns `true` when a cut happened. The marker line is not a valid unified-diff line, so a
/// client that tries to apply the patch fails loudly instead of applying half a change.
fn truncate(text: &mut String) -> bool {
    if text.len() <= MAX_PATCH_BYTES {
        return false;
    }
    let mut limit = MAX_PATCH_BYTES;
    while limit > 0 && !text.is_char_boundary(limit) {
        limit -= 1;
    }
    let cut = text[..limit].rfind('\n').map_or(0, |index| index + 1);
    text.truncate(cut);
    text.push_str("\\ patch truncated\n");
    true
}

/// Splits text into lines without their `\n`, keeping a trailing `\r`.
///
/// A file written with CRLF must render a CRLF patch, otherwise the client or `git apply`
/// sees every line as changed.
fn lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n')
        .map(|line| line.strip_suffix('\n').unwrap_or(line))
        .collect()
}

/// A change reported as one replacement hunk covering the whole file.
fn whole_file(before: &[&str], after: &[&str]) -> (String, usize, usize) {
    let mut body = String::new();
    body.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        if before.is_empty() { 0 } else { 1 },
        before.len(),
        if after.is_empty() { 0 } else { 1 },
        after.len()
    ));
    for line in before {
        body.push_str(&format!("-{line}\n"));
    }
    for line in after {
        body.push_str(&format!("+{line}\n"));
    }
    (body, after.len(), before.len())
}

#[derive(Clone, Copy)]
enum Op {
    Keep(usize),
    Delete(usize),
    Insert(usize),
}

/// Builds one hunk around the changed region, with up to [`CONTEXT`] unchanged lines each side.
fn lcs_hunk(before: &[&str], after: &[&str]) -> (String, usize, usize) {
    let (n, m) = (before.len(), after.len());
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if before[i] == after[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && before[i] == after[j] {
            ops.push(Op::Keep(i));
            i += 1;
            j += 1;
        } else if j < m && (i == n || dp[i][j + 1] > dp[i + 1][j]) {
            ops.push(Op::Insert(j));
            j += 1;
        } else {
            ops.push(Op::Delete(i));
            i += 1;
        }
    }

    let additions = ops.iter().filter(|op| matches!(op, Op::Insert(_))).count();
    let deletions = ops.iter().filter(|op| matches!(op, Op::Delete(_))).count();
    let Some(first) = ops.iter().position(|op| !matches!(op, Op::Keep(_))) else {
        return (String::new(), 0, 0);
    };
    let last = ops
        .iter()
        .rposition(|op| !matches!(op, Op::Keep(_)))
        .unwrap_or(first);
    let start = first.saturating_sub(CONTEXT);
    let end = (last + 1 + CONTEXT).min(ops.len());

    let (mut old_seen, mut new_seen) = (0usize, 0usize);
    for op in &ops[..start] {
        match op {
            Op::Keep(_) => {
                old_seen += 1;
                new_seen += 1;
            }
            Op::Delete(_) => old_seen += 1,
            Op::Insert(_) => new_seen += 1,
        }
    }

    let mut old_count = 0usize;
    let mut new_count = 0usize;
    let mut body = String::new();
    for op in &ops[start..end] {
        match *op {
            Op::Keep(index) => {
                old_count += 1;
                new_count += 1;
                body.push_str(&format!(" {}\n", before[index]));
            }
            Op::Delete(index) => {
                old_count += 1;
                body.push_str(&format!("-{}\n", before[index]));
            }
            Op::Insert(index) => {
                new_count += 1;
                body.push_str(&format!("+{}\n", after[index]));
            }
        }
    }

    let header = format!(
        "@@ -{},{} +{},{} @@\n",
        if old_count == 0 {
            old_seen
        } else {
            old_seen + 1
        },
        old_count,
        if new_count == 0 {
            new_seen
        } else {
            new_seen + 1
        },
        new_count
    );
    (header + &body, additions, deletions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_modification_reports_git_ordered_lines_and_counts() {
        let patch = unified(
            "edit-test.txt",
            Some("文件编辑测试\n第一行：原始内容\n"),
            "文件编辑测试\n第一行：已修改内容\n第二行：新增内容\n",
        );
        assert_eq!(patch.additions, 2);
        assert_eq!(patch.deletions, 1);
        assert!(!patch.truncated);
        assert!(
            patch.text.starts_with("Index: edit-test.txt\n"),
            "{}",
            patch.text
        );
        assert!(
            patch
                .text
                .contains("--- edit-test.txt\n+++ edit-test.txt\n"),
            "{}",
            patch.text
        );
        let body = patch
            .text
            .split_once("@@ -1,2 +1,3 @@\n")
            .unwrap_or_else(|| panic!("hunk header missing: {}", patch.text))
            .1;
        // git order: the removed line comes first, then the added ones. Asserting the whole
        // body (not substrings) is what keeps the two orders from silently swapping back.
        assert_eq!(
            body,
            " 文件编辑测试\n-第一行：原始内容\n+第一行：已修改内容\n+第二行：新增内容\n"
        );
    }

    #[test]
    fn a_crlf_file_keeps_its_line_endings() {
        let patch = unified("win.txt", Some("a\r\nb\r\n"), "a\r\nB\r\n");
        assert!(patch.text.contains(" a\r\n"), "{:?}", patch.text);
        assert!(patch.text.contains("-b\r\n"), "{:?}", patch.text);
        assert!(patch.text.contains("+B\r\n"), "{:?}", patch.text);
    }

    #[test]
    fn an_oversized_patch_is_cut_on_a_line_boundary_and_flagged() {
        // Multi-byte lines also cover the character-boundary handling of the cut.
        let old: String = (0..20_000).map(|i| format!("第{i}行旧内容\n")).collect();
        let new: String = (0..20_000).map(|i| format!("第{i}行新内容\n")).collect();
        let patch = unified("big.txt", Some(&old), &new);
        assert!(patch.truncated);
        assert_eq!(patch.additions, 20_000);
        assert_eq!(patch.deletions, 20_000);
        assert!(
            patch.text.ends_with("\\ patch truncated\n"),
            "{}",
            patch.text.len()
        );
        assert!(
            patch.text.len() <= MAX_PATCH_BYTES + "\\ patch truncated\n".len(),
            "{}",
            patch.text.len()
        );
    }

    #[test]
    fn a_new_file_uses_dev_null_and_only_additions() {
        let patch = unified("new.txt", None, "one\ntwo\n");
        assert_eq!(patch.additions, 2);
        assert_eq!(patch.deletions, 0);
        assert!(
            patch.text.contains("--- /dev/null\n+++ new.txt\n"),
            "{}",
            patch.text
        );
        assert!(patch.text.contains("@@ -0,0 +1,2 @@\n"), "{}", patch.text);
    }

    #[test]
    fn unchanged_content_produces_no_patch() {
        assert!(unified("same.txt", Some("a\n"), "a\n").text.is_empty());
        assert!(unified("same.txt", Some(""), "").text.is_empty());
    }

    #[test]
    fn a_change_far_down_keeps_three_lines_of_context() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n";
        let new = "1\n2\n3\n4\n5\n6\n7\nCHANGED\n";
        let patch = unified("n.txt", Some(old), new);
        assert!(patch.text.contains("@@ -5,4 +5,4 @@\n"), "{}", patch.text);
        assert!(patch.text.contains(" 5\n"), "{}", patch.text);
        assert!(patch.text.contains("-8\n"), "{}", patch.text);
        assert!(patch.text.contains("+CHANGED\n"), "{}", patch.text);
    }
}
