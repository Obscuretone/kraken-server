# Connect an iPhone or browser

The connection path is **iPhone or browser → private HTTPS edge → ntka session and trusted reverse tunnel → loopback gateway → pinned TLS workspace owner**. The owner runs the providers. Both edge and gateway are trusted with plaintext. Use your own compatible OIDC identity provider. The app calls this sign-in route ntka. No hosted account or issuer is included.

Use one administrator, a dedicated test account and a private DNS name. A physical iPhone needs an signed build, a valid TLS chain and network access to that name. Build from the matching iPhone source, provision the app and choose a bundle ID you control.

## 1. Join the gateway

Follow [Start here, steps 3 and 5](START-HERE.md) to serve the owner and redeem an invitation **on the gateway machine**. Keep the link profile there. If you also paired a desktop Mac, use a fresh invitation for the gateway.

Replace the example HTTPS names and the subject below. Replace the placeholder subject before running the command. Use the immutable `sub` for the owner in the registered ntka client, never a username, mutable email or guest subject. No URL path, trailing slash or query string is allowed. The generated Linux edge assumes HTTPS port 443.

~~~sh
L="$HOME/.kraken-studio-link"
G="$HOME/.kraken-lab-gateway"
SITE=https://kraken.example.test
ISSUER=https://login.example.test
SUB=REPLACE_WITH_OWNER_SUB
./kraken-link gateway-init "$G" --origin "$SITE" --subject "$SUB" \
  --project studio "Studio" "$L"
./kraken-link edge "$G" "$HOME/kraken-edge-stage" --issuer "$ISSUER"
~~~

The example exposes only the workspace in the redeemed invitation. For a second workspace, add a second `--project ID "Title" LINK` to the same `gateway-init` command. Give each owner a separate pairing. IDs start with a lowercase letter and contain up to 48 lowercase letters, digits and hyphens. Never reuse an ID to point at another workspace.

`gateway-init` creates private state, an empty approval ledger, a 64-hex proxy secret and the matching nginx include. It binds to `127.0.0.1:8789` when started. No service starts during configuration. Keep `$G` and `$L` out of repositories and web roots. Do not share their contents. `edge` creates a **private staging tree** with a secret and the matched web assets. It never uploads the tree or edits a running host. Choose an unused output directory each time.

## 2. Prepare the private HTTPS edge

Use an authorized, isolated Linux host with systemd, nginx built with `auth_request`, OpenSSH, OAuth2 Proxy, Valkey and TLS for `SITE`. Existing operators should diff the staged files against the running system and preserve an encrypted backup. Do not install these examples over a public site or personal SSH configuration.

1. Register a confidential OIDC client at your trusted OIDC issuer. Default client ID is `kraken`. Supply `--client-id` to `edge` if different. Use the exact callback `https://YOUR_HOST/oauth2/callback`, code flow, PKCE S256 and the openid, email and profile scopes. Confirm the provider returns the expected immutable owner subject.
2. Enforce verified email at the issuer. The alpha requires the exact account email and subject. An issuer without a verified email claim will not work with these templates.
3. Install only the reviewed paths in the table. A staging directory is private by design. Use appropriate service permissions when installing individual files. The systemd units assume `/opt/kraken-sso/oauth2-proxy` and `/usr/bin/valkey-server`. Check those paths, the installed versions, service groups and unit hardening on the target.
4. Mount the valid certificate and key at the paths in the generated `kraken.conf`. The private virtual host listens for TLS on `127.0.0.1:8443`. Route the dedicated hostname from your existing private TLS passthrough on 443 to this listener. Keep the original host and WebSocket upgrades intact. Never publish 8788, 8789, 8790, Valkey or the Unix socket.
5. Configure the relay account in the next section. Review `sshd -t`, `nginx -t`, `systemd-analyze verify` and the merged `kraken-ntka-proxy` unit before an authorized activation. Start the Valkey session service, then the proxy and private edge using that host's service manager. Never restart a service intentionally stopped by its operator.

