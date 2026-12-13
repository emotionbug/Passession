//! Read workflow_dispatch inputs from the committed YAML, not a client-provided command.

use super::{Checkout, github::clean, required, version};
use crate::git::command;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

pub(super) const NATIVE: &str = "desktop-release.yml";

pub(super) fn filename(s: &str) -> bool {
    (s.ends_with(".yml") || s.ends_with(".yaml"))
        && !s.starts_with(['-', '.'])
        && !s.contains("..")
        && s.len() <= 96
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn scalar(value: &Value) -> Result<String> {
    let text = match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(_) | Value::Number(_) => value.to_string(),
        _ => bail!("Workflow requires a non-scalar input"),
    };
    ensure!(
        text.len() <= 100
            && !text.starts_with('-')
            && !text.contains("..")
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._/-,".contains(&b)),
        "Use short, literal workflow input values"
    );
    Ok(text)
}

fn dispatch_fields(document: &Value, native: bool) -> Result<Vec<Value>> {
    let trigger = &document["on"];
    let enabled = trigger == "workflow_dispatch"
        || trigger.get("workflow_dispatch").is_some()
        || trigger
            .as_array()
            .is_some_and(|list| list.iter().any(|v| v == "workflow_dispatch"));
    ensure!(enabled, "This workflow does not accept manual dispatches");
    let mut fields = Vec::new();
    let inputs = &trigger["workflow_dispatch"]["inputs"];
    if inputs.is_null() {
        return Ok(fields);
    }
    let inputs = inputs.as_object().context("Invalid workflow inputs")?;
    ensure!(inputs.len() <= 20, "Workflow has too many inputs");
    for (key, spec) in inputs {
        ensure!(
            key.len() <= 50
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                && clean(key, 50).is_some(),
            "Workflow requires a sensitive or unsupported field"
        );
        ensure!(
            !key.eq_ignore_ascii_case("publish") || key == "publish",
            "Use an explicit lowercase publish input for publication"
        );
        if native && matches!(key.as_str(), "checkout_ref" | "notice_supplement_sha") {
            ensure!(
                spec["default"].is_null() || spec["default"] == "",
                "Native Release must not default to a different source or notice revision"
            );
            continue;
        }
        let choices = match spec["type"].as_str().unwrap_or("string") {
            "choice" => {
                let list = spec["options"]
                    .as_array()
                    .context("Missing workflow input choices")?;
                ensure!((1..=40).contains(&list.len()), "Unsupported choice count");
                list.iter().map(scalar).collect::<Result<Vec<_>>>()?
            }
            "boolean" => vec!["false".to_string(), "true".to_string()],
            "string" | "number" | "environment" => vec![],
            _ => bail!("Unsupported workflow input type"),
        };
        let default = if key == "publish" {
            ensure!(
                choices.is_empty() || choices.iter().any(|s| s == "false"),
                "Cannot disable publication in this workflow"
            );
            "false".to_string()
        } else if spec["default"].is_null() {
            choices.first().cloned().unwrap_or_default()
        } else {
            scalar(&spec["default"])?
        };
        let public_value = |value: &str| value.is_empty() || clean(value, 100).is_some();
        ensure!(
            public_value(&default) && choices.iter().all(|choice| public_value(choice)),
            "Sensitive-looking default or workflow choice; review this workflow on GitHub"
        );
        fields.push(json!({"name":key,"required":spec["required"] == true,"choices":choices,"default":default}));
    }
    Ok(fields)
}

fn validate_inputs(fields: &[Value], supplied: &Value) -> Result<Value> {
    let supplied = supplied.as_object().context("Missing workflow inputs")?;
    ensure!(
        supplied.len() == fields.len(),
        "Workflow fields changed; reload the form"
    );
    let mut result = json!({});
    for field in fields {
        let key = required(field, "name")?;
        let value = supplied
            .get(key)
            .filter(|v| v.is_string())
            .context("Missing workflow input")?;
        let text = scalar(value)?;
        ensure!(
            text.is_empty() || clean(&text, 100).is_some(),
            "Sensitive-looking default or workflow choice; review this workflow on GitHub"
        );
        ensure!(
            !text.is_empty() || field["required"] != true,
            "Enter a value for {key}"
        );
        let choices = field["choices"].as_array().unwrap();
        ensure!(
            choices.is_empty() || choices.contains(value),
            "Unsupported choice for {key}"
        );
        if key == "publish" {
            ensure!(
                matches!(text.as_str(), "true" | "false"),
                "Select a publication mode"
            );
        }
        result[key] = value.clone();
    }
    Ok(result)
}

