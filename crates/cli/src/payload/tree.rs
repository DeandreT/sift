use std::fmt::Write as _;

use serde_json::{Value, json};
use sift_core::body::{MAX_INLINE_TEXT_BYTES, push_jsonpath_key};

use crate::output::{ErrorKind, Failure};

use super::invalid;

const ROWS_PER_PAGE: usize = 32;

pub(super) fn select<'a>(root: &'a Value, path: &str) -> Result<&'a Value, Failure> {
    let mut rest = path.strip_prefix('$').ok_or_else(invalid_selector)?;
    if path.len() > MAX_INLINE_TEXT_BYTES {
        return Err(invalid_selector());
    }
    let mut value = root;
    while !rest.is_empty() {
        if let Some(after_dot) = rest.strip_prefix('.') {
            let end = after_dot
                .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .unwrap_or(after_dot.len());
            let key = &after_dot[..end];
            if key.is_empty() || key.as_bytes()[0].is_ascii_digit() {
                return Err(invalid_selector());
            }
            value = value.get(key).ok_or_else(missing_node)?;
            rest = &after_dot[end..];
        } else if let Some(after_bracket) = rest.strip_prefix('[') {
            if after_bracket.starts_with('"') {
                let mut strings =
                    serde_json::Deserializer::from_str(after_bracket).into_iter::<String>();
                let key = strings
                    .next()
                    .and_then(Result::ok)
                    .ok_or_else(invalid_selector)?;
                let suffix = &after_bracket[strings.byte_offset()..];
                rest = suffix.strip_prefix(']').ok_or_else(invalid_selector)?;
                value = value.get(&key).ok_or_else(missing_node)?;
            } else {
                let (index, suffix) = after_bracket.split_once(']').ok_or_else(invalid_selector)?;
                if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(invalid_selector());
                }
                let index = index.parse::<usize>().map_err(|_| invalid_selector())?;
                value = value.get(index).ok_or_else(missing_node)?;
                rest = suffix;
            }
        } else {
            return Err(invalid_selector());
        }
    }
    Ok(value)
}

const fn invalid_selector() -> Failure {
    invalid("Use a concrete JSONPath such as $.order[0][\"item.id\"].")
}

const fn missing_node() -> Failure {
    Failure::new(
        ErrorKind::NotFound,
        "The JSONPath does not select an existing node.",
    )
}

pub(super) fn page(value: &Value, page: usize) -> Result<Value, Failure> {
    let mut rows = Vec::new();
    let count = visit(value, |index, path, label| {
        if node_page(index) == page {
            rows.push(json!({"path": path, "label": label}));
        }
        true
    });
    let pages = count.div_ceil(ROWS_PER_PAGE);
    if page > pages {
        return Err(super::missing_page());
    }
    Ok(json!({"page": page, "pages": pages, "rows": rows}))
}

pub(super) const fn node_page(index: usize) -> usize {
    index / ROWS_PER_PAGE + 1
}

pub(super) fn visit(value: &Value, mut visitor: impl FnMut(usize, &str, &str) -> bool) -> usize {
    let mut count = 0;
    walk(value, "$", &mut "$".to_owned(), &mut count, &mut visitor);
    count
}

fn walk(
    value: &Value,
    member: &str,
    path: &mut String,
    count: &mut usize,
    visitor: &mut impl FnMut(usize, &str, &str) -> bool,
) -> bool {
    let label = match value {
        Value::Array(items) if !items.is_empty() => format!("{member}: […]  {} items", items.len()),
        Value::Object(fields) if !fields.is_empty() => {
            format!("{member}: {{…}}  {} keys", fields.len())
        }
        _ => format!("{member}: {value}"),
    };
    if !visitor(*count, path, &label) {
        return false;
    }
    *count += 1;
    let base = path.len();
    match value {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let member = format!("[{index}]");
                path.push_str(&member);
                if !walk(item, &member, path, count, visitor) {
                    return false;
                }
                path.truncate(base);
            }
        }
        Value::Object(fields) => {
            for (key, value) in fields {
                push_jsonpath_key(path, key);
                let mut member = String::new();
                let _ = write!(member, "{}", Value::String(key.clone()));
                if !walk(value, &member, path, count, visitor) {
                    return false;
                }
                path.truncate(base);
            }
        }
        _ => {}
    }
    true
}