| Path on the edge | Owner and access |
| --- | --- |
| `/opt/kraken-web-edge/owner` | Static assets only. Root-owned directories 0755 and files 0644. The only web root in the built kit. |
| `/opt/kraken-web-edge/signin-templates` | Root-owned template readable by OAuth2 Proxy, separate from the static root. |
| `/etc/kraken-ntka` | Root-owned, private. The generated identity and proxy includes are read by the nginx master. Protect `nginx-proxy-key.conf` as a credential. |
| `/etc/kraken-ntka/oidc-client-secret` | Supply the registered secret without a trailing newline. Root only, 0600. |
| `/etc/kraken-ntka/oidc-cookie-secret` | Generate 32 fresh random binary bytes on the edge in a new file, root only. Preserve this secret across normal updates. |
| `/etc/kraken-ntka/oidc-owner-email` | Exactly one allowed owner email, root only. |
| `/etc/kraken-ntka-sessions/valkey.conf` | Root-owned, readable by the dedicated `kraken-ntka-sessions` service user and group. Valkey uses only its private Unix socket. |
| `/etc/systemd/system` | Install both units and the `hosted-sessions.conf` drop-in. The drop-in loads `hosted-sessions.env` for server-side tickets. |
| `/etc/nginx/conf.d/kraken.conf` | Include once inside the nginx HTTP context. Require the exact subject map and preserve the deny-by-default fallback. |
| `/etc/tmpfiles.d/kraken-web-relay.conf` and `/etc/ssh/sshd_config.d/90-kraken.conf` | Review the dedicated user, group, socket and per-user forwarding restrictions before installation. |

The nginx configuration supplies the authenticated subject and strips browser-supplied trust headers. `/session`, `/v1/socket`, `/native/authorize` and `/native/exchange` use the private gateway. Keep access logs free of authorization codes, cookies, proxy keys and pairing data. Check that `/var/empty/kraken-web-denied` has no content. No directories containing credentials may be served as static files.

## 3. Start the gateway and tunnel

Run this on the gateway machine in your local kit folder. The default profile keeps existing native chat history read-only. It omits the test text providers, Web Push keys and private push runners.

~~~sh
G="$HOME/.kraken-lab-gateway"
./kraken-link gateway "$G"
~~~

From a second terminal on the same machine, check `curl --fail --silent --show-error http://127.0.0.1:8789/healthz`. Expect `ok`. A health response proves only that the process is listening.

The edge needs a dedicated `kraken-web-relay` user without shell access, the nginx socket group (the example uses `www-data`), and a dedicated public key at `/etc/ssh/kraken-web-relay/authorized_keys`. The supplied tmpfiles rule creates `/run/kraken-web-relay` with mode 2710. Its setgid group permits nginx to reach the socket. Check that your OpenSSH version supports the supplied Match settings and that unrelated users cannot connect. Keep the relay's private key on the gateway. Verify and record the edge SSH host key independently.

For a remote edge, replace the SSH hostname and identity file. Keep this tunnel in the foreground in a separate terminal. On a different gateway port change the final port here too.

~~~sh
ssh -NT -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes \
  -o ExitOnForwardFailure=yes -o ForwardAgent=no \
  -o ServerAliveInterval=30 -o ServerAliveCountMax=3 \
  -i "$HOME/.ssh/kraken-relay" \
  -R /run/kraken-web-relay/engine.sock:127.0.0.1:8789 \
  kraken-web-relay@edge.example.test
~~~

A network failure or Control-C ends this foreground session. Inspect the reason before reconnecting. No retry job is installed.

## 4. Enroll one client

**iPhone.** Use a separately provisioned matching build on iOS 17 or later. Go to **Gateway address**, enter the exact HTTPS origin and choose **Sign in with ntka**. Complete your issuer’s challenge and choose **Connect this iPhone** only for the request you initiated. Return to Kraken promptly. The short-lived code is bound to this sign-in attempt. Start again if it expires. The app should now say **Approve this iPhone**.

**Web.** On your own trusted device open your private site and finish ntka sign-in. Expect **Approve this browser**. A browser profile is a distinct device. A saved account session alone cannot list projects or read a chat.

**Gateway.** Compare the entire 32-character device ID with the screen you are holding. Do not approve an ID from a message. Enter the ID after the read prompt and choose a label you will recognize.

