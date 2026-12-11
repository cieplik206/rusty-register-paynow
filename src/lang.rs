//! The plugin's own strings in Polish and English, in the storefront's current locale.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::Value;

static CATALOGS: LazyLock<HashMap<&'static str, HashMap<String, String>>> = LazyLock::new(|| {
    [
        ("en", include_str!("../resources/lang/en.json")),
        ("pl", include_str!("../resources/lang/pl.json")),
    ]
    .into_iter()
    .map(|(locale, json)| {
        (
            locale,
            flatten(&serde_json::from_str(json).expect("the plugin's translations parse")),
        )
    })
    .collect()
});

/// The storefront's locale, when the plugin speaks it, else English.
pub fn locale() -> String {
    let locale = rusty_register::support::translator::locale();

    if CATALOGS.contains_key(locale.as_str()) {
        locale
    } else {
        "en".to_owned()
    }
}

/// The string under `key`, or the key itself when neither locale has it.
pub fn get(key: &str) -> String {
    get_with(key, &[])
}

/// The string under `key` with its `:placeholders` replaced.
pub fn get_with(key: &str, replace: &[(&str, &str)]) -> String {
    let line = CATALOGS
        .get(locale().as_str())
        .and_then(|catalog| catalog.get(key))
        .or_else(|| CATALOGS["en"].get(key))
        .cloned()
        .unwrap_or_else(|| key.to_owned());

    rusty_register::support::translator::make_replacements(&line, replace)
}

/// Every string of the current locale, for the views.
pub fn all() -> Value {
    let mut strings = CATALOGS["en"].clone();

    if let Some(catalog) = CATALOGS.get(locale().as_str()) {
        strings.extend(catalog.clone());
    }

    serde_json::to_value(strings).unwrap_or_default()
}

fn flatten(value: &Value) -> HashMap<String, String> {
    let mut strings = HashMap::new();
    walk(value, "", &mut strings);
    strings
}

fn walk(value: &Value, prefix: &str, strings: &mut HashMap<String, String>) {
    match value {
        Value::Object(entries) => {
            for (key, value) in entries {
                let key = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                walk(value, &key, strings);
            }
        }
        Value::String(line) => {
            strings.insert(prefix.to_owned(), line.clone());
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_locales_have_the_same_strings() {
        let mut english: Vec<_> = CATALOGS["en"].keys().collect();
        let mut polish: Vec<_> = CATALOGS["pl"].keys().collect();
        english.sort();
        polish.sort();

        assert_eq!(english, polish);
    }
}
