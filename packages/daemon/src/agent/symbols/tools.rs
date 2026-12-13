use super::CHANGED;
use anyhow::{Context, Result, ensure};
use paseo_client::process::CommandSpec;
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Language {
    Rust,
    TypeScript,
    Cpp,
}

impl Language {
    pub(super) fn for_path(path: &str) -> Option<Self> {
        Some(match path.rsplit_once('.')?.1 {
            "rs" => Self::Rust,
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Self::TypeScript,
            "c" | "cpp" | "h" | "hpp" => Self::Cpp,
            _ => return None,
        })
    }

    pub(super) fn id(self, path: &str) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript if path.ends_with(".tsx") => "typescriptreact",
            Self::TypeScript if path.ends_with(".jsx") => "javascriptreact",
            Self::TypeScript if path.ends_with(".ts") => "typescript",
            Self::TypeScript => "javascript",
            Self::Cpp if path.ends_with(".c") => "c",
            Self::Cpp => "cpp",
        }
    }

    pub(super) fn server(self) -> &'static str {
        match self {
            Self::Rust => "rust-analyzer",
            Self::TypeScript => "typescript-language-server",
            Self::Cpp => "clangd",
        }
    }
}

#[derive(Debug, PartialEq)]
struct Identity {
    target: PathBuf,
    size: u64,
    modified: SystemTime,
}

#[derive(Debug, PartialEq)]
pub(super) struct Tool {
    pub(super) language: Language,
    pub(super) executable: PathBuf,
    binary: Identity,
    path: String,
    script: Option<Identity>,
    tsserver: Option<Identity>,
}

fn outside(path: &Path, checkout: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.starts_with(checkout) {
        return None;
    }
    path.canonicalize()
        .ok()
        .filter(|p| !p.starts_with(checkout))
}

fn identity(path: &Path, checkout: &Path, executable: bool) -> Option<Identity> {
    let target = outside(path, checkout)?;
    let meta = fs::metadata(&target).ok()?;
    if !meta.is_file() {
        return None;
    }
    if executable {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                return None;
            }
        }
        #[cfg(windows)]
        if !target.extension()?.to_str()?.eq_ignore_ascii_case("exe") {
            return None;
        }
    }
    Some(Identity {
        target,
        size: meta.len(),
        modified: meta.modified().ok()?,
    })
}

impl Tool {
    pub(super) fn resolve(language: Language, checkout: &Path) -> Result<Self> {
        let path = env::var_os("PATH").unwrap_or_default();
        let dirs: Vec<_> = env::split_paths(&path)
            .take(128)
            .filter_map(|p| outside(&p, checkout))
            .collect();
        let path = env::join_paths(&dirs)
            .context("symbols.noPath")?
            .into_string()
            .map_err(|_| anyhow::anyhow!("symbols.noPath"))?;
        let find = |name: &str| {
            let file = format!("{name}{}", env::consts::EXE_SUFFIX);
            dirs.iter().find_map(|dir| {
                let candidate = dir.join(&file);
                // Preserve argv[0] for rustup proxies, but pin their real target too.
                identity(&candidate, checkout, true).map(|id| (candidate, id))
            })
        };
        let (executable, binary) = match language {
            Language::Rust => find(language.server()).context("symbols.noRust")?,
            Language::Cpp => find(language.server()).context("symbols.noClang")?,
            Language::TypeScript => find("node").context("symbols.noTs")?,
        };
        let mut script = None;
        let mut tsserver = None;
        if language == Language::TypeScript {
            // Use npm's installed JS entry directly, never a .cmd wrapper, npx,
            // a workspace tsserver, or a package manager that can download tools.
            for dir in &dirs {
                let marker = if cfg!(windows) {
                    "typescript-language-server.cmd"
                } else {
                    "typescript-language-server"
                };
                let Some(wrapper) = outside(&dir.join(marker), checkout) else {
                    continue;
                };
                for modules in [
                    dir.join("node_modules"),
                    dir.join("../lib/node_modules"),
                    dir.join(".."),
                    dir.join("../share/nodejs"),
                ] {
                    if let Some(cli) = identity(
                        &modules.join("typescript-language-server/lib/cli.mjs"),
                        checkout,
                        false,
                    ) && (cfg!(windows) || cli.target == wrapper)
                        && let Some(server) =
                            identity(&modules.join("typescript/lib/tsserver.js"), checkout, false)
                    {
                        script = Some(cli);
                        tsserver = Some(server);
                        break;
                    }
                }
                if script.is_some() {
                    break;
                }
            }
            ensure!(script.is_some(), "symbols.noTs");
        }
        Ok(Self {
            language,
            executable,
            binary,
            path,
            script,
            tsserver,
        })
    }

