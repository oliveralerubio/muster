//! Ownership records: which keys of a native file Muster manages.
//!
//! Owned keys are derived from the adapter's own output (render against an
//! empty file), so no adapter-specific knowledge lives here: a top-level object
//! owns its children (`mcpServers.github`, `hooks.PreToolUse`), anything else
//! owns itself (`model`). Markdown files own their managed block. Pruning a key
//! that is no longer desired leaves every other byte of user content alone.

use serde_json::Value;

use crate::adapters::{strip_markdown_block, yaml, FileFormat};
use yaml_rust2::Yaml;

const BLOCK: &str = "block";
/// Owned key of a whole-file (managed dotfile) record.
const FILE: &str = "file";

/// Keys an adapter wrote into `rendered` (its output for an empty file).
pub fn owned_keys(format: FileFormat, rendered: &str) -> Vec<Vec<String>> {
    match format {
        FileFormat::Markdown => vec![vec![BLOCK.to_string()]],
        FileFormat::Text => vec![vec![FILE.to_string()]],
        FileFormat::Json => match serde_json::from_str::<Value>(rendered) {
            Ok(Value::Object(map)) => map
                .iter()
                .flat_map(|(k, v)| {
                    if k == "provider" {
                        let mut keys = Vec::new();
                        json_leaf_keys(v, vec![k.clone()], &mut keys);
                        keys
                    } else {
                        match v {
                            Value::Object(children) => children
                                .keys()
                                .map(|c| vec![k.clone(), c.clone()])
                                .collect::<Vec<_>>(),
                            _ => vec![vec![k.clone()]],
                        }
                    }
                })
                .collect(),
            _ => Vec::new(),
        },
        FileFormat::Yaml => match yaml::mapping(rendered, "YAML") {
            Ok(map) => map
                .iter()
                .flat_map(|(k, v)| {
                    let Some(k) = k.as_str() else {
                        return Vec::new();
                    };
                    match v {
                        Yaml::Hash(children) => children
                            .keys()
                            .filter_map(|c| c.as_str().map(|c| vec![k.into(), c.into()]))
                            .collect(),
                        _ => vec![vec![k.into()]],
                    }
                })
                .collect(),
            Err(_) => Vec::new(),
        },
        FileFormat::Toml => match rendered.parse::<toml_edit::DocumentMut>() {
            Ok(doc) => doc
                .iter()
                .flat_map(|(k, item)| {
                    if k == "model_providers" {
                        let mut keys = Vec::new();
                        toml_leaf_keys(item, vec![k.to_string()], &mut keys);
                        keys
                    } else {
                        match item.as_table_like() {
                            Some(t) => t
                                .iter()
                                .map(|(c, _)| vec![k.to_string(), c.to_string()])
                                .collect::<Vec<_>>(),
                            None => vec![vec![k.to_string()]],
                        }
                    }
                })
                .collect(),
            Err(_) => Vec::new(),
        },
    }
}

/// Whether [`prune`] can read `text`.
pub fn parses(format: FileFormat, text: &str) -> bool {
    match format {
        FileFormat::Markdown | FileFormat::Text => true,
        FileFormat::Json => matches!(serde_json::from_str::<Value>(text), Ok(Value::Object(_))),
        FileFormat::Yaml => yaml::mapping(text, "YAML").is_ok(),
        FileFormat::Toml => text.parse::<toml_edit::DocumentMut>().is_ok(),
    }
}

