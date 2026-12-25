//! The JSON Schema of the configuration, `heki check --output-format-json-schema config-1`.
//!
//! The keys, their types, and their descriptions come from the types that read the
//! configuration ([`HekiConfig`] and the tables below it), so a key added to a type is in the
//! schema. A key's default is the one its type states: the `Default` of the table, or an
//! `extend("default" = ...)` on the field that reads the same constant or `Default` the check
//! applies. The words of a key that takes one of a few come from [`crate::modes`], the tables
//! the check reads them through, and the first of them is the default.

use crate::HekiConfig;
use crate::SCHEMA_SITE;
use crate::defaults::NOT_DEFAULTED;
use crate::defaults::SUFFIX;
use schemars::generate::SchemaSettings;
use schemars::transform::RecursiveTransform;
use schemars::{Schema, json_schema};
use serde_json::Value;

/// The schema of `heki.toml` and of `[tool.heki]`, draft 2020-12, with the `$id` of the
/// published file `name` and the `title` given. Every table is inlined, so
/// `properties."write-owners-defaults".properties.unresolved.default` is the key's default.
pub fn config_schema(name: &str, title: &str) -> Value {
    let mut settings = SchemaSettings::draft2020_12().for_deserialize();
    settings.inline_subschemas = true;
    let generator = settings
        .with_transform(RecursiveTransform(|schema: &mut Schema| {
            drop_table_default(schema);
            drop_null_default(schema);
            drop_null_type(schema);
            default_to_first_word(schema);
        }))
        .into_generator();
    let mut schema = generator.into_root_schema_for::<HekiConfig>();
    schema.insert("$id".to_owned(), format!("{SCHEMA_SITE}{name}.json").into());
    schema.insert("title".to_owned(), title.into());
    let mut value = schema.to_value();
    describe_defaults_tables(&mut value);
    drop_call_target_key(&mut value);
    drop_items_default(&mut value);
    value
}

/// A table's default is the default of each of its keys.
fn drop_table_default(schema: &mut Schema) {
    if schema.get("properties").is_some() {
        schema.remove("default");
    }
}

/// A key left out has no value to default to, which the schema says by no `default`.
fn drop_null_default(schema: &mut Schema) {
    if schema.get("default").is_some_and(Value::is_null) {
        schema.remove("default");
    }
}

/// TOML has no null: an optional key is its type, or absent.
fn drop_null_type(schema: &mut Schema) {
    if let Some(Value::Array(types)) = schema.get_mut("type") {
        types.retain(|t| t != "null");
        if let [only] = types.as_slice() {
            let only = only.clone();
            schema.insert("type".to_owned(), only);
        }
    }
    if let Some(Value::Array(words)) = schema.get_mut("enum") {
        words.retain(|w| !w.is_null());
    }
    if let Some(Value::Array(branches)) = schema.get_mut("anyOf") {
        branches.retain(|branch| branch != &json_schema!({"type": "null"}).to_value());
        if let [only] = branches.as_slice() {
            let only = only.clone();
            schema.remove("anyOf");
            for (key, value) in only.as_object().into_iter().flatten() {
                schema.insert(key.clone(), value.clone());
            }
        }
    }
}

/// A key that takes one of a few words defaults to the first of its table.
fn default_to_first_word(schema: &mut Schema) {
    if schema.get("default").is_none()
        && let Some(Value::Array(words)) = schema.get("enum")
        && let Some(first) = words.first().cloned()
    {
        schema.insert("default".to_owned(), first);
    }
}

/// The words the items of a list take do not make a default: the default of the key is its list.
fn drop_items_default(schema: &mut Value) {
    let Some(keywords) = schema.as_object_mut() else {
        return;
    };
    if let Some(items) = keywords.get_mut("items").and_then(Value::as_object_mut) {
        items.remove("default");
    }
    for (keyword, inner) in keywords {
        match (keyword.as_str(), inner) {
            ("properties", Value::Object(properties)) => {
                properties.values_mut().for_each(drop_items_default);
            }
            (_, Value::Array(branches)) => branches.iter_mut().for_each(drop_items_default),
            (_, inner) => drop_items_default(inner),
        }
    }
}

/// A `<contract>-defaults` table does not take the keys that name one contract.
fn describe_defaults_tables(schema: &mut Value) {
    for (name, table) in schema["properties"].as_object_mut().into_iter().flatten() {
        let Some(contract) = name.strip_suffix(SUFFIX) else {
            continue;
        };
        let defaulted = |key: &String, _: &mut Value| !NOT_DEFAULTED.contains(&key.as_str());
        (table["properties"].as_object_mut().into_iter()).for_each(|keys| keys.retain(defaulted));
        let unnamed = NOT_DEFAULTED.map(|key| format!("`{key}`")).join(", ");
        table["description"] = format!(
            "The value of a key that a table of `{contract}` leaves out. {unnamed} identify or \
             locate one contract, so a defaults table does not take them."
        )
        .into();
    }
}

