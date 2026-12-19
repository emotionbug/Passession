//! Windows executable resources (icon, VERSIONINFO, PerMonitorV2 DPI manifest) from
//! `packaging/windows/psess-sessions.rc`; nothing on other targets.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=PSESS_VERSION");
    println!("cargo:rerun-if-env-changed=PSESS_BUILD_NUMBER");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let root = manifest_dir.join("../..");
    let windows = root.join("packaging/windows");
    let desktop = root.join("packaging/desktop");
    let rc = windows.join("psess-sessions.rc");
    for file in [
        &rc,
        &windows.join("psess-sessions.exe.manifest"),
        &desktop.join("icon.ico"),
    ] {
        println!("cargo:rerun-if-changed={}", file.display());
    }

    let version = std::env::var("PSESS_VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| {
            std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION")
        });
    // Numeric core of "x.y.z[-pre]"; a malformed part reads as 0.
    let core = version.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.').map(|part| part.parse::<u32>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    let build = std::env::var("PSESS_BUILD_NUMBER")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(0, |v| v.min(65535));

    let macros = [
        format!("PSESS_VERSION={version}"),
        format!("PSESS_VERSION_MAJOR={major}"),
        format!("PSESS_VERSION_MINOR={minor}"),
        format!("PSESS_VERSION_PATCH={patch}"),
        format!("PSESS_VERSION_BUILD={build}"),
    ];
    let includes = [desktop, windows];

    // Cargo selects build dependencies by host. Only native Windows hosts need
    // SDK discovery; cross-tools supplies the compiler and SDK via wrappers.
    #[cfg(windows)]
    embed_resource::compile_for(
        &rc,
        ["psess-sessions"],
        embed_resource::ParamsMacrosAndIncludeDirs(&macros, &includes),
    )
    .manifest_required()
    .expect("compile packaging/windows/psess-sessions.rc");

    #[cfg(not(windows))]
    cross_compile(&rc, &macros, &includes);
}

#[cfg(not(windows))]
fn cross_compile(rc: &std::path::Path, macros: &[String], includes: &[PathBuf]) {
    use std::{env, fs::File, process::Command};

    fn run(command: &mut Command) {
        let status = command
            .status()
            .unwrap_or_else(|error| panic!("cannot run {command:?}: {error}"));
        assert!(status.success(), "{command:?} failed with {status}");
    }

    let target = env::var("TARGET").expect("cargo sets TARGET");
    let suffix = target.replace('-', "_");
    let tool = |name: &str, default: &str| {
        for key in [
            format!("{name}_{target}"),
            format!("{name}_{suffix}"),
            name.into(),
        ] {
            println!("cargo:rerun-if-env-changed={key}");
            if let Some(path) = env::var_os(key) {
                return Command::new(path);
            }
        }
        Command::new(default)
    };
    let configure = |command: &mut Command| {
        for definition in macros {
            command.arg("-D").arg(definition);
        }
        for dir in includes {
            command.arg("-I").arg(dir);
        }
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let resource = if target.ends_with("-msvc") {
        // The clang-cl wrapper owns the Windows SDK include paths. llvm-rc's
        // built-in preprocessor would use the host's clang instead.
        let source = out.join("psess-sessions-preprocessed.rc");
        let mut cc = tool("CC", "clang-cl");
        configure(&mut cc);
        run(cc
            .args(["/EP", "/TC", "/DRC_INVOKED", "--"])
            .arg(rc)
            .stdout(File::create(&source).expect("create preprocessed Windows resource")));

        let resource = out.join("psess-sessions.res");
        let mut compiler = tool("RC", "llvm-rc");
        for dir in includes {
            compiler.arg("/I").arg(dir);
        }
        run(compiler
            .args(["/no-preprocess", "/C", "65001", "/fo"])
            .arg(&resource)
            .arg("--")
            .arg(source));
        resource
    } else {
        let arch = target.split('-').next().unwrap();
        let mut compiler = tool("RC", &format!("{arch}-w64-mingw32-windres"));
        configure(&mut compiler);
        let resource = out.join("psess-sessions.o");
        run(compiler.arg("--output-format=coff").arg(rc).arg(&resource));
        resource
    };
    println!(
        "cargo:rustc-link-arg-bin=psess-sessions={}",
        resource.display()
    );
}
