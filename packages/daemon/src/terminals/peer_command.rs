//! One noninteractive command on behalf of a connected daemon. The shell has
//! the daemon's OS permissions, and Unix ownership covers descendants that
//! stay in its process group.

use anyhow::{Context, Result, anyhow, bail};
use psess_client::process::{CommandSpec, ManagedProcess};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

const OUTPUT_LIMIT: usize = 64 * 1024;
const PIPE_CLEANUP_LIMIT: Duration = Duration::from_secs(2);

/// Returns the child's exit code, including nonzero exits. On Unix a signal
/// has no numeric exit code. A deadline also returns a null exit code, with
/// `timedOut` set; a cancellation is an error and does not yield a result.
/// Each pipe retains its first 64 KiB (decoded lossily as UTF-8). Truncation
/// means bytes were discarded or EOF could not be collected during cleanup.
/// There is no retry on failure, timeout, or cancellation.
pub(super) async fn run(
    cwd: &Path,
    command: &str,
    timeout_seconds: u64,
    cancel: CancellationToken,
) -> Result<Value> {
    if !cwd.is_absolute() {
        bail!("Remote command requires an absolute working directory");
    }
    if command.contains('\0') {
        bail!("Remote command contains a NUL character");
    }
    if !(1..=120).contains(&timeout_seconds) {
        bail!("Remote command timeout must be between 1 and 120 seconds");
    }
    let spec = shell(cwd, command)?;
    if cancel.is_cancelled() {
        bail!("Remote command cancelled before spawn");
    }
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let (process, stdout, stderr) = ManagedProcess::spawn_with_null_stdin(spec).await?;
    let mut output = Capture::default();
    let mut errors = Capture::default();
    let result = {
        let operation = async {
            let ((), (), status) = tokio::try_join!(
                output.drain(stdout),
                errors.drain(stderr),
                process.wait_status(),
            )?;
            Ok(status)
        };
        tokio::pin!(operation);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(anyhow!("Remote command cancelled")),
            _ = sleep_until(deadline) => {
                // Terminate and continue draining together. Even a writer
                // outside the owned tree cannot hold this request open forever.
                let (stopped, drained) = tokio::join!(
                    process.terminate(Duration::ZERO),
                    timeout(PIPE_CLEANUP_LIMIT, &mut operation),
                );
                stopped.context("cleaning up timed-out remote command")?;
                if let Ok(drained) = drained {
                    drained?;
                }
                Ok(None)
            }
            result = &mut operation => result.map(Some),
        }
    };
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            if let Err(cleanup) = process.terminate(Duration::ZERO).await {
                return Err(error.context(format!("Remote command cleanup failed: {cleanup:#}")));
            }
            return Err(error);
        }
    };
    if cancel.is_cancelled() {
        bail!("Remote command cancelled");
    }
    let (stdout, stdout_truncated) = output.finish();
    let (stderr, stderr_truncated) = errors.finish();
    Ok(json!({
        "exitCode": status.and_then(|status| status.code()),
        "stdout": stdout,
        "stderr": stderr,
        "stdoutTruncated": stdout_truncated,
        "stderrTruncated": stderr_truncated,
        "timedOut": status.is_none(),
    }))
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
    eof: bool,
}

impl Capture {
    async fn drain(&mut self, mut reader: impl AsyncRead + Unpin) -> Result<()> {
        let mut buffer = [0; 8192];
        loop {
            let read = reader
                .read(&mut buffer)
                .await
                .context("reading command output")?;
            if read == 0 {
                self.eof = true;
                return Ok(());
            }
            let retained = read.min(OUTPUT_LIMIT - self.bytes.len());
            let needed = self.bytes.len() + retained;
            let capacity = self.bytes.capacity();
            if needed > capacity {
                let capacity = (2 * capacity).max(needed).min(OUTPUT_LIMIT);
                self.bytes.reserve_exact(capacity - self.bytes.len());
            }
            self.bytes.extend_from_slice(&buffer[..retained]);
            self.truncated |= read > retained;
        }
    }

    fn finish(self) -> (String, bool) {
        let text = String::from_utf8(self.bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
        (text, self.truncated || !self.eof)
    }
}

#[cfg(unix)]
fn shell(cwd: &Path, command: &str) -> Result<CommandSpec> {
    Ok(CommandSpec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), command.into()],
        cwd: Some(cwd.to_owned()),
        env: [("PATH".into(), "/usr/bin:/bin".into())].into(),
        clear_env: true,
    })
}

