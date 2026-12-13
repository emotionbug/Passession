//! Project only the native settings we understand. Edit physical lines for
//! block mappings and reparse against an independently patched value tree;
//! ambiguous layouts fail closed instead of reserializing credentials.
use super::{BTreeMap, CHAT_ROLES, Context, KIND_ROLES, LIMIT, Result, Value, bail, ensure, json};
use crate::agent::rules::{effort, model_id};
use serde_yaml::{Mapping, Value as Yaml};

const LAYOUT: &str = "Use a simple YAML block mapping for the edited OMP setting";
const INVALID: &str = "Invalid OMP settings. Check YAML syntax and duplicate keys on the host.";

#[derive(Clone, Copy)]
enum Kind {
    Role,
    Effort,
    Toggle,
    Number(u32, u32),
}

const OPTIONS: &[(&str, Kind)] = &[
    ("defaultThinkingLevel", Kind::Effort),
    ("hideThinkingBlock", Kind::Toggle),
    ("readLineNumbers", Kind::Toggle),
    ("read.renderMarkdown", Kind::Toggle),
    ("read.defaultLimit", Kind::Number(1, 5000)),
    ("grep.enabled", Kind::Toggle),
    ("glob.enabled", Kind::Toggle),
    ("grep.contextBefore", Kind::Number(0, 20)),
    ("grep.contextAfter", Kind::Number(0, 20)),
    ("tools.outputMaxColumns", Kind::Number(0, 8192)),
    ("task.maxConcurrency", Kind::Number(0, 32)),
];

fn schema() -> impl Iterator<Item = (String, Kind)> {
    CHAT_ROLES
        .iter()
        .chain(KIND_ROLES)
        .map(|role| (format!("modelRoles.{role}"), Kind::Role))
        .chain(OPTIONS.iter().map(|(key, kind)| ((*key).to_owned(), *kind)))
}

fn parse(raw: &str) -> Result<Mapping> {
    ensure!(raw.len() <= LIMIT, "OMP settings exceed 256 KiB");
    if raw
        .lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
    {
        return Ok(Mapping::new());
    }
    // Aliases can silently change another field (or expand far beyond the file).
    ensure!(
        !raw.lines()
            .flat_map(|line| line
                .split('#')
                .next()
                .unwrap_or_default()
                .split_whitespace())
            .any(|part| part
                .trim_start_matches(['[', ',', '{'])
                .starts_with(['*', '&'])),
        "Expand YAML aliases before editing OMP settings"
    );
    serde_yaml::from_str::<Mapping>(raw).map_err(|_| anyhow::anyhow!(INVALID))
}

fn role(value: &str) -> bool {
    let mut seen = Vec::new();
    value.len() <= 1024
        && value.split(',').all(|part| {
            let part = part.trim();
            let id = match part.rsplit_once(':') {
                Some((id, level)) if effort(level) => id,
                _ => part,
            };
            if seen.len() == 8 || seen.contains(&part) || !model_id(id) {
                return false;
            }
            seen.push(part);
            true
        })
}

impl Kind {
    fn value(self, text: &str) -> Result<Yaml> {
        match self {
            Self::Role => {
                ensure!(
                    role(text),
                    "Use up to eight unique provider/model[:effort] selectors separated by commas"
                );
                if text.contains(',') {
                    Ok(Yaml::Sequence(
                        text.split(',')
                            .map(|id| Yaml::String(id.trim().into()))
                            .collect(),
                    ))
                } else {
                    Ok(Yaml::String(text.trim().into()))
                }
            }
            Self::Effort => {
                ensure!(effort(text), "Unknown OMP reasoning level");
                Ok(Yaml::String(text.into()))
            }
            Self::Toggle => match text {
                "true" => Ok(Yaml::Bool(true)),
                "false" => Ok(Yaml::Bool(false)),
                _ => bail!("Choose On or Off"),
            },
            Self::Number(min, max) => {
                let Some(value) = text.parse::<u32>().ok().filter(|n| (min..=max).contains(n))
                else {
                    bail!("Use a whole number between {min} and {max}")
                };
                Ok(Yaml::Number(value.into()))
            }
        }
    }

