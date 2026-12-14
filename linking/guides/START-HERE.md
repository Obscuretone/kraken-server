# Pair your first device

**v0.1.0-alpha.2 · Use at your own risk.** Work from a separate OS account on a private network with an empty test folder. Providers can run commands and change files with the permissions of the account running them. A folder picker is no security boundary.

The **owner** runs the provider and keeps the chat. A **Mac** can link directly. A **gateway** acts as a client of the owner and gives a signed-in, individually approved **phone or browser** access to that workspace. One owner can have many paired clients. Each gets a separate credential.

## 1. Check your local kit

Start in the folder created by `release.py build`. If you only have the source, follow the server README first. Use Python 3.11+, OpenSSL and a private terminal. All commands below run from your kit, on the computer indicated.

~~~sh
cd "$HOME/kraken-alpha-kit"
./kraken-link check
./kraken-link --help
~~~

`check` verifies the files built together. It cannot authenticate a download. Check the source archive digest against an independent copy before extracting it. If a check fails, stop and rebuild in a new directory.

## 2. Try the pairing flow without an account

This optional command opens temporary loopback listeners on this computer. It uses a fake provider and disposable profiles. No browser, gateway account, login or real project is needed.

~~~sh
./kraken-link rehearse
~~~

Look for passes covering a wrong fingerprint, a single-use invitation, gateway startup, device approval, cancelling removal and revoking access. The test cleans up its own processes and files. It does not test your provider, real phone or private site. Skip it on a machine where local listeners are forbidden.

## 3. Create the workspace owner

Install and sign in to a supported provider CLI on the owner computer. For the first run use Codex CLI. Claude Code can also be configured. Use a test account with no unrelated keys, cloud folders, SSH agent or private projects. Check the provider’s own tool and approval policy.

**Owner terminal A** runs the owner. These commands are for pairing on the same machine.

~~~sh
mkdir -m 700 "$HOME/KrakenLab"
O="$HOME/.kraken-lab-owner"
./kraken-link init "$O" --workspace "$HOME/KrakenLab"
./kraken-link serve "$O"
~~~

For a different Mac or a remote gateway, add `--bind 192.168.1.40 --port 8788` to `init`, replacing the IP with the owner’s actual private LAN or VPN address. Limit access to the intended client hosts. A loopback invitation works only on the owner computer. Never forward these ports from the internet. Existing profiles are never overwritten.

`init` prints the workspace, endpoint, owner UUID and SHA-256 fingerprint. It starts no listener. `serve` stays in the foreground until Control-C. If discovery fails, give `serve` the absolute path with `--codex /path/to/codex` or `--claude /path/to/claude`. Keep the owner profile private and outside the workspace.

**Owner terminal B** issues an invitation. First change into the same kit directory.

~~~sh
cd "$HOME/kraken-alpha-kit"
O="$HOME/.kraken-lab-owner"
./kraken-link fingerprint "$O"
./kraken-link invite "$O" "Studio Mac"
~~~

Give the receiving client the entire `kraken1:` code. It works once within ten minutes. Anyone with it can try to enroll. Keep it out of shell arguments, chat, recordings, screenshots, logs and issue reports. A misplaced code can be cancelled with `./kraken-link disown "$O"`.

Read the **64-character certificate fingerprint** on the trusted owner console or obtain it through a separate trusted channel. Check the address, UUID and workspace too. Stop on any mismatch. The fingerprint identifies the owner certificate. It differs from the device ID issued after pairing.

## 4. Connect a Mac

Choose one route. Give each new route its own invitation.

**From the desktop app**, use a kit built with `--mac`. The normal desktop window needs a local Codex CLI. In `Kraken Alpha.app` choose **New Chat → Runs on → Link Installation…**. If the saved installations list appears, choose **Pair with Code…**. Paste the code into **Pairing code** and choose **Review**. In **Verify Installation**, compare the address, UUID and workspace. Paste the independently verified fingerprint and choose **Link**.

**From a remote-only Mac**, follow step 5 on the Mac with the invitation from step 3, then run `./kraken-link view "$L"` from the Mac kit. This uses that link directly and opens a viewer. There is no need to give the viewer computer your provider credentials.

On the owner, run `./kraken-link devices "$O"`. Look for the expected label, `approved` and a 64-character device ID. Record it privately. Open the linked workspace, start a harmless test chat and confirm that another authorized client can see it. If you see an unexpected device, disown it before proceeding.

Linking leaves configuration sharing off. **Sync Shared Configuration…** is a separate two-way operation that can copy credentials, executable tools, skills and instructions. Leave it off for a first test.

## 5. Pair a gateway or a terminal client

For a phone, use the Linux kit on the same private host as nginx. Run the gateway steps as its dedicated `kraken-gateway` user. First issue a separate code on the owner with `./kraken-link invite "$O" "Studio gateway"`. On the gateway machine run the following. For the remote-only Mac option in step 4, use the Mac’s code on the Mac instead.

~~~sh
cd "$HOME/kraken-alpha-kit"
L="$HOME/.kraken-studio-link"
printf 'Owner fingerprint from a separate channel: '
read -r PIN
./kraken-link join "$L" --pin "$PIN"
unset PIN
~~~

Paste the code when asked. The prompt hides it. Expect `Paired via pinned TLS` and a 64-character device ID. Confirm that ID in the owner’s `devices` list. The `$L` directory contains a private credential. Never share it or reuse one directory across clients. `join` creates no desktop picker entry.

**If pairing stops halfway**, leave the directory private. A lost reply can leave a valid device on the owner even if this computer has no usable profile. In owner terminal B, run `./kraken-link devices "$O"`. If you can identify the unused invitation or grant for this attempt, run `./kraken-link disown "$O"`, verify the full ID in the picker and confirm removal. Check for `revoked`. If two entries look alike, follow [the recovery guide](RECOVERY.md) before removing anything.

Issue a fresh invitation. On the client, repeat the commands above with a new path such as `L="$HOME/.kraken-studio-link-2"`. Use that same path in the following steps. A cancellation at the hidden prompt or a fingerprint mismatch sends no code to the owner.

To review a code offline, use `./kraken-link inspect --pin "$PIN"` before `join`, while `PIN` is still set. Inspection checks the supplied fingerprint against the code. Only the owner can validate its lifetime and complete enrollment. Both `invite` and `join` accept `--file` for a private invitation file. Use mode 0600 inside a 0700 directory and remove it after use.

## 6. Enroll a phone or browser

Follow [Gateway setup](GATEWAY.md) on your own private infrastructure. After sign-in, compare the full **32-character device ID** on the screen in your hand with the ID you approve on the gateway. Each browser profile needs its own approval. The Mac pairing code does not go into the phone.

## 7. Practice recovery

Try [revoking a disposable device](RECOVERY.md) while it is offline. Confirm it cannot reconnect and that another trusted client still sees the chat. Disown the device first. Clear a stale controller separately with `disown-chat` only if a particular conversation is still assigned to it.

[Gateway and iPhone](GATEWAY.md) · [Lost device](RECOVERY.md) · [Security and updates](SECURITY.md)
