//! GitHub CLI owns host credentials. Return projections, never raw CLI errors or API responses.

use super::{Checkout, number, required, version};
use anyhow::{Context, Result, bail, ensure};
use psess_client::process::{self, CommandSpec, ManagedProcess};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::LazyLock, time::Duration};
use tokio::io::AsyncReadExt;

const CLI_ERROR: &str = "GitHub request failed. Check gh installation, authentication, access and API limits on the host.";
const MAX_ASSET: u64 = 1024 * 1024 * 1024;

// Drop the entire record instead of trying to identify the end of an unknown credential.
static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"(?i)secret|token|passw(or)?d|passphrase|private[ _-]?key|api[ _-]?key|authorization|credential|",
    r"cookie|bearer |[a-z][a-z0-9+.-]*://|add-mask|::set-output|\*\*\*|\bgh[pousr]_|github_pat_|",
    r"\b(?:AKIA|ASIA)[A-Z0-9]{16}|\bsk-[a-z0-9_-]{12,}|[a-z0-9+/=_]{36,}|",
    r"\b[a-z_][a-z0-9_]*\s*=\s*[^=\s]"
)).unwrap()
});
static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(error\w*|failed|failure\w*|fatal|panic\w*|exception|timed out|assertion|exit code|cannot|mismatched|undefined reference)\b|^\s*-->"
).unwrap()
});
static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap());

pub(super) fn clean(text: &str, limit: usize) -> Option<String> {
    let text = text.trim();
    if text.is_empty()
        || text.len() > 4096
        || SENSITIVE.is_match(text)
        || text.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return None;
    }
    Some(text.chars().take(limit).collect())
}

fn diagnostics(log: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut bytes = 0;
    for raw in log.lines().rev().filter(|line| line.len() < 4096) {
        let line = ANSI.replace_all(raw, "");
        let line = line
            .split_once(' ')
            .filter(|(s, _)| s.ends_with('Z') && s.contains('T'))
            .map_or(line.as_ref(), |(_, rest)| rest);
        if !DIAGNOSTIC.is_match(line) || line.contains("##[command]") || line.contains("##[group]")
        {
            continue;
        }
        if let Some(message) = clean(line, 320) {
            bytes += message.len();
            if bytes > 8 * 1024 {
                break;
            }
            if lines.last() != Some(&message) {
                lines.push(message);
            }
            if lines.len() == 32 {
                break;
            }
        }
    }
    lines.reverse();
    lines
}

fn label(value: &Value, key: &str) -> Option<String> {
    clean(value[key].as_str()?, 150)
}

fn run_row(v: &Value) -> Result<Value> {
    Ok(
        json!({"id":number(v,"id")?,"name":label(v,"name"),"branch":label(v,"head_branch"),
        "sha":v["head_sha"],"attempt":number(v,"run_attempt")?,"status":v["status"],"conclusion":v["conclusion"],
        "event":v["event"],"updated":v["updated_at"]}),
    )
}

fn assets(value: &Value, field: &str) -> Vec<Value> {
    value[field].as_array().into_iter().flatten().take(100).map(|v| {
        let size = v["size_in_bytes"].as_u64().or_else(|| v["size"].as_u64());
        let digest = v["digest"].as_str().and_then(|s| s.strip_prefix("sha256:"))
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        json!({"id":v["id"],"name":label(v,"name"),"bytes":size,"digest":digest,
            "expired":v["expired"] == true,"verifiable":v["expired"] != true && digest.is_some() && size.is_some_and(|n| n <= MAX_ASSET)})
    }).collect()
}

fn asset_size(metadata: &Value, id: u64, archive: bool, expected: &str) -> Result<u64> {
    let digest = required(metadata, "digest")?
        .strip_prefix("sha256:")
        .context("No SHA-256 published")?;
    ensure!(
        metadata["id"] == id
            && expected.len() == 64
            && expected.bytes().all(|b| b.is_ascii_hexdigit())
            && digest == expected
            && (!archive || metadata["expired"] == false),
        "Artifact changed or expired; refresh"
    );
    let size = metadata[if archive { "size_in_bytes" } else { "size" }]
        .as_u64()
        .context("Missing asset size")?;
    ensure!(size <= MAX_ASSET, "Artifact exceeds 1 GiB");
    Ok(size)
}