    // Unsupported native values are left in place and never displayed. In
    // particular, arbitrary strings in known fields are not trusted selectors.
    fn project(self, root: &Mapping, id: &str) -> Option<String> {
        let value = match id.split_once('.') {
            None => root.get(id),
            Some((parent, key)) => {
                let child = match root.get(parent) {
                    Some(obj) => obj.as_mapping()?.get(key),
                    None => None,
                };
                match (child, root.get(id)) {
                    (Some(_), Some(_)) => return None,
                    (Some(v), None) | (None, Some(v)) => Some(v),
                    _ => None,
                }
            }
        };
        let Some(value) = value else {
            return Some(String::new());
        };
        match (self, value) {
            (Self::Role, Yaml::String(v)) if role(v) => Some(v.clone()),
            (Self::Role, Yaml::Sequence(values)) if values.len() <= 8 => {
                let text = values
                    .iter()
                    .map(Yaml::as_str)
                    .collect::<Option<Vec<_>>>()?
                    .join(", ");
                role(&text).then_some(text)
            }
            (Self::Effort, Yaml::String(v)) if effort(v) => Some(v.clone()),
            (Self::Toggle, Yaml::Bool(v)) => Some(v.to_string()),
            (Self::Number(min, max), Yaml::Number(n)) => n
                .as_u64()
                .filter(|n| (min as u64..=max as u64).contains(n))
                .map(|n| n.to_string()),
            _ => None,
        }
    }
}

pub(super) fn roles(raw: &str) -> Result<BTreeMap<String, String>> {
    let doc = parse(raw)?;
    Ok(CHAT_ROLES
        .iter()
        .chain(KIND_ROLES)
        .filter_map(|role| {
            let value = Kind::Role.project(&doc, &format!("modelRoles.{role}"))?;
            (!value.is_empty()).then(|| ((*role).to_owned(), value))
        })
        .collect())
}

pub(super) fn fields(raw: &str) -> Result<Vec<Value>> {
    let doc = parse(raw)?;
    Ok(schema()
        .map(|(id, kind)| {
            let current = kind.project(&doc, &id);
            let mut field = json!({"id":id,"value":current,"locked":current.is_none()});
            let name = match kind {
                Kind::Role => "role",
                Kind::Effort => "effort",
                Kind::Toggle => "toggle",
                Kind::Number(min, max) => {
                    field["min"] = json!(min);
                    field["max"] = json!(max);
                    "number"
                }
            };
            field["kind"] = json!(name);
            field
        })
        .collect())
}

