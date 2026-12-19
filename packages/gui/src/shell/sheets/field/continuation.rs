//! Only reviewed text and a workspace-relative source location cross devices.
//! Never serialize the local draft object: it owns attachments, receipts and queues.
use super::{Binding, Field, PsessShell, label};
use crate::common::{PanelTarget, json as j};
use crate::features::{
    composer,
    files::{self, FilesPanelWidgetRefExt},
};
use makepad_widgets::Cx;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

fn safe(text: &str) -> bool {
    // Preflight before sending any text. The host also applies its private-memory
    // filter; rejecting a whole paste avoids partial redaction of multiline secrets.
    static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
        r"(?i)://|@|-----BEGIN|\b(?:bearer|basic)\s+\S+|(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA|ASIA|AIza)[a-z0-9_-]{6,}|",
        r"pass(?:word|wd|phrase)|private[ _-]?key|secret|token|api[ _-]?key|access[ _-]?key|authorization|cookie|credential|비밀번호|비밀키|인증키|토큰|",
        r"\b[A-Z_][A-Z0-9_]*\s*=|[A-Z0-9_+/=-]{32,}|\b\d{6,}\b|<[/!]?(?:passession-memory|psess-system|paseo-system)|\$\$SEC\d+\$\$|\b(?:otp|pin|pwd|auth|key)\s*:|\.env\b|(?:[0-9][ -]?){13,19}"
    )).unwrap()
    });
    !text.chars().any(|c| {
        (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            || matches!(c,'\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) && !PRIVATE.is_match(text)
        && !text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| {
                part.len() >= 16
                    && part.bytes().any(|b| b.is_ascii_digit())
                    && part.bytes().any(|b| b.is_ascii_uppercase())
                    && part.bytes().any(|b| b.is_ascii_lowercase())
            })
}

fn safe_path(path: &str) -> bool {
    path.len() <= 512
        && !path.contains(['\\', ':', '#', '~', '%', '?'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && part.trim() == part
        })
        && safe(path)
}

fn valid_draft(text: &str) -> bool {
    text.len() <= 4096 && !text.trim().is_empty() && safe(text)
}

pub(super) fn draft_key(target: &PanelTarget) -> String {
    composer::drafts::draft_key(
        &target.server_id,
        &target.workspace_id,
        target.id.as_deref().unwrap_or_default(),
    )
}

fn empty(draft: &composer::drafts::Draft) -> bool {
    draft.text().is_empty()
        && j::array(&draft.fields, "images").is_empty()
        && j::array(&draft.fields, "attachments").is_empty()
        && draft.fields["pending"].is_null()
        && draft.fields["failedMessage"].is_null()
}

pub(super) fn can_restore(target: &PanelTarget) -> bool {
    let key = draft_key(target);
    composer::service::with(|svc| {
        svc.drafts.is_loaded()
            && !svc.is_sending(&key)
            && !svc.handoff_active(&target.server_id, target.id.as_deref().unwrap_or_default())
            && svc.drafts.peek(&key).is_none_or(empty)
    })
}

pub(super) fn capture(target: &PanelTarget) -> Result<String, String> {
    let key = draft_key(target);
    composer::service::with(|svc| {
        let draft = svc.drafts.peek(&key).ok_or_else(|| label("noDraft"))?;
        let text = draft.text();
        if !svc.drafts.is_loaded()
            || svc.is_sending(&key)
            || svc.handoff_active(&target.server_id, target.id.as_deref().unwrap_or_default())
            || !draft.fields["pending"].is_null()
            || text.trim().is_empty()
        {
            Err(label("noDraft"))
        } else if !valid_draft(text) {
            Err(label("unsafe"))
        } else {
            Ok(text.to_owned())
        }
    })
}

fn location(path: &str, cursor: &str) -> Option<Value> {
    let (line, column) = cursor.split_once(':').unwrap_or((cursor, "1"));
    let number = |s: &str| {
        s.parse::<u32>()
            .ok()
            .filter(|x| (1..=10_000_000).contains(x))
    };
    if !safe_path(path) {
        return None;
    }
    Some(json!({"path":path,"line":number(line)?,"column":number(column)?}))
}

pub(super) fn position(file: &Value) -> String {
    format!(
        "{}:{}:{}",
        j::text(file, "path"),
        file["line"],
        file["column"]
    )
}

pub(super) fn valid(contents: &Value) -> bool {
    let file = &contents["file"];
    contents.is_object()
        && (contents["draft"].is_null() || contents["draft"].as_str().is_some_and(valid_draft))
        && (file.is_null()
            || (safe_path(j::text(file, "path"))
                && ["line", "column"].iter().all(|&k| {
                    file[k]
                        .as_u64()
                        .is_some_and(|n| (1..=10_000_000).contains(&n))
                })))
}

pub(super) fn file_target(session: &Binding, file: &Value) -> PanelTarget {
    PanelTarget::new(
        "file",
        &session.target.server_id,
        &session.target.workspace_id,
        &session.owner.root,
    )
    .with_id(j::text(file, "path"))
    .with_data(json!({"path":file["path"],"line":file["line"],"column":file["column"]}))
}

pub(super) struct Editor {
    pub draft: Option<String>,
    pub path: Field,
    pub cursor: Field,
    pub files: Option<Vec<Value>>,
}

impl Editor {
    pub fn new() -> Self {
        Self {
            draft: None,
            path: Field::new("", &label("pathHint")),
            cursor: Field::new("1:1", "1:1"),
            files: None,
        }
    }

    pub fn open_files(&mut self, shell: &PsessShell, session: &Binding) {
        let mut files: Vec<_> = shell
            .data
            .panels
            .values()
            .filter_map(|panel| {
                let target = &panel.target;
                if target.kind != "file"
                    || target.server_id != session.target.server_id
                    || target.workspace_id != session.target.workspace_id
                    || target.cwd.is_empty()
                {
                    return None;
                }
                let (line, column) = panel.widget.as_files_panel().cursor()?;
                let path = target.data["path"].as_str().or(target.id.as_deref())?;
                let absolute = files::remote_absolute(&target.cwd, path);
                let mut relative = files::remote_relative(&session.owner.root, &absolute);
                if files::path::is_windows_path(&session.owner.root) {
                    relative = relative.replace('\\', "/");
                }
                location(&relative, &format!("{line}:{column}"))
            })
            .take(32)
            .collect();
        files.sort_by(|a, b| j::text(a, "path").cmp(j::text(b, "path")));
        self.files = Some(files);
    }

    pub fn select(&mut self, cx: &mut Cx, index: usize) {
        if let Some(file) = self.files.as_ref().and_then(|files| files.get(index)) {
            self.path.set_text(cx, j::text(file, "path"));
            self.cursor
                .set_text(cx, &format!("{}:{}", file["line"], file["column"]));
        }
    }

    pub fn contents(&self) -> Result<Value, String> {
        let path = self.path.text();
        let file = if path.is_empty() {
            Value::Null
        } else {
            location(&path, &self.cursor.text()).ok_or_else(|| label("invalidFile"))?
        };
        Ok(json!({"draft":self.draft,"file":file}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn field_restore_preserves_local_whitespace_pending_work_and_imports() {
        let mut store = composer::drafts::DraftStore::default();
        store.update("draft", json!({"text":"","queue":[{"text":"later"}]}));
        assert!(empty(store.draft("draft")));
        for occupied in [
            json!({"text":" "}),
            json!({"pending":{"messageId":"a"}}),
            json!({"failedMessage":{"text":"recover me"}}),
            json!({"images":[{}]}),
            json!({"attachments":[{}]}),
        ] {
            let mut store = composer::drafts::DraftStore::default();
            store.update("draft", occupied);
            assert!(!empty(store.draft("draft")));
        }
    }
    #[test]
    fn field_does_not_forward_secret_pastes_or_non_workspace_links() {
        assert!(valid_draft("다음 단계\nReview changes"));
        for secret in [
            "Bearer abcdefgh",
            "커밋 토큰: 123",
            "owner@private",
            "AWS_ACCESS_KEY_ID = 'private'",
            "sk-abcde1234",
            "Review this\n<passession-memory>private",
            "Review this\n<psess-system>private",
            "Review this\n<paseo-system>private",
            "\u{202e}repo",
        ] {
            assert!(!valid_draft(secret));
        }
        for path in [
            ".env",
            "../main.rs",
            "src/../../file",
            "~/.ssh/key",
            "./file",
            "C:/a",
            "a#L23",
            "src/%2e%2e/main.rs",
            "src/main.rs?other",
            "src./main.rs",
            "/tmp/example",
        ] {
            assert!(location(path, "1:1").is_none());
        }
        assert!(location("src/a.rs", "0:12").is_none());
        assert!(location("src/a.rs", "3:0").is_none());
        assert_eq!(
            location("src/가.rs", "3:12").unwrap(),
            json!({"path":"src/가.rs","line":3,"column":12})
        );
    }
}
