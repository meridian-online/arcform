//! Reading DuckDB's `json_serialize_sql` trees, which nest far past the 128 levels
//! `serde_json` reads by default: 50 subtractions in a row are 157 levels.
//!
//! DuckDB stops an expression at 1,000 levels, which it writes as up to about 4,000 levels
//! of JSON, and does not stop a query nested through `WITH`, a join or a `UNION`. So arc
//! reads to [`MAX_DEPTH`] and refuses a deeper tree by name. Everything that reads a tree
//! recurses through it, dropping it included, so whatever takes one runs inside
//! [`on_deep_stack`], whose stack holds a tree that deep.

use serde::Deserialize;
use serde_json::Value;

/// The deepest tree arc reads, in levels of JSON.
const MAX_DEPTH: usize = 5_000;

/// The deepest JSON read outside [`on_deep_stack`]: just under `serde_json`'s own limit.
/// A caller that forgets the deep stack refuses a deep tree and does not overflow.
const SHALLOW_DEPTH: usize = 120;

/// The stack [`on_deep_stack`] gives, whose pages are used only as they are reached, and
/// the least of it that must be left to read a tree of [`MAX_DEPTH`].
const DEEP_STACK: usize = 128 * 1024 * 1024;
const DEEP_STACK_LEFT: usize = 64 * 1024 * 1024;

/// Runs `read` on this thread with stack enough to read, walk and drop a tree of
/// [`MAX_DEPTH`]. The tree must not leave `read`.
pub(crate) fn on_deep_stack<T>(read: impl FnOnce() -> T) -> T {
    stacker::maybe_grow(DEEP_STACK_LEFT, DEEP_STACK, read)
}

/// The one JSON value `json` holds, or why arc cannot read it.
pub(crate) fn parse(json: &str) -> Result<Value, String> {
    within_depth(json)?;
    let mut reader = serde_json::Deserializer::from_str(json);
    reader.disable_recursion_limit();
    let value = Value::deserialize(&mut reader).map_err(|e| e.to_string())?;
    reader.end().map_err(|e| e.to_string())?;
    Ok(value)
}

/// The JSON values `json` holds one after another, up to the first text that is not JSON,
/// or why arc cannot read them when one nests too deeply.
pub(crate) fn parse_each(json: &str) -> Result<Vec<Value>, String> {
    within_depth(json)?;
    let mut reader = serde_json::Deserializer::from_str(json);
    reader.disable_recursion_limit();
    Ok(reader.into_iter::<Value>().map_while(Result::ok).collect())
}

fn within_depth(json: &str) -> Result<(), String> {
    let deep = stacker::remaining_stack().is_some_and(|left| left >= DEEP_STACK_LEFT);
    let limit = if deep { MAX_DEPTH } else { SHALLOW_DEPTH };
    let depth = depth(json);
    if depth > limit {
        return Err(format!(
            "the SQL is nested too deeply: DuckDB's tree of it is {depth} levels deep and arc \
             reads {limit}. Split it into steps, or nest fewer subqueries, joins or operators"
        ));
    }
    Ok(())
}

/// How many arrays and objects are open at the deepest place in `json`.
fn depth(json: &str) -> usize {
    let (mut open, mut deepest) = (0usize, 0usize);
    let mut bytes = json.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => {
                while let Some(byte) = bytes.next() {
                    match byte {
                        b'\\' => {
                            bytes.next();
                        }
                        b'"' => break,
                        _ => {}
                    }
                }
            }
            b'[' | b'{' => {
                open += 1;
                deepest = deepest.max(open);
            }
            b']' | b'}' => open = open.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nested(levels: usize) -> String {
        format!("{}{}", "[".repeat(levels), "]".repeat(levels))
    }

    #[test]
    fn depth_counts_no_bracket_inside_a_string() {
        assert_eq!(depth(r#"{"a": [1, {"b": "[[[\"[[{"}], "c\\": []}"#), 3);
        assert_eq!(depth("1"), 0);
    }

    #[test]
    fn a_tree_is_read_to_the_limit_and_refused_past_it() {
        on_deep_stack(|| {
            assert!(parse(&nested(MAX_DEPTH)).is_ok());
            assert_eq!(parse_each(&nested(MAX_DEPTH)).unwrap().len(), 1);
            for refusal in [
                parse(&nested(MAX_DEPTH + 1)).unwrap_err(),
                parse_each(&nested(MAX_DEPTH + 1)).unwrap_err(),
            ] {
                assert!(refusal.contains("nested too deeply"), "{refusal}");
                assert!(refusal.contains("5001 levels"), "{refusal}");
            }
        });
    }

    #[test]
    fn a_caller_off_the_deep_stack_refuses_a_deep_tree() {
        // A thread of its own, so the stack is small whatever runs the tests.
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                assert!(parse(&nested(SHALLOW_DEPTH)).is_ok());
                assert!(parse(&nested(SHALLOW_DEPTH + 1)).is_err());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn text_after_the_value_is_refused() {
        assert!(parse("{} x").is_err());
        assert_eq!(parse_each("[1] [2] x").unwrap().len(), 2);
    }
}
