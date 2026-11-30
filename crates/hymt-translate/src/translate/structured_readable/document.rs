//! Parse and reassemble a reading copy with serializers for the source format.

use anyhow::{anyhow, bail, ensure, Result};
use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_yaml::Value as YamlValue;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use toml_edit::{DocumentMut, Item as TomlItem, TableLike, Value as TomlValue};

/// A parsed document with native typed scalars and localizable strings.
pub(super) struct ReadableDocument(Document);

enum Document {
    Json(JsonValue),
    Yaml(Vec<YamlValue>),
    Toml(DocumentMut),
}

impl ReadableDocument {
    /// Read the complete input before selecting any text for translation.
    pub(super) fn parse(source: &str, extension: &str) -> Result<Self> {
        let document = match extension.to_ascii_lowercase().as_str() {
            "json" => Document::Json(read_json(json_parse(source)?, 0)?),
            "yaml" | "yml" => Document::Yaml(yaml_parse(source)?),
            "toml" => Document::Toml(toml_parse(source)?),
            _ => bail!("readable translation requires a .json, .yaml, .yml, or .toml file"),
        };
        Ok(Self(document))
    }

    /// Exact distinct nonblank string keys and values. Compound YAML keys stay opaque.
    pub(super) fn strings(&self) -> BTreeSet<String> {
        let mut strings = BTreeSet::new();
        let mut add = |text: &str| {
            if !text.trim().is_empty() {
                strings.insert(text.to_owned());
            }
        };
        match &self.0 {
            Document::Json(value) => collect_json(value, &mut add),
            Document::Yaml(documents) => {
                for value in documents {
                    collect_yaml(value, &mut add);
                }
            }
            Document::Toml(value) => collect_toml_table(value.as_table(), &mut add),
        }
        strings
    }

    /// Apply only supplied translations, then publish a same-format document.
    pub(super) fn render(mut self, translated: &BTreeMap<String, String>) -> Result<String> {
        match &mut self.0 {
            Document::Json(value) => {
                rewrite_json(value, translated);
                let output = serde_json::to_string_pretty(value)
                    .map_err(|_| anyhow!("could not serialize translated JSON"))?;
                json_parse::<&RawValue>(&output)?;
                Ok(output + "\n")
            }
            Document::Yaml(documents) => {
                let mut serializer = serde_yaml::Serializer::new(Vec::new());
                for value in documents {
                    rewrite_yaml(value, translated);
                    value
                        .serialize(&mut serializer)
                        .map_err(|_| anyhow!("could not serialize translated YAML"))?;
                }
                let bytes = serializer
                    .into_inner()
                    .map_err(|_| anyhow!("could not finish translated YAML"))?;
                let output = String::from_utf8(bytes)?;
                yaml_parse(&output)?;
                Ok(output)
            }
            Document::Toml(value) => {
                rewrite_toml_table(value.as_table_mut(), translated)?;
                let output = value.to_string();
                toml_parse(&output)?;
                Ok(output)
            }
        }
    }
}

fn json_parse<'source, T: Deserialize<'source>>(source: &'source str) -> Result<T> {
    serde_json::from_str(source).map_err(|error| {
        anyhow!(
            "invalid JSON at line {}, column {}",
            error.line(),
            error.column()
        )
    })
}

fn yaml_parse(source: &str) -> Result<Vec<YamlValue>> {
    super::yaml_input::validate_yaml_scalars(source)?;
    serde_yaml::Deserializer::from_str(source)
        .map(|value| {
            YamlValue::deserialize(value).map_err(|error| match error.location() {
                Some(location) => anyhow!(
                    "invalid YAML at line {}, column {}",
                    location.line(),
                    location.column()
                ),
                None => anyhow!("invalid YAML"),
            })
        })
        .collect()
}

fn toml_parse(source: &str) -> Result<DocumentMut> {
    source
        .parse::<DocumentMut>()
        .map_err(|error| match error.span() {
            Some(span) => anyhow!("invalid TOML at byte {}", span.start),
            None => anyhow!("invalid TOML"),
        })
}

#[derive(Serialize)]
#[serde(untagged)]
enum JsonValue {
    Text(String),
    Sequence(Vec<JsonValue>),
    Map(JsonMap),
    Scalar(Box<RawValue>),
}

struct JsonMap(Vec<(String, JsonValue)>);

impl Serialize for JsonMap {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

struct JsonMembers<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for JsonMembers<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct MembersVisitor;

