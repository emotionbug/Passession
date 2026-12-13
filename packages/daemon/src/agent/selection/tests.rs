use super::*;
use std::{fs, process::Command};

fn plan(files: &[(&str, &str)], changed: &[&str]) -> Plan {
    let mut tree = Checkout::default();
    tree.sources.extend(
        files
            .iter()
            .map(|(path, text)| ((*path).into(), (*text).into())),
    );
    tree.changed
        .extend(changed.iter().map(|path| (*path).into()));
    graph::select(tree, true, &["test".into()], 12, &CancellationToken::new()).unwrap()
}

#[test]
fn selects_one_transitive_pytest_target_and_keeps_unrelated_changes_visible() {
    let plan = plan(
        &[
            ("src/store/math.py", "def price(): pass"),
            ("src/store/tax.py", "def rate(): pass"),
            (
                "src/store/cart.py",
                "from .math import price\nfrom . import tax\nfrom .checkout import charge",
            ),
            ("src/store/checkout.py", "from .cart import total"),
            ("tests/test_cart.py", "from store.checkout import charge"),
            ("tests/test_price.py", "import store.math"),
            (
                "tests/test_help.py",
                "# import store.tax\n'''from store.cart import total'''",
            ),
            ("README.md", "changed"),
        ],
        &["src/store/math.py", "src/store/tax.py", "README.md"],
    );
    assert_eq!(plan.selected.len(), 1);
    assert!(
        plan.selected[0]
            .command
            .ends_with("-m pytest -q tests/test_cart.py")
    );
    assert_eq!(
        plan.selected[0].reasons[0].chain,
        [
            "tests/test_cart.py",
            "src/store/checkout.py",
            "src/store/cart.py",
            "src/store/math.py"
        ]
    );
    assert_eq!(
        plan.selected[0].reasons[1].chain.last().unwrap(),
        "src/store/tax.py"
    );
    assert_eq!(plan.gaps, ["README.md"]);
}

#[test]
fn resolves_reexports_typescript_js_specifiers_and_deleted_sources() {
    let files = [
        ("package.json", r#"{"scripts":{"test":"jest"}}"#),
        ("src/api/index.ts", "export {parse} from '../codec.js';"),
        ("tests/io.test.ts", "import {parse} from '../src/api';"),
        (
            "tests/bogus.test.ts",
            "// require('../src/codec');\nconst s = \"from '../src/codec'\";",
        ),
    ];
    let impact = plan(&files, &["src/codec.ts"]);
    assert_eq!(
        impact.selected[0].command,
        "npm test -- --runTestsByPath tests/io.test.ts"
    );
    assert_eq!(
        impact.selected[0].reasons[0].chain,
        ["tests/io.test.ts", "src/api/index.ts", "src/codec.ts"]
    );
    let mut unsupported = files;
    unsupported[0].1 = r#"{"scripts":{"test":"jest && echo started"}}"#;
    let impact = plan(&unsupported, &["src/codec.ts"]);
    assert!(impact.selected.is_empty());
    assert_eq!(impact.gaps, ["src/codec.ts"]);
}

#[test]
fn rust_matches_inline_modules_and_cross_crate_integration_targets() {
    let files = [
        ("Cargo.toml", "[workspace]\nmembers = ['core', 'ui']"),
        ("core/Cargo.toml", "[package]\nname='core-lib'"),
        ("core/src/lib.rs", "pub mod auth;"),
        ("core/src/auth.rs", "pub fn login() {}"),
        ("ui/Cargo.toml", "[package]\nname='ui'"),
        ("ui/src/lib.rs", "pub mod panel;"),
        ("ui/src/panel.rs", "use core_lib::auth::login;"),
        (
            "ui/tests/session.rs",
            "use ui::panel::show;\n#[test] fn opens() {}",
        ),
        (
            "ui/src/account.rs",
            "#[cfg(test)] mod tests { #[tokio::test] async fn paid() {} }",
        ),
    ];
    let impact = plan(&files, &["core/src/auth.rs", "ui/src/account.rs"]);
    assert_eq!(impact.selected.len(), 2);
    assert_eq!(
        impact.selected[0].command,
        "cargo test -p ui --lib account::"
    );
    assert_eq!(
        impact.selected[1].command,
        "cargo test -p ui --test session"
    );
    assert_eq!(
        impact.selected[1].reasons[0].chain,
        ["ui/tests/session.rs", "ui/src/panel.rs", "core/src/auth.rs"]
    );
}

#[test]
fn filename_hints_never_cross_ambiguous_names_or_become_arguments() {
    let files = [
        ("src/pay.py", ""),
        ("tests/test_pay.py", ""),
        ("tests/test_x;pwd.py", ""),
    ];
    let impact = plan(&files, &["src/pay.py", "tests/test_x;pwd.py"]);
    assert_eq!(impact.selected.len(), 1);
    assert!(impact.selected[0].reasons[0].inferred);
    assert_eq!(impact.gaps, ["tests/test_x;pwd.py"]);
    let mut both = files.to_vec();
    both.push(("other/pay.py", ""));
    assert_eq!(plan(&both, &["src/pay.py"]).gaps, ["src/pay.py"]);
}

#[tokio::test]
async fn scan_keeps_staging_and_moves_scoped_and_invalidates_on_live_edits() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().canonicalize()?;
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(&repo)
            .args([
                "-c",
                "user.name=Selection",
                "-c",
                "user.email=selection@example.invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    let root = repo.join("app");
    fs::create_dir(&root)?;
    fs::write(root.join("old.py"), "def order(): pass\n")?;
    fs::write(root.join("cart.py"), "# before\n")?;
    git(&["add", "app"]);
    let cancel = CancellationToken::new();
    assert!(checkout(&root, &cancel).await?.changed.contains("old.py"));
    git(&["commit", "-qm", "initial"]);
    git(&["mv", "app/old.py", "app/new.py"]);
    fs::write(root.join("cart.py"), "# after\n")?;
    fs::write(root.join("test_order.py"), "import new\n")?;
    fs::write(root.join(".env"), "secret")?;
    fs::write(repo.join("other.py"), "")?;
    #[cfg(unix)]
    {
        // A passive scan must not call status, diff-files or other commands
        // that invoke repository programs on unstaged worktree contents.
        git(&[
            "config",
            "filter.selection.clean",
            "touch scan-ran-filter; cat",
        ]);
        fs::write(root.join(".gitattributes"), "cart.py filter=selection\n")?;
        std::os::unix::fs::symlink(&repo, root.join("linked"))?;
    }
    let before = checkout(&root, &cancel).await?;
    assert_eq!(
        before.changed.into_iter().collect::<Vec<_>>(),
        ["cart.py", "new.py", "old.py", "test_order.py"]
    );
    assert!(!before.digests.contains_key(".env"));
    assert!(!repo.join("scan-ran-filter").exists());
    assert!(!root.join("scan-ran-filter").exists());
    assert!(!before.digests.contains_key("linked"));
    fs::write(root.join("test_order.py"), "import cart\n")?;
    let after = checkout(&root, &cancel).await?;
    assert_ne!(before.revision, after.revision);
    cancel.cancel();
    assert!(checkout(&root, &cancel).await.is_err());
    Ok(())
}
