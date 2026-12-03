use std::path::PathBuf;

fn main() {
    if std::env::var_os("CARGO_FEATURE_NODE").is_none() {
        return;
    }
    println!("cargo:rerun-if-env-changed=PASEO_TAILSCALE_STATIC_DIR");
    let target = std::env::var("CARGO_CFG_TARGET_OS");
    if !matches!(target.as_deref(), Ok("macos" | "ios")) {
        return;
    }
    let dir = PathBuf::from(
        std::env::var_os("PASEO_TAILSCALE_STATIC_DIR")
            .expect("Set PASEO_TAILSCALE_STATIC_DIR via cargo xtask build-gui"),
    );
    let archive = dir.join("libpaseo_tailscale.a");
    assert!(archive.is_file(), "missing {}", archive.display());
    println!("cargo:rerun-if-changed={}", archive.display());
    println!("cargo:rustc-link-search=native={}", dir.display());
    println!("cargo:rustc-link-lib=static=paseo_tailscale");
    // The macOS Go graph's certstore and crypto/x509 use these frameworks;
    // internal/syscall/unix needs libresolv in addition to libSystem.
    for framework in ["CoreFoundation", "Security"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
    if target.as_deref() == Ok("ios") {
        for framework in ["SystemConfiguration", "Foundation"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    println!("cargo:rustc-link-lib=resolv");
}
