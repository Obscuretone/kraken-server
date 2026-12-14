## Client protocol v1

One WebSocket carries requests, replies and events for the selected installation. The `kraken.protobuf.v1` subprotocol uses one binary frame per message. The JSON examples show the same application fields. The legacy `kraken.v1` subprotocol uses one UTF-8 JSON object per text message. `version` is the integer `1` on every frame. A peer that receives an unsupported version closes the WebSocket with protocol error `1002`. v1 receivers may ignore unrecognized object fields. New required fields, new tags sent to existing clients, or changes to existing semantics require a new version. Optional fields may be omitted or set to `null`.

### Frames

```json
{"version":1,"request_id":"call-1","command":{"type":"open_chat","chat_id":"chat-a","after":null}}
{"version":1,"type":"reply","request_id":"call-2","result":{"type":"turn_accepted","turn_id":"turn-a"}}
{"version":1,"type":"error","request_id":"call-3","code":"conflict","message":"Turn already finished"}
{"version":1,"type":"event","event":{"chat_id":"chat-a","position":{"stream_id":"stream-a","sequence":5},"update":{"type":"text_delta","item_id":"reply-a","append":"Streaming works."}}}
```

All IDs and pagination cursors are opaque nonempty strings. Request IDs are client-generated and unique within a connection. Every decoded v1 request gets one correlated `reply` or `error`. A v1 request with a usable `request_id` and malformed command gets `invalid_request`, and one with an unknown command type gets `unsupported`. Frames without a usable version or request ID close with `1002`. Error codes are `invalid_request`, `not_found`, `conflict` for stale or conflicting state, `unsupported` for unavailable operations, `unavailable` for temporary dependency failures, and `internal`. `message` is safe for display. Replies may arrive out of request order or interleave with events. A lost reply leaves the command outcome unknown. A request ID does not provide idempotency across connections.

### Hosted workspaces in v0.1.0-alpha.2

This deployment profile changes admission for both JSON and Protobuf. Match the
client, gateway and edge to the same alpha. The v1 envelope is unchanged.
Older clients that start by listing workspaces cannot use this profile.

After ntka authentication, the **first** application command within eight
seconds must be `identify_frontend`. Supply `identity.key` as 64 lowercase hex
characters from 32 cryptographically random bytes, unique to this origin and
client profile, plus a printable `identity.name`. Send it only to the trusted
gateway over the authenticated channel. Do not log it. The public enrollment
ID is the first 32 lowercase hexadecimal characters of SHA-256 of the ASCII
key string. An operator compares that ID in person and approves it on the
gateway. The gateway derives a separate key for the workspace owner.

Wait for a correlated `accepted` before requesting data. An unapproved client
receives `device_pending` and must wait for approval, then reconnect. A revoked
key receives `device_revoked` and must be retired. Revocation during a live
session can close the socket with code `4003` or race a transport disconnect.
Stop automatic retries on explicit revocation, clear in-memory chat state and
require deliberate re-enrollment. Treat transport failures as an unknown
operation outcome until reconciled. A device grant, an ntka session and a
chat assignment have independent lifetimes.

### Direct native owner connection

On the owner, `device_only: true` disables legacy shared-token admission. Device
disown closes active links and prevents reuse of the pairing. Clearing a chat
assignment only removes an obsolete frontend record and preserves all
execution-owner fences. See [recovery](../linking/guides/RECOVERY.md).

An explicitly paired native viewer opens `/v1/socket` over TLS using `kraken.protobuf.v1`. The TLS trust comes from the pairing file, and `kraken-server` authenticates the viewer’s pairing token before the WebSocket upgrade. The viewer asks for `describe_installation` and compares the authenticated installation ID with the saved pairing before sending an owner operation.

The native owner exchange adds `owner_request`, `owner_reply` and bounded `owner_stream` frames to the binary envelope. Request and reply values preserve exact 64-bit integers. A single exchange carries one scoped owner operation and any associated terminal or transfer bytes. The TLS listener runs in the workspace owner process. It hands requests to the same workspace dispatcher that serves the local owner socket. Existing workspace checks, engine epochs, and operation receipts apply there. Chat and workspace transfers retain their existing manifest and receipt verification. Standard web viewer endpoints keep their existing command and event types.

An owner catalog page can include `codex_handoffs`, keyed by chat ID for rows on that page. `local` means this installation has a copy with no handoff fence. `released` means it retained a read-only copy after handing off the chat. `pending_publication` means an incoming copy is still being published. An absent entry means the handoff state is unknown or the chat uses another provider. The owner checks workspace authorization and the write fence on each operation.

When `chat_control` reports `status.shared: true`, every authorized frontend can send, queue, steer, or answer a pending interaction on that execution owner. The owner still checks the chat, turn, and interaction identifiers. The saved assignment remains available for compatibility with earlier handoff records. A status without `shared` uses the earlier assignment rules.

