# Where to use this alpha

**Use at your own risk.** Limit this version to one administrator testing on a private network with disposable data. It has no independent security review. Do not put it on a public endpoint, share it with a team, or give it production credentials. No hosted service, support commitment or signed installer comes with these sources.

## What you are trusting

| Component | Access | Precaution |
| --- | --- | --- |
| Owner and provider CLI | Chats, files, tool approvals, shell commands and connected services under the OS account | Use a separate low-privilege account. Keep unrelated secrets and personal workspaces out of it. Review provider policies and charges before running a turn. |
| Direct Mac or gateway | A reusable bearer credential for the paired owner | Issue a different invitation per client. Treat anyone with the credential as that device. Keep private state off shared disks and backups untrusted parties can read. |
| Private HTTPS edge, identity provider and relay | The edge and gateway handle plaintext and authentication data. The issuer controls sign-in. | Use hosts you administer. The route has no end-to-end encryption through an untrusted intermediary. Keep nginx and the gateway together on one trusted host. Restrict the gateway socket to its worker group. Use certificate-pinned TLS to the paired owner and protect the proxy secret. |
| Browser or iPhone | A local device secret and account session, plus anything already displayed or cached | Use a dedicated browser profile or a protected phone. Restrict extensions, protect device storage and enable screen lock. The public device ID alone cannot sign in. |
| Build tools and packages | Source and dependencies run with your account’s permissions | Review the source. Use the checked-in locks. Keep signing credentials out of the build environment and release assets. |

A selected workspace does not sandbox a provider. A paired client can have broad control. Use a private, empty workspace backed by version control and a tested independent backup. Keep the gateway in its default read-only history mode unless you have verified approvals with a test account. Run only one writer for a chat.

## How pairing and expiry work

- The owner creates a fresh identity, device-only access and a local TLS certificate. The example certificate lasts 365 days. Keep the owner key private. Compare the certificate fingerprint independently before pairing. A changed certificate needs a new verification and pairing.
- The invitation works once for up to ten minutes. It can be cancelled. After redemption, the client keeps a separate credential until disowned. Pairing does not automatically exchange provider configuration.
- A hosted client needs a valid login and a separately approved device key before it can see workspaces. The gateway matches one immutable account subject. Its HTTPS edge also restricts sign-in to one verified email. Use only an issuer whose exact claims and logout behavior you have tested.
- A hosted connection renews during idle time. A lost lease ends the socket. A sign-in ticket can expire independently. Neither event cancels the device grant, moves the conversation or authorizes a second writer. Read [Gateway setup](GATEWAY.md) for ticket lifetimes.
- Never share a profile, legacy token, pairing configuration, web storage export, approval ledger or screen recording of enrollment. The legacy development modes in the source are outside these instructions.

## If something goes wrong

1. Stop accepting connections on the affected route. From a trusted machine [disown the lost device](RECOVERY.md) on every owner or gateway it used. An offline device cannot veto removal.
2. End its login sessions. Rotate any affected credentials, including shared tool access. Check accepted work and the working tree. Disowning blocks future access. It cannot recall a notification, erase a remote copy or undo a command.
3. If the execution host was lost, isolate it. Reconcile the last accepted operation and any handoff before restoring one authoritative backup. A stale copy can restore a revoked grant. Never reconnect an old device registry without reconciling every revocation.

## Migrate without restoring lost access

A shared legacy owner token has no per-device identity. Anyone with a copy may still use its old endpoint. A new device registry cannot fix a route that keeps accepting that token.

1. Isolate the old listener and any forwarding rules. Inventory every direct client, gateway and separately shared provider credential. Keep a protected backup and the list of revoked grants.
2. Start with a fresh private owner identity and a disposable workspace. `kraken-link init` sets `device_only`. Retire the shared token and old paired routes. Never copy a working credential into another client.
3. Create a separate invitation for each trusted Mac and gateway, checking the new fingerprint independently. On each gateway approve only the phone and browser IDs you verify in person.
4. Verify rejection of old credentials in isolation. Reconcile any history and prior assignments before enabling writes. This release has no automatic migration for an older shared login.

## Upgrade and rollback

Keep the four repositories on one tag. Back up the original state, including device and revocation records, under encryption. Check the backup on an isolated machine. Build into a new empty directory. Compare the manifests, run the offline checks and use temporary profiles for rehearsal. Confirm a revoked device is still denied before accepting real work. Keep the approved state paths stable. An unknown state format or an unclear writer is a reason to stop.

For rollback, stop the new processes and restore the previous matched code only when the current state and revocations remain compatible. Never revert to shared access or restore an earlier authorization database to fix a login. If uncertain, isolate the old installation, rotate credentials and pair afresh in a clean lab. Preserve original data separately. This alpha makes no compatibility guarantee.

## Report a concern privately

Use **Security → Report a vulnerability** on the server repository if enabled. If no private channel is available, request one without sharing the details. Keep sensitive material out of public issues. Include only the tag, component, OS, expected behavior and a minimal example using synthetic data. Check logs and screenshots for credentials, conversation text, private paths and hostnames before sharing.

[Start here](START-HERE.md) · [Gateway](GATEWAY.md) · [Recovery](RECOVERY.md)
