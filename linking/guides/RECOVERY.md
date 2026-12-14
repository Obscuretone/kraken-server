# Lost device and chat recovery

Start on a **trusted** machine. Use the original profile directory and service account. These commands run from the locally built kit directory. A missing device need never come online or approve anything.

| What was lost | Where to act | Scope |
| --- | --- | --- |
| iPhone, tablet or browser session | Each gateway that approved that device | All of that device's chats and sockets on this gateway. The ID has 32 lowercase hex characters. |
| Mac connected directly to an owner | Each owner that paired with the Mac | All connections for that one pairing. The ID has 64 lowercase hex characters. |
| Gateway computer | Every owner linked through that gateway, plus the private edge | Remove the gateway pairing and rotate the edge proxy key, invalidate exposed sessions and review the local socket permissions. |
| Unused or misdirected code | Issuing owner | Cancel the named invitation immediately. |
| One old chat assignment | Current execution owner | Clear the recorded controller. This action leaves other chats, device access, provider records and execution ownership intact. |
| The only computer running a chat | Isolate that installation, then locate an independent backup | A lost owner may have the only writable copy. Never start two writers from a stale copy. |

**Practice with two fake chats.** In an isolated lab where loopback listeners are allowed, run `python3 -B tests/recover-chat.py` from the built kit. It uses temporary state and a fake provider. It checks cancellation, a change of controller during confirmation and removing one assignment without changing either history. Skip the drill during an actual loss.

## 1. Remove the missing device

For an iPhone or browser, use the gateway profile. For a direct Mac or a lost gateway, substitute the owner profile, for example `P="$HOME/.kraken-lab-owner"`. On multiple gateways or owners, repeat for each route. Approving another client with the same display name gives it a different ID.

~~~sh
P="$HOME/.kraken-lab-gateway"
./kraken-link devices "$P"
./kraken-link disown "$P"
./kraken-link devices "$P"
~~~

The numbered picker shows each approved, invited or invalid record and your local label. An invalid credential file cannot authenticate. Revoke the record and enroll afresh. Match the complete ID against your private inventory, choose its number, then type `DISOWN`. Press Return at the selection prompt to cancel. The exact-ID form `./kraken-link disown "$P" "$ID"` acts immediately. Never select an arbitrary row when two labels match. If you cannot identify the lost installation, isolate the route and reconcile the device inventory before restoring access.

Expect `revoked` in the last list. Trusted devices retain their grants. The trusted host checks active sessions repeatedly and before further work. The nominal recheck interval is 300 ms. Network timing can delay the visible disconnect. A revoked credential cannot be approved again. A new key requires a new approval. A new code requires a separate owner invitation. Do not remove the revocation records.

If you manage an existing service without a kit profile, use the matching binary as the service user. Substitute the actual configured paths. `STATE` is the original `KRAKEN_SYNC_STATE_DIR` and `OWNER_JSON` is the exact `--owner-link` file used by the server. Choose `bin=linux` on x86-64 Linux.

~~~sh
bin=native
"./$bin/kraken-sync-dev" devices "$STATE" list
"./$bin/kraken-sync-dev" devices "$STATE" disown "$HOSTED_ID"
"./$bin/kraken-server" devices "$OWNER_JSON" list
"./$bin/kraken-server" devices "$OWNER_JSON" disown "$PAIRED_ID"
~~~

An older shared owner token cannot be revoked per device. Isolate that endpoint, retire the old token and issue fresh device-only pairings. See [migration](SECURITY.md#migrate-without-restoring-lost-access).

## 2. Reclaim the chat

Most chats are shared. Open the same workspace and chat from a trusted client. Check the latest turn and any pending interaction before submitting again. If an assignment to the missing frontend survives, run these commands with the current owner online and the same `HOME` and `CODEX_HOME` used by the service.

~~~sh
O="$HOME/.kraken-lab-owner"
./kraken-link chats "$O"
./kraken-link disown-chat "$O"
./kraken-link chats "$O"
~~~

Only stored assignments appear. Choose the title and thread, check the displayed controller, then type `DISOWN`. An empty list means no matching controller was recorded in the catalog. There is nothing to clear for an unassigned shared chat. If an expected record is missing, verify the owner, workspace and provider profile. Do not guess a thread ID.

For a precise scripted action, take `thread` and `controller.revision` from the same row. Run `./kraken-link disown-chat "$O" "$THREAD" "$REVISION"`. A stale revision fails. List again and review who now holds the assignment. The operation takes the chat lock and clears just the matching assignment. Its execution owner and move records remain intact. A trusted frontend can claim it again where controller selection is available.

**Clearing the assignment alone does not revoke a device.** Keep step 1 for every genuinely missing device. Conversely, disowning a phone never deletes a conversation.

## 3. Contain the loss

- At your identity provider, end the missing device’s active sessions. Review its passkeys, SSH credentials and provider sign-ins. Rotate credentials the device could have copied, including any previously shared MCP tokens. Remove untrusted operating-system access.
- Review the last accepted turn, file changes, terminal sessions, scheduled work and the private approval ledger. Use **Stop** on the active turn from a trusted client if necessary. Removal cuts off future access. Work that was already accepted may finish.
- Hosted Swift and web clients clear their current view when they receive the disconnection. An offline device may retain data. Enrollment cannot wipe files, cached messages, OS notifications, screenshots or a copied bearer credential from storage. Use your platform’s lost-device controls where available.
- Hosted Web Push checks the current grant at dispatch. A notification already handed to the push provider cannot be recalled. The kit does not start private push runners. If you separately configured another notification service, remove the device there too.
- If the **execution host** is missing, block its network and credentials first. Preserve reachable history and any handoff journal. Never remove publication or release markers to force a write. Restore a verified backup to an isolated location. Verify the last accepted operation and single owner before allowing writes. Without a backup Kraken cannot reconstruct the only lost copy.

## 4. Re-enroll safely

Secure a recovered device first. The old ID stays revoked. On iPhone use **Get a new device ID** on the revoked screen, then sign in again. In a browser use the corresponding button or a new clean profile. Compare the new ID in person and use `approve` on the gateway. For a direct Mac create a fresh code and verify the owner fingerprint. Discard obsolete local pairings only after checking your backup. Never copy another device's credentials.

## What to check when something fails

| Symptom | Check |
| --- | --- |
| Old device still sees data | Check which gateway, browser profile or direct pairing it used. Disconnect each route and disable any legacy token. Distinguish cached text from a live reply. |
| New key is pending | Verify the full device ID on the screen of the client you hold. Approval uses the local service account and the same state directory. |
| Wrong device or unknown ID | Direct and hosted IDs differ in length. Use `devices` on the issuing host. Names are advisory. |
| Controller changed | Another action won. Review the new assignment and current turn instead of replaying the old command. |
| Chat was moved | Open it on the active owner. A released or pending copy cannot be made writable with `disown-chat`. |
| Owner offline | Check host reachability and the original private profile. Obtain permission before resuming any intentionally stopped service. |
| Permission failure | Check ownership, the private 0700 directory and 0600 key files. Do not make them world-readable. |

[Start here](START-HERE.md) · [Gateway setup](GATEWAY.md) · [Security scope](SECURITY.md)
