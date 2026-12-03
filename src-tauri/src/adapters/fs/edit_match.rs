//! ZCode-style Edit matching for workspace patches.
//!
//! The model reads files through a line-numbered, LF-rendered view. Exact
//! byte matching alone therefore fails for perfectly correct patches on CRLF
//! files. Matching is performed on LF-normalized text, while candidates keep
//! the real text from the file so replacement never depends on JS-style
//! string indexes or lossy normalization.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditMatchStrategy {
    Exact,
    QuoteNormalized,
    LineNumberPrefixStripped,
    EscapeNormalized,
    UnicodeEscapeNormalized,
    LineTrimmed,
    IndentationFlexible,
    BlockAnchor,
}

impl EditMatchStrategy {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::QuoteNormalized => "quote_normalized",
            Self::LineNumberPrefixStripped => "line_number_prefix_stripped",
            Self::EscapeNormalized => "escape_normalized",
            Self::UnicodeEscapeNormalized => "unicode_escape_normalized",
            Self::LineTrimmed => "line_trimmed",
            Self::IndentationFlexible => "indentation_flexible",
            Self::BlockAnchor => "block_anchor",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EditMatch {
    pub(crate) actual_string: String,
    pub(crate) strategy: EditMatchStrategy,
    pub(crate) candidate_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EditMatchResult {
    Matched(EditMatch),
    Ambiguous {
        strategy: EditMatchStrategy,
        candidate_count: usize,
    },
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PatchHunkReport {
    pub(crate) strategy: EditMatchStrategy,
    pub(crate) candidate_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineEnding {
    Lf,
    Crlf,
}

#[derive(Debug, Clone)]
struct Candidate {
    value: String,
}

const BLOCK_ANCHOR_MIN_SIMILARITY: f64 = 0.8;
const LEFT_SINGLE_CURLY_QUOTE: char = '‘';
const RIGHT_SINGLE_CURLY_QUOTE: char = '’';
const LEFT_DOUBLE_CURLY_QUOTE: char = '“';
const RIGHT_DOUBLE_CURLY_QUOTE: char = '”';

/// ZCode normalizeLineEndings: only CRLF is normalized. Lone CR is preserved.
pub(crate) fn normalize_line_endings(content: &str) -> String {
    content.replace("\r\n", "\n")
}

/// Detect the dominant line ending in the original file. Ties and files with
/// no newline default to LF, matching the conservative ZCode adapter behavior.
pub(crate) fn detect_line_ending(content: &str) -> LineEnding {
    let crlf = content.matches("\r\n").count();
    let lf_total = content.matches('\n').count();
    let bare_lf = lf_total.saturating_sub(crlf);
    if crlf > bare_lf {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    }
}

/// Convert LF-normalized content back to the original dominant line ending.
pub(crate) fn encode_line_endings(content: &str, ending: LineEnding) -> String {
    match ending {
        LineEnding::Lf => content.to_string(),
        LineEnding::Crlf => content.replace('\n', "\r\n"),
    }
}

/// Find the replacement target using ZCode's ordered matcher cascade.
pub(crate) fn find_edit_match(content: &str, search: &str) -> EditMatchResult {
    let exact = collect_substring_candidates(content, search);
    if !exact.is_empty() {
        return to_match_result(EditMatchStrategy::Exact, exact);
    }

    for strategy in [
        EditMatchStrategy::QuoteNormalized,
        EditMatchStrategy::LineNumberPrefixStripped,
        EditMatchStrategy::EscapeNormalized,
        EditMatchStrategy::UnicodeEscapeNormalized,
        EditMatchStrategy::LineTrimmed,
        EditMatchStrategy::IndentationFlexible,
        EditMatchStrategy::BlockAnchor,
    ] {
        let candidates = collect_candidates(strategy, content, search);
        if candidates.is_empty() {
            continue;
        }
        return to_match_result(strategy, candidates);
    }

    EditMatchResult::NotFound
}

/// Apply one or more hunks to LF-normalized text semantics. The input may be
/// CRLF or LF; the returned text is LF-normalized and callers decide how to
/// encode it for storage. All hunks are validated as they evolve, so a bad
/// hunk never produces a partial write.
pub(crate) fn apply_patch_text(
    original: &str,
    hunks: &[(&str, &str)],
) -> Result<(String, Vec<PatchHunkReport>), String> {
    let mut updated = normalize_line_endings(original);
    let mut reports = Vec::with_capacity(hunks.len());
    for (index, (before, after)) in hunks.iter().enumerate() {
        let before = normalize_line_endings(before);
        let after = normalize_line_endings(after);
        let result = find_edit_match(&updated, &before);
        let found = match result {
            EditMatchResult::Matched(found) => found,
            EditMatchResult::Ambiguous {
                candidate_count, ..
            } => {
                return Err(format!(
                    "补丁第 {} 个 hunk 定位失败：before 出现 {} 次（需要恰好 1 次）",
                    index + 1,
                    candidate_count.max(2)
                ));
            }
            EditMatchResult::NotFound => {
                return Err(format!(
                    "补丁第 {} 个 hunk 定位失败：before 出现 0 次（需要恰好 1 次）",
                    index + 1
                ));
            }
        };
        let literal_count = count_occurrences(&updated, &found.actual_string);
        if literal_count != 1 {
            return Err(format!(
                "补丁第 {} 个 hunk 定位失败：before 出现 {literal_count} 次（需要恰好 1 次）",
                index + 1
            ));
        }
        let replacement = normalize_replacement_for_match(found.strategy, &after);
        let replacement = preserve_quote_style(&before, &found.actual_string, &replacement);
        updated = updated.replacen(&found.actual_string, &replacement, 1);
        reports.push(PatchHunkReport {
            strategy: found.strategy,
            candidate_count: found.candidate_count,
        });
    }
    Ok((updated, reports))
}

fn collect_candidates(strategy: EditMatchStrategy, content: &str, search: &str) -> Vec<Candidate> {
    match strategy {
        EditMatchStrategy::Exact => collect_substring_candidates(content, search),
        EditMatchStrategy::QuoteNormalized => collect_quote_normalized_candidates(content, search),
        EditMatchStrategy::LineNumberPrefixStripped => {
            collect_line_number_prefix_candidates(content, search)
        }
        EditMatchStrategy::EscapeNormalized => {
            collect_escape_normalized_candidates(content, search)
        }
        EditMatchStrategy::UnicodeEscapeNormalized => {
            collect_unicode_escape_normalized_candidates(content, search)
        }
        EditMatchStrategy::LineTrimmed => collect_line_trimmed_candidates(content, search),
        EditMatchStrategy::IndentationFlexible => {
            collect_indentation_flexible_candidates(content, search)
        }
        EditMatchStrategy::BlockAnchor => collect_block_anchor_candidates(content, search),
    }
}

fn to_match_result(strategy: EditMatchStrategy, candidates: Vec<Candidate>) -> EditMatchResult {
    let mut unique: Vec<&str> = Vec::new();
    for candidate in &candidates {
        if !unique.iter().any(|value| *value == candidate.value) {
            unique.push(&candidate.value);
        }
    }
    if unique.len() != 1 {
        return EditMatchResult::Ambiguous {
            strategy,
            candidate_count: candidates.len(),
        };
    }
    EditMatchResult::Matched(EditMatch {
        actual_string: unique[0].to_string(),
        strategy,
        candidate_count: candidates.len(),
    })
}

fn collect_substring_candidates(content: &str, search: &str) -> Vec<Candidate> {
    if search.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let mut position = 0usize;
    while position <= content.len() {
        let Some(relative) = content.get(position..).and_then(|tail| tail.find(search)) else {
            break;
        };
        let index = position + relative;
        candidates.push(Candidate {
            value: search.to_string(),
        });
        position = index.saturating_add(search.len().max(1));
    }
    candidates
}

fn collect_quote_normalized_candidates(content: &str, search: &str) -> Vec<Candidate> {
    if search.is_empty() {
        return Vec::new();
    }
    let content_chars: Vec<char> = content.chars().map(normalize_quote_char).collect();
    let search_chars: Vec<char> = search.chars().map(normalize_quote_char).collect();
    if search_chars.len() > content_chars.len() {
        return Vec::new();
    }
    let offsets = char_byte_offsets(content);
    let mut candidates = Vec::new();
    let mut position = 0usize;
    while position + search_chars.len() <= content_chars.len() {
        if content_chars[position..position + search_chars.len()] == search_chars[..] {
            let start = offsets[position];
            let end = offsets[position + search_chars.len()];
            candidates.push(Candidate {
                value: content[start..end].to_string(),
            });
            position += search_chars.len().max(1);
        } else {
            position += 1;
        }
    }
    candidates
}

fn collect_line_number_prefix_candidates(content: &str, search: &str) -> Vec<Candidate> {
    let Some(stripped) = strip_read_line_number_prefixes(search) else {
        return Vec::new();
    };
    if stripped == search {
        return Vec::new();
    }
    collect_substring_candidates(content, &stripped)
}

fn collect_escape_normalized_candidates(content: &str, search: &str) -> Vec<Candidate> {
    let unescaped = unescape_visible_characters(search);
    if unescaped == search {
        return Vec::new();
    }
    collect_substring_candidates(content, &unescaped)
}

fn collect_unicode_escape_normalized_candidates(content: &str, search: &str) -> Vec<Candidate> {
    let unescaped = unescape_unicode_characters(search);
    if unescaped == search {
        return Vec::new();
    }
    collect_substring_candidates(content, &unescaped)
}

fn collect_line_trimmed_candidates(content: &str, search: &str) -> Vec<Candidate> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let search_lines = trim_trailing_empty_line(search.split('\n').collect());
    if search_lines.is_empty() || search_lines.len() > content_lines.len() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for index in 0..=content_lines.len() - search_lines.len() {
        let block = &content_lines[index..index + search_lines.len()];
        if block
            .iter()
            .zip(search_lines.iter())
            .all(|(actual, expected)| actual.trim() == expected.trim())
        {
            candidates.push(block_candidate(&content_lines, index, search_lines.len()));
        }
    }
    candidates
}

fn collect_indentation_flexible_candidates(content: &str, search: &str) -> Vec<Candidate> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let search_lines = trim_trailing_empty_line(search.split('\n').collect());
    if search_lines.len() < 2 || search_lines.len() > content_lines.len() {
        return Vec::new();
    }
    let normalized_search = remove_common_indent(&search_lines);
    let mut candidates = Vec::new();
    for index in 0..=content_lines.len() - search_lines.len() {
        let block = &content_lines[index..index + search_lines.len()];
        if remove_common_indent(block) == normalized_search {
            candidates.push(block_candidate(&content_lines, index, search_lines.len()));
        }
    }
    candidates
}

fn collect_block_anchor_candidates(content: &str, search: &str) -> Vec<Candidate> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let search_lines = trim_trailing_empty_line(search.split('\n').collect());
    if search_lines.len() < 3 || search_lines.len() > content_lines.len() {
        return Vec::new();
    }
    let first = search_lines[0].trim();
    let last = search_lines[search_lines.len() - 1].trim();
    let mut candidates = Vec::new();
    for index in 0..=content_lines.len() - search_lines.len() {
        let block = &content_lines[index..index + search_lines.len()];
        if block[0].trim() != first || block[block.len() - 1].trim() != last {
            continue;
        }
        if average_middle_similarity(block, &search_lines) < BLOCK_ANCHOR_MIN_SIMILARITY {
            continue;
        }
        candidates.push(block_candidate(&content_lines, index, search_lines.len()));
    }
    candidates
}

fn block_candidate(lines: &[&str], start_line: usize, line_count: usize) -> Candidate {
    Candidate {
        value: lines[start_line..start_line + line_count].join("\n"),
    }
}

fn trim_trailing_empty_line(mut lines: Vec<&str>) -> Vec<&str> {
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

fn remove_common_indent(lines: &[&str]) -> String {
    let non_empty: Vec<&&str> = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if non_empty.is_empty() {
        return lines.join("\n");
    }
    let min_indent = non_empty
        .iter()
        .map(|line| leading_spaces_and_tabs(line))
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                (*line).to_string()
            } else {
                line.get(min_indent..).unwrap_or("").to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn leading_spaces_and_tabs(line: &str) -> usize {
    line.bytes()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count()
}

fn average_middle_similarity(actual: &[&str], expected: &[&str]) -> f64 {
    if actual.len() <= 2 {
        return 1.0;
    }
    let mut total = 0.0;
    let mut count = 0usize;
    for index in 1..actual.len() - 1 {
        total += line_similarity(actual[index].trim(), expected[index].trim());
        count += 1;
    }
    if count == 0 {
        1.0
    } else {
        total / count as f64
    }
}

fn line_similarity(left: &str, right: &str) -> f64 {
    if left == right {
        return 1.0;
    }
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    let max_length = left_chars.len().max(right_chars.len());
    if max_length == 0 {
        return 1.0;
    }
    1.0 - levenshtein_distance(&left_chars, &right_chars) as f64 / max_length as f64
}

fn levenshtein_distance(left: &[char], right: &[char]) -> usize {
    if left.is_empty() {
        return right.len();
    }
    if right.is_empty() {
        return left.len();
    }
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (left_index, left_char) in left.iter().enumerate() {
        current[0] = left_index + 1;
        for (right_index, right_char) in right.iter().enumerate() {
            let substitution = previous[right_index] + usize::from(left_char != right_char);
            current[right_index + 1] = (current[right_index] + 1)
                .min(previous[right_index + 1] + 1)
                .min(substitution);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

/// Strip line prefixes emitted by Maestro/ZCode Read. Every content line must
/// carry a prefix; otherwise the input is treated as ordinary file text.
pub(crate) fn strip_read_line_number_prefixes(search: &str) -> Option<String> {
    if search.is_empty() {
        return None;
    }
    let trailing_newline = search.ends_with('\n');
    let body = if trailing_newline {
        &search[..search.len() - 1]
    } else {
        search
    };
    let mut stripped = Vec::new();
    for line in body.split('\n') {
        stripped.push(strip_one_line_number_prefix(line)?);
    }
    let mut out = stripped.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    (out != search).then_some(out)
}

fn strip_one_line_number_prefix(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && bytes[index] == b' ' {
        index += 1;
    }
    let digits_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == digits_start {
        return None;
    }
    if index < bytes.len() && bytes[index] == b'\t' {
        return Some(line[index + 1..].to_string());
    }
    // ZCode also accepts the `12: content` rendering used by some harnesses.
    if digits_start == 0
        && index + 1 < bytes.len()
        && bytes[index] == b':'
        && bytes[index + 1] == b' '
    {
        return Some(line[index + 2..].to_string());
    }
    None
}

fn normalize_replacement_for_match(strategy: EditMatchStrategy, new_string: &str) -> String {
    if strategy == EditMatchStrategy::EscapeNormalized {
        unescape_visible_characters(new_string)
    } else {
        new_string.to_string()
    }
}

fn normalize_quote_char(value: char) -> char {
    match value {
        LEFT_SINGLE_CURLY_QUOTE | RIGHT_SINGLE_CURLY_QUOTE => '\'',
        LEFT_DOUBLE_CURLY_QUOTE | RIGHT_DOUBLE_CURLY_QUOTE => '"',
        _ => value,
    }
}

fn preserve_quote_style(old_string: &str, actual_old_string: &str, new_string: &str) -> String {
    if old_string == actual_old_string {
        return new_string.to_string();
    }
    let mut result = new_string.to_string();
    if actual_old_string.contains(LEFT_DOUBLE_CURLY_QUOTE)
        || actual_old_string.contains(RIGHT_DOUBLE_CURLY_QUOTE)
    {
        result = apply_curly_double_quotes(&result);
    }
    if actual_old_string.contains(LEFT_SINGLE_CURLY_QUOTE)
        || actual_old_string.contains(RIGHT_SINGLE_CURLY_QUOTE)
    {
        result = apply_curly_single_quotes(&result);
    }
    result
}

fn apply_curly_double_quotes(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(index, character)| {
            if *character != '"' {
                return *character;
            }
            if is_opening_quote_context(&chars, index) {
                LEFT_DOUBLE_CURLY_QUOTE
            } else {
                RIGHT_DOUBLE_CURLY_QUOTE
            }
        })
        .collect()
}

fn apply_curly_single_quotes(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(index, character)| {
            if *character != '\'' {
                return *character;
            }
            let previous = index.checked_sub(1).and_then(|i| chars.get(i));
            let next = chars.get(index + 1);
            if previous.is_some_and(|c| c.is_alphabetic())
                && next.is_some_and(|c| c.is_alphabetic())
            {
                return RIGHT_SINGLE_CURLY_QUOTE;
            }
            if is_opening_quote_context(&chars, index) {
                LEFT_SINGLE_CURLY_QUOTE
            } else {
                RIGHT_SINGLE_CURLY_QUOTE
            }
        })
        .collect()
}

fn is_opening_quote_context(chars: &[char], index: usize) -> bool {
    if index == 0 {
        return true;
    }
    matches!(
        chars.get(index - 1),
        Some(' ' | '\t' | '\n' | '\r' | '(' | '[' | '{' | '—' | '–')
    )
}

fn unescape_visible_characters(search: &str) -> String {
    let mut out = String::with_capacity(search.len());
    let mut chars = search.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        let Some(next) = chars.peek().copied() else {
            out.push('\\');
            break;
        };
        let replacement = match next {
            'n' => Some('\n'),
            't' => Some('\t'),
            'r' => Some('\r'),
            '"' | '\'' | '`' | '\\' | '$' => Some(next),
            _ => None,
        };
        if let Some(replacement) = replacement {
            chars.next();
            out.push(replacement);
        } else {
            out.push('\\');
        }
    }
    out
}

fn unescape_unicode_characters(search: &str) -> String {
    let chars: Vec<char> = search.chars().collect();
    let mut out = String::with_capacity(search.len());
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '\\' && chars.get(index + 1) == Some(&'\\') {
            // Preserve escaped backslashes exactly; the following `u` is not a
            // unicode escape in that form (same guard as the ZCode regex).
            out.push('\\');
            out.push('\\');
            index += 2;
            continue;
        }
        if chars[index] == '\\' && chars.get(index + 1) == Some(&'u') {
            if let Some((value, consumed)) = parse_unicode_escape(&chars, index) {
                out.push(value);
                index += consumed;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn parse_unicode_escape(chars: &[char], index: usize) -> Option<(char, usize)> {
    let hex = chars.get(index + 2..index + 6)?;
    let value = hex.iter().collect::<String>();
    let first = u32::from_str_radix(&value, 16).ok()?;
    if (0xD800..=0xDBFF).contains(&first) {
        // Combine a surrogate pair when the input writes `\uD83D\uDE00`.
        if chars.get(index + 6) == Some(&'\\') && chars.get(index + 7) == Some(&'u') {
            let low_hex = chars.get(index + 8..index + 12)?.iter().collect::<String>();
            let low = u32::from_str_radix(&low_hex, 16).ok()?;
            if (0xDC00..=0xDFFF).contains(&low) {
                let combined = 0x10000 + ((first - 0xD800) << 10) + (low - 0xDC00);
                return char::from_u32(combined).map(|c| (c, 12));
            }
        }
        return None;
    }
    char::from_u32(first).map(|c| (c, 6))
}

fn count_occurrences(content: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    content.matches(needle).count()
}

fn char_byte_offsets(content: &str) -> Vec<usize> {
    content
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(content.len()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matched(content: &str, search: &str) -> EditMatch {
        match find_edit_match(content, search) {
            EditMatchResult::Matched(found) => found,
            other => panic!("expected match, got {other:?}"),
        }
    }

    #[test]
    fn crlf_content_matches_lf_multiline_patch() {
        let original = "one\r\ntwo\r\nthree\r\n";
        let (updated, reports) = apply_patch_text(original, &[("two\nthree", "2\n3")]).unwrap();
        assert_eq!(updated, "one\n2\n3\n");
        assert_eq!(reports[0].strategy, EditMatchStrategy::Exact);
        assert_eq!(
            encode_line_endings(&updated, detect_line_ending(original)),
            "one\r\n2\r\n3\r\n"
        );
    }

    #[test]
    fn strips_maestro_read_line_number_prefixes() {
        let content = "alpha\n    beta\n";
        let search = "     1\talpha\n     2\t    beta";
        let found = matched(content, search);
        assert_eq!(found.strategy, EditMatchStrategy::LineNumberPrefixStripped);
        assert_eq!(found.actual_string, "alpha\n    beta");
    }

    #[test]
    fn strips_colon_and_plain_tab_prefixes() {
        assert_eq!(
            strip_read_line_number_prefixes("1: alpha"),
            Some("alpha".into())
        );
        assert_eq!(
            strip_read_line_number_prefixes("2\talpha"),
            Some("alpha".into())
        );
    }

    #[test]
    fn quote_normalization_preserves_curly_quote_style() {
        let content = "say “hello” now";
        let found = matched(content, "say \"hello\"");
        assert_eq!(found.strategy, EditMatchStrategy::QuoteNormalized);
        assert_eq!(found.actual_string, "say “hello”");
        let replacement =
            preserve_quote_style("say \"hello\"", &found.actual_string, "say \"bye\"");
        assert_eq!(replacement, "say “bye”");
    }

    #[test]
    fn visible_escape_normalization_matches_real_newline_and_tab() {
        let found = matched("a\n\tb", r"a\n\tb");
        assert_eq!(found.strategy, EditMatchStrategy::EscapeNormalized);
        assert_eq!(
            normalize_replacement_for_match(found.strategy, r"x\n\ty"),
            "x\n\ty"
        );
    }

    #[test]
    fn unicode_escape_matches_real_character_and_pairs() {
        let found = matched("const x = '中😀';", r"const x = '\u4e2d\uD83D\uDE00';");
        assert_eq!(found.strategy, EditMatchStrategy::UnicodeEscapeNormalized);
        assert_eq!(found.actual_string, "const x = '中😀';");
    }

    #[test]
    fn line_trimmed_matches_when_edge_whitespace_differs() {
        let found = matched("  alpha  \n\tbeta\t\ngamma", "alpha\nbeta\ngamma");
        assert_eq!(found.strategy, EditMatchStrategy::LineTrimmed);
        assert_eq!(found.actual_string, "  alpha  \n\tbeta\t\ngamma");
    }

    #[test]
    fn indentation_flexible_matches_shifted_block() {
        // line_trimmed 在级联顺序中更靠前且更宽，因此这里直接验证该 matcher
        // 自己的相对缩进语义；级联行为由其他测试覆盖。
        let content = "if x {\n        alpha\n            beta\n    }\n";
        let candidates = collect_candidates(
            EditMatchStrategy::IndentationFlexible,
            content,
            "    alpha\n        beta",
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].value, "        alpha\n            beta");
    }

    #[test]
    fn block_anchor_matches_similar_middle_lines() {
        let content = "start\nalpha one\nbeta two\nfinish\nend";
        let found = matched(content, "start\nalpha onw\nbeta tow\nfinish");
        assert_eq!(found.strategy, EditMatchStrategy::BlockAnchor);
        assert_eq!(found.actual_string, "start\nalpha one\nbeta two\nfinish");
    }

    #[test]
    fn ambiguous_candidates_are_rejected_without_writing() {
        let err = apply_patch_text("same\nsame\n", &[("same", "changed")]).unwrap_err();
        assert!(err.contains("需要恰好 1 次"), "{err}");
    }

    #[test]
    fn patch_application_is_sequential_for_multiple_hunks() {
        let (updated, reports) = apply_patch_text(
            "one\r\ntwo\r\nthree\r\n",
            &[("one\ntwo", "1\n2"), ("2\nthree", "2\n3")],
        )
        .unwrap();
        assert_eq!(updated, "1\n2\n3\n");
        assert_eq!(reports.len(), 2);
    }

    #[test]
    fn detect_dominant_line_ending() {
        assert_eq!(detect_line_ending("a\r\nb\r\n"), LineEnding::Crlf);
        assert_eq!(detect_line_ending("a\nb\n"), LineEnding::Lf);
        assert_eq!(detect_line_ending(""), LineEnding::Lf);
    }
}