        impl<'de> Visitor<'de> for MembersVisitor {
            type Value = JsonMembers<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object with unique keys")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut mapping: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                let mut seen = BTreeSet::new();
                while let Some((key, value)) = mapping.next_entry::<String, &RawValue>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom("duplicate JSON object key"));
                    }
                    entries.push((key, value));
                }
                Ok(JsonMembers(entries))
            }
        }

        deserializer.deserialize_map(MembersVisitor)
    }
}

fn read_json(raw: &RawValue, depth: usize) -> Result<JsonValue> {
    ensure!(depth < 128, "JSON nesting exceeds the translation limit");
    let source = raw.get();
    match source.as_bytes().first() {
        Some(b'"') => Ok(JsonValue::Text(json_parse(source)?)),
        Some(b'[') => {
            let items: Vec<&RawValue> = json_parse(source)?;
            let values = items
                .into_iter()
                .map(|value| read_json(value, depth + 1))
                .collect::<Result<_>>()?;
            Ok(JsonValue::Sequence(values))
        }
        Some(b'{') => {
            let JsonMembers(members) = json_parse(source)?;
            let entries = members
                .into_iter()
                .map(|(key, value)| Ok((key, read_json(value, depth + 1)?)))
                .collect::<Result<_>>()?;
            Ok(JsonValue::Map(JsonMap(entries)))
        }
        // Raw scalar tokens preserve exact numbers without floating-point coercion.
        _ => Ok(JsonValue::Scalar(raw.to_owned())),
    }
}

fn collect_json(value: &JsonValue, add: &mut impl FnMut(&str)) {
    match value {
        JsonValue::Text(text) => add(text),
        JsonValue::Sequence(values) => {
            for value in values {
                collect_json(value, add);
            }
        }
        JsonValue::Map(JsonMap(mapping)) => {
            for (key, value) in mapping {
                add(key);
                collect_json(value, add);
            }
        }
        JsonValue::Scalar(_) => {}
    }
}

fn collect_yaml(value: &YamlValue, add: &mut impl FnMut(&str)) {
    match value {
        YamlValue::String(text) => add(text),
        YamlValue::Sequence(values) => {
            for value in values {
                collect_yaml(value, add);
            }
        }
        YamlValue::Mapping(mapping) => {
            for (key, value) in mapping {
                if let YamlValue::String(key) = key {
                    add(key);
                }
                collect_yaml(value, add);
            }
        }
        YamlValue::Tagged(value) => collect_yaml(&value.value, add),
        _ => {}
    }
}

fn collect_toml_item(item: &TomlItem, add: &mut impl FnMut(&str)) {
    match item {
        TomlItem::Table(table) => collect_toml_table(table, add),
        TomlItem::ArrayOfTables(tables) => {
            for table in tables.iter() {
                collect_toml_table(table, add);
            }
        }
        TomlItem::Value(value) => collect_toml_value(value, add),
        TomlItem::None => {}
    }
}

fn collect_toml_table(table: &dyn TableLike, add: &mut impl FnMut(&str)) {
    for (key, item) in table.iter() {
        add(key);
        collect_toml_item(item, add);
    }
}

fn collect_toml_value(value: &TomlValue, add: &mut impl FnMut(&str)) {
    match value {
        TomlValue::String(text) => add(text.value()),
        TomlValue::Array(values) => {
            for value in values.iter() {
                collect_toml_value(value, add);
            }
        }
        TomlValue::InlineTable(table) => collect_toml_table(table, add),
        _ => {}
    }
}

type Translations = BTreeMap<String, String>;

fn replace_text(text: &mut String, translated: &Translations) {
    if let Some(replacement) = translated.get(text).filter(|_| !text.trim().is_empty()) {
        text.clone_from(replacement);
    }
}

struct MapKeys {
    original: BTreeSet<String>,
    used: BTreeSet<String>,
}

impl MapKeys {
    fn new<K: AsRef<str>>(keys: impl Iterator<Item = K>) -> Self {
        Self {
            original: keys.map(|key| key.as_ref().to_owned()).collect(),
            used: BTreeSet::new(),
        }
    }

    fn admit(&mut self, candidate: &str) -> bool {
        !self.original.contains(candidate) && self.used.insert(candidate.to_owned())
    }

    fn replace(&mut self, key: String, translated: &Translations) -> String {
        let Some(candidate) = translated.get(&key).filter(|_| !key.trim().is_empty()) else {
            return key;
        };
        if candidate == &key || candidate.trim().is_empty() {
            return key;
        }
        // Reserve every source key so fallback is always available to each sibling.
        if self.admit(candidate) {
            return candidate.clone();
        }
        let disambiguated = format!("{candidate} ({key})");
        if self.admit(&disambiguated) {
            disambiguated
        } else {
            key
        }
    }
}

