# 2241: Clear serde_json advisories by bumping the lockfile

`cargo-deny advisories` failed on `develop` because `core/Cargo.lock` pinned
serde_json 1.0.154, which is hit by:

- RUSTSEC-2026-0649: RawValue from Map skips JSON validation (fixed in >= 1.0.157)
- RUSTSEC-2026-0650: parsing Value from untrusted input can overflow the stack (fixed in >= 1.0.157)
- RUSTSEC-2026-0659: `bool` in a map key can produce a non-UTF-8 error message (fixed in >= 1.0.156)

Decision: `cargo update -p serde_json --precise 1.0.157`. Only the lockfile
moved; `core/Cargo.toml` already allows `1.0`. No advisory was added to
`core/deny.toml`; the only ignore remains RUSTSEC-2025-0134.
