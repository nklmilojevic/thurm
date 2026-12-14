# T3 Code chat parity

The reference is [T3 Code at 17133456](https://github.com/pingdotgg/t3code/tree/171334560587a0c4b81d30cb54d7d9294dabf87c). This follow-up to the [managed agent plan](agent-chat-plan.md) covers the gaps found by comparing the host, Mac and mobile clients with T3. The release gate for each workflow is observable behavior on Mac, iPhone and iPad. Keep terminal chat available on older hosts. Check off a workflow only after exercising the corresponding acceptance case.

## Choose a provider and compose a prompt

- [ ] Show the host's model choices, supported effort levels and effective permissions. Switch between models with incompatible settings. Clear invalid settings before sending. A model selection cannot grant write access.
- [ ] Discover supported skills and commands for the selected project. Change projects mid-search and confirm stale suggestions disappear. Confirm the selected action runs once and never invoke an unsupported command.
- [ ] Attach multiple images, inspect and remove one, edit the remaining prompt and switch threads before sending. Preserve the draft and enforce host size and count limits. Exclude attachments from transfers unless explicitly supported and selected.

## Continue work across devices

- [ ] Queue A and B from Mac, remove A and edit B on iPhone, then disconnect. On success only edited B runs once. Stop the original turn and confirm the queue remains paused. Reject edits from stale views. Never auto-dispatch an uncertain turn after restart.
- [ ] Pin and archive threads. Restore an archive on another device without losing history or child links. Keep archive separate from permanent deletion.
- [ ] Present grouped tools, failures and navigable patches. Run a turn with ten tools, one failure and two edits to the same file. Keep the failure visible, show the latest patch and retain scroll position.
- [ ] Render plan step updates, token usage and available context. Show a percentage only with known capacity and occupancy. Offer compaction only through a supported provider API. Preserve the draft during compaction.

## Review and transfer changes

- [ ] Deliver two child results after the parent turn ends. Distinguish waiting, failed and completed tasks and retain unread state across reconnects. Open a child result and its diff from the parent. Reading results never applies changes.
- [ ] Choose history and tracked changes for a review. Exclude a private message and one of two modified files. Confirm the exact prompt and reject stale changes. Treat sharing a checkout, including a patch in context and applying edits as separate decisions.
- [ ] Verify the transferred patch against a detached checkout before offering to apply it. Keep untracked files and unselected hunks out of the transfer. Preserve both original checkouts on failure.

## Verification

Use the same scripted turn on both native clients before running a live provider. Include interruption, an expired receipt, competing decisions, a stale checkout and network loss. Check VoiceOver, keyboard navigation, large type and split view. Record the provider version and which actions were actually exercised. A mock response verifies client behavior only.

Reference locations in T3 include ChatComposer, QueuedRunsControl, MessagesTimeline, ProposedPlanCard, ThreadSubagentsPanel, DiffPanel, CommandPaletteThreadActions and the server's ContextHandoffService.
