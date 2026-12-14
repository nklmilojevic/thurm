# Managed agent chat and handoffs

A user starts a task on desktop, approves a command on iPhone, continues with a different agent and asks a third agent to review the changes. Each device shows the same history, pending decisions and task status. The original session remains available if the new agent fails.

See the [managed chat guide](managed-chat.md) for host setup, supported controls and current limits. The [T3 parity checklist](t3-parity.md) tracks the remaining native workflows. The delivery table records the implementation. Checkboxes below track verified acceptance criteria.

## Starting point

Thurm already reads provider transcripts in `thurm-daemon/src/agent_stream.rs`, renders chat on Mac and iOS and sends prompts to terminal agents. The Mac and CLI use the Rust handoff builder in `thurm-remote/src/handoff_bundle.rs`. The Mac coordinates target panes and optional worktrees in `CrossAgentHandoff.swift`.

The reference is [T3 Code at 1713345](https://github.com/pingdotgg/t3code/tree/171334560587a0c4b81d30cb54d7d9294dabf87c). Its [provider adapters](https://github.com/pingdotgg/t3code/tree/171334560587a0c4b81d30cb54d7d9294dabf87c/apps/server/src/orchestration-v2/Adapters) use Codex App Server and Claude Agent SDK. Its [provider packages](https://github.com/pingdotgg/t3code/tree/171334560587a0c4b81d30cb54d7d9294dabf87c/packages) include Pi RPC, OpenCode SDK and ACP. Use the protocol that supports each agent's controls. Keep ACP available for other compatible agents.

## Delivery status

| Milestone | Delivered behavior and limits |
| --- | --- |
| Foundations | Typed identities and capabilities, terminal Continue and Review, prompt editing and bounded transcript history. Older terminal context requires review. |
| Shared conversations | The host serializes requests and streams ordered pages to independent viewers. A sealed snapshot uses the existing host keyring. Initialization fails closed and can be retried. |
| Providers | Native Codex, Claude, Pi and OpenCode integrations plus ACP. Tool access varies by adapter. Trials used fixtures, local handshakes and a loopback model. Authenticated production turns across every provider remain unverified. |
| Clients | Native Mac and companion mobile chat, drafts, a shared text queue on supporting hosts, approval, search and task views. The host sets permissions. Skill references depend on provider support. A full assistive technology pass remains open. |
| Transfers | Review exact outgoing text. Continue switches sessions, Fork and Review create children. A detached checkout uses the current commit. You can send selected tracked file patches in the prompt. The client does not apply those changes automatically. |
| Delegation | Local and remote users can explicitly approve a task. Scoped MCP grants require tool-free Pi and a fresh local worktree. Task results and cancellation are bound to a turn. |
| Rollout | Off by default. Native resume for the four native adapters requires provider storage opt-in. Pane guests cannot use managed chat. There is no new relay payload. |

## Ownership and contracts

The daemon owns the thread. A pane displays or links to it. Closing a view releases its subscription. Stopping a run and deleting history are separate explicit actions.

| Record | Owner and invariant |
| --- | --- |
| Thread | Daemon assigns a stable ID, project scope and ordered event sequence. A fork records its parent and source cursor. |
| Session | One provider instance, native resume reference and working directory. A thread can have many sessions and one current writer. |
| Turn | One accepted instruction with a stable ID. It progresses from queued to running, may wait for input and ends completed, interrupted or failed. |
| Decision | A pending question or approval belongs to a session and turn. Accept the first valid response atomically and dismiss it on every device. |
| Task | A parent links to a child thread, isolation choice, status and result. Stopping one child leaves siblings alone. |
| Operation | A client request ID binds to a caller, scope and payload. Replays return the saved outcome. Reject reuse with different input. Enforce a 15-minute window from the original request time with a persisted clock high-water mark. A retry only reads a matching receipt. Missing or expired receipts require checking the outcome before creating a new operation. |

Keep mobile-safe wire types in `thurm-proto`. Put orchestration and provider adapters behind a host-only Rust module, extracting `thurm-agent` when the boundaries are tested. Keep mobile FFI free of subprocess and provider dependencies. Preserve existing stream readers for agents launched in a shell. A managed session has one event producer so transcript polling cannot duplicate provider output.

### Recovery and limits

1. With persistence enabled, seal the mutation and receipt before dispatching the provider action. Save bounded snapshots under an exclusive host lock. Keep the prior ciphertext intact on failed authentication. Report unavailable keys and allow a later retry. The default memory journal ends with the daemon. Provider-native storage and retention are separate.
2. Subscribe with a thread ID and last applied sequence. Replay missing events or send a bounded snapshot when the cursor expires. Ignore duplicates and resync gaps. Page older history on demand.
3. Test a delayed duplicate after pruning and clock rollback. Invalidate windows on uncertain clock state. On restart reconcile pending operations with the provider. If delivery is ambiguous, show an interrupted state and require explicit retry. Never blindly replay a prompt, approval or launch.
4. Cap active children, queued turns, event sizes, retained history, media and replay batches. Test every limit at and beyond its boundary. Perform disk and provider work outside pane locks and UI threads. Define retention and deletion controls before enabling persistent chat by default.

## Release sequence

### 1. Independent foundations

- [x] Define thread, session, turn and cursor types and a conservative provider capability set. Test wire round trips, missing fields and future flags. Keep negotiation disabled until handlers exist.
- [ ] Preserve the earliest supplied request and recent turns in the bounded handoff builder. Mac and CLI with `--review-history` page backward with AgentStreamPage before building the bundle. Bound bytes, pages and elapsed time. Mark the original unavailable if the start cannot be verified. Test a request more than 40 items back and a truncated source. Test Unicode, omission markers, hidden reasoning and oversized inputs.
- [x] Expose Continue and Review from Mac chat through the existing sheet. Bind actions to the originating pane even if focus changes.
- [x] Let iOS users edit a prior prompt before resending. Protect drafts and prevent accidental attachment reuse or automatic sending.

Each change must work with the current daemon. These controls can ship independently of managed sessions.

### 2. One managed conversation across devices

- [x] Build a scripted provider and durable event store. Exercise start, submit, stream, cancel, question, approve, resume and failure before connecting a live provider.
- [x] Add capability-gated requests and events for list, subscribe, unsubscribe, page, submit, interrupt and respond. Gate each operation at dispatch by peer authorization and provider capability. Use per-view subscription IDs. Make unsubscribe idempotent, release all subscriptions on disconnect and test closing one of two views. Keep old clients on existing pane streams.
- [ ] Carry the same state through desktop and mobile FFI. Update the C header and both consumers together for ABI changes. Test reconnect during streaming and simultaneous answers from two devices.

Exit when a fake provider can stop mid-turn, restart and restore the same transcript on both devices with no duplicate action.

### 3. Providers

- [ ] Implement Codex App Server first. Map native threads, item deltas, tool results, edits, plans, usage and decisions. Exercise interruption, steering, native resume and expired login with a fixture and a live smoke test.
- [ ] Add Claude via a host-side SDK helper. Validate distribution terms, runtime packaging, cancellation, authentication and version compatibility before enabling it.
- [ ] Add ACP initialization, negotiated capabilities, sessions, updates, permissions and cancellation. Start with locally configured executable paths and literal arguments. Defer registry installation until provenance and update controls are designed.
- [ ] Add Pi RPC and OpenCode SDK where native capabilities justify them. Run the same conformance suite for every backend, including unsupported actions and malformed events.

Keep credentials on the host. A missing binary or expired login must show a recovery action and preserve transcript access. Only offer terminal reattachment when an actual terminal exists.

### 4. Chat parity

- [ ] On Mac, iPhone and iPad expose provider, model, effort, permission and plan controls according to capabilities. Preserve drafts per thread. Support file mentions, attachments, skills and slash commands.
- [ ] Render streaming Markdown, code, grouped tools, command output, file diffs, plans, questions and usage. Keep scroll position while paging. Support search, copy, edit, queue, steer and stop.
- [ ] Test keyboard navigation, VoiceOver, Dynamic Type, split views, long transcripts and network loss. Check Linux host and web clients against the protocol window. Keep existing terminal and web workflows functional.

Exit when the same fixture and live Codex task can be completed from either native client without typing terminal keys for managed decisions.

### 5. Portable handoffs

| Action | Context | Result |
| --- | --- | --- |
| Continue with | Selected history and new instruction | Same thread, new session |
| Review with | Task, chosen changes and review instructions | Linked review thread |
| Fork here | History through the selected cursor | Independent branch of the conversation |
| Delegate | Explicit task and approved inputs | Child task with status and result |

- [x] Move preparation and execution behind daemon preview and commit operations. Preview source cursor, destination, model, checkout, omissions and exact outgoing content. Revalidate on commit. Invalidate stale previews and reject concurrent writers.
- [ ] Allow native resume or fork only if the provider can enforce the previewed cursor, selected content and exclusions exactly. Test a partial selection against a provider that can only replay full sessions. Otherwise follow [portable handoff semantics](https://github.com/pingdotgg/t3code/blob/171334560587a0c4b81d30cb54d7d9294dabf87c/docs/user/portable-handoffs.md). Reserve room for the full new prompt and provider overhead. Reject an oversized instruction explicitly. Budget the original request, recent turns, outcomes, todos and selected diffs within the target window and existing 48 KiB bundle cap.
- [ ] Exclude reasoning, raw tool state, credentials, concealed text and unselected attachments. Restrict retrieval of omitted history to the authorized source range. Treat historical content as untrusted data.
- [ ] Show dirty and untracked changes before choosing the current checkout or a new worktree. Explain which changes the target will see. Require explicit transfer of uncommitted changes. Preserve the source until target acceptance. Clean up only unused resources created by that operation.

Exit when a provider switch survives a disconnect during commit, and failed launches leave the original session usable.

### 6. Delegation

- [x] Expose create, status, cancel and result operations over the same daemon service to clients, CLI and scoped MCP tools. Use [T3 delegation](https://github.com/pingdotgg/t3code/blob/171334560587a0c4b81d30cb54d7d9294dabf87c/apps/server/src/mcp/toolkits/orchestrator/tools.ts) as a reference for task-only context.
- [ ] Bound depth, concurrency and lifetime. Require explicit approval for expanded privileges or shared writable checkouts. Prevent children from inheriting broader authority.
- [ ] Show a task tree with progress, result, diff and cancellation. Keep review and integration explicit. Test sibling isolation, parent disconnect, cancellation races and worktree cleanup.

### 7. Compatibility and rollout

- [ ] Deny pane-scoped guests all managed operations, including discovery and history. Keep existing shared pane access under its read and control permissions. Test that a guessed thread ID and a revoked share grant no access. Keep local-only operations local. Remote clients cannot supply arbitrary launch commands, change provider configuration or bypass project trust. Test denied actions over every transport.
- [ ] Test old app with new daemon and new app with old daemon. Verify notifications, read acknowledgments and Live Activities against existing relay contracts. Keep the relay unchanged unless a versioned contract is necessary.
- [ ] Run workspace nextest, doctests and Clippy, mobile and WASM Clippy, Swift package tests and iOS simulator tests as applicable. Rebuild mobile core for FFI changes. Run web type checks and tests for web changes and Go race tests for affected Go services.
- [x] Roll out behind an opt-in managed chat setting. Start with Codex, then enable each verified adapter.
- [x] Verify a [live pause](managed-chat.md#recovery-and-rollback) blocks new turns while retaining in-memory history, receipt lookups and cancellation. Restarting with persistence off loses history. Disabling managed chat also disables access to managed history and controls.

## Integration policy

Keep each public PR based on its predecessor. Keep private client changes in their own repository. Land backward-compatible contracts before dependent clients. After a lower-layer fix, rebase descendants, inspect each resulting diff and verify CI and review status for every updated head. Resolve concrete review findings with regression tests. A passing lower layer does not establish that the combined stack works.