fn native_policy(values: &Value) -> Result<Option<u64>> {
    let publishing = match required(values, "publish")? {
        "true" => true,
        "false" => false,
        _ => bail!("Select a publication mode"),
    };
    let mode = required(values, "mode")?;
    let platform = required(values, "platform")?;
    let recovery = values["recovery_run_id"].as_str().unwrap_or("");
    let restore = mode == "publish-only";
    ensure!(restore || mode == "build", "Invalid recovery mode");
    if restore {
        ensure!(
            publishing
                && matches!(
                    platform,
                    "all" | "linux-windows-x64-android" | "linux-windows-x64-android-macos-arm64"
                ),
            "Publish-only requires publication and a complete supported platform group"
        );
    }
    let single_desktop = matches!(
        platform,
        "linux-x64" | "linux-arm64" | "macos-x64" | "macos-arm64" | "windows-x64" | "windows-arm64"
    );
    let run = if restore || (publishing && single_desktop) {
        let id = recovery
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0 && n.to_string() == recovery)
            .context("Enter the exact prior Native Release run ID")?;
        Some(id)
    } else {
        ensure!(
            recovery.is_empty(),
            "Clear the recovery run ID for this build"
        );
        None
    };
    ensure!(
        required(values, "rollout_hours")?
            .parse::<f64>()
            .is_ok_and(|n| n.is_finite() && n >= 0.0),
        "Enter a nonnegative rollout duration"
    );
    Ok(run)
}

impl Checkout {
    pub(super) async fn workflow(&self, filename_input: &str) -> Result<Value> {
        ensure!(filename(filename_input), "Invalid workflow filename");
        let file = format!("{}:.github/workflows/{filename_input}", self.sha);
        let source = self.git(&["show", &file]).await?;
        ensure!(source.len() <= 128 * 1024, "Workflow exceeds 128 KiB");
        let native =
            filename_input == NATIVE && (self.canonical() || self.collection().await?.is_some());
        let document: Value = serde_yaml::from_str(&source)
            .map_err(|_| anyhow::anyhow!("Cannot read committed workflow"))?;
        let fields = dispatch_fields(&document, native)?;
        Ok(json!({"workflow":filename_input,"native":native,"fields":fields}))
    }