    pub(super) fn entry(&self) -> &Path {
        self.script.as_ref().map_or(&self.executable, |s| &s.target)
    }

    pub(super) fn tsserver(&self) -> Option<&Path> {
        self.tsserver.as_ref().map(|s| s.target.as_path())
    }

    pub(super) fn command(&self, root: &Path, checkout: &Path) -> Result<CommandSpec> {
        let home = root.parent().context(CHANGED)?.to_str().context(CHANGED)?;
        let args = match self.language {
            Language::Rust => vec![],
            Language::TypeScript => vec![
                self.entry().to_str().context(CHANGED)?.into(),
                "--stdio".into(),
            ],
            Language::Cpp => vec![
                "--enable-config=false".into(),
                "--clang-tidy=false".into(),
                "--pch-storage=memory".into(),
                "--background-index=true".into(),
                "--limit-references=128".into(),
                "-j=2".into(),
                format!("--compile-commands-dir={}", root.display()),
            ],
        };
        let mut vars = std::collections::BTreeMap::from([
            ("PATH".into(), self.path.clone()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
            ("RUSTUP_AUTO_INSTALL".into(), "0".into()),
        ]);
        for key in [
            "HOME",
            "USERPROFILE",
            "TEMP",
            "TMP",
            "TMPDIR",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
        ] {
            vars.insert(key.into(), home.into());
        }
        if self.language == Language::Rust {
            let rustup = env::var_os("RUSTUP_HOME")
                .map(PathBuf::from)
                .or_else(|| dirs::home_dir().map(|p| p.join(".rustup")));
            if let Some(path) = rustup.and_then(|p| outside(&p, checkout)) {
                vars.insert("RUSTUP_HOME".into(), path.to_str().context(CHANGED)?.into());
            }
        }
        #[cfg(windows)]
        if let Ok(dir) = env::var("SystemRoot") {
            vars.insert("SystemRoot".into(), dir);
        }
        Ok(CommandSpec {
            program: self.executable.to_str().context(CHANGED)?.into(),
            args,
            cwd: Some(root.to_owned()),
            env: vars,
            clear_env: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbols_approval_cannot_cross_connections_or_be_replayed() -> Result<()> {
        use super::super::{Plan, Registry};
        use tokio_util::sync::CancellationToken;

        let root = tempfile::tempdir()?;
        let checkout = root.path().canonicalize()?;
        let executable = env::current_exe()?;
        let binary = identity(&executable, &checkout, true).context("test executable")?;
        let plan = Plan {
            root: checkout.clone(),
            checkout,
            path: "main.c".to_owned(),
            revision: "r1".to_owned(),
            symbol: "main".to_owned(),
            point: None,
            tool: Tool {
                language: Language::Cpp,
                executable,
                binary,
                path: String::new(),
                script: None,
                tsserver: None,
            },
        };
        let mut registry = Registry::default();
        let token = registry.issue([1; 32], plan)?;
        let cancel = CancellationToken::new();
        assert!(registry.start([2; 32], token, cancel.clone()).is_err());
        registry.start([1; 32], token, cancel.clone())?;
        assert!(registry.start([1; 32], token, cancel.clone()).is_err());
        registry.cancel([2; 32], token);
        assert!(!cancel.is_cancelled());
        registry.cancel([1; 32], token);
        assert!(cancel.is_cancelled());
        Ok(())
    }

    #[test]
    fn symbol_server_paths_exclude_checkout_and_relative_entries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let checkout = dir.path().join("project");
        fs::create_dir(&checkout)?;
        let fake = checkout.join("clangd");
        fs::write(&fake, "do not run")?;
        assert!(outside(&fake, &checkout).is_none());
        assert!(outside(Path::new("."), &checkout).is_none());
        #[cfg(unix)]
        {
            let proxy = dir.path().join("proxy");
            std::os::unix::fs::symlink(&fake, &proxy)?;
            assert!(outside(&proxy, &checkout.canonicalize()?).is_none());
        }
        Ok(())
    }
}