The catalog revision changes when the source commits its release and when the destination publishes the incoming chat. `catalog_revision` and `owner_sidebar` report the same revision within the owner epoch. A replay of a completed move leaves the revision unchanged.

A native prompt in a snapshot or `native_interaction_changed` carries an opaque `interaction_id`. Send it with `answer_native_interaction` alongside the original numeric request. It remains stable through replay while that exact prompt is pending. A missing or stale ID returns `conflict`, including if a replacement owner reused the number.

### Receipts through the private relay

Open the affected chat and obtain a window with `{"type":"operation_window"}`. Before sending a message, approving a request, or stopping a turn, generate one UUIDv4 and wrap the command in `execute_once` with the `window`, `operation_id`, and original `command`. The reply uses the normal command result. After a lost reply, reopen the same chat and send the identical wrapper with a fresh connection-local request ID. The Mac compares the chat, action and payload and returns the original result. A different payload with the same operation ID returns `conflict`.

The gateway retains receipts for the current and previous one-hour windows while the process is running. Capacity is 8,192 receipts across those windows. When full, the gateway refuses new operations and still answers retained receipts. An expired window or gateway restart returns `outcome_unknown` and does not execute the old action. Use the Mac chat to reconcile that result. Keep the original operation ID and window until a result arrives. The encrypted Mac reply is the confirmation. Relay delivery only indicates that ciphertext reached the next hop.

### Commands and replies

| Command `type` | Fields beside `type` | Result `type` and fields |
| --- | --- | --- |
| `describe_installation` | None | `installation` with `installation_id`, `name` and `online` |
| `list_projects` | None | `projects` with `projects: Project[]` |
| `list_chats` | `project_id`, optional `cursor` | `chats` with `chats: Chat[]` and optional `next_cursor` |
| `open_chat` | `chat_id`, optional `after: Position` | `opened` with `chat_id`, `through: Position` and `sync` |
| `list_models` | `chat_id` | `models` with `models: ModelChoice[]` |
| `begin_attachments` | `chat_id` | `accepted` |
| `upload_attachment` | `chat_id`, file `id`, `name`, total `size`, byte `offset`, base64 `data` | `accepted` |
| `send` | `chat_id`, `text`, optional `attachments` | `turn_accepted` with `turn_id` |
| `stop` | `chat_id`, `turn_id` | `accepted` |
| `queue` | `chat_id`, `text`, optional `attachments` | `queued` with `queue_id` |
| `steer` | `chat_id`, `turn_id`, `text`, optional `attachments` | `accepted` |
| `answer_approval` | `chat_id`, `approval_id`, `decision` (`approve` or `deny`) | `accepted` |
| `change_model` | `chat_id`, `model: ModelSelection` | `accepted` |
| `identify_frontend` | `identity` with `key` and `name` | `accepted` |
| `chat_control` | `chat_id`, `change` with `type` equal to `read` or `assign` | `chat_control` with `status` |
| `push_settings` | optional `endpoint` | `push_settings` with optional `public_key` and `subscribed` |
| `subscribe_push` | `subscription` with `endpoint`, `p256dh`, `auth` | `accepted` |
| `unsubscribe_push` | `endpoint` | `accepted` |

Configure one stable `KRAKEN_SYNC_INSTALLATION_ID` UUID and a `KRAKEN_SYNC_INSTALLATION_NAME` per installation. Use that identity on every route to the same owner and retain it across process restarts. An authenticated viewer can ask for it before opening a chat and check it again on reconnect. The workspace gateway derives `online` from its ability to contact the owner. A gateway without an installation identity returns `unavailable`. The UUID identifies the installation within the authenticated connection. Pairing or endpoint authentication establishes trust.

Web Push commands are optional extensions for the trusted owner gateway. An absent `public_key` means push enrollment is unavailable. `subscribed` refers to the supplied endpoint. Registration and removal can be retried with the same subscription. Use the browser's push subscription values and treat them as secrets.

`Project` has `project_id` and `title`. `Chat` has `chat_id`, `project_id` and `title`. A chat-list cursor is bound to its project. `ModelChoice` has `model_id`, `label`, `provider_label` for display and `efforts` (an array of opaque strings). `ModelSelection` has a `model_id` from that chat's catalog and an optional `effort`. An absent effort requests the model default. A model change stays within the chat's provider.

### Shared frontend access

On the owner-attached route, an authenticated client identifies its frontend once per connection. The `key` is a private random 32-byte value encoded as lowercase hex. Keep it across reconnects. The owner derives a stable frontend ID from its hash. The `name` is a label and carries no authority.

Use the chat snapshot and connection state to enable chat actions. All authorized frontends attached to the same writable chat can act on it. The current execution owner checks and serializes those actions.

The legacy `chat_control` command can read or change saved assignment metadata used in Codex handoff records. The handoff signs any carried metadata together with the release. Workspace authorization and the execution owner's write fence govern chat access after publication.

