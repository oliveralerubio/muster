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
            let mut changed = false;
            for key in keys {
                changed |= remove_toml(doc.as_table_mut(), key);
            }
            if changed {
                doc.to_string()
            } else {
                text.to_string()
            }
        }
    }
}

/// Whether two texts hold the same settings. Layout, key order, comments and
/// the final newline belong to whoever wrote the file.
pub fn same_config(format: FileFormat, a: &str, b: &str) -> bool {
    a == b
        || match format {
            FileFormat::Markdown | FileFormat::Text => false,
            FileFormat::Json => matches!(
                (serde_json::from_str::<Value>(a), serde_json::from_str::<Value>(b)),
                (Ok(a), Ok(b)) if a == b
            ),
            FileFormat::Yaml => matches!(
                (yaml::mapping(a, "YAML"), yaml::mapping(b, "YAML")),
                (Ok(a), Ok(b)) if yaml::same_mapping(&a, &b)
            ),
            FileFormat::Toml => matches!(
                (a.parse::<toml::Table>(), b.parse::<toml::Table>()),
                (Ok(a), Ok(b)) if a == b
            ),
        }
}

/// The change from `before` to `after` made in `now`, a later version of the
/// same file: `stale` keys go, and every key in `owned` is as `after` has it.
/// The rest of `now` stays. `None` when that does not describe the whole
/// change, or it has no place in `now`, or `now` differs in a table that a plan
/// may replace whole: only MCP servers are surely written one by one.
pub fn rebase(
    format: FileFormat,
    before: &str,
    after: Option<&str>,
    now: &str,
    stale: &[Vec<String>],
    owned: &[Vec<String>],
) -> Option<String> {
    let change = |text: &str| {
        let text = prune(format, text, stale);
        match after.filter(|_| !owned.is_empty()) {
            Some(after) => graft(format, after, &text, owned),
            None => Some(text),
        }
    };
    let changed = change(before)?;
    let same = match after {
        Some(after) => settings(format, &changed, stale)? == settings(format, after, stale)?,
        None => is_empty(format, &changed),
    };
    if !same {
        return None;
    }
    let (was, is) = (parse(format, before)?, parse(format, now)?);
    let wanted = after.map_or(Some(Value::Null), |text| parse(format, text))?;
    let empty = wanted.as_object().into_iter().flatten();
    let empty = empty.filter(|(_, value)| value.as_object().is_some_and(|t| t.is_empty()));
    let inside = owned.iter().filter(|key| key.len() > 1).map(|key| &key[0]);
    let mut tables = inside.chain(empty.map(|(name, _)| name));
    if tables.any(|t| !ONE_BY_ONE.contains(&t.as_str()) && was.get(t) != is.get(t)) {
        return None;
    }
    change(now)
}

/// Tables whose entries Muster writes one by one.
const ONE_BY_ONE: [&str; 3] = ["mcpServers", "mcp", "mcp_servers"];

/// What `text` says, without an empty table of MCP servers that a `stale` one
/// was in: after the last one is removed it may stay or go. Any other empty
/// table is a setting, whatever its name: agents name that table differently.
fn settings(format: FileFormat, text: &str, stale: &[Vec<String>]) -> Option<Value> {
    let mut value = parse(format, text)?;
    value.as_object_mut()?.retain(|name, value| {
        let emptied = ONE_BY_ONE.contains(&name.as_str())
            && stale.iter().any(|key| key.len() > 1 && key[0] == *name);
        !emptied || value.as_object().is_none_or(|table| !table.is_empty())
    });
    Some(value)
}

fn parse(format: FileFormat, text: &str) -> Option<Value> {
    match format {
        FileFormat::Json => serde_json::from_str(text).ok(),
        FileFormat::Toml => serde_json::to_value(text.parse::<toml::Table>().ok()?).ok(),
        FileFormat::Yaml | FileFormat::Markdown | FileFormat::Text => None,
    }
}

fn at<'v>(root: &'v Value, key: &[String]) -> Option<&'v Value> {
    key.iter().try_fold(root, |value, name| value.get(name))
}

