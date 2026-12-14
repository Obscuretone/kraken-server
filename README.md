# Kraken

**Developer alpha · v0.1.0-alpha.2 · Use at your own risk.** Use one test account, disposable data and a private network. Kraken can run commands and change files. Keep production systems and credentials out of this test.

Run Codex or Claude Code on one computer and pick up the same conversation on a Mac, iPhone or browser. The owner computer runs the provider and keeps the chat. A direct Mac checks the owner certificate. A phone or browser signs in to your private gateway and waits for you to approve the device.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/chat-dark.png">
  <img src="docs/screenshots/chat-light.png" alt="Kraken for Mac showing a sample Codex chat, the TypeScript fix for archived notes and the command to test it.">
</picture>

*Kraken for Mac shows how Codex fixed a search bug in a sample notes app.*

<details>
<summary>See the iPhone chat and approval prompt</summary>

<p align="center">
  <img src="docs/screenshots/iphone-chat.png" width="33%" alt="A release notes review in progress with a follow-up ready to steer the current turn or queue for later.">
  <img src="docs/screenshots/iphone-approval.png" width="53%" alt="A calendar tool asks to create an event. You can allow it once, allow it for the session or decline.">
</p>

*SwiftUI previews of the iPhone app with sample data.*

</details>

## What to try first

1. Build the local kit. The optional rehearsal uses a fake provider and disposable profiles.
2. [Pair a Mac](linking/guides/START-HERE.md) using a ten-minute, single-use invitation and an independently verified fingerprint.
3. If you run your own identity provider, [connect an iPhone or browser](linking/guides/GATEWAY.md). Run nginx and the gateway on one private Linux host. It needs an exact account match and a direct private route to the paired owner. No hosted service or app download is included.
4. [Disown a test device](linking/guides/RECOVERY.md) while it is offline. Verify that your trusted client can still open the conversation.

## Get the matching sources

Use the combined `kraken-v0.1.0-alpha.2-source.zip` release asset or all four tagged repositories. The automatic source download for a single repository leaves out its submodules. Check a downloaded archive’s SHA-256 against a trusted copy before you extract it. If you have the combined archive, unpack it and skip the clone commands.

~~~sh
mkdir kraken-alpha && cd kraken-alpha
for part in server mac relay iphone; do
  git clone --branch v0.1.0-alpha.2 --recurse-submodules \
    "https://github.com/Obscuretone/kraken-$part.git" || break
done
~~~

| Repository | Responsibility | What ties it to this release |
| --- | --- | --- |
| [kraken-server](https://github.com/Obscuretone/kraken-server/tree/v0.1.0-alpha.2) | Owner, provider processes, pairing, history and shared Rust library | Canonical [v1 protocol](docs/client-protocol-v1.md) and release verifier |
| [kraken-mac](https://github.com/Obscuretone/kraken-mac/tree/v0.1.0-alpha.2) | Native desktop app | `engine` submodule at the server commit |
| [kraken-relay](https://github.com/Obscuretone/kraken-relay/tree/v0.1.0-alpha.2) | Trusted gateway, web client and HTTPS templates | Same `engine` commit and packaged web binding |
| [kraken-iphone](https://github.com/Obscuretone/kraken-iphone/tree/v0.1.0-alpha.2) | SwiftUI app | `protocol.lock.json`, generated Swift binding and exact SwiftProtobuf release |

## Build on your computer

Use Python 3.11+, OpenSSL, a recent stable Rust toolchain supporting edition 2024 and the platform build tools. This release was prepared with Rust 1.100.0. On Apple Silicon use macOS 15+ and Xcode command line tools. On x86-64 Linux install a C compiler, linker and development headers. Cargo needs access to the locked dependencies on the first build.

From the directory containing all four folders, run the check and **one** build. The output must be new and outside the checkout.

~~~sh
python3 kraken-server/release.py check

# Apple Silicon with the desktop app
python3 kraken-server/release.py build "$HOME/kraken-alpha-kit" --mac

# Alternatively, an owner and gateway only on macOS or Linux
python3 kraken-server/release.py build "$HOME/kraken-alpha-kit"
~~~

A successful build verifies the local kit. It starts no listeners, installs nothing and leaves your existing apps alone. The optional Mac app is signed locally for development. The iPhone app requires a separate Xcode build and your own provisioning.

~~~sh
cd "$HOME/kraken-alpha-kit"
./kraken-link check
./kraken-link rehearse
~~~

The optional rehearsal starts temporary loopback services. Skip that command if local listeners are prohibited. Open `START-HERE.md` in the kit for the real setup. Run `./kraken-link --help` at any time.

## What this alpha leaves to you

The HTTPS edge and gateway see plaintext. Anyone who gets a device credential can act as that device when the other access checks pass. The gateway starts with native history read-only. A direct client has broader access. Keep configuration sharing off until you have reviewed both computers. The owner can keep running accepted work after a client disconnects. A lost device may still hold local copies.

The hosted connection renews while idle. Device approval survives sleep. The default account ticket lasts four minutes. Read [the session settings](linking/guides/GATEWAY.md#idle-time-sleep-and-account-expiry) before choosing a longer sign-in. Do not expose this alpha publicly or rely on it for the only copy of a project.

[Security and updates](linking/guides/SECURITY.md) · [Build and verification](RELEASE.md) · [Third-party code](NOTICE.md)
