//! Checks a command's JSON against `docs/cli-json.md` (and `docs/report-json.md`, which defines
//! the report's types and those the two share). Each document's tables list every object type
//! and its fields; a type with a `format` field of one fixed value is the top level of that
//! format.

#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::BTreeMap;

type Types = BTreeMap<String, Vec<(String, String)>>;

fn parse(doc: &str, types: &mut Types) {
    let mut current: Option<String> = None;
    for line in doc.lines() {
        if let Some(h) = line.strip_prefix("### `") {
            let name = h.split('`').next().unwrap().to_owned();
            assert!(!types.contains_key(&name), "type {name} defined twice");
            types.insert(name.clone(), Vec::new());
            current = Some(name);
            continue;
        }
        if line.starts_with("## ") {
            current = None;
        }
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if cells.len() >= 4
            && let Some(field) = cells[1].strip_prefix('`').and_then(|p| p.strip_suffix('`'))
            && let Some(name) = &current
        {
            types
                .get_mut(name)
                .unwrap()
                .push((field.to_owned(), cells[2].to_owned()));
        }
    }
}

fn documented() -> Types {
    let mut types = Types::new();
    parse(
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/cli-json.md"
        )),
        &mut types,
    );
    parse(
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/report-json.md"
        )),
        &mut types,
    );
    types
}

/// The type whose `format` field is exactly `format`.
fn root_type(types: &Types, format: &str) -> String {
    let want = format!("string (\"{format}\")");
    types
        .iter()
        .find(|(_, fields)| fields.iter().any(|(f, t)| f == "format" && *t == want))
        .map_or_else(
            || panic!("format {format} is not documented"),
            |(n, _)| n.clone(),
        )
}

/// Validates a command's output against its documented type (found by its `format`). Returns
/// the format.
pub(crate) fn validate(value: &serde_json::Value) -> String {
    let types = documented();
    let format = value["format"]
        .as_str()
        .unwrap_or_else(|| panic!("no format in {value}"))
        .to_owned();
    let root = root_type(&types, &format);
    check(value, &root, "", &types);
    format
}

fn check(v: &serde_json::Value, ty: &str, path: &str, types: &Types) {
    use serde_json::Value as J;
    if let Some(base) = ty.strip_suffix(" or null") {
        if v.is_null() {
            return;
        }
        return check(v, base, path, types);
    }
    if let Some(elem) = ty.strip_prefix("array of ") {
        let items = v
            .as_array()
            .unwrap_or_else(|| panic!("{path}: {v} is not an array"));
        for (i, x) in items.iter().enumerate() {
            check(x, elem, &format!("{path}[{i}]"), types);
        }
        return;
    }
    if let Some(elem) = ty.strip_prefix("map of ") {
        let m = v
            .as_object()
            .unwrap_or_else(|| panic!("{path}: {v} is not an object"));
        for (k, x) in m {
            check(x, elem, &format!("{path}.{k}"), types);
        }
        return;
    }
    if let Some(list) = ty.strip_prefix("string (") {
        let s = v
            .as_str()
            .unwrap_or_else(|| panic!("{path}: {v} is not a string"));
        let allowed: Vec<&str> = list
            .trim_end_matches(')')
            .split(',')
            .map(|x| x.trim().trim_matches('"'))
            .collect();
        assert!(
            allowed.contains(&s),
            "{path}: {s:?} is not one of {allowed:?}"
        );
        return;
    }
    let ok = match ty {
        "integer" => v.is_u64() || v.is_i64(),
        "number" => v.is_number(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "scalar" => v.is_number() || v.is_string() || v.is_boolean(),
        "any" => true,
        name => {
            let fields = types
                .get(name)
                .unwrap_or_else(|| panic!("{path}: unknown type {name}"));
            let J::Object(m) = v else {
                panic!("{path}: {v} is not an object ({name})");
            };
            // `T or absent`: the field may be missing.
            let mut got: Vec<&str> = m.keys().map(String::as_str).collect();
            got.sort_unstable();
            let mut want: Vec<&str> = fields
                .iter()
                .filter(|f| !f.1.ends_with(" or absent") || m.contains_key(&f.0))
                .map(|f| f.0.as_str())
                .collect();
            want.sort_unstable();
            assert_eq!(got, want, "{path}: fields of {name}");
            for (field, t) in fields {
                if let Some(x) = m.get(field) {
                    check(
                        x,
                        t.trim_end_matches(" or absent"),
                        &format!("{path}.{field}"),
                        types,
                    );
                }
            }
            true
        }
    };
    assert!(ok, "{path}: {v} is not {ty}");
}