impl Checkout {
    fn api_command(&self, endpoint: &str) -> Result<CommandSpec> {
        let mut env = self.env.clone();
        env.insert("GH_PROMPT_DISABLED".into(), "1".into());
        env.insert("GH_NO_UPDATE_NOTIFIER".into(), "1".into());
        env.insert("GH_PAGER".into(), String::new());
        let mut path = format!("repos/{}", self.slug()?);
        if !endpoint.is_empty() {
            path.push('/');
            path.push_str(endpoint);
        }
        Ok(CommandSpec {
            program: "gh".into(),
            cwd: Some(self.root.clone()),
            env,
            clear_env: false,
            args: vec!["api".into(), "--hostname".into(), "github.com".into(), path],
        })
    }

    async fn fetch(&self, endpoint: &str, limit: usize) -> Result<Vec<u8>> {
        let output = process::run(
            self.api_command(endpoint)?,
            limit,
            Duration::from_secs(22),
            self.cancel.clone(),
        )
        .await
        .map_err(|_| anyhow::anyhow!(CLI_ERROR))?;
        ensure!(output.status == 0, CLI_ERROR);
        Ok(output.stdout)
    }

    pub(super) async fn api(&self, endpoint: &str) -> Result<Value> {
        serde_json::from_slice(&self.fetch(endpoint, 6 << 20).await?)
            .context("Invalid GitHub reply")
    }

    pub(super) async fn repository_id(&self) -> Result<u64> {
        let repo = self.api("").await?;
        ensure!(
            required(&repo, "full_name")?.eq_ignore_ascii_case(self.slug()?),
            "GitHub repository moved; update origin and review again"
        );
        number(&repo, "id")
    }

    pub(super) async fn post(&self, endpoint: &str, body: Option<&Value>) -> Result<()> {
        let mut spec = self.api_command(endpoint)?;
        spec.args
            .extend(["--method".into(), "POST".into(), "--silent".into()]);
        if body.is_some() {
            spec.args.extend(["--input".into(), "-".into()]);
        }
        let (child, mut stdout) = ManagedProcess::spawn(spec).await.context(CLI_ERROR)?;
        if let Some(body) = body {
            child.write_json(body).await?;
        }
        child.close_stdin().await?;
        tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await?;
        ensure!(
            child.wait().await? == 0,
            "GitHub did not confirm the operation. Refresh and inspect the run, permissions and inputs before retrying."
        );
        Ok(())
    }

