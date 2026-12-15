//! Character-budget helpers for the memory files replayed into the flush and consolidation
//! prompts (mirrors Java `MemoryInputBudget`, #4477).
//!
//! `MEMORY.md` is only size-bounded while consolidation succeeds: `memory_save` and the agent's
//! own file tools append to it unbounded, and the daily ledgers grow with every flush / save.
//! Once a memory or ledger outgrows the model's input window, replaying it whole makes every
//! flush and consolidation fail, so neither can ever shrink the file again. The prompts
//! therefore carry a bounded slice of each file.

/// Keeps the leading `max_chars`: `MEMORY.md` leads with its most important entries.
pub(crate) fn head(label: &str, content: &str, max_chars: usize) -> String {
    let total = content.chars().count();
    if total <= max_chars {
        return content.to_string();
    }
    warn(label, total, max_chars);
    let end = char_to_byte(content, max_chars.min(total));
    format!(
        "{}\n[... {} trailing characters of {label} omitted ...]\n",
        &content[..end],
        total - max_chars
    )
}

/// Keeps the trailing `max_chars`: a daily ledger is append-only, so its tail is newest.
pub(crate) fn tail(label: &str, content: &str, max_chars: usize) -> String {
    let total = content.chars().count();
    if total <= max_chars {
        return content.to_string();
    }
    warn(label, total, max_chars);
    let dropped = total - max_chars;
    let start = char_to_byte(content, dropped);
    format!(
        "\n[... {dropped} earlier characters of {label} omitted ...]\n{}",
        &content[start..]
    )
}

/// Byte offset of the `char_index`-th character (saturates at the end).
fn char_to_byte(content: &str, char_index: usize) -> usize {
    content
        .char_indices()
        .nth(char_index)
        .map(|(byte, _)| byte)
        .unwrap_or(content.len())
}

fn warn(label: &str, total: usize, kept: usize) {
    tracing::warn!(
        memory = label,
        chars = total,
        kept,
        "memory file is oversized; replaying only a bounded slice to the memory model"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_content_passes_through_unchanged() {
        assert_eq!(head("MEMORY.md", "hello", 5), "hello");
        assert_eq!(tail("ledger", "hello", 5), "hello");
        assert_eq!(head("MEMORY.md", "", 10), "");
    }

    #[test]
    fn head_keeps_the_start_and_marks_the_omitted_tail() {
        let out = head("MEMORY.md", "abcdefghij", 4);
        assert_eq!(
            out,
            "abcd\n[... 6 trailing characters of MEMORY.md omitted ...]\n"
        );
    }

    #[test]
    fn tail_keeps_the_end_and_marks_the_omitted_head() {
        let out = tail("memory/2025-01-01.md", "abcdefghij", 3);
        assert_eq!(
            out,
            "\n[... 7 earlier characters of memory/2025-01-01.md omitted ...]\nhij"
        );
    }

    #[test]
    fn multibyte_boundaries_never_split_a_character() {
        // Every `😀` is one char (4 UTF-8 bytes); cutting by bytes would split it.
        let content = "😀😁😂🤣😃😄😅";
        let out = head("MEMORY.md", content, 3);
        assert!(out.starts_with("😀😁😂\n"));
        assert!(out.contains("4 trailing characters"));
        let out = tail("ledger", content, 3);
        assert!(out.ends_with("😃😄😅"));
        assert!(out.contains("4 earlier characters"));
        // Mixed ASCII + multibyte stays valid UTF-8 and keeps the requested count.
        let mixed = "aé漢😀z";
        assert_eq!(
            head("x", mixed, 4),
            "aé漢😀\n[... 1 trailing characters of x omitted ...]\n"
        );
        assert_eq!(
            tail("x", mixed, 2),
            "\n[... 3 earlier characters of x omitted ...]\n😀z"
        );
    }
}
