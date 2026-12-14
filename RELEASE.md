# Verifying v0.1.0-alpha.1

This is a source release for private, single-owner experiments. It ships no binary, signing identity, login service, configured network or provider credentials. The development snapshots do not share history with any earlier private build. Use the [README](README.md) to obtain all four sources.

## Verify source before use

From the directory containing the four folders run `python3 kraken-server/release.py check`.

- For Git checkouts this requires clean trees, all four annotated tags, identical manifest bodies, the correct sibling submodule URLs and the exact server commit in both engine checkouts.
- For the combined source ZIP, verify its external SHA-256 through a trusted channel first. The checker compares the internal file list and digests and both complete engine copies. A freshly extracted directory is the reference. Avoid placing work or credentials inside it.
- Both modes compare the v1 frame schema, command definitions, owner adapter, Swift pins, generated bindings, device registry and pairing tool. A matching digest establishes consistency. It cannot prove who produced the source.

Build into a new path outside the tree. Run `./kraken-link check` in the resulting kit. No check installs software, starts a service or changes a live configuration. `build --mac` uses a local ad hoc signature for development. Never distribute the resulting kit as a signed release.

## Offline regression checks

From the four-folder parent, after populating the dependencies, run the following. The filtered Rust tests, Node fixtures and Swift timing check do not require a browser, real login, local listener or provider account.

~~~sh
python3 -B kraken-server/linking/tests/checksums.py
cargo test --locked --offline --manifest-path kraken-server/Cargo.toml --lib -- \
  device_access::tests owner_link::pairing::tests profile_sync::tests transcript::markdown::tests
cargo test --locked --offline --manifest-path kraken-server/Cargo.toml --test client_protocol
cargo test --locked --offline --manifest-path kraken-relay/Cargo.toml --bin kraken-sync-dev -- sync_auth::tests native_sign_in::tests
node kraken-relay/tests/codec.mjs
node kraken-relay/tests/enrollment.mjs
node kraken-relay/tests/lease-schedule.mjs
~~~

On an Apple Silicon Mac also check the desktop targets and the iPhone renewal policy.

~~~sh
cargo check --locked --offline --manifest-path kraken-mac/Cargo.toml --all-targets
t=$(mktemp -d)
xcrun swiftc -parse-as-library kraken-iphone/ios/Kraken/WorkspaceLease.swift \
  kraken-iphone/ios/Tests/LeaseSchedule.swift -o "$t/lease-check"
"$t/lease-check"
~~~

See the other repositories for the iPhone build and deterministic web regeneration. Before distributing sources, inspect every tracked file, scan the complete public histories and archive for secrets and private metadata, audit all three Cargo locks and the web generator lock, review third-party notices and confirm publication rights. Preserve the existing tag. If sources change after publication, use a new version.

## Integration tests require an isolated lab

Use an account with no real keys or provider configuration. These tests open temporary loopback listeners. Run them only with permission. Use a freshly built kit. Choose `linux` instead of `native` on Linux.

~~~sh
KIT="$HOME/kraken-alpha-kit"
bin="$KIT/native"
"$KIT/kraken-link" rehearse
python3 -B "$KIT/tests/recover-chat.py"
node kraken-relay/tests/idle-lease.mjs "$bin/kraken-sync-dev" "$KIT/edge"
~~~

These fixtures cannot verify the configured identity provider, a real browser or iPhone, or the full private edge. Do not infer physical readiness from a timer test.

## Before trusting a deployment

- Check [device enrollment and login renewal](linking/guides/GATEWAY.md) against a real private issuer. Confirm the exact email and subject, same-origin callbacks, rejection of guests, logout, session revocation and an approved signed phone.
- Leave a draft idle for more than four minutes. Check wake after sleep. Verify the chat, last accepted turn and draft before typing. Repeat after disowning the device while it is offline. Reconnect must be denied. Recheck after a gateway restart in the lab.
- [Remove one device](linking/guides/RECOVERY.md) while a second trusted client is connected. Verify the second client retains the history. Clear a stale assignment only if needed. Confirm a stale revision fails.
- Verify backup restoration and rollback without restoring access to any revoked ID. Test control and durable approval logging separately before enabling writes.

Keep a private test record with the four source revisions, OS, tool versions, time, pass or failure and what remains untested. Use synthetic data. Keep codes, fingerprints, logs, device IDs and project names out of public reports.