    pub(super) async fn dispatch_scope(&self, request: &Value) -> Result<Value> {
        let filename = required(request, "workflow")?;
        let schema = self.workflow(filename).await?;
        let fields = schema["fields"].as_array().unwrap();
        let mut values = validate_inputs(fields, &request["inputs"])?;
        let native = schema["native"] == true;
        let branch = if native { "main" } else { &self.branch };
        command::request_ref(branch, "workflow branch")?;
        let remote = self.api(&format!("git/ref/heads/{branch}")).await?;
        ensure!(
            remote["ref"] == format!("refs/heads/{branch}") && remote["object"]["type"] == "commit",
            "GitHub did not return the exact workflow branch"
        );
        let revision = required(&remote["object"], "sha")?;
        let mut tag_sha = None;
        let mut recovery = None;
        if native {
            ensure!(
                self.canonical(),
                "Native Release must target emotionbug/Passession"
            );
            if let Some(run) = native_policy(&values)? {
                recovery = Some(self.recovery_run(run).await?);
            }
            let tag = required(&values, "tag")?;
            let selected = version(&json!({"version":tag}), true)?;
            ensure!(
                tag == format!("v{selected}")
                    && self.collection().await?.as_ref() == Some(&selected),
                "Choose the committed collection version tag. Prepare and commit a new version first if needed."
            );
            let tagged = self.tag_commit(tag).await?;
            if tagged != self.sha {
                let file = format!("{tagged}:packaging/release.json");
                let raw = self
                    .git(&["show", &file])
                    .await
                    .context("Fetch the version tag locally to verify its collection version")?;
                let collection: Value =
                    serde_json::from_str(&raw).context("Invalid tagged collection")?;
                ensure!(
                    version(&collection, true)? == selected,
                    "The tagged collection version differs from the reviewed source"
                );
            }
            tag_sha = Some(tagged);
            let source = self.api(&format!("git/commits/{}", self.sha)).await?;
            ensure!(source["sha"] == self.sha, "Push the reviewed commit first");
            if revision != self.sha {
                ensure!(
                    revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()),
                    "Invalid remote main commit"
                );
                let main = self
                    .git(&[
                        "rev-parse",
                        "--verify",
                        &format!("{revision}:.github/workflows"),
                    ])
                    .await
                    .context("Fetch main locally before dispatching from a different commit")?;
                let target = self
                    .git(&[
                        "rev-parse",
                        "--verify",
                        &format!("{}:.github/workflows", self.sha),
                    ])
                    .await?;
                ensure!(main == target, "Workflow definitions must match main");
            }
            values["checkout_ref"] = json!(self.sha);
        } else {
            ensure!(
                revision == self.sha,
                "Push this branch before dispatching its committed workflow"
            );
        }
        Ok(
            json!({"workflow":filename,"workflowSha":revision,"native":native,"tagSha":tag_sha,
            "recovery":recovery,"body":{"ref":branch,"inputs":values}}),
        )
    }

    pub(super) async fn tag_commit(&self, tag: &str) -> Result<String> {
        let reference = self
            .api(&format!("git/ref/tags/{tag}"))
            .await
            .context("Check the version tag on GitHub before releasing")?;
        ensure!(
            reference["ref"] == format!("refs/tags/{tag}"),
            "GitHub did not return the exact release tag"
        );
        let object = &reference["object"];
        let sha = required(object, "sha")?;
        ensure!(
            sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid GitHub tag object"
        );
        if object["type"] == "commit" {
            return Ok(sha.to_string());
        }
        ensure!(
            object["type"] == "tag",
            "Release tag does not identify a commit"
        );
        let annotated = self.api(&format!("git/tags/{sha}")).await?;
        ensure!(
            annotated["object"]["type"] == "commit",
            "Release tag does not point to a commit"
        );
        let commit = required(&annotated["object"], "sha")?;
        ensure!(
            commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid annotated tag commit"
        );
        Ok(commit.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_publication_is_opt_in_even_when_github_defaults_to_true() {
        let yaml = "on:\n  workflow_dispatch:\n    inputs:\n      publish:\n        type: choice\n        options: ['true','false']\n        default: 'true'\n      checkout_ref:\n        type: string\n";
        let fields = dispatch_fields(&serde_yaml::from_str(yaml).unwrap(), true).unwrap();
        assert_eq!(fields[0]["default"], "false");
        assert!(
            validate_inputs(&fields, &json!({"publish":"true","checkout_ref":"other"})).is_err()
        );
        assert!(validate_inputs(&fields, &json!({"publish":"yes"})).is_err());
    }

    #[test]
    fn single_desktop_publication_requires_recovery_but_build_does_not() {
        let mut values = json!({"mode":"build","publish":"false","platform":"windows-arm64","rollout_hours":"36"});
        assert!(native_policy(&values).is_ok());
        values["publish"] = json!("true");
        assert!(native_policy(&values).is_err());
        values["recovery_run_id"] = json!("01234");
        assert!(native_policy(&values).is_err());
        values["recovery_run_id"] = json!("1234");
        assert_eq!(native_policy(&values).unwrap(), Some(1234));
        values["mode"] = json!("publish-only");
        assert!(native_policy(&values).is_err());
    }

    #[test]
    fn workflow_cannot_hide_publication_or_an_unreviewed_notice_revision() {
        let publish = json!({"on":{"workflow_dispatch":{"inputs":{"Publish":{"default":true}}}}});
        assert!(dispatch_fields(&publish, false).is_err());
        let notice = json!({"on":{"workflow_dispatch":{"inputs":{"notice_supplement_sha":{"default":"another"}}}}});
        assert!(dispatch_fields(&notice, true).is_err());
    }

    #[test]
    fn workflow_defaults_never_forward_inline_credentials() {
        let document =
            json!({"on":{"workflow_dispatch":{"inputs":{"version":{"default":"ghp_redacted"}}}}});
        assert!(dispatch_fields(&document, false).is_err());
        let fields = dispatch_fields(
            &json!({"on":{"workflow_dispatch":{"inputs":{"version":{"type":"string"}}}}}),
            false,
        )
        .unwrap();
        assert!(validate_inputs(&fields, &json!({"version":"ghp_redacted"})).is_err());
        assert!(validate_inputs(&fields, &json!({"version":"v1.2.3"})).is_ok());
    }

    #[test]
    fn refs_and_values_are_not_executable_or_arbitrary_api_paths() {
        assert!(!filename("../other.yml"));
        assert!(scalar(&json!("$(cat ./file)")).is_err());
        assert!(scalar(&json!("release\nnext")).is_err());
        assert!(dispatch_fields(&json!({"on":["push"]}), false).is_err());
    }
}