/// `to` with the entries at `keys` exactly as `from` has them. `None` when a
/// text cannot be parsed, or an entry is missing in `from` or has no place in
/// `to`.
fn graft(format: FileFormat, from: &str, to: &str, keys: &[Vec<String>]) -> Option<String> {
    match format {
        FileFormat::Json => {
            let from: Value = serde_json::from_str(from).ok()?;
            let mut to: Value = serde_json::from_str(to).ok()?;
            for key in keys {
                let (name, parents) = key.split_last()?;
                let value = at(&from, key)?;
                let mut table = to.as_object_mut()?;
                for parent in parents {
                    table = table
                        .entry(parent.clone())
                        .or_insert_with(|| Value::Object(Default::default()))
                        .as_object_mut()?;
                }
                table.insert(name.clone(), value.clone());
            }
            let mut out = serde_json::to_string_pretty(&to).expect("JSON");
            out.push('\n');
            Some(out)
        }
        FileFormat::Toml => {
            let (wanted, held) = (parse(format, from)?, parse(format, to)?);
            let from: toml_edit::DocumentMut = from.parse().ok()?;
            let mut to: toml_edit::DocumentMut = to.parse().ok()?;
            for key in keys {
                // Already right: leave its layout and comments alone.
                if at(&held, key).is_some_and(|value| Some(value) == at(&wanted, key)) {
                    continue;
                }
                let (name, parents) = key.split_last()?;
                let mut value = from.get(&key[0])?;
                for part in &key[1..] {
                    value = value.as_table_like()?.get(part)?;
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
                // In place: inserting would drop the comments beside the key.
                match table.get_mut(name) {
                    Some(place) => *place = value.clone(),
                    None => {
                        table.insert(name, value.clone());
                    }
                }
            }
            Some(to.to_string()).filter(|text| parses(format, text))
        }
        FileFormat::Yaml | FileFormat::Markdown | FileFormat::Text => None,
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

fn remove_toml(table: &mut dyn toml_edit::TableLike, key: &[String]) -> bool {
    let Some((head, tail)) = key.split_first() else {
        return false;
    };
    if tail.is_empty() {
        return table.remove(head).is_some();
    }
    let Some(children) = table.get_mut(head).and_then(|i| i.as_table_like_mut()) else {
        return false;
    };
    let removed = remove_toml(children, tail);
    if children.is_empty() {
        table.remove(head);
    }
    removed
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

/// The values at `keys`, in order. `None` when one is missing, for text that
/// cannot be parsed and for other formats.
pub fn values(format: FileFormat, text: &str, keys: &[Vec<String>]) -> Option<Vec<Value>> {
    let root = match format {
        FileFormat::Json => serde_json::from_str::<Value>(text).ok()?,
        FileFormat::Toml => serde_json::to_value(text.parse::<toml::Table>().ok()?).ok()?,
        FileFormat::Yaml | FileFormat::Markdown | FileFormat::Text => return None,
    };
    keys.iter()
        .map(|key| key.iter().try_fold(&root, |value, name| value.get(name)))
        .map(|value| value.cloned())
        .collect()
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
    fn same_config_ignores_layout_but_not_values() {
        let same = |format, a, b| same_config(format, a, b);
        assert!(same(
            FileFormat::Json,
            r#"{"a":1,"b":{}}"#,
            "{\"b\": {}, \"a\": 1}\n"
        ));
        assert!(!same(FileFormat::Json, r#"{"a":1}"#, r#"{"a":2}"#));
        assert!(!same(FileFormat::Json, "{", "{\n"));
        assert!(same(
            FileFormat::Toml,
            "# mine\r\na = 1\r\n[t]\r\nb = { c = 1 }",
            "a = 1\n[t.b]\nc = 1\n"
        ));
        assert!(!same(FileFormat::Toml, "a = 1", "a = 2\n"));
        assert!(same(FileFormat::Yaml, "a: 1\nb: 2", "b: 2\na: 1\n"));
        assert!(!same(FileFormat::Text, "a", "a\n"));
    }

    #[test]
    fn pruning_absent_toml_keys_keeps_the_text() {
        let text = "a = 1\r\n[t]\r\nb = 2";
        assert_eq!(
            prune(FileFormat::Toml, text, &keys(&[&["gone", "x"]])),
            text
        );
    }

    /// Muster adds `two`, keeps `one` and drops `old`, whatever the agent did to
    /// each of them and to its own settings meanwhile.
    #[test]
    fn rebase_takes_every_owned_key_from_the_plan_and_the_rest_from_the_agent() {
        let owned = keys(&[&["model"], &["mcp", "one"], &["mcp", "two"]]);
        let stale = keys(&[&["mcp", "old"]]);
        let render = |format, value: &Value| match format {
            FileFormat::Toml => toml::to_string(value).unwrap(),
            _ => value.to_string(),
        };
        let entry = |command: &str| serde_json::json!({ "command": command });
        let before = serde_json::json!({
            "model": "m", "count": 1, "mcp": {"one": entry("one"), "old": entry("old")},
        });
        let after = serde_json::json!({
            "model": "m", "count": 1, "mcp": {"one": entry("one"), "two": entry("two")},
        });
        let states = [
            None,
            Some(entry("agent")),
            Some(serde_json::json!({"extra": 1})),
        ];
        for format in [FileFormat::Json, FileFormat::Toml] {
            for one in &states {
                for two in &states {
                    for old in &states {
                        let mut now = serde_json::json!({
                            "model": "agent", "count": 2, "new": [1, 2], "mcp": {"mine": entry("mine")},
                        });
                        for (name, state) in [("one", one), ("two", two), ("old", old)] {
                            if let Some(state) = state {
                                now["mcp"][name] = state.clone();
                            }
                        }
                        let text = rebase(
                            format,
                            &render(format, &before),
                            Some(&render(format, &after)),
                            &render(format, &now),
                            &stale,
                            &owned,
                        )
                        .unwrap();
                        let expected = serde_json::json!({
                            "model": "m", "count": 2, "new": [1, 2],
                            "mcp": {"one": entry("one"), "two": entry("two"), "mine": entry("mine")},
                        });
                        assert_eq!(parse(format, &text).unwrap(), expected, "{now}");
                    }
                }
            }
        }
    }

    #[test]
    fn rebase_gives_up_unless_the_keys_are_the_whole_change() {
        let owned = keys(&[&["mcp", "a"]]);
        let rebase =
            |before, after, now| rebase(FileFormat::Json, before, Some(after), now, &[], &owned);
        let (before, after) = (r#"{"mcp": {}, "k": 1}"#, r#"{"mcp": {"a": 1}, "k": 1}"#);
        assert!(rebase(before, after, r#"{"k": 2}"#).is_some());
        // The plan also changed a key nobody listed, or lacks a listed one.
        assert_eq!(rebase(before, r#"{"mcp": {"a": 1}}"#, r#"{"k": 2}"#), None);
        assert_eq!(
            rebase(before, r#"{"mcp": {}, "k": 1}"#, r#"{"k": 2}"#),
            None
        );
        // No place for it, or nothing to read.
        assert_eq!(rebase(before, after, r#"{"mcp": 5}"#), None);
        assert_eq!(rebase(before, after, ""), None);
    }

    #[test]
    fn rebase_that_removes_the_last_entry_keeps_one_the_agent_added() {
        for (format, before, now, kept) in [
            (
                FileFormat::Json,
                r#"{"mcp": {"a": 1}}"#,
                r#"{"mcp": {"a": 1, "mine": 2}}"#,
                "mine",
            ),
            (
                FileFormat::Toml,
                "[mcp.a]\nx = 1\n",
                "[mcp.a]\nx = 1\n# note\n[mcp.mine]\nx = 2\n",
                "# note\n[mcp.mine]",
            ),
        ] {
            let stale = keys(&[&["mcp", "a"]]);
            for after in [
                None,
                Some(if format == FileFormat::Json {
                    r#"{"mcp": {}}"#
                } else {
                    ""
                }),
            ] {
                let text = rebase(format, before, after, now, &stale, &[]).unwrap();
                assert!(text.contains(kept), "{text}");
                assert!(!text.contains("\"a\"") && !text.contains("mcp.a"), "{text}");
            }
        }
    }

    /// An empty table or list is a setting too, but only a list is an owned key.
    #[test]
    fn rebase_never_drops_an_empty_table_the_plan_adds() {
        for (format, before, after, now) in [
            (
                FileFormat::Toml,
                "m = 1\n",
                "m = 1\n[tui]\n",
                "m = 1\nn = 2\n",
            ),
            // Not where Codex keeps its servers.
            (
                FileFormat::Toml,
                "m = 1\n",
                "m = 1\n[mcp]\n",
                "m = 1\nn = 2\n",
            ),
            (
                FileFormat::Json,
                r#"{"m": 1}"#,
                r#"{"m": 1, "sandbox": {}}"#,
                r#"{"m": 1, "n": 2}"#,
            ),
        ] {
            let owned = keys(&[&["m"]]);
            assert_eq!(rebase(format, before, Some(after), now, &[], &owned), None);
        }
        let list = rebase(
            FileFormat::Toml,
            "m = 1\n",
            Some("m = 1\nlist = []\n"),
            "m = 1\nn = 2\n",
            &[],
            &keys(&[&["m"], &["list"]]),
        );
        let list = parse(FileFormat::Toml, &list.unwrap()).unwrap();
        assert_eq!(list, serde_json::json!({"m": 1, "n": 2, "list": []}));
    }

    #[test]
    fn rebase_leaves_the_text_of_an_owned_table_that_already_is_right() {
        let before = "[mcp.a]\nx = 1\n";
        let after = "[mcp.a]\nx = 1\n\n[mcp.b]\nx = 2\n";
        let now = "# mine\n[ mcp . a ]\nx = 1 # note\n\n[projects.p]\ny = 1\n";
        let owned = keys(&[&["mcp", "a"], &["mcp", "b"]]);
        let text = rebase(FileFormat::Toml, before, Some(after), now, &[], &owned).unwrap();
        assert!(
            text.contains("# mine\n[ mcp . a ]\nx = 1 # note\n"),
            "{text}"
        );
        let table = parse(FileFormat::Toml, &text).unwrap();
        assert_eq!(table["mcp"]["b"]["x"], 2, "{text}");
        assert_eq!(table["projects"]["p"]["y"], 1, "{text}");
    }

    /// `tui = {}` and `tui = { theme = "dark" }` are replaced whole by a plan.
    #[test]
    fn rebase_gives_up_when_the_agent_changed_a_table_muster_may_replace() {
        let before = "count = 1\n[tui]\ntheme = \"dark\"\n[empty]\n[projects.a]\nx = 1\n";
        let after = format!("model = \"m\"\n{before}");
        let owned = keys(&[&["model"], &["tui", "theme"]]);
        let rebase = |from: &str, to: &str| {
            let now = before.replace(from, to);
            assert_ne!(now, before);
            rebase(FileFormat::Toml, before, Some(&after), &now, &[], &owned)
        };
        assert_eq!(rebase("[empty]", "extra = 1\n[empty]"), None);
        assert_eq!(rebase("[empty]", "[empty]\nextra = 1"), None);
        assert!(rebase("x = 1", "x = 2").unwrap().contains("x = 2"));
        assert!(rebase("count = 1", "count = 2").unwrap().contains("model"));
    }

    #[test]
    fn emptiness_ignores_empty_structure() {
        assert!(is_empty(FileFormat::Json, "{\"mcpServers\": {}}\n"));
        assert!(!is_empty(FileFormat::Json, "{\"user\": 1}"));
        assert!(is_empty(FileFormat::Toml, "[mcp_servers]\n"));
        assert!(is_empty(FileFormat::Markdown, "\n"));
    }
}