    pub(super) async fn runs(&self) -> Result<Value> {
        let data = self.api("actions/runs?per_page=15").await?;
        let runs = data["workflow_runs"]
            .as_array()
            .context("Missing Actions runs")?
            .iter()
            .take(15)
            .map(run_row)
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"runs":runs}))
    }

    pub(super) async fn run(&self, run: u64) -> Result<Value> {
        let endpoint = format!("actions/runs/{run}");
        let raw = self.api(&endpoint).await?;
        ensure!(raw["id"] == run, "GitHub returned a different run");
        let attempt = number(&raw, "run_attempt")?;
        let jobs_path = format!("{endpoint}/attempts/{attempt}/jobs?per_page=100");
        let assets_path = format!("{endpoint}/artifacts?per_page=100");
        let (jobs, archives) = tokio::try_join!(self.api(&jobs_path), self.api(&assets_path))?;
        let rows: Vec<_> = jobs["jobs"].as_array().context("Missing Actions jobs")?.iter().take(100).map(|job| {
            let steps = job["steps"].as_array().map(Vec::as_slice).unwrap_or_default();
            let step = steps.iter().find(|s| s["conclusion"] == "failure" || s["status"] == "in_progress");
            json!({"id":job["id"],"name":label(job,"name"),"status":job["status"],"conclusion":job["conclusion"],
                "done":steps.iter().filter(|s| s["status"] == "completed").count(),"total":steps.len(),
                "step":step.and_then(|s| label(s,"name"))})
        }).collect();
        Ok(
            json!({"run":run_row(&raw)?,"jobs":rows,"count":jobs["total_count"],"assets":assets(&archives,"artifacts"),"assetCount":archives["total_count"]}),
        )
    }

    pub(super) async fn failed_run(&self, run: u64) -> Result<Value> {
        let value = self.api(&format!("actions/runs/{run}")).await?;
        ensure!(
            value["id"] == run
                && value["status"] == "completed"
                && value["conclusion"] == "failure",
            "Only completed failed runs can be retried"
        );
        run_row(&value)
    }

    pub(super) async fn recovery_run(&self, run: u64) -> Result<Value> {
        let value = self.api(&format!("actions/runs/{run}")).await?;
        ensure!(
            value["id"] == run
                && value["status"] == "completed"
                && value["path"] == format!(".github/workflows/{}", super::workflow::NATIVE)
                && value["event"] == "workflow_dispatch"
                && value["head_repository"]["full_name"] == super::NATIVE_REPO,
            "Recovery requires a completed canonical Native Release run"
        );
        run_row(&value)
    }

    pub(super) async fn logs(&self, run: u64, job: u64) -> Result<Value> {
        let endpoint = format!("actions/jobs/{job}");
        let info = self.api(&endpoint).await?;
        ensure!(
            info["run_id"] == run && info["conclusion"] == "failure",
            "Select a failed job from this run"
        );
        let bytes = self.fetch(&format!("{endpoint}/logs"), 16 << 20).await?;
        let lines = diagnostics(&String::from_utf8_lossy(&bytes));
        Ok(
            json!({"run":run,"job":job,"name":label(&info,"name"),"sha":info["head_sha"],"diagnostics":lines}),
        )
    }

    pub(super) async fn history(&self) -> Result<Value> {
        let response = self.api("releases?per_page=8").await?;
        let rows: Vec<_> = response.as_array().context("Missing release history")?.iter().take(8).map(|v| {
            json!({"id":v["id"],"tag":label(v,"tag_name"),"draft":v["draft"],"pre":v["prerelease"],
                "published":v["published_at"],"assets":assets(v,"assets"),"assetCount":v["assets"].as_array().map(Vec::len)})
        }).collect();
        Ok(json!({"releases":rows}))
    }

    pub(super) async fn compare(&self, input: &Value) -> Result<Value> {
        let base = required(input, "base")?;
        let head = required(input, "head")?;
        ensure!(base != head, "Select two different versions");
        for tag in [base, head] {
            ensure!(
                tag.len() <= 100
                    && !tag.contains("..")
                    && tag
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                "Unsupported release tag"
            );
        }
        let response = self
            .api(&format!("compare/{base}...{head}?per_page=30"))
            .await?;
        let changes: Vec<_> = response["commits"]
            .as_array()
            .context("Missing commits")?
            .iter()
            .take(30)
            .filter_map(|c| {
                let subject = c["commit"]["message"].as_str()?.lines().next()?;
                clean(subject, 180)
            })
            .collect();
        Ok(
            json!({"base":base,"head":head,"ahead":response["ahead_by"],"behind":response["behind_by"],"changes":changes}),
        )
    }

    pub(super) async fn verify(&self, input: &Value) -> Result<Value> {
        let id = number(input, "asset")?;
        let (endpoint, archive) = match required(input, "source")? {
            "run" => (format!("actions/artifacts/{id}"), true),
            "release" => (format!("releases/assets/{id}"), false),
            _ => bail!("Unknown asset source"),
        };
        let metadata = self.api(&endpoint).await?;
        let expected = required(input, "digest")?;
        let size = asset_size(&metadata, id, archive, expected)?;
        let mut spec = if archive {
            self.api_command(&format!("{endpoint}/zip"))?
        } else {
            self.api_command(&endpoint)?
        };
        if !archive {
            spec.args
                .extend(["--header".into(), "Accept: application/octet-stream".into()]);
        }
        let (child, mut stream) = ManagedProcess::spawn(spec).await.context(CLI_ERROR)?;
        child.close_stdin().await?;
        let mut hasher = Sha256::new();
        let mut count = 0u64;
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let length = stream.read(&mut buffer).await?;
            if length == 0 {
                break;
            }
            count += length as u64;
            ensure!(
                count <= size,
                "Download exceeded the published size; refresh the artifact"
            );
            hasher.update(&buffer[..length]);
        }
        ensure!(child.wait().await? == 0, CLI_ERROR);
        let current = self.api(&endpoint).await?;
        ensure!(
            asset_size(&current, id, archive, expected)? == size,
            "Artifact size changed during verification; refresh"
        );
        let actual = hex::encode(hasher.finalize());
        Ok(
            json!({"asset":id,"name":label(&current,"name"),"bytes":count,"expected":expected,"actual":actual,
            "verified":actual.eq_ignore_ascii_case(expected) && count == size}),
        )
    }

    pub(super) async fn publish_scope(&self, input: &Value) -> Result<Value> {
        ensure!(
            !self.canonical(),
            "Use the repository release workflow for native publication"
        );
        if self.collection().await?.is_some() {
            let workflow = format!(".github/workflows/{}", super::workflow::NATIVE);
            ensure!(
                self.git(&["ls-tree", "--name-only", &self.sha, "--", &workflow])
                    .await?
                    .is_empty(),
                "Use the repository release workflow for native publication"
            );
        }
        let version = version(input, false)?;
        let tag = format!("v{version}");
        let notes = required(input, "notes")?;
        ensure!(
            notes.len() <= 12 * 1024
                && notes
                    .lines()
                    .all(|s| s.trim().is_empty() || clean(s, 4096).is_some()),
            "Check release notes for sensitive data or overlong text"
        );
        ensure!(
            self.tag_commit(&tag).await? == self.sha,
            "Push the matching version tag before publishing"
        );
        Ok(
            json!({"tag_name":tag,"target_commitish":self.sha,"name":tag,"body":notes,"draft":false,"prerelease":!version.pre.is_empty()}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_excerpt_excludes_masked_credentials_commands_and_ansi() {
        let log = "2026-01-08T10:00:00Z ##[command]echo failed\nfailed token=abc\nerror: ghp_abc\nerror: sk-abcdefghijklmn\nerror: ***\nerror: https://user:pass@host\nunrelated\n\x1b[31merror[E0308]: mismatched types\x1b[0m";
        assert_eq!(diagnostics(log), ["error[E0308]: mismatched types"]);
    }

    #[test]
    fn refreshed_artifact_must_still_identify_the_reviewed_bytes() {
        let digest = "a".repeat(64);
        let mut asset =
            json!({"id":7,"size_in_bytes":4,"expired":false,"digest":format!("sha256:{digest}")});
        assert_eq!(asset_size(&asset, 7, true, &digest).unwrap(), 4);
        assert!(asset_size(&asset, 8, true, &digest).is_err());
        assert!(asset_size(&asset, 7, true, &"b".repeat(64)).is_err());
        asset["expired"] = json!(true);
        assert!(asset_size(&asset, 7, true, &digest).is_err());
    }

    #[test]
    fn expired_and_unsigned_assets_are_not_verifiable() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let values = assets(
            &json!({"artifacts":[{"digest":digest,"expired":true,"size_in_bytes":3},{"size_in_bytes":5},{"digest":digest,"size_in_bytes":3}]}),
            "artifacts",
        );
        assert_eq!(
            values
                .iter()
                .map(|v| v["verifiable"].as_bool().unwrap())
                .collect::<Vec<_>>(),
            [false, false, true]
        );
    }
}