~~~sh
G="$HOME/.kraken-lab-gateway"
printf 'Device ID from the screen in your hand: '
read -r ID
./kraken-link approve "$G" "$ID" "Everyday iPhone"
./kraken-link devices "$G"
unset ID
~~~

Choose **Check again**. Confirm the Studio workspace and the correct saved chat. In the phone's **Account** menu choose **Device ID** to verify it later and **Turn On App Lock** to protect the display. Use **Device ID** in the web sidebar. A second device needs separate approval. **Sign out** ends this login. Use [disown](RECOVERY.md) to remove access for a lost device.

## 5. Verify before granting control

- On a disposable project, confirm that an unauthenticated user cannot see a catalog, a guest is denied, a new device requires approval, a trusted client sees only the intended workspaces and a revoked ID cannot reopen one.
- Check ticket renewal, logout, issuer revocation and a clean boot with the Valkey service. A Valkey restart loses outstanding in-memory tickets. Verify that a nonmember cannot connect to its socket.
- To test native writes on a separate, authorized, disposable gateway session, run `./kraken-link gateway "$G" --control`. It requires `$G/approvals.jsonl`. Verify that owner policy asks before sensitive actions, one decision produces one durable entry and an unavailable ledger blocks the decision. Check **New chat → Runs on**, the chosen provider, one harmless prompt, reconnect and **Stop**. Review current history before resending a prompt.
- Stop on a missing decision, stale assignment, wrong workspace or duplicate turn. Return to read-only operation after the test. Record the candidate, UTC time, device build, host, count and outcome without credentials or chat content.

## Idle time, sleep and account expiry

There are three different clocks.

| Check | What happens |
| --- | --- |
| Device approval | Stays in force across inactivity and sleep until disowned. Signing out leaves the device approved for a future login. |
| Connection lease | The gateway allows 20 seconds. The active web page checks every six seconds and the foreground iPhone every five. Both retry a transient failure after one second, then two. Rejection ends the old socket. |
| Account sign-in | The conservative template expires after four minutes with refresh disabled. A healthy socket cannot extend this ticket by itself. The client may need another login. |

A backgrounded phone disconnects. A hidden browser can keep a healthy socket. If that socket closes, it waits for visibility before reconnecting. When you return, Kraken rechecks access. The owner retains the chat and previously accepted work. An unsent draft can survive a normal reconnect within the same app process. Do not count on it after sign-out, revocation, browser reload or process termination.

**Optional longer sign-in.** First confirm that your issuer supplies refresh credentials bound to the active account session, rejects them after logout and enforces its own absolute lifetime. Keep the Valkey session store. If your provider needs extra scopes, have its administrator review the client registration and scope configuration first. Do not grant a persistent offline token to avoid sign-in prompts.

After confirming those conditions, stage a *different, unused* destination instead of the default edge command.

~~~sh
./kraken-link edge "$G" "$HOME/kraken-edge-renewable" --issuer "$ISSUER" --renew-sessions
~~~

The flag requests a refresh after two minutes of use and sets an eight-hour cookie lifetime. The issuer can end the session sooner. A renewed cookie can move its expiry. Set the absolute limit at the issuer. Keep [OAuth2 Proxy session storage](https://oauth2-proxy.github.io/oauth2-proxy/configuration/session_storage/) private. Preserve replacement cookies on session requests. Never log them.

On a disposable account, stay idle beyond four minutes, then lock and unlock the phone. Confirm the same chat reopens without another turn. Repeat after issuer sign-out, and separately after disowning a sleeping device. Verify a revoked device cannot resume even with a valid login. If any check fails, keep the short configuration and investigate before enabling control.

## Troubleshooting

A 403 suggests the subject, email, proxy include or origin does not match. A 502 usually means the reverse socket or gateway is missing. If the app cannot return from consent, check the exact registered callback, the matched native paths and iPhone build. An old browser shell may need a full reload after deploying the matched web assets. Clearing site data loses the browser identity, so disown the old one and approve a fresh one. If authorization succeeds but chats stay empty, verify owner reachability, the link and `--project` mapping. Never work around an error by forwarding the proxy key to a client.

[Start here](START-HERE.md) · [Recovery](RECOVERY.md) · [Security scope](SECURITY.md)
