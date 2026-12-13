//! Resolve once to immutable objects. No checkout, temporary index, fetch,
//! hooks, text conversion, or user-provided revision expressions.
use super::{Query, Trace, changes};
use crate::git::command;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

const LIMIT: usize = 16 << 20;
const PATCH: &[&str] = &[
    "-p",
    "--relative",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--no-renames",
    "--ignore-submodules=all",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "-U0",
];

pub(super) struct Git<'a> {
    cwd: &'a Path,
    cancel: &'a CancellationToken,
    env: BTreeMap<String, String>,
}

fn oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn subject(raw: &str) -> &str {
    if changes::safe_text(raw).is_err() {
        return "";
    }
    &raw[..raw.floor_char_boundary(240.min(raw.len()))]
}

impl<'a> Git<'a> {
    pub(super) fn new(cwd: &'a Path, cancel: &'a CancellationToken) -> Result<Self> {
        for key in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
        ] {
            ensure!(
                std::env::var_os(key).is_none(),
                "Custom Git paths are not supported"
            );
        }
        Ok(Self {
            cwd,
            cancel,
            env: BTreeMap::from([
                ("GIT_NO_LAZY_FETCH".into(), "1".into()),
                ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
                ("GIT_LITERAL_PATHSPECS".into(), "1".into()),
            ]),
        })
    }

    async fn run(&self, args: &[&str], allow_one: bool, limit: usize) -> Result<Option<String>> {
        let mut cmd = [
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
            "-c",
            "diff.interHunkContext=0",
        ]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
        cmd.extend(args.iter().map(|s| s.to_string()));
        let out = command::run(
            self.cwd,
            &cmd,
            &self.env,
            self.cancel.clone(),
            limit,
            Duration::from_secs(12),
        )
        .await
        .context("Could not read Git history; narrow the range or file")?;
        if allow_one && out.status == 1 {
            return Ok(None);
        }
        ensure!(
            out.status == 0,
            "Git {} failed; check the local checkout and revision",
            args[0]
        );
        Ok(Some(match String::from_utf8(out.stdout) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        }))
    }

    async fn get(&self, args: &[&str], limit: usize) -> Result<String> {
        self.run(args, false, limit)
            .await?
            .context("Missing Git result")
    }

    pub(super) async fn head(&self) -> Result<String> {
        let head = self
            .get(&["rev-parse", "--verify", "HEAD^{commit}"], 128)
            .await?;
        let head = head.trim();
        ensure!(oid(head), "Invalid HEAD");
        Ok(head.into())
    }

    pub(super) async fn recent(&self, head: &str) -> Result<Vec<Value>> {
        let log = self
            .get(
                &[
                    "log",
                    "--first-parent",
                    "--max-count=24",
                    "--no-notes",
                    "--no-show-signature",
                    "--format=%H%x00%s",
                    head,
                    "--",
                ],
                128 << 10,
            )
            .await?;
        log.lines()
            .map(|line| {
                let (sha, name) = line.split_once('\0').context("Invalid Git record")?;
                ensure!(oid(sha), "Invalid Git object");
                Ok(json!({"sha":sha,"subject":subject(name)}))
            })
            .collect()
    }

    pub(super) async fn resolve(&self, good: &str, head: &str) -> Result<String> {
        ensure!(good.len() <= 256, "Invalid good revision");
        command::request_ref(good, "good revision")?;
        if good == "HEAD" {
            return Ok(head.into());
        }
        let reference = if oid(good) {
            ensure!(good.len() == head.len(), "Enter a full commit ID");
            good.to_ascii_lowercase()
        } else {
            // Do not let Git's DWIM priority silently prefer one of a tag and
            // a branch with the same name, or accept an abbreviated object ID.
            let mut found = None;
            for prefix in ["refs/heads/", "refs/tags/", "refs/remotes/"] {
                let name = if good.starts_with("refs/") {
                    if !good.starts_with(prefix) {
                        continue;
                    }
                    good.to_owned()
                } else {
                    format!("{prefix}{good}")
                };
                if self
                    .run(&["show-ref", "--verify", "--quiet", &name], true, 256)
                    .await?
                    .is_some()
                {
                    ensure!(found.is_none(), "Ambiguous good revision; use a full ref");
                    found = Some(name);
                }
            }
            found.context("Unknown good revision; use a local ref or full commit ID")?
        };
        let sha = self
            .get(
                &[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{reference}^{{commit}}"),
                ],
                128,
            )
            .await?;
        let sha = sha.trim();
        ensure!(
            oid(sha) && (!oid(good) || sha == reference),
            "Invalid good commit"
        );
        ensure!(
            self.run(&["merge-base", "--is-ancestor", sha, head], true, 128)
                .await?
                .is_some(),
            "Good revision is not an ancestor of HEAD"
        );
        Ok(sha.into())
    }

    // Even `git diff --no-ext-diff` can invoke configured clean/process
    // filters while comparing the checkout. Disable them for this read only.
    async fn disable_filters(&self) -> Result<Vec<String>> {
        let mut flags = Vec::new();
        if let Some(keys) = self
            .run(
                &[
                    "config",
                    "-z",
                    "--name-only",
                    "--get-regexp",
                    r"^filter\..*\.(clean|process)$",
                ],
                true,
                8192,
            )
            .await?
        {
            ensure!(!keys.contains('\u{fffd}'), "Unsupported Git filter name");
            for key in keys.split_terminator('\0') {
                let (driver, _) = key.rsplit_once('.').context("Invalid Git filter")?;
                flags.extend([
                    "-c".into(),
                    format!("{key}="),
                    "-c".into(),
                    format!("{driver}.required=false"),
                ]);
            }
        }
        Ok(flags)
    }

    pub(super) async fn trace(&self, query: &Query, good: &str, head: &str) -> Result<Trace> {
        let flags = self.disable_filters().await?;
        let scope = query.scope();
        let mut args = flags.iter().map(String::as_str).collect::<Vec<_>>();
        args.push("diff");
        args.extend_from_slice(PATCH);
        args.extend([head, "--", scope]);
        let working = self.get(&args, LIMIT).await?;
        let others = self
            .get(
                &[
                    "ls-files",
                    "-z",
                    "--others",
                    "--exclude-standard",
                    "--",
                    scope,
                ],
                1 << 20,
            )
            .await?;
        let range = format!("{good}..{head}");
        let mut args = vec![
            "log",
            "--no-notes",
            "--no-show-signature",
            "--topo-order",
            "--sparse",
            "--full-history",
            "--diff-merges=first-parent",
            "--max-count=129",
            "--format=%x00%H%x00%P%x00%s%x00",
        ];
        args.extend_from_slice(PATCH);
        args.extend([range.as_str(), "--", scope]);
        let history = self.get(&args, LIMIT).await?;
        let cwd = self.cwd.to_path_buf();
        let cancel = self.cancel.clone();
        let mut trace = Trace::new(query.clone(), head);
        tokio::task::spawn_blocking(move || {
            trace.working(&working, &others, &cwd, &cancel)?;
            let mut records = history.split('\0');
            ensure!(
                records.next().is_some_and(|s| s.trim().is_empty()),
                "Unexpected Git history"
            );
            while let Some(sha) = records.next() {
                ensure!(!cancel.is_cancelled(), "Request cancelled");
                if trace.scanned == 128 {
                    trace.partial = true;
                    break;
                }
                let parents = records.next().context("Missing Git parents")?;
                let title = records.next().context("Missing Git subject")?;
                let patch = records.next().context("Missing Git patch")?;
                ensure!(
                    oid(sha) && parents.split_whitespace().all(oid),
                    "Invalid Git history"
                );
                trace.commit(sha, parents, subject(title), patch, &cancel)?;
            }
            trace.finish();
            Ok(trace)
        })
        .await?
    }
}