fn content(line: &str) -> &str {
    let line = line.trim_start();
    if line.starts_with('#') { "" } else { line }
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn key(line: &str, name: &str, level: usize) -> bool {
    indent(line) == level
        && content(line)
            .split_once(':')
            .is_some_and(|(key, _)| key.trim_end().trim_matches(['\'', '"']) == name)
}

fn comment(line: &str) -> &str {
    // None of the accepted scalar values or role chains can contain '#'.
    line.find('#')
        .map_or("", |i| &line[line[..i].trim_end().len()..])
}

fn mapping_header(line: &mut String, empty: bool) -> Result<()> {
    let (before, value) = line.split_once(':').context(LAYOUT)?;
    let tail = comment(value);
    ensure!(
        matches!(value[..value.len() - tail.len()].trim(), "" | "{}"),
        LAYOUT
    );
    *line = format!("{before}:{}{tail}", if empty { " {}" } else { "" });
    Ok(())
}

fn replace(
    lines: &mut Vec<String>,
    expected: &mut Mapping,
    id: &str,
    next: Option<Yaml>,
) -> Result<()> {
    let mut parent = None;
    let mut start = 0;
    let mut end = lines
        .iter()
        .position(|line| content(line).trim_end() == "...")
        .unwrap_or(lines.len());
    let mut level = 0;
    let (map, name) =
        if let Some((group, name)) = id.split_once('.').filter(|_| !expected.contains_key(id)) {
            let group_line = if !expected.contains_key(group) {
                expected.insert(Yaml::String(group.into()), Yaml::Mapping(Mapping::new()));
                lines.insert(end, format!("{group}:"));
                end
            } else {
                lines
                    .iter()
                    .position(|line| key(line, group, 0))
                    .context(LAYOUT)?
            };
            mapping_header(&mut lines[group_line], false)?;
            parent = Some(group_line);
            start = group_line + 1;
            end = (start..lines.len())
                .find(|&i| !content(&lines[i]).is_empty() && indent(&lines[i]) == 0)
                .unwrap_or(lines.len());
            level = lines[start..end]
                .iter()
                .find(|line| !content(line).is_empty())
                .map_or(2, |line| indent(line));
            (
                expected
                    .get_mut(group)
                    .and_then(Yaml::as_mapping_mut)
                    .context(LAYOUT)?,
                name,
            )
        } else {
            (expected, id)
        };
    let index = (start..end).find(|&i| key(&lines[i], name, level));
    ensure!(map.contains_key(name) == index.is_some(), LAYOUT);
    let mut at = index.unwrap_or(end);
    if let Some(i) = index {
        let mut next_line = i + 1;
        // Block-form model fallback arrays become a flow array when edited.
        while next_line < end {
            let line = &lines[next_line];
            if content(line).is_empty() {
                next_line += 1;
                continue;
            }
            if indent(line) < level || (indent(line) == level && !content(line).starts_with("- ")) {
                break;
            }
            ensure!(
                map.get(name).is_some_and(Yaml::is_sequence) && content(line).starts_with("- "),
                LAYOUT
            );
            let suffix = comment(line);
            if suffix.is_empty() {
                lines.remove(next_line);
                end -= 1;
            } else {
                lines[next_line] = format!("{:level$}{}", "", suffix.trim_start());
                next_line += 1;
            }
        }
    }
    if let Some(value) = next {
        let text = serde_json::to_string(&value).map_err(|_| anyhow::anyhow!(INVALID))?;
        map.insert(Yaml::String(name.into()), value);
        if index.is_some() {
            let (head, old) = lines[at].split_once(':').context(LAYOUT)?;
            lines[at] = format!("{head}: {text}{}", comment(old));
        } else {
            while at > start && lines[at - 1].trim().is_empty() {
                at -= 1;
            }
            lines.insert(at, format!("{:level$}{name}: {text}", ""));
        }
    } else {
        let index = index.context(LAYOUT)?;
        map.remove(name);
        let suffix = comment(&lines[index]);
        if suffix.is_empty() {
            lines.remove(index);
        } else {
            lines[index] = format!("{:level$}{}", "", suffix.trim_start());
        }
        if map.is_empty()
            && let Some(i) = parent
        {
            mapping_header(&mut lines[i], true)?;
        }
    }
    Ok(())
}

pub(super) fn patch(raw: &str, changes: &BTreeMap<String, String>) -> Result<String> {
    let mut expected = parse(raw)?;
    ensure!(!changes.is_empty(), "No OMP settings changed");
    let eol = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    ensure!(
        !raw.contains('\r')
            || raw
                .split_inclusive('\n')
                .all(|s| !s.ends_with('\n') || s.ends_with("\r\n")),
        LAYOUT
    );
    let mut lines = raw.lines().map(str::to_owned).collect::<Vec<_>>();
    if expected.is_empty()
        && let Some(index) = lines.iter().position(|line| line.trim() == "{}")
    {
        lines.remove(index);
    }
    for (id, value) in changes {
        let (_, kind) = schema()
            .find(|(name, _)| name == id)
            .context("This OMP setting cannot be edited here")?;
        let old = kind
            .project(&expected, id)
            .context("This native value cannot be safely edited here")?;
        if value == &old {
            continue;
        }
        let next = (!value.is_empty()).then(|| kind.value(value)).transpose()?;
        replace(&mut lines, &mut expected, id, next)?;
    }
    let mut result = lines.join(eol);
    if result.is_empty() {
        result.push_str("{}");
    }
    if raw.is_empty() || raw.ends_with('\n') {
        result.push_str(eol);
    }
    ensure!(parse(&result)? == expected, LAYOUT);
    ensure!(raw != result, "No OMP settings changed");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_comments_and_unknown_roles_stay_verbatim() -> Result<()> {
        let raw = "# global\r\nmodelRoles:\r\n  default: openai/gpt-5 # main\r\n  custom: 'unknown: value'\r\nauth:\r\n  broker: {token: private-data}\r\ngrep.enabled: true\r\n";
        let next = patch(
            raw,
            &[
                ("modelRoles.default".into(), "provider/next:high".into()),
                ("grep.enabled".into(), "false".into()),
                ("read.defaultLimit".into(), "500".into()),
            ]
            .into(),
        )?;
        assert_eq!(
            next,
            format!(
                "{}read:\r\n  defaultLimit: 500\r\n",
                raw.replace("openai/gpt-5", "\"provider/next:high\"")
                    .replace("true", "false")
            )
        );
        assert!(!json!(fields(raw)?).to_string().contains("private-data"));
        assert!(patch(raw, &[("auth.broker.token".into(), "x".into())].into()).is_err());
        assert!(
            patch(
                raw,
                &[("modelRoles.plan".into(), "a/b\nother: true".into())].into()
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn array_chain_and_unset_last_child_round_trip() -> Result<()> {
        let raw = "modelRoles:\n  plan:\n    - provider/a:high\n    - provider/b\n";
        assert_eq!(roles(raw)?["plan"], "provider/a:high, provider/b");
        let changed = patch(
            raw,
            &[("modelRoles.plan".into(), "provider/c, provider/d".into())].into(),
        )?;
        assert_eq!(roles(&changed)?["plan"], "provider/c, provider/d");
        let removed = patch(
            &changed,
            &[("modelRoles.plan".into(), String::new())].into(),
        )?;
        assert!(roles(&removed)?.is_empty());
        assert!(
            parse(&removed)?
                .get("modelRoles")
                .is_some_and(Yaml::is_mapping)
        );
        Ok(())
    }
    #[test]
    fn nested_model_ids_keep_catalog_suffixes_distinct_from_effort() -> Result<()> {
        let chain = "router/vendor/chat:free:high, router/vendor/other:free";
        let raw = patch("", &[("modelRoles.plan".into(), chain.into())].into())?;
        assert_eq!(roles(&raw)?["plan"], chain);
        for invalid in [
            "provider:bad/model",
            "router/chat:",
            "router/chat::high",
            "router/chat:token",
        ] {
            assert!(!role(invalid));
        }
        Ok(())
    }

    #[test]
    fn ambiguous_yaml_and_credential_shaped_selectors_are_not_projected() -> Result<()> {
        let raw = "modelRoles:\n  default: auth/secret-value\n  smol: https://user:private@example.test\n";
        assert!(roles(raw)?.is_empty());
        assert!(!json!(fields(raw)?).to_string().contains("secret-value"));
        let ambiguous = "grep.enabled: false\ngrep:\n  enabled: true\n";
        assert!(patch(ambiguous, &[("grep.enabled".into(), "true".into())].into()).is_err());
        assert!(
            parse("apiKey: value\napiKey: private")
                .unwrap_err()
                .to_string()
                == INVALID
        );
        Ok(())
    }
}