`send` starts a turn on an idle chat. `queue` adds a follow-up to the chat's queue. `steer` targets an active turn. The phone gateway accepts up to 8 KiB of UTF-8 prompt text and requires text or at least one attachment. `stop` and `steer` return `conflict` when their target turn is no longer active. `answer_approval` applies to a pending request within the specified chat. The first valid decision wins. A stale or already resolved approval returns `conflict`. `accepted` confirms command acceptance. Events carry the resulting turn, approval or model state.

An authorized frontend can start an attachment batch for its open, writable native chat. Upload each file in order using its own UUID, with chunks of up to 24 KiB before base64 encoding. A batch supports up to eight files and 32 MiB total, with a limit of 10 MiB per supported image. The final chunk is acknowledged after the complete file is saved in the execution workspace. Pass the attachment IDs to the turn command and to both stages of any explicit skill review. The upload batch belongs to the open chat and socket. If the socket closes before submission, upload the draft files again. Once submitted through `execute_once`, retry the original receipt request with its existing IDs.

### Chat events

| Update `type` | Fields beside `type` | Application |
| --- | --- | --- |
| `item_upserted` | `item: Item` | Add an item at the end or replace an existing item with the same ID in place. |
| `text_delta` | `item_id`, `append` | Append text to an item established by a snapshot or earlier upsert. |
| `chat_execution_changed` | `read_only`, `execution` | Apply an execution-owner transition to the open chat immediately. |
| `turn_changed` | `turn: Turn` | Replace the chat's current or most recent turn. |
| `approval_requested` | `approval: Approval` | Add a pending approval. |
| `approval_resolved` | `approval_id`, `resolution` (`approved`, `denied` or `expired`) | Remove the pending approval. |
| `quota_changed` | `quota: QuotaWindow[]` | Replace the visible quota windows for this chat. An empty array clears them. |
| `queue_changed` | `queue: QueueItem[]` | Replace the chat's queue in execution order. |
| `model_changed` | `model: ModelSelection` | Replace the chat's selected model and effort. |

- `Item` has `item_id`, `turn_id`, `kind` (`user`, `assistant`, `tool` or `status`) and `text`. IDs are stable within a chat. User and assistant text may contain Markdown. Tool and status text are plain text. Text is untrusted display content.
- `Turn` has `turn_id`, `status` (`running`, `completed`, `stopped` or `failed`) and optional display `message`.
- `Approval` has `approval_id`, `turn_id`, `summary` and optional display `command`. It represents one specific action. An approval that can no longer be answered is resolved as `expired`.
- `QuotaWindow` has `label`, integer `used_percent` from 0 through 100, optional integer `window_minutes` and optional `resets_at_unix` in Unix seconds. A provider-wide quota change can produce one local event for each affected chat.
- `QueueItem` has `queue_id` and `preview`.

### Sequence and reconnect

`Position` is `{ "stream_id": "…", "sequence": 0 }`. Every event has a `chat_id` and a position. Each chat stream starts at event `1` and advances contiguously, once per published event. Zero is a baseline position. Sequence numbers are safe JSON integers up to `9007199254740991`. Retained events keep their original positions across clients and replays. A stream keeps its ID only while the server can preserve its positions. If positions are reset, including after a restart without a persisted position, or the sequence is exhausted, the server uses a fresh stream ID. Different chats advance independently.

In an `opened` reply, `through` is the server's inclusive high-water mark for that chat. The reply establishes the subscription boundary. If a client reopens a chat on the same socket, the reply replaces its previous subscription for that chat. Frames for different chats can interleave.

- `sync.type: snapshot` replaces local state at `through`. It includes `chat: Chat`, ordered `items: Item[]`, `transcript_truncated`, optional `turn: Turn`, `pending_approvals: Approval[]`, `quota: QuotaWindow[]`, `queue: QueueItem[]` and optional `model: ModelSelection`. A bounded transcript may omit older items, but includes any items still receiving deltas. Subsequent events for that chat start after `through`.
- `sync.type: replay` keeps local state. After the `opened` reply, the server delivers retained events in `(after, through]` before live events for that chat. Replay is available when `after` matches the stream, is at or below `through`, and the full interval is retained. A missing position, a changed stream or an unfillable range gets a snapshot.
- The client stores the last fully applied position per chat. Within the same stream it discards events at or below that position and applies only the next contiguous event. On a forward gap or an unexpected stream ID, the client reopens from its last applied position. A client without the corresponding local state requests a snapshot by omitting `after`.

The Rust types are in `src/client_protocol.rs`. The local recording in `tests/fixtures/client-protocol-v1.jsonl` uses a turn captured from the existing disposable App Server fixture and normalized to v1 with synthetic Kraken IDs. The replay test checks serialization, transcript reconstruction, quota, approval resolution and duplicate handling.