fn rewrite_json(value: &mut JsonValue, translated: &Translations) {
    match value {
        JsonValue::Text(text) => replace_text(text, translated),
        JsonValue::Sequence(values) => {
            for value in values {
                rewrite_json(value, translated);
            }
        }
        JsonValue::Map(JsonMap(mapping)) => {
            let mut names = MapKeys::new(mapping.iter().map(|(key, _)| key));
            for (key, value) in mapping {
                *key = names.replace(std::mem::take(key), translated);
                rewrite_json(value, translated);
            }
        }
        JsonValue::Scalar(_) => {}
    }
}

fn rewrite_yaml(value: &mut YamlValue, translated: &Translations) {
    match value {
        YamlValue::String(text) => replace_text(text, translated),
        YamlValue::Sequence(values) => {
            for value in values {
                rewrite_yaml(value, translated);
            }
        }
        YamlValue::Mapping(mapping) => {
            let mut names = MapKeys::new(mapping.keys().filter_map(|key| match key {
                YamlValue::String(key) => Some(key),
                _ => None,
            }));
            for (key, mut value) in std::mem::take(mapping) {
                let key = match key {
                    YamlValue::String(text) => YamlValue::String(names.replace(text, translated)),
                    _ => key,
                };
                rewrite_yaml(&mut value, translated);
                mapping.insert(key, value);
            }
        }
        YamlValue::Tagged(value) => rewrite_yaml(&mut value.value, translated),
        _ => {}
    }
}

fn rewrite_toml_item(item: &mut TomlItem, translated: &Translations) -> Result<()> {
    match item {
        TomlItem::Table(table) => rewrite_toml_table(table, translated)?,
        TomlItem::ArrayOfTables(tables) => {
            for table in tables.iter_mut() {
                rewrite_toml_table(table, translated)?;
            }
        }
        TomlItem::Value(value) => rewrite_toml_value(value, translated)?,
        TomlItem::None => {}
    }
    Ok(())
}

