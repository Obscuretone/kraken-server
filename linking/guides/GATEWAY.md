# Connect an iPhone or browser

Run nginx and the Kraken gateway on one trusted Linux host. The phone or browser connects over HTTPS and signs in with ntka. Nginx uses a local Unix socket to reach the gateway. The gateway connects to the paired workspace owner over a certificate-pinned Protobuf WebSocket. Provider logins and files stay on the owner. The HTTPS host can read your chats.

**Check the network first.** The gateway must be able to reach the owner on a private address. If your Mac is behind a home router and the VPS has no private route to it, put the gateway on the same private network as the Mac or connect both hosts to a VPN you control. Keep the owner port off the public internet. There is no SSH relay or fallback.

Supply a compatible OIDC issuer for ntka. Use one administrator, a dedicated test account and a private DNS name. A physical iPhone needs a signed build, a valid TLS chain and network access to that name. Build from the matching iPhone source, provision the app and choose a bundle ID you control.

## 1. Pair the gateway with the owner

Use the Linux kit on the HTTPS host as an unprivileged service account named `kraken-gateway`. Give it a private home directory. The administrator installs the system files in step 2. Keep the profile, pairing credentials and audit log under the service account.

Follow [Start here, steps 3 and 5](START-HERE.md). If the owner is on another machine, bind it to the private address reachable from this host. Redeem the invitation here as `kraken-gateway`. Verify the fingerprint separately. If you also paired a desktop Mac, use a fresh invitation for the gateway.

Set `L` to the directory where pairing succeeded. If you retried, use the new directory. Replace both HTTPS names and the subject below. Use the immutable `sub` for the owner in the registered ntka client, never a username, mutable email or guest subject. No URL path, trailing slash or query string is allowed. The generated Linux edge assumes HTTPS port 443.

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

`gateway-init` creates private state, an empty approval ledger, a 64-hex proxy secret and the matching nginx include. No service starts during configuration. Keep `$G` and `$L` out of repositories and web roots. Do not share their contents. `edge` creates a **private staging tree** with a secret and the matched web assets. It never uploads the tree or edits a running host. Choose an unused output directory each time.

Before writing anything, `edge` checks the web files and templates against the kit checksums and checks that the proxy key matches its nginx header. If it reports a changed, missing or unexpected file, rebuild from verified source. Keep operator notes and configuration outside the kit. Apply site-specific changes to the private staging tree after generation.

## 2. Prepare the private HTTPS edge

Use systemd, nginx built with `auth_request`, OAuth2 Proxy, Valkey and a valid certificate for `SITE`. Compare the staged files with any existing installation and keep an encrypted backup. Never overwrite a public site with these examples.

1. Register a confidential OIDC client at your trusted OIDC issuer. Default client ID is `kraken`. Supply `--client-id` to `edge` if different. Use the exact callback `https://YOUR_HOST/oauth2/callback`, code flow, PKCE S256 and the openid, email and profile scopes. Confirm the provider returns the expected immutable owner subject.
2. Enforce verified email at the issuer. The alpha requires the exact account email and subject. An issuer without a verified email claim will not work with these templates.
3. Install only the reviewed paths in the table. A staging directory is private by design. Use appropriate service permissions when installing individual files. The systemd units assume `/opt/kraken-sso/oauth2-proxy` and `/usr/bin/valkey-server`. Check those paths, the installed versions, service groups and unit hardening on the target.
4. Mount the valid certificate and key at the paths in the generated `kraken.conf`. The private virtual host listens for TLS on `127.0.0.1:8443`. Route the dedicated hostname from your existing private TLS passthrough on 443 to this listener. Keep the original host and WebSocket upgrades intact. Never publish 8788, 8789, 8790, Valkey or the Unix socket.
5. Check the nginx worker group in the tmpfiles rule. Review `nginx -t`, `systemd-analyze verify` and the merged `kraken-ntka-proxy` unit before an authorized activation. Start the Valkey session service, then the proxy and private edge using that host's service manager. Never restart a service intentionally stopped by its operator.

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
| `/etc/tmpfiles.d/kraken-gateway.conf` | Root-owned. The gateway owns the socket directory. Use a group restricted to the trusted nginx workers. The example uses `www-data`. |

The nginx configuration supplies the authenticated subject and strips browser-supplied trust headers. `/session`, `/v1/socket`, `/native/authorize` and `/native/exchange` use the private gateway. Keep access logs free of authorization codes, cookies, proxy keys and pairing data. Check that `/var/empty/kraken-web-denied` has no content. No directories containing credentials may be served as static files.

## 3. Start the gateway on the HTTPS host

After installing the reviewed files, run these two commands as administrator. Check for `2710 kraken-gateway www-data` or the worker group you chose.

~~~sh
systemd-tmpfiles --create /etc/tmpfiles.d/kraken-gateway.conf
stat -c '%a %U %G' /run/kraken-gateway
~~~

In the kit directory as `kraken-gateway`, start the gateway in the foreground. The default access to native history is read-only.

~~~sh
G="$HOME/.kraken-lab-gateway"
./kraken-link gateway "$G" --edge
~~~

Expect `Kraken sync listening on the private edge socket`. The gateway creates `/run/kraken-gateway/gateway.sock` with mode 0660 and the directory's group. If it cannot bind, it exits. Without `--edge`, the gateway uses a separate loopback listener for local testing. The HTTPS configuration cannot reach that test listener.

In another terminal, check access as the nginx worker account. Replace `www-data` if needed.

~~~sh
sudo -u www-data curl --fail --silent --show-error \
  --unix-socket /run/kraken-gateway/gateway.sock http://localhost/healthz
~~~

Expect `ok`. From a private client, `curl --silent --output /dev/null --write-out '%{http_code}\n' "$SITE/session"` without cookies should return 401. Stop if the result differs. The first check verifies the socket. The second checks signed-out access. Neither verifies an approved device.

### Moving from an older setup

Keep the old forwarder disabled and revoke its dedicated key at the former host. Do not reuse its socket path, startup job or account. If you move the gateway to a new host, revoke its former owner pairing, invalidate active sessions and use a new invitation and proxy key. Approve each trusted device again. Preserve previous revocations and keep the original state and audit history in an encrypted backup. If the new route fails, leave hosted access offline and use a direct paired client.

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
- To test native writes on a separate, authorized, disposable gateway session, run `./kraken-link gateway "$G" --edge --control`. It requires `$G/approvals.jsonl`. Verify that owner policy asks before sensitive actions, one decision produces one durable entry and an unavailable ledger blocks the decision. Check **New chat → Runs on**, the chosen provider, one harmless prompt, reconnect and **Stop**. Review current history before resending a prompt.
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

A 403 suggests the subject, email, proxy include or origin does not match. For a 502, check the service account, directory mode, nginx group and socket health. After an unclean shutdown, verify the socket belongs to this gateway and has no live listener before removing a stale file. Never replace an active socket. If the app cannot return from consent, check the exact registered callback, the matched native paths and iPhone build. An old browser shell may need a full reload after deploying the matched web assets. Clearing site data loses the browser identity, so disown the old one and approve a fresh one. If authorization succeeds but chats stay empty, verify owner reachability, the link and `--project` mapping. Never work around an error by forwarding the proxy key to a client.

[Start here](START-HERE.md) · [Recovery](RECOVERY.md) · [Security scope](SECURITY.md)