/// `text` without `keys` (empty parents removed too). Unparsable text is
/// returned unchanged: the adapter's render reports it and leaves it alone.
pub fn prune(format: FileFormat, text: &str, keys: &[Vec<String>]) -> String {
    if keys.is_empty() {
        return text.to_string();
    }
    match format {
        FileFormat::Markdown => strip_markdown_block(text),
        FileFormat::Text => String::new(),
        FileFormat::Json => {
            let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(text) else {
                return text.to_string();
            };
            let mut changed = false;
            for key in keys {
                changed |= remove_json(&mut map, key);
            }
            if !changed {
                return text.to_string();
            }
            let mut out = serde_json::to_string_pretty(&Value::Object(map)).expect("JSON");
            out.push('\n');
            out
        }
        FileFormat::Yaml => {
            let Ok(mut map) = yaml::mapping(text, "YAML") else {
                return text.to_string();
            };
            let mut changed = false;
            for key in keys {
                match key.as_slice() {
                    [k] => {
                        changed |= map.remove(&yaml::key(k)).is_some();
                    }
                    [k, child] => {
                        if let Some(Yaml::Hash(children)) = map.get_mut(&yaml::key(k)) {
                            changed |= children.remove(&yaml::key(child)).is_some();
                            if children.is_empty() {
                                map.remove(&yaml::key(k));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if changed {
                yaml::merge(text, map)
            } else {
                text.to_string()
            }
        }
        FileFormat::Toml => {
            let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else {
                return text.to_string();
            };
            for key in keys {
                remove_toml(doc.as_table_mut(), key);
            }
            doc.to_string()
        }
    }
}

// Provider entries own only the leaves they emit, not the whole endpoint.
fn json_leaf_keys(value: &Value, prefix: Vec<String>, out: &mut Vec<Vec<String>>) {
    if let Value::Object(children) = value {
        for (key, value) in children {
            let mut path = prefix.clone();
            path.push(key.clone());
            json_leaf_keys(value, path, out);
        }
    } else {
        out.push(prefix);
    }
}

fn toml_leaf_keys(item: &toml_edit::Item, prefix: Vec<String>, out: &mut Vec<Vec<String>>) {
    if let Some(table) = item.as_table_like() {
        for (key, value) in table.iter() {
            let mut path = prefix.clone();
            path.push(key.to_string());
            toml_leaf_keys(value, path, out);
        }
    } else {
        out.push(prefix);
    }
}

fn remove_toml(table: &mut dyn toml_edit::TableLike, key: &[String]) {
    let Some((head, tail)) = key.split_first() else {
        return;
    };
    if tail.is_empty() {
        table.remove(head);
    } else if let Some(children) = table.get_mut(head).and_then(|i| i.as_table_like_mut()) {
        remove_toml(children, tail);
        if children.is_empty() {
            table.remove(head);
        }
    }
}

fn remove_json(map: &mut serde_json::Map<String, Value>, key: &[String]) -> bool {
    let Some((head, tail)) = key.split_first() else {
        return false;
    };
    if tail.is_empty() {
        return map.remove(head).is_some();
    }
    let Some(Value::Object(children)) = map.get_mut(head) else {
        return false;
    };
    let removed = remove_json(children, tail);
    if children.is_empty() {
        map.remove(head);
    }
    removed
}

/// The values at `keys`, in order (`[]` where there is none). `None` for text
/// that cannot be parsed and for other formats.
pub fn values(format: FileFormat, text: &str, keys: &[Vec<String>]) -> Option<Value> {
    let root = match format {
        FileFormat::Json => serde_json::from_str::<Value>(text).ok()?,
        FileFormat::Toml => serde_json::to_value(text.parse::<toml::Table>().ok()?).ok()?,
        FileFormat::Yaml | FileFormat::Markdown | FileFormat::Text => return None,
    };
    let at = |key: &Vec<String>| key.iter().try_fold(&root, |value, name| value.get(name));
    let found = |key| Value::Array(at(key).cloned().into_iter().collect());
    Some(Value::Array(keys.iter().map(found).collect()))
}

/// `to` with the entries at `keys` exactly as `from` has them. `None` when a
/// text cannot be parsed or an entry has no place in `to`.
pub fn graft(format: FileFormat, from: &str, to: &str, keys: &[Vec<String>]) -> Option<String> {
    match format {
        FileFormat::Json => {
            let from: Value = serde_json::from_str(from).ok()?;
            let mut to: Value = serde_json::from_str(to).ok()?;
            for key in keys {
                let (name, parents) = key.split_last()?;
                let value = key.iter().try_fold(&from, |value, name| value.get(name));
                let mut table = to.as_object_mut()?;
                for parent in parents {
                    table = table
                        .entry(parent.clone())
                        .or_insert_with(|| Value::Object(Default::default()))
                        .as_object_mut()?;
                }
                match value {
                    Some(value) => table.insert(name.clone(), value.clone()),
                    None => table.shift_remove(name),
                };
            }
            let mut out = serde_json::to_string_pretty(&to).expect("JSON");
            out.push('\n');
            Some(out)
        }
        FileFormat::Toml => {
            let from: toml_edit::DocumentMut = from.parse().ok()?;
            let mut to: toml_edit::DocumentMut = to.parse().ok()?;
            for key in keys {
                let (name, parents) = key.split_last()?;
                let mut value = from.get(&key[0]);
                for part in &key[1..] {
                    value = value.and_then(|v| v.as_table_like()?.get(part));
                }
                let mut table: &mut dyn toml_edit::TableLike = to.as_table_mut();
                for parent in parents {
                    if !table.contains_key(parent) {
                        let mut new = toml_edit::Table::new();
                        new.set_implicit(true);
                        table.insert(parent, toml_edit::Item::Table(new));
                    }
                    table = table.get_mut(parent)?.as_table_like_mut()?;
                }
                match (value, table.get_mut(name)) {
                    // In place: inserting would drop the comments above the key.
                    (Some(value), Some(place)) => *place = value.clone(),
                    (Some(value), None) => {
                        table.insert(name, value.clone());
                    }
                    (None, _) => {
                        table.remove(name);
                    }
                }
            }
            Some(to.to_string()).filter(|text| parses(format, text))
        }
        FileFormat::Yaml | FileFormat::Markdown | FileFormat::Text => None,
    }
}

/// True when nothing but empty structure is left (a file Muster created and
/// no longer manages can then be deleted).
pub fn is_empty(format: FileFormat, text: &str) -> bool {
    match format {
        FileFormat::Markdown => text.trim().is_empty(),
        FileFormat::Text => text.is_empty(),
        FileFormat::Json => match serde_json::from_str::<Value>(text) {
            Ok(v) => json_empty(&v),
            Err(_) => text.trim().is_empty(),
        },
        FileFormat::Yaml => match yaml::mapping(text, "YAML") {
            Ok(map) => yaml_empty(&Yaml::Hash(map)),
            Err(_) => text.trim().is_empty(),
        },
        FileFormat::Toml => match text.parse::<toml_edit::DocumentMut>() {
            Ok(doc) => doc
                .iter()
                .all(|(_, item)| item.as_table_like().is_some_and(|t| t.is_empty())),
            Err(_) => text.trim().is_empty(),
        },
    }
}

fn yaml_empty(v: &Yaml) -> bool {
    match v {
        Yaml::Hash(map) => map.values().all(yaml_empty),
        _ => false,
    }
}

fn json_empty(v: &Value) -> bool {
    match v {
        Value::Object(map) => map.values().all(json_empty),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(list: &[&[&str]]) -> Vec<Vec<String>> {
        list.iter()
            .map(|k| k.iter().map(|s| s.to_string()).collect())
            .collect()
    }

    #[test]
    fn json_objects_own_their_children_and_scalars_themselves() {
        let rendered = r#"{"model": "m", "mcpServers": {"github": {}}, "hooks": {}}"#;
        assert_eq!(
            owned_keys(FileFormat::Json, rendered),
            keys(&[&["model"], &["mcpServers", "github"]])
        );
    }

    #[test]
    fn pruning_json_keeps_user_keys() {
        let text = r#"{"mcpServers": {"old": {}, "mine": {}}, "user": 1}"#;
        let pruned = prune(FileFormat::Json, text, &keys(&[&["mcpServers", "old"]]));
        assert!(
            !pruned.contains("\"old\"") && pruned.contains("\"mine\""),
            "{pruned}"
        );
        assert!(pruned.contains("\"user\""));
        let all = prune(FileFormat::Json, &pruned, &keys(&[&["mcpServers", "mine"]]));
        assert!(!all.contains("mcpServers"), "empty parent removed: {all}");
    }

    #[test]
    fn pruning_toml_keeps_comments_and_user_tables() {
        let text =
            "model = \"x\"\n\n[mcp_servers.old]\ncommand = \"a\"\n\n# user config\n[user]\nk = 1\n";
        let pruned = prune(
            FileFormat::Toml,
            text,
            &keys(&[&["model"], &["mcp_servers", "old"]]),
        );
        assert_eq!(pruned.trim_start(), "# user config\n[user]\nk = 1\n");
    }

    #[test]
    fn emptiness_ignores_empty_structure() {
        assert!(is_empty(FileFormat::Json, "{\"mcpServers\": {}}\n"));
        assert!(!is_empty(FileFormat::Json, "{\"user\": 1}"));
        assert!(is_empty(FileFormat::Toml, "[mcp_servers]\n"));
        assert!(is_empty(FileFormat::Markdown, "\n"));
    }
}