fn rewrite_toml_table(table: &mut dyn TableLike, translated: &Translations) -> Result<()> {
    let keys = table
        .iter()
        .map(|(name, _)| {
            table
                .key(name)
                .cloned()
                .ok_or_else(|| anyhow!("could not read parsed TOML key"))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut names = MapKeys::new(keys.iter().map(toml_edit::Key::get));
    // Take entries from the tail so removing a key does not shift its siblings.
    let mut entries = Vec::with_capacity(keys.len());
    for original in keys.into_iter().rev() {
        let item = table
            .remove(original.get())
            .ok_or_else(|| anyhow!("could not read parsed TOML entry"))?;
        entries.push((original, item));
    }
    for (original, mut item) in entries.into_iter().rev() {
        let name = names.replace(original.get().to_owned(), translated);
        rewrite_toml_item(&mut item, translated)?;
        ensure!(
            table.insert(&name, item).is_none(),
            "translated TOML keys collided"
        );
        let mut key = table
            .key_mut(&name)
            .ok_or_else(|| anyhow!("could not write translated TOML key"))?;
        *key.leaf_decor_mut() = original.leaf_decor().clone();
        *key.dotted_decor_mut() = original.dotted_decor().clone();
    }
    Ok(())
}

fn rewrite_toml_value(value: &mut TomlValue, translated: &Translations) -> Result<()> {
    match value {
        TomlValue::String(text) => {
            let original = text.value();
            if let Some(replacement) = translated
                .get(original)
                .filter(|replacement| !original.trim().is_empty() && *replacement != original)
            {
                let mut replacement = TomlValue::from(replacement.as_str());
                *replacement.decor_mut() = value.decor().clone();
                *value = replacement;
            }
        }
        TomlValue::Array(values) => {
            for value in values.iter_mut() {
                rewrite_toml_value(value, translated)?;
            }
        }
        TomlValue::InlineTable(table) => rewrite_toml_table(table, translated)?,
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translations(pairs: &[(&str, &str)]) -> Translations {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn readable_json_retains_number_literals_order_and_unique_keys() {
        let source = r#"{"last": 18446744073709551617, "first": ["Welcome", "", null, false]}"#;
        let document = ReadableDocument::parse(source, "JSON").unwrap();
        assert_eq!(
            document.strings(),
            BTreeSet::from(["Welcome".into(), "first".into(), "last".into()])
        );
        let output = document
            .render(&translations(&[
                ("last", "计数"),
                ("Welcome", "欢迎"),
                ("", "unused"),
            ]))
            .unwrap();
        assert!(output.contains("\"计数\": 18446744073709551617"));
        assert!(output.contains("\"欢迎\",\n    \"\",\n    null,\n    false"));
        assert!(output.find("计数").unwrap() < output.find("first").unwrap());
        let duplicate = r#"{"inner": {"\u006b": 1, "k": 2}}"#;
        assert!(ReadableDocument::parse(duplicate, "json").is_err());
        assert!(ReadableDocument::parse("{name: value}", "json").is_err());
    }

    #[test]
    fn readable_yaml_preserves_document_boundaries_tags_and_nonstring_keys() {
        let source =
            "---\nname: Hello\n42: true\nspecial: !message Welcome\n---\n- false\n- null\n";
        let document = ReadableDocument::parse(source, "yml").unwrap();
        assert_eq!(
            document.strings(),
            BTreeSet::from([
                "Hello".into(),
                "Welcome".into(),
                "name".into(),
                "special".into()
            ])
        );
        let output = document
            .render(&translations(&[
                ("name", "名字"),
                ("Hello", "您好"),
                ("Welcome", "欢迎"),
            ]))
            .unwrap();
        let parsed = yaml_parse(&output).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["名字"].as_str(), Some("您好"));
        assert_eq!(parsed[0][YamlValue::from(42)].as_bool(), Some(true));
        assert!(
            matches!(&parsed[0]["special"], YamlValue::Tagged(item) if item.tag == "message" && item.value.as_str() == Some("欢迎"))
        );
        assert_eq!(
            parsed[1],
            YamlValue::Sequence(vec![YamlValue::Bool(false), YamlValue::Null])
        );
    }

    #[test]
    fn readable_toml_handles_translated_key_collisions_without_losing_types() {
        let source = concat!(
            "first = 'Hello'\nsecond = 'World'\nTitle = 3\n",
            "'Title (started)' = false\nstarted = 1979-05-27T07:32:00Z\n"
        );
        let document = ReadableDocument::parse(source, "toml").unwrap();
        let output = document
            .render(&translations(&[
                ("first", "Nom"),
                ("second", "Nom"),
                ("started", "Title"),
                ("Hello", "Bonjour"),
            ]))
            .unwrap();
        let parsed = toml_parse(&output).unwrap();
        assert_eq!(parsed["Title"].as_integer(), Some(3));
        assert_eq!(parsed["Nom"].as_str(), Some("Bonjour"));
        assert_eq!(parsed["Nom (second)"].as_str(), Some("World"));
        assert_eq!(parsed["Title (started)"].as_bool(), Some(false));
        assert_eq!(
            parsed["started"].as_datetime(),
            toml_parse(source).unwrap()["started"].as_datetime()
        );
    }

    #[test]
    fn readable_toml_retains_native_dates_inline_maps_and_array_tables() {
        let source = concat!(
            "local_day = 1980-02-03\n",
            "inline = { '$__toml_private_datetime' = 'Welcome' } # Reading note\n",
            "[[entries]]\n",
            "details.labels = ['One', { label = 'Name' }]\n"
        );
        let document = ReadableDocument::parse(source, "toml").unwrap();
        let strings = document.strings();
        assert!(strings.contains("$__toml_private_datetime"));
        assert!(!strings.contains("1980-02-03"));
        let output = document
            .render(&translations(&[
                ("Welcome", "Bienvenue"),
                ("entries", "Les entrées"),
                ("label", "libellé"),
                ("Name", "Nom"),
            ]))
            .unwrap();
        let parsed = toml_parse(&output).unwrap();
        assert_eq!(
            parsed["inline"]["$__toml_private_datetime"].as_str(),
            Some("Bienvenue")
        );
        assert_eq!(
            parsed["local_day"].as_datetime(),
            toml_parse(source).unwrap()["local_day"].as_datetime()
        );
        let entries = parsed["Les entrées"].as_array_of_tables().unwrap();
        assert_eq!(entries.len(), 1);
        let labels = entries.get(0).unwrap()["details"]["labels"]
            .as_array()
            .unwrap();
        assert_eq!(labels.get(0).and_then(TomlValue::as_str), Some("One"));
        assert_eq!(
            labels
                .get(1)
                .and_then(TomlValue::as_inline_table)
                .and_then(|table| table.get("libellé"))
                .and_then(TomlValue::as_str),
            Some("Nom")
        );
        assert!(output.contains("# Reading note"));
    }
}
