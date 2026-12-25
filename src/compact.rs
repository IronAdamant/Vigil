//! First-principles compact-by-default output shaper (`<= 2-4 KB`, with
//! explicit `verbose: true` opt-in).
//!
//! Why this exists: AI host tool outputs spill to temporary files when JSON or
//! text replies exceed ~4-8 KB, forcing an extra read turn. By bounding default
//! responses strictly under `COMPACT_MAX_BYTES` and emitting explicit
//! `truncated_count` and `verbose_hint` metadata when items are omitted, normal
//! calls stay inline while callers can opt into full untruncated diagnostics.

use crate::json::Value;

/// Default maximum byte budget for compact JSON responses (3 KiB — safely
/// inside the 2-4 KB suite convention).
pub const COMPACT_MAX_BYTES: usize = 3072;

/// Default maximum byte budget for compact plain-text CLI responses.
pub const COMPACT_TEXT_MAX_BYTES: usize = 3584;

/// Hint emitted whenever compact mode omits items or verbose fields.
pub const VERBOSE_HINT: &str = "pass verbose=true (CLI: --verbose) for full output";

/// UTF-8-safe byte-bounded truncation with an ASCII `"..."` ellipsis when
/// `s` exceeds `max_bytes`. Never splits a multi-byte UTF-8 codepoint.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes <= 3 {
        return ".".repeat(max_bytes);
    }
    let limit = max_bytes - 3;
    let mut end = limit.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push_str("...");
    out
}

/// Shape a JSON object containing a primary array field (`key`) plus extra
/// metadata fields. When `verbose` is false, greedily includes array items up
/// to `max_bytes` total serialized UTF-8 bytes, appending `truncated_count`
/// (and `verbose_hint` when items were omitted). When `verbose` is true, keeps
/// every item and sets `truncated_count` to `0`.
pub fn shape_array_response(
    key: &str,
    items: Vec<Value>,
    extra: Vec<(&str, Value)>,
    verbose: bool,
    max_bytes: usize,
) -> (Value, usize) {
    if verbose {
        let mut pairs = vec![(key, Value::Array(items))];
        pairs.extend(extra);
        pairs.push(("truncated_count", Value::uint(0)));
        return (Value::obj(pairs), 0);
    }
    let total = items.len();
    let build = |kept: &[Value], omitted: usize| -> Value {
        let mut pairs = vec![(key, Value::Array(kept.to_vec()))];
        pairs.extend(extra.clone());
        pairs.push(("truncated_count", Value::uint(omitted as u64)));
        if omitted > 0 {
            pairs.push(("verbose_hint", Value::str(VERBOSE_HINT)));
        }
        Value::obj(pairs)
    };
    let full = build(&items, 0);
    if full.to_json().len() <= max_bytes {
        return (full, 0);
    }
    let mut kept: Vec<Value> = Vec::with_capacity(items.len());
    for item in items {
        let next_omitted = total - (kept.len() + 1);
        kept.push(item);
        let candidate = build(&kept, next_omitted);
        if candidate.to_json().len() > max_bytes {
            kept.pop();
            break;
        }
    }
    let omitted = total - kept.len();
    (build(&kept, omitted), omitted)
}

/// Bound plain-text output to `max_bytes` UTF-8 bytes when `!verbose`, breaking
/// cleanly at a newline when possible and appending a compact omission note.
pub fn bound_text(
    text: &str,
    verbose: bool,
    max_bytes: usize,
    omitted_note: Option<&str>,
) -> String {
    if verbose {
        return text.to_string();
    }
    let trailer = match omitted_note {
        Some(note) if !note.is_empty() => format!("\n... {note} ({VERBOSE_HINT})\n"),
        _ => format!("\n... output truncated ({VERBOSE_HINT})\n"),
    };
    if text.len() <= max_bytes {
        if let Some(note) = omitted_note.filter(|n| !n.is_empty()) {
            let with_note = format!("{text}... {note} ({VERBOSE_HINT})\n");
            if with_note.len() <= max_bytes {
                return with_note;
            }
        } else {
            return text.to_string();
        }
    }
    let budget = max_bytes.saturating_sub(trailer.len());
    if budget == 0 {
        return truncate_utf8(text, max_bytes);
    }
    let mut end = budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let slice = &text[..end];
    let cut = slice.rfind('\n').filter(|&i| i > 0).unwrap_or(end);
    format!("{}{}", &text[..cut], trailer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_truncation_preserves_multibyte_boundaries() {
        let s = "héllo 世界 🚀 vigil";
        for cap in 0..=s.len() {
            let t = truncate_utf8(s, cap);
            assert!(t.len() <= cap, "cap={cap} len={}", t.len());
        }
    }

    #[test]
    fn shapes_large_arrays_within_budget_and_allows_verbose() {
        let items: Vec<Value> = (0..40)
            .map(|i| {
                Value::obj(vec![
                    ("id", Value::str(format!("g-{i}"))),
                    ("command", Value::str("cargo test --workspace ".repeat(4))),
                ])
            })
            .collect();
        let (compact, omitted) =
            shape_array_response("groups", items.clone(), vec![], false, COMPACT_MAX_BYTES);
        let compact_json = compact.to_json();
        assert!(
            compact_json.len() <= COMPACT_MAX_BYTES,
            "compact len {}",
            compact_json.len()
        );
        assert!(omitted > 0);
        assert_eq!(
            compact.get("truncated_count").and_then(Value::as_u64),
            Some(omitted as u64)
        );
        assert!(compact.get("verbose_hint").is_some());

        let (full, omitted_v) =
            shape_array_response("groups", items, vec![], true, COMPACT_MAX_BYTES);
        assert_eq!(omitted_v, 0);
        assert_eq!(
            full.get("groups").and_then(Value::as_array).unwrap().len(),
            40
        );
        assert!(full.to_json().len() > COMPACT_MAX_BYTES);
    }
}