#[cfg(windows)]
fn shell(cwd: &Path, command: &str) -> Result<CommandSpec> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut buffer = vec![0u16; 260];
    let system = loop {
        let size =
            unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if size == 0 {
            return Err(std::io::Error::last_os_error())
                .context("locating Windows system directory");
        }
        if size < buffer.len() {
            break PathBuf::from(OsString::from_wide(&buffer[..size]));
        }
        buffer.resize(size + 1, 0);
    };
    let powershell = system.join(r"WindowsPowerShell\v1.0");
    let root = system
        .parent()
        .context("Windows system directory has no parent")?;
    let text = |value: OsString| {
        value
            .into_string()
            .map_err(|_| anyhow!("Windows system path is not Unicode"))
    };
    let root = text(root.as_os_str().to_owned())?;
    let path = text(std::env::join_paths([
        system.as_path(),
        powershell.as_path(),
    ])?)?;
    // Windows PowerShell takes -EncodedCommand in UTF-16LE. Encoding passes
    // the supplied script without argv quoting or joining rewriting its text.
    let utf16: Vec<_> = command.encode_utf16().flat_map(u16::to_le_bytes).collect();
    Ok(CommandSpec {
        program: text(powershell.join("powershell.exe").into_os_string())?,
        args: vec![
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-EncodedCommand".into(),
            STANDARD.encode(utf16),
        ],
        cwd: Some(cwd.to_owned()),
        // PowerShell runs a file as a program, waiting for it and capturing its
        // output and exit code, only when PATHEXT lists its extension; otherwise it
        // opens the file through the shell and returns at once.
        env: [
            ("Path".into(), path),
            (
                "PATHEXT".into(),
                ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC".into(),
            ),
            ("SystemRoot".into(), root.clone()),
            ("WINDIR".into(), root),
        ]
        .into(),
        clear_env: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_multiline_in_exact_cwd_without_input_and_keeps_streams_separate() {
        let fixture = tempfile::tempdir().unwrap();
        let cwd = fixture.path().join("with spaces");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("marker.txt"), "fixture\n").unwrap();
        #[cfg(unix)]
        let command = r#"if IFS= read -r line; then exit 99; fi
IFS= read -r marker < marker.txt || exit 98
printf '%s' "$marker"
printf '%s' 'separate' >&2
exit 7"#;
        #[cfg(windows)]
        let command = r#"if ([Console]::Read() -ne -1) { exit 99 }
[Console]::Out.Write((Get-Content -LiteralPath marker.txt -TotalCount 1))
[Console]::Error.Write('separate')
exit 7"#;
        let result = run(&cwd, command, 5, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            result,
            json!({
                "exitCode": 7, "stdout": "fixture", "stderr": "separate",
                "stdoutTruncated": false, "stderrTruncated": false, "timedOut": false,
            })
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn signal_is_not_an_exit_code_or_timeout() {
        let fixture = tempfile::tempdir().unwrap();
        let result = run(
            fixture.path(),
            r#"kill -TERM "$$""#,
            5,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result["exitCode"], Value::Null);
        assert_eq!(result["timedOut"], false);
    }

    #[tokio::test]
    async fn deadline_preserves_output_and_closes_inherited_pipes() {
        let fixture = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let command = "printf started; sleep 30 & wait";
        #[cfg(windows)]
        let command = r#"[Console]::Out.Write('started')
& "$PSHOME\powershell.exe" -NoProfile -NonInteractive -Command 'Start-Sleep -Seconds 30'"#;
        let result = run(fixture.path(), command, 2, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result["exitCode"], Value::Null);
        assert_eq!(result["stdout"], "started");
        assert_eq!(result["stdoutTruncated"], false);
        assert_eq!(result["stderrTruncated"], false);
        assert_eq!(result["timedOut"], true);
    }

    #[tokio::test]
    async fn cancellation_stops_a_running_command() {
        let fixture = tempfile::tempdir().unwrap();
        let marker = fixture.path().join("started.txt");
        let cancel = CancellationToken::new();
        #[cfg(unix)]
        let command = "printf ready > started.txt; sleep 30 & wait";
        #[cfg(windows)]
        let command = "Set-Content -LiteralPath started.txt -Value ready\nStart-Sleep -Seconds 30";
        let (result, ready) = timeout(Duration::from_secs(8), async {
            tokio::join!(run(fixture.path(), command, 30, cancel.clone()), async {
                let ready = timeout(Duration::from_secs(5), async {
                    while !marker.is_file() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                cancel.cancel();
                ready
            })
        })
        .await
        .unwrap();
        ready.unwrap();
        assert_eq!(result.unwrap_err().to_string(), "Remote command cancelled");
    }

    #[tokio::test]
    async fn drains_both_pipes_after_the_retention_limit() {
        let fixture = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let command = format!(
            r#"chunk='{}'
overflow='{}'
i=0
while [ "$i" -lt {} ]; do
    printf '%s' "$chunk"
    printf '%s' "$chunk" >&2
    i=$((i + 1))
done
i=0
while [ "$i" -lt {} ]; do
    printf '%s' "$overflow" >&2
    i=$((i + 1))
done
exit 11"#,
            "x".repeat(1024),
            "y".repeat(1024),
            OUTPUT_LIMIT / 1024,
            OUTPUT_LIMIT / 1024,
        );
        #[cfg(windows)]
        let command = format!(
            "[Console]::Out.Write('x' * {OUTPUT_LIMIT})\n\
             [Console]::Error.Write(('x' * {OUTPUT_LIMIT}) + ('y' * {OUTPUT_LIMIT}))\n\
             exit 11"
        );
        let result = run(fixture.path(), &command, 5, CancellationToken::new())
            .await
            .unwrap();
        let retained = "x".repeat(OUTPUT_LIMIT);
        assert_eq!(result["stdout"], retained.as_str());
        assert_eq!(result["stderr"], retained.as_str());
        assert_eq!(result["exitCode"], 11);
        assert_eq!(result["stdoutTruncated"], false);
        assert_eq!(result["stderrTruncated"], true);
        assert_eq!(result["timedOut"], false);
    }
}
