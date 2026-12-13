//! On-demand only. A pattern needs independent submissions, not two copies
//! inside one prompt or a provider echo from a fork of the same conversation.
use super::*;
use crate::agent::text;
use regex::Regex;
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

#[derive(Default)]
struct Patterns {
    seen: HashSet<String>,
    lines: HashMap<String, (usize, String)>,
}

impl Patterns {
    fn collect(&mut self, page: &Value) {
        static DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
            r"(?i)\b(always|never|must|prefer|please|avoid|only|instead|remember|do not|don't|after|before|make sure|from now on)\b|항상|절대|반드시|선호|대신|하지\s*마|먼저|이후|완료\s*후|해\s*줘|해\s*주|하세요|지켜|앞으로|수정|검증"
        ).unwrap()
        });
        for row in page["rows"].as_array().into_iter().flatten().rev() {
            let item = &row["item"];
            if item["type"] != "user_message" || item["rejected"] == true {
                continue;
            }
            let (Some(id), Some(message)) = (
                text(item, "clientMessageId").or_else(|| text(item, "messageId")),
                text(item, "text"),
            ) else {
                continue;
            };
            let message =
                message.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            if id.is_empty()
                || id.len() > 256
                || message.len() > 4096
                || message.starts_with(['!', '/', '<', '>'])
                || message.contains("```")
                || message.contains(['<', '>'])
                || memory::sensitive(message)
                || !self.seen.insert(id.to_owned())
            {
                continue;
            }
            let mut unique = HashSet::new();
            for line in message.lines().map(str::trim).take(32) {
                let line = line.trim_start_matches(['-', '*', ' ']);
                if !(8..=320).contains(&line.len())
                    || line.starts_with(['!', '/', '#', '`'])
                    || !DIRECTIVE.is_match(line)
                {
                    continue;
                }
                let key = line
                    .trim_end_matches(['.', '!', '。'])
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase();
                if unique.insert(key.clone()) {
                    self.lines
                        .entry(key)
                        .or_insert_with(|| (0, line.to_owned()))
                        .0 += 1;
                }
            }
            if self.seen.len() >= 120 {
                break;
            }
        }
    }

    fn view(self) -> Value {
        let mut lines = self
            .lines
            .into_values()
            .filter(|(count, _)| *count >= 2)
            .collect::<Vec<_>>();
        lines.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let candidates = lines
            .into_iter()
            .take(8)
            .map(|(count, line)| json!({"count":count,"line":line}))
            .collect::<Vec<_>>();
        json!({"suggestions":candidates,"messages":self.seen.len()})
    }
}

pub(super) async fn suggest(
    manager: &AgentManager,
    context: &RequestContext,
    agent: &Value,
    workspace: &Value,
) -> Result<Value> {
    let app = manager.app()?;
    let mut sessions = Vec::new();
    let mut spaces = app.projects.list_workspaces().await?;
    spaces.retain(|w| w["projectId"] == workspace["projectId"] && w["archivedAt"].is_null());
    spaces.sort_unstable_by_key(|w| w["workspaceId"] != agent["workspaceId"]);
    for space in spaces.into_iter().take(8) {
        let id = required(&space, "workspaceId")?;
        for session in manager.list_workspace_snapshots(id).await? {
            if session["workspaceId"] != id
                || !session["archivedAt"].is_null()
                || !session["parentAgentId"].is_null()
                || session["owner"]["kind"] == "daemon"
                || session["internal"] == true
            {
                continue;
            }
            let Some(sid) = text(&session, "id") else {
                continue;
            };
            let date = text(&session, "lastUserMessageAt")
                .or_else(|| text(&session, "updatedAt"))
                .unwrap_or_default();
            sessions.push((
                session["id"] == agent["id"],
                date.to_owned(),
                sid.to_owned(),
                id.to_owned(),
            ));
        }
    }
    sessions.sort_unstable_by(|a, b| b.cmp(a));
    let mut patterns = Patterns::default();
    for (_, _, id, wid) in sessions.into_iter().take(12) {
        ensure!(context.is_live(), "Suggestion scan canceled");
        if manager.authorize(context.principal(), &id).await.is_err() {
            continue;
        }
        let Ok(page) = manager
            .observe_timeline(&id, &json!({"direction":"before","limit":80}))
            .await
        else {
            continue;
        };
        let Some(current) = manager.agent_snapshot(&id).await? else {
            continue;
        };
        let Some(space) = app.projects.workspace(&wid).await? else {
            continue;
        };
        if current["workspaceId"] != wid
            || !current["archivedAt"].is_null()
            || !space["archivedAt"].is_null()
            || space["projectId"] != workspace["projectId"]
            || !desk::in_directory(&space, required(&current, "cwd")?).await
        {
            continue;
        }
        patterns.collect(&page);
        if patterns.seen.len() >= 120 {
            break;
        }
    }
    desk::reauthorize(manager, context, agent, workspace).await?;
    Ok(patterns.view())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_user_messages_only_no_echoes_or_sensitive_pastes() {
        let mut patterns = Patterns::default();
        patterns.collect(&json!({"rows":[
            {"item":{"type":"user_message","clientMessageId":"a","text":"Always use Rust.\nAlways use Rust."}},
            {"item":{"type":"user_message","clientMessageId":"a","text":"Always use Rust."}},
            {"item":{"type":"user_message","messageId":"b","text":"always   use rust!"}},
            {"item":{"type":"assistant_message","messageId":"c","text":"Always use Rust."}},
            {"item":{"type":"user_message","messageId":"d","text":"Always use Rust.\nsecret: no"}},
            {"item":{"type":"user_message","messageId":"e","text":"/compact\nAlways use Rust."}},
            {"item":{"type":"user_message","messageId":"f","text":"항상 한국어로 답해 주세요.\n항상 한국어로 답해 주세요."}}
        ]}));
        let data = patterns.view();
        assert_eq!(
            data["suggestions"],
            json!([{"count":2,"line":"always   use rust!"}])
        );
    }
}
