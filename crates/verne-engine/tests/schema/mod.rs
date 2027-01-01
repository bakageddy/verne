//! Checks a report's JSON against `docs/report-json.md`, whose tables list every object type
//! and its fields. Shared by the unit tests and the fixture tests.

#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

/// The object types of `docs/report-json.md`: name -> (field, type) in table order.
fn documented_types() -> std::collections::BTreeMap<String, Vec<(String, String)>> {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/report-json.md"
    ));
    let mut types = std::collections::BTreeMap::new();
    let mut current: Option<String> = None;
    for line in doc.lines() {
        if let Some(h) = line.strip_prefix("### `") {
            let name = h.split('`').next().unwrap().to_owned();
            types.insert(name.clone(), Vec::new());
            current = Some(name);
            continue;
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
    types
}

/// Validates `value` against the documented structure: each object has exactly its type's
/// fields, each value its field's type.
pub(crate) fn validate_json(value: &serde_json::Value) {
    let types = documented_types();
    assert!(types.len() > 15, "types not found: {:?}", types.keys());
    check(value, "Report", "", &types);
}

/// Validates `value` against one documented type.
#[allow(dead_code)] // not every user of this module checks single types
pub(crate) fn validate_type(value: &serde_json::Value, ty: &str) {
    check(value, ty, "", &documented_types());
}

fn check(
    v: &serde_json::Value,
    ty: &str,
    path: &str,
    types: &std::collections::BTreeMap<String, Vec<(String, String)>>,
) {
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
