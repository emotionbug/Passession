# Vendored zbus-secret-service-keyring-store 1.0.1

Source: published crates.io archive `zbus-secret-service-keyring-store-1.0.1.crate`,
SHA-256 `74801d001b9e7729adb4f1825b67b398185fed424749aa3d8bacf70417137d9a`
(upstream `open-source-cooperative/zbus-secret-service-keyring-store` commit
`a97612aa64dd0148ad2504b3a9d4d82ca94e070b`, repository root). The root workspace
patches this crate and excludes the vendor directory. The archive's Cargo.lock,
.cargo_vcs_info.json, .cargo-ok and .gitignore are omitted.
`examples/`, `README.md`, `LICENSE-MIT`, `LICENSE-APACHE` and `Cargo.toml.orig`
are unchanged. The manifest declares MIT OR Apache-2.0.

## Secret Service on Tokio

The published store uses zbus 5 and secret-service 5. The normalized manifest
uses version 6 of both with the Tokio runtime and no default executor. The
old bundled runtime/crypto feature flags are no longer available. Object paths
come from `zbus::OwnedObjectPath` now that zbus owns the wire types.

Use the blocking store off Tokio worker threads. Item attributes and the
DH-encrypted Secret Service session are unchanged.