/// An attribute table in the `targets` of `call-owners` names methods, so it does not take
/// `key`, which names an entry an attribute holds (the check refuses it).
fn drop_call_target_key(schema: &mut Value) {
    let branches =
        schema.pointer_mut("/properties/call-owners/items/properties/targets/items/anyOf");
    for branch in branches.and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(keys) = branch.get_mut("properties").and_then(Value::as_object_mut) {
            keys.remove("key");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flags;
    use crate::schema::tables;
    use std::collections::BTreeSet;

    /// The keys that have no default in any table they are in: the check derives the value from
    /// the project or the rest of the configuration, or the key says nothing until it is set.
    /// The top-level `baseline` has none either, unlike the `baseline` of a contract.
    const NO_DEFAULT: &[&str] = &[
        "home",
        "target-version",
        "required-version",
        "exclude",
        "src",
        "baseline",
        "select",
        "message",
        "rationale",
        "owner",
        "test-message",
        "guarded-by",
        "importers",
        "layers",
        "independent",
        "python",
        "reason",
        "effects",
        "async-safe",
        "offloads-blocking-arg",
        "excluded",
        "copy-sanitizer",
        "return-type",
        "sync-lock-or-tx",
        "non-reentrant-lock",
        "one-at-a-time",
        "attribute-type",
        "task-scope",
        "context-token",
        "data-value",
        "data-key",
        "nondeterminism",
        "arg",
        "param",
        "sorted-by",
        "unmatched-contract-entries",
        "unchecked-contracts",
        // An allow table of `lint.inline-suppressions`: without `scopes` or `codes`, every place
        // or code, which no value of the key says. `tools` is required.
        "scopes",
        "codes",
        "tools",
        // A `lambda-parameters` table: all three keys are required.
        "passed-to",
        "parameter",
        "classes",
    ];

    /// The table of the schema at `path`, a dotted path of the configuration.
    fn table_at<'s>(schema: &'s Value, path: &str) -> &'s Value {
        let mut node = schema;
        for part in path.split('.').filter(|part| !part.is_empty()) {
            node = match part {
                "*" => node["additionalProperties"]["anyOf"]
                    .as_array()
                    .and_then(|branches| branches.iter().find(|b| b.get("properties").is_some()))
                    .expect("a group table"),
                key => &node["properties"][key],
            };
            // A key written as a word or as a table (`lint.inline-suppressions`): its table.
            if let Some(table) = (node["anyOf"].as_array().into_iter().flatten())
                .find(|branch| branch.get("properties").is_some())
            {
                node = table;
            }
            if node["type"] == "array" && node.get("items").is_some() {
                node = &node["items"];
            }
        }
        node
    }

    #[test]
    fn every_key_of_every_table_has_an_entry_with_its_default() {
        let schema = config_schema("config-1", "test");
        let mut without_default = BTreeSet::new();
        let with_keys = tables().iter().filter_map(|t| Some((t, t.keys.as_ref()?)));
        for (table, keys) in with_keys {
            let node = table_at(&schema, table.path);
            for key in keys {
                let entry = &node["properties"][key];
                assert!(
                    entry.is_object(),
                    "`{}` has no entry in the schema for `{key}`",
                    table.path
                );
                if entry.get("default").is_some() || entry.get("properties").is_some() {
                    continue;
                }
                let top_level_baseline = table.path.is_empty() && key == "baseline";
                assert!(
                    top_level_baseline || NO_DEFAULT.contains(&key.as_str()),
                    "`{}.{key}` has no default in the schema: give its field one, or list it \
                     in NO_DEFAULT if the key has none",
                    table.path
                );
                without_default.insert(key.as_str());
            }
            assert_eq!(
                node["properties"].as_object().map(|p| p.len()),
                Some(keys.len()),
                "`{}` has keys in the schema that the reader does not list",
                table.path
            );
        }
        let stale: Vec<_> = NO_DEFAULT
            .iter()
            .filter(|key| !without_default.contains(**key))
            .collect();
        assert!(
            stale.is_empty(),
            "NO_DEFAULT lists keys that have one: {stale:?}"
        );
    }

    /// The keys the check reads unset as one of two, with the value it reads and the number of
    /// tables (each contract kind, and its defaults table) and `[lint]` that take them.
    const READ_UNSET: &[(&str, bool, usize)] = &[
        ("subclasses", flags::SUBCLASSES, 2),
        ("relax-async-in-tests", flags::RELAX_ASYNC_IN_TESTS, 1),
        ("relax-slowdown-in-tests", flags::RELAX_SLOWDOWN_IN_TESTS, 1),
    ];

    #[test]
    fn a_key_read_unset_has_the_value_read_as_its_default_in_every_table_that_has_it() {
        let schema = config_schema("config-1", "test");
        for (key, read, count) in READ_UNSET {
            let tables_with_key: Vec<_> = (tables().iter())
                .filter(|t| {
                    t.keys
                        .as_ref()
                        .is_some_and(|k| k.iter().any(|name| name == key))
                })
                .collect();
            assert_eq!(tables_with_key.len(), *count, "{key}");
            for table in tables_with_key {
                assert_eq!(
                    table_at(&schema, table.path)["properties"][key]["default"],
                    Value::Bool(*read),
                    "`{}.{key}`",
                    table.path
                );
            }
        }
    }

    #[test]
    fn no_description_names_a_rust_item() {
        fn walk(path: &str, node: &Value) {
            if let Some(Value::String(text)) = node.get("description") {
                assert!(
                    !text.contains("[`") && !text.contains("None") && !text.contains("Some("),
                    "{path}: {text}"
                );
            }
            for (key, inner) in node.as_object().into_iter().flatten() {
                walk(&format!("{path}.{key}"), inner);
            }
            for inner in node.as_array().into_iter().flatten() {
                walk(path, inner);
            }
        }
        walk("", &config_schema("config-1", "test"));
    }
}
