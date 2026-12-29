/*
 * thurm.h — C interface between the Thurm macOS app (Swift) and the Rust core.
 *
 * The Rust side (libthurm_ffi.a) connects to the session daemon `thurmd`, which owns
 * every PTY and terminal state. The app is a thin client: it forwards input, receives
 * screen frames and renders them with Metal + CoreText.
 *
 * Threading: every function may be called from any thread. Callbacks are invoked on a
 * Rust background thread; hop to the main queue before touching AppKit.
 *
 * Signals: on Unix, the first connect, probe, or remote-management entry point switches
 * SIGPIPE from SIG_DFL to SIG_IGN once per process so broken pipes/sockets return EPIPE
 * instead of terminating the host. Any non-default SIGPIPE handler is preserved.
 *
 * Strings returned as `char *` are heap allocated and must be released with
 * thurm_string_free(). Strings returned as `const char *` are borrowed.
 */
#ifndef THURM_H
#define THURM_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct thurm_client thurm_client;
typedef uint64_t thurm_pane_id;

/* A daemon event, JSON encoded. See docs/PROTOCOL.md for the shapes. Examples:
 *   {"PaneInfo":{"id":1,"title":"zsh",...}}
 *   {"PaneExited":{"pane":1,"code":0}}
 *   {"Notify":{"pane":1,"title":"Claude Code","body":"needs your input","escalated":false,"policy_rule":null}}
 *   {"PolicyAuditAdded":{"id":1,"timestamp_ms":...,"pane":1,...}}
 *   {"Ui":{"Split":{"target":1,"pane":4,"dir":"right"}}}
 *   "ConfigReloaded"                     (unit variants are bare strings)
 *   "Disconnected"                       (connection to the daemon was lost)
 *   {"ClipboardStore":{"pane":1,"text":"...","user":true}}   (copy on select: the user's own
 *                                        selection; without "user" it is a program's OSC 52)
 *   {"ClipboardWrite":{"pane":1,"id":7,"text":"..."}}   (a clipboard tool copies, or clears with
 *                                        "text":null; per the Mac's write policy, then answer it
 *                                        with thurm_clipboard_answer: empty data done, NULL refused)
 */
typedef void (*thurm_event_cb)(void *ctx, const char *json);

/* New screen contents are available for `pane`: call thurm_grid_lock() on the next display
 * refresh. Coalesced: called at most once per frame the daemon sends. */
typedef void (*thurm_frame_cb)(void *ctx, thurm_pane_id pane);

/* Optional client capability flags for `thurm_connect_with_flags`,
 * `thurm_connect_socket_with_flags`, and `thurm_direct_connect_host_with_flags`. Combine with
 * bitwise OR; pass 0 for the default capability set. */
#define THURM_CONNECT_FLAG_PANE_UID ((uint64_t)1u << 0)
#define THURM_CONNECT_FLAG_AGENT_STATUS_SINCE ((uint64_t)1u << 1)

/* Connect to the daemon, spawning `daemon_path` (the thurmd executable, e.g. inside the app
 * bundle) if no daemon is running. `daemon_path` may be NULL to never spawn.
 * `client_name` identifies the client in logs. Returns NULL on failure and, when `err` is
 * non-NULL, stores an error string to free with thurm_string_free(). */
thurm_client *thurm_connect(const char *daemon_path, const char *client_name,
                            thurm_event_cb on_event, thurm_frame_cb on_frame, void *ctx,
                            char **err);

/* Like `thurm_connect`, with optional capability opt-in flags (`THURM_CONNECT_FLAG_*`). */
thurm_client *thurm_connect_with_flags(const char *daemon_path, const char *client_name,
                                       uint64_t flags, thurm_event_cb on_event,
                                       thurm_frame_cb on_frame, void *ctx, char **err);

/* Like thurm_connect, to the daemon listening on `socket`: a remote host's daemon through the
 * tunnel's local end (see thurm_remotes_start). Each connection has its own panes: pane ids
 * are only unique per connection. `ctx` comes back with every callback, so it can say which
 * connection an event or frame belongs to. */
thurm_client *thurm_connect_socket(const char *socket, const char *daemon_path,
                                   const char *client_name, thurm_event_cb on_event,
                                   thurm_frame_cb on_frame, void *ctx, char **err);

/* Like `thurm_connect_socket`, with optional capability opt-in flags (`THURM_CONNECT_FLAG_*`). */
thurm_client *thurm_connect_socket_with_flags(const char *socket, const char *daemon_path,
                                              const char *client_name, uint64_t flags,
                                              thurm_event_cb on_event, thurm_frame_cb on_frame,
                                              void *ctx, char **err);

/* Close the connection. Strictly non-blocking (`@MainActor`-safe); panes keep running inside
 * remote daemons, while in-process direct hosts are signalled to cancel and end their shells. */
void thurm_disconnect(thurm_client *client);

/* Close the connection and, when `client` is an in-process direct host (`thurm_direct_connect*`
 * or `thurm_direct_connect_host`), wait up to `timeout_ms` (clamped to 5000 ms) for creating
 * panes, remote `kill`, SSH disconnect, and Mosh close datagrams. Do not call from `@MainActor`. */
void thurm_disconnect_and_wait(thurm_client *client, uint64_t timeout_ms);

/* Returns `true` when `client` is backed by an in-process `Direct` host (`thurm_direct_connect*`
 * or `thurm_direct_connect_host`), `false` otherwise (including when `client` is NULL). */
bool thurm_is_direct_host(const thurm_client *client);

/* Optional teardown hook for `ctx`, invoked once when the last reference holding `ctx`
 * (including background reader and sync-flush tasks) drops. Safe to call with NULL.
 * It may run on any thread (the reader thread, a background task, or the caller's), never
 * necessarily the main one: it must only release what `ctx` holds, without touching UI or
 * main-thread state.
 * When any connect function fails and returns NULL, any in-flight callback has completed and
 * `ctx` is detached before returning, so the caller may immediately release `ctx`. */
typedef void (*thurm_ctx_drop_cb)(void *ctx);
void thurm_client_set_ctx_drop(thurm_client *client, thurm_ctx_drop_cb on_drop);

/* Monotonic, non-zero identifier for this connection (0 when `client` is NULL). Never reused
 * across `thurm_client` lifetimes. */
uint64_t thurm_connection_id(const thurm_client *client);

/* Callback for asynchronous requests (`thurm_request_async`, `thurm_write_temp_file_async`):
 * `json` is heap allocated and must be freed with thurm_string_free(). */
typedef void (*thurm_response_cb)(void *ctx, char *json);

/* Write `data` to a new file (0600) in the daemon's runtime directory, on the daemon's machine,
 * and return its path (NULL with `err` set on failure). An image pasted into a remote pane goes
 * over like this, and the program gets a path it can read. Free the result. Gives up after
 * 30 seconds on a stalled daemon. */
char *thurm_write_temp_file(thurm_client *client, const char *name, const uint8_t *data,
                            size_t len, char **err);

/* Asynchronous variant of `thurm_write_temp_file`: copies `name` and `data` before returning
 * so caller buffers may be freed immediately, writes on a background thread, and invokes `cb`
 * with `{"Text":"/path/..."}` or `{"error":"..."}` (free with `thurm_string_free()`). If
 * `timeout_ms` is 0, defaults to 30000 ms. If `client` or `data` is invalid, `cb` is invoked
 * synchronously before returning. */
void thurm_write_temp_file_async(thurm_client *client, const char *name, const uint8_t *data,
                                 size_t len, uint64_t timeout_ms, thurm_response_cb cb,
                                 void *ctx);

/* Whether the daemon listed `cap` (e.g. "transfer") in its answer to the Hello. */
bool thurm_has_capability(thurm_client *client, const char *cap);

/* Files to and from the connection's host, on streams through its daemon ("transfer"
 * capability). Each runs on a thread of its own; `cb` gets JSON on that thread:
 * {"done":n,"total":n} as bytes go, then once {"finished":true,"error":null|"...",
 * "cancelled":bool,"unsupported":bool,"folder":bool,"not_found":bool (nothing at a
 * download's path),...}. Both return an id for the cancel calls, or 0 when nothing started:
 * then the final callback has already come, on the calling thread, before the return (bad
 * arguments, or no thread to run on). */
typedef void (*thurm_transfer_cb)(void *ctx, const char *json);

/* Send files (and optionally folders) to `pane`'s host as one batch. `files_json` is either:
 *   - a legacy array: `[{"path":"/local/file"}]` (with optional `"name"` to send under another
 *     name; always uses `"drops"` with `"allow_folders":false`), or
 *   - an options object (unknown keys rejected), e.g.:
 *     `{"destination":"pane_cwd","allow_folders":true,"files":[{"path":"/local/folder"}]}`.
 *     Omitted `"destination"` defaults to `"drops"` and omitted `"allow_folders"` defaults to
 *     `false`.
 *
 * Folders are accepted only when `"destination":"pane_cwd"` and `"allow_folders":true`, AND the
 * daemon advertises `"transfer-cwd"`. Setting `"allow_folders":true` with `"destination":"drops"`
 * still refuses folders. Against an older daemon that advertises `"transfer"` without
 * `"transfer-cwd"`, `"destination":"pane_cwd"` automatically falls back to `"drops"` for regular
 * files and refuses folders.
 *
 * Once all entries have landed, the daemon types their top-level paths into the pane; if one
 * fails, nothing is typed and only upload-created entries are rolled back (existing files in the
 * pane CWD are never overwritten or deleted). A cancel that reaches the daemon before the batch is
 * complete does the same; once the paths are typed it is too late, and the final callback says the
 * upload went ("error":null). */
uint64_t thurm_upload(thurm_client *client, thurm_pane_id pane, const char *files_json,
                      thurm_transfer_cb cb, void *ctx);
void thurm_upload_cancel(uint64_t transfer);

/* Fetch the regular file at `path` on `pane`'s host (relative to the pane's directory, `~`
 * for home) into `dest`, written beside it and then moved there, replacing whatever `dest` is
 * (for a destination the caller owns; see thurm_download_to_folder for a folder others write to). Cancelling stops a download
 * under way and deletes what it wrote beside `dest`, leaving a file already at `dest` as it was;
 * a download already moved into place stays, and the final callback says it was saved. With `if_version` (or NULL)
 * still the file's version, nothing is written ("not_modified":true). A file over `max_bytes`
 * (0: no limit) is refused. The final callback has "info":{"name","path","size","modified"
 * (ms since 1970),"version"|null}. */
uint64_t thurm_download(thurm_client *client, thurm_pane_id pane, const char *path,
                        const char *dest, const char *if_version, uint64_t max_bytes,
                        thurm_transfer_cb cb, void *ctx);
void thurm_download_cancel(uint64_t transfer);

/* Like thurm_download, into the folder `dir` (one others write to, like ~/Downloads) as
 * `name`, or `name 2`, `name 3`... when taken: written in a private folder of its own inside
 * `dir`, then moved in by a rename that never replaces a file, so nothing already in `dir` is
 * written into, moved or deleted. The final callback's "saved_to" is where it went. Cancel
 * with thurm_download_cancel. */
uint64_t thurm_download_to_folder(thurm_client *client, thurm_pane_id pane, const char *path,
                                  const char *dir, const char *name, thurm_transfer_cb cb,
                                  void *ctx);

/* Answer the daemon's {"ClipboardQuery":{"pane":1,"id":7,"mime":"text/plain"}} (a clipboard tool
 * in the pane pastes): `len` bytes at `data` in that type ("TARGETS": the types the clipboard
 * holds, one per line), at most 32 MiB, or NULL to refuse. A {"ClipboardWrite":...} is answered
 * the same way: empty data (not NULL) once done, NULL when refused. Does not wait. */
void thurm_clipboard_answer(thurm_client *client, uint64_t id, const uint8_t *data, size_t len);

/* Callback for thurm_clipboard_read_chunk_async: when `err` is NULL, `data` points to `len`
 * borrowed bytes (non-NULL even when `len == 0`) and `eof` is true on the final chunk; when
 * `err` is non-NULL, `data` is NULL and `len` is 0. Both `data` and `err` are borrowed for
 * the duration of the callback only. */
typedef void (*thurm_clipboard_chunk_cb)(void *ctx, const uint8_t *data, size_t len, bool eof,
                                         const char *err);

/* Asynchronously reads a byte chunk from a spooled clipboard payload (`Event::ClipboardSpoolReady`
 * with `inline == NULL`). `max_bytes == 0` defaults to 48 KiB and clamps to 960 KiB.
 * Requires the daemon's `clip-spool` capability. */
void thurm_clipboard_read_chunk_async(thurm_client *client, thurm_pane_id pane, uint64_t id,
                                      uint64_t offset, uint32_t max_bytes,
                                      thurm_clipboard_chunk_cb cb, void *ctx);

/* Callback for thurm_read_agent_media_async: when `err` is NULL, `mime` is the validated
 * raster MIME type (e.g. "image/png"), `data` points to `data_len` borrowed bytes (non-NULL
 * even when `data_len == 0`), `total_len` is the full media size, and `eof` is true on the
 * final chunk. When `err` is non-NULL, `mime` and `data` are NULL and `data_len` is 0.
 * Borrowed pointers are valid for the duration of the callback only. */
typedef void (*thurm_agent_media_chunk_cb)(const char *mime, const uint8_t *data, size_t data_len,
                                           uint64_t total_len, bool eof, const char *err,
                                           void *ctx);

/* Asynchronously reads a raw byte chunk of an `AgentMediaRef` attachment registered for `pane`
 * by its 64-char SHA-256 hex `id`. `max_bytes == 0` defaults to 256 KiB and clamps to 960 KiB.
 * Requires the daemon's `agent-media` capability. Invokes `cb` on every exit path. */
void thurm_read_agent_media_async(thurm_client *client, thurm_pane_id pane, const char *id,
                                  uint64_t offset, uint32_t max_bytes,
                                  thurm_agent_media_chunk_cb cb, void *ctx);

/* Re-read this Mac's config into the connection's terminal copies. The local daemon's
 * "ConfigReloaded" does this for its own connection; call it for remote connections. */
void thurm_reload_engine(thurm_client *client);

/* Show the connection's panes in the light or dark variant of this device's theme, without
 * telling the daemon (unlike a "SetAppearance" request, which changes the host's). For the
 * iPhone, which follows its own appearance. */
void thurm_set_local_appearance(thurm_client *client, bool dark);

void thurm_string_free(char *s);

/* ---------------------------------------------------------------------------------------
 * Generic request: `json` is a serde-JSON encoded `Request` (externally tagged), e.g.
 *   {"CreatePane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,
 *     "cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false}}
 *   {"ClosePane":{"pane":3}}
 *   "ListPanes"
 *   {"SetLayout":{"json":"{...layout json...}"}}
 *   "GetLayout"
 *   {"Selection":{"pane":1,"op":{"Start":{"col":0,"row":0,"right_half":false,"kind":"Simple"}}}}
 *   {"Search":{"pane":1,"query":"error","direction":"Backward"}}
 *   {"Scroll":{"pane":1,"scroll":"PageUp"}}   {"Scroll":{"pane":1,"scroll":{"Lines":3}}}
 * Blocks until the daemon answers. Returns a JSON `Response` such as {"PaneCreated":{"pane":5}},
 * "Ok", {"Text":"..."}, {"Layout":"..."|null}, or {"error":"message"}. Free the result.
 * ------------------------------------------------------------------------------------- */
char *thurm_request(thurm_client *client, const char *json);
/* Same as thurm_request, but gives up after timeout_ms (0: no limit) with an error. */
char *thurm_request_timeout(thurm_client *client, const char *json, uint64_t timeout_ms);
/* Sends a request without waiting: cb gets the response JSON (free it with
 * thurm_string_free) on another thread, or an error after timeout_ms (0: no limit). The
 * connection stays open until then, so client may be disconnected meanwhile. */
void thurm_request_async(thurm_client *client, const char *json, uint64_t timeout_ms,
                         thurm_response_cb cb, void *ctx);

/* Same as thurm_request but does not wait for the answer. */
void thurm_send(thurm_client *client, const char *json);

/* ---------------------------------------------------------------------------------------
 * Undo Close (pane/tab close quarantine, requires `undo_close` capability).
 * ------------------------------------------------------------------------------------- */

/* Whether the connected daemon advertises the `undo_close` capability. */
bool thurm_supports_undo_close(thurm_client *client);

/* Close `pane` undoably for up to `undoable_for_secs` seconds (clamped to 600). Falls back
 * to an immediate `ClosePane` when `undoable_for_secs == 0` or the daemon lacks `undo_close`.
 * Returns true on Ok. */
bool thurm_close_pane_undoable(thurm_client *client, thurm_pane_id pane,
                               uint32_t undoable_for_secs);

/* Atomically close `count` panes (`1..=32`) undoably for up to `undoable_for_secs` seconds
 * (clamped to 600). Falls back to immediate `ClosePane` for each pane when
 * `undoable_for_secs == 0` or the daemon lacks `undo_close`. Returns false on NULL/invalid
 * arguments or error. */
bool thurm_close_panes_undoable(thurm_client *client, const thurm_pane_id *panes, size_t count,
                                uint32_t undoable_for_secs);

/* Restore the most recently undoably closed pane or pane group for this caller on
 * `client`'s daemon. Returns a heap-allocated JSON array of restored `PaneInfo` objects
 * (free with thurm_string_free()), or NULL if nothing undoable remains, unsupported, or on
 * error. */
char *thurm_undo_close(thurm_client *client);

/* ---------------------------------------------------------------------------------------
 * Agent Permission Prompts & Interrupts.
 * ------------------------------------------------------------------------------------- */

/* Whether the connected daemon advertises the `pending-prompt` capability. */
bool thurm_supports_pending_prompt(thurm_client *client);

/* Whether the connected daemon advertises the `permission-actions` capability. */
bool thurm_supports_permission_actions(thurm_client *client);

/* Whether the connected daemon advertises the `agent-interrupt` capability. */
bool thurm_supports_agent_interrupt(thurm_client *client);

/* Fetch pending permission prompt metadata (verbatim request when available) for `pane`.
 * Synchronous helper waiting up to 10s (non-blocking callers should use `thurm_request_async`).
 * Returns heap-allocated JSON (`{"PendingPrompt":{...}}`, `{"PendingPrompt":null}`, or
 * `{"error":"..."}`; free with thurm_string_free()), or NULL only on NULL client. */
char *thurm_get_pending_prompt(thurm_client *client, thurm_pane_id pane);

/* Answer `prompt` in `pane` using extended action (`action`: "allow_once" |
 * "allow_for_session" | "deny" | "deny_with_reason"). `reason` is required for
 * "deny_with_reason" and ignored (may be NULL) otherwise. Synchronous helper waiting up to 10s
 * (non-blocking callers should use `thurm_request_async`). Returns heap-allocated JSON
 * (`"Ok"` or `{"error":"..."}`; free with thurm_string_free()), or NULL only on NULL client. */
char *thurm_answer_permission_with(thurm_client *client, thurm_pane_id pane,
                                   uint64_t prompt, const char *action,
                                   const char *reason);

/* Interrupt a working agent in `pane`. Synchronous helper waiting up to 10s (non-blocking
 * callers should use `thurm_request_async`). Returns heap-allocated JSON (`"Ok"` or
 * `{"error":"..."}`; free with thurm_string_free()), or NULL only on NULL client. */
char *thurm_interrupt_agent(thurm_client *client, thurm_pane_id pane);

/* ---------------------------------------------------------------------------------------
 * Scoped Git Diff & Commits (`git-diff` and `git-diff-scopes` capabilities).
 * ------------------------------------------------------------------------------------- */

/* Whether the connected daemon advertises `git-diff`. */
bool thurm_supports_git_diff(thurm_client *client);

/* Whether the connected daemon advertises `git-diff-scopes`. */
bool thurm_supports_git_diff_scopes(thurm_client *client);

/* Asynchronously fetch a scoped git diff for `pane`.
 * `scope_json` may be NULL (defaults to `"working"`), or a JSON-encoded `GitDiffScope`:
 * `"working"`, `"staged"`, `"unstaged"`, or `{"commit":{"rev":null|"..."}}`.
 * When `timeout_ms == 0`, defaults to `12000` ms (12 s; unlike `thurm_request_async` where
 * `0` is unbounded, so UI callers never hang indefinitely).
 * Falls back to `Request::GitDiff` ONLY when scope is `"working"` and the daemon lacks
 * `git-diff-scopes` (while having `git-diff`). Other scopes fail with `{"error":"..."}`
 * if `git-diff-scopes` is absent.
 * Invokes `cb(ctx, json)` with `{"GitDiff":{...}}` or `{"error":"..."}` (free `json` with
 * `thurm_string_free()`). Guarantees `cb` is invoked on every exit path. */
void thurm_git_diff_scoped_async(thurm_client *client, thurm_pane_id pane,
                                 const char *scope_json, uint64_t timeout_ms,
                                 thurm_response_cb cb, void *ctx);

/* Synchronous convenience wrapper over `thurm_git_diff_scoped_async` (12 s default timeout).
 * Returns heap-allocated JSON (`{"GitDiff":{...}}` or `{"error":"..."}`; free with
 * `thurm_string_free()`). */
char *thurm_git_diff_scoped(thurm_client *client, thurm_pane_id pane, const char *scope_json);

/* Asynchronously fetch up to `limit` recent commits (`0` defaults to 20; clamped to 1..=50
 * by the daemon) for `pane`'s repository. Requires `git-diff-scopes`.
 * When `timeout_ms == 0`, defaults to `12000` ms (12 s).
 * Invokes `cb(ctx, json)` with `{"GitCommits":[...]}` or `{"error":"..."}` (free `json`
 * with `thurm_string_free()`). Guarantees `cb` is invoked on every exit path. */
void thurm_git_commits_async(thurm_client *client, thurm_pane_id pane, uint32_t limit,
                             uint64_t timeout_ms, thurm_response_cb cb, void *ctx);

/* Synchronous convenience wrapper (12 s timeout). Returns heap-allocated JSON
 * (`{"GitCommits":[...]}` or `{"error":"..."}`; free with `thurm_string_free()`). */
char *thurm_git_commits(thurm_client *client, thurm_pane_id pane, uint32_t limit);

/* ---------------------------------------------------------------------------------------
 * Program Resume v2 inspection (desktop-only, `desktop` feature; `program-resume-v2` cap).
 * ------------------------------------------------------------------------------------- */

/* Whether the connected daemon advertises `program-resume-v2`. Desktop-only (`desktop`
 * feature; not exported on `mobile` builds). */
bool thurm_supports_program_resume_v2(thurm_client *client);

/* Synchronously fetch Program Resume v2 records (`{"ResumeRecordsV2":[...]}` or
 * `{"error":"..."}`) for one pane (`!all_panes`) or all panes (`all_panes == true`), waiting
 * up to 10s. Desktop-only (`desktop` feature). Returns NULL if `client` is NULL. Free with
 * `thurm_string_free()`. */
char *thurm_resume_records_v2(thurm_client *client, bool all_panes, thurm_pane_id pane);

/* Asynchronous variant of `thurm_resume_records_v2`. Desktop-only (`desktop` feature). When
 * `timeout_ms == 0`, defaults to `10000` ms. Invokes `cb(ctx, json)` on every exit path (free
 * `json` with `thurm_string_free()`). */
void thurm_resume_records_v2_async(thurm_client *client, bool all_panes, thurm_pane_id pane,
                                   uint64_t timeout_ms, thurm_response_cb cb, void *ctx);

/* ---------------------------------------------------------------------------------------
 * Hot paths (asynchronous, no JSON).
 * ------------------------------------------------------------------------------------- */

void thurm_subscribe(thurm_client *client, thurm_pane_id pane);
void thurm_unsubscribe(thurm_client *client, thurm_pane_id pane);

/* Keep up to `limit` recently unsubscribed panes subscribed in the background (LRU) so
 * switching back paints immediately without re-attaching. Default 0 (unsubscribe at once).
 * Setting a lower limit immediately evicts excess warm panes. */
void thurm_set_warm_limit(thurm_client *client, uint32_t limit);
/* Immediately drop `pane` from active and warm caches, unsubscribing if it was subscribed. */
void thurm_evict_pane(thurm_client *client, thurm_pane_id pane);
/* Subscribe `pane` into the warm cache (when the warm limit is > 0 and it is not already
 * subscribed or active) without bumping its active refcount. */
void thurm_prewarm_pane(thurm_client *client, thurm_pane_id pane);

/* Override the retention key used to match retained terminal copies across reconnects (when
 * connecting via different transports to the same host). Passing NULL or empty disables
 * retention for this connection. */
void thurm_set_retention_key(thurm_client *client, const char *key);
/* Drop retained terminal copies for `key`, or all retained panes when `key` is NULL. */
void thurm_clear_retained(const char *key);

/* Raw bytes to the PTY. */
void thurm_input(thurm_client *client, thurm_pane_id pane, const uint8_t *data, size_t len);

/* User paste (bracketed paste is applied when the program enabled it). UTF-8. */
void thurm_paste(thurm_client *client, thurm_pane_id pane, const char *text);

/* Whether `data` (`len` UTF-8 bytes) is safe to paste without a confirmation prompt
 * (no CR, LF, or bracketed-paste end escape `\x1b[201~`). */
bool thurm_paste_is_safe(const uint8_t *data, size_t len);

void thurm_resize(thurm_client *client, thurm_pane_id pane, uint16_t cols, uint16_t rows,
                  uint16_t cell_width_px, uint16_t cell_height_px);

void thurm_focus(thurm_client *client, thurm_pane_id pane, bool focused);

/* Modifier bits (kitty keyboard protocol encoding). */
enum {
    THURM_MOD_SHIFT = 1,
    THURM_MOD_ALT = 2,
    THURM_MOD_CTRL = 4,
    THURM_MOD_SUPER = 8,
    THURM_MOD_HYPER = 16,
    THURM_MOD_META = 32,
    THURM_MOD_CAPS_LOCK = 64,
    THURM_MOD_NUM_LOCK = 128,
};

enum { THURM_KEY_PRESS = 0, THURM_KEY_REPEAT = 1, THURM_KEY_RELEASE = 2 };

/* Named (non text) keys. */
enum {
    THURM_KEY_ESCAPE = 1,
    THURM_KEY_ENTER,
    THURM_KEY_TAB,
    THURM_KEY_BACKSPACE,
    THURM_KEY_INSERT,
    THURM_KEY_DELETE,
    THURM_KEY_LEFT,
    THURM_KEY_RIGHT,
    THURM_KEY_UP,
    THURM_KEY_DOWN,
    THURM_KEY_PAGE_UP,
    THURM_KEY_PAGE_DOWN,
    THURM_KEY_HOME,
    THURM_KEY_END,
    THURM_KEY_CAPS_LOCK,
    THURM_KEY_SCROLL_LOCK,
    THURM_KEY_NUM_LOCK,
    THURM_KEY_PRINT_SCREEN,
    THURM_KEY_PAUSE,
    THURM_KEY_MENU,
    THURM_KEY_KP_0, /* KP_0 .. KP_9 are consecutive */
    THURM_KEY_KP_1,
    THURM_KEY_KP_2,
    THURM_KEY_KP_3,
    THURM_KEY_KP_4,
    THURM_KEY_KP_5,
    THURM_KEY_KP_6,
    THURM_KEY_KP_7,
    THURM_KEY_KP_8,
    THURM_KEY_KP_9,
    THURM_KEY_KP_DECIMAL,
    THURM_KEY_KP_DIVIDE,
    THURM_KEY_KP_MULTIPLY,
    THURM_KEY_KP_SUBTRACT,
    THURM_KEY_KP_ADD,
    THURM_KEY_KP_ENTER,
    THURM_KEY_KP_EQUAL,
    THURM_KEY_LEFT_SHIFT,
    THURM_KEY_LEFT_CONTROL,
    THURM_KEY_LEFT_ALT,
    THURM_KEY_LEFT_SUPER,
    THURM_KEY_RIGHT_SHIFT,
    THURM_KEY_RIGHT_CONTROL,
    THURM_KEY_RIGHT_ALT,
    THURM_KEY_RIGHT_SUPER,
    THURM_KEY_VOLUME_DOWN,
    THURM_KEY_VOLUME_UP,
    THURM_KEY_VOLUME_MUTE,
    THURM_KEY_F1 = 100, /* F1 .. F35 are 100 .. 134 */
};

typedef struct {
    /* 0 = text key (`code` is the unshifted Unicode scalar, e.g. 'a' for Shift+A),
     * 1 = named key (`code` is a THURM_KEY_* value). */
    uint32_t kind;
    uint32_t code;
    uint8_t mods;
    uint8_t action;
    /* Text produced by the key (after Option/IME), UTF-8, may be NULL. */
    const char *text;
    /* Shifted character (e.g. 'A' or '!'), 0 when none. */
    uint32_t shifted;
    /* The key in the US layout (for non-Latin layouts), 0 when none. */
    uint32_t base_layout;
} thurm_key_event;

/* Encoded by the daemon according to the pane's current mode (legacy / kitty protocol). */
void thurm_key(thurm_client *client, thurm_pane_id pane, const thurm_key_event *event);

enum { THURM_MOUSE_PRESS = 0, THURM_MOUSE_RELEASE = 1, THURM_MOUSE_MOVE = 2 };
enum {
    THURM_BUTTON_LEFT = 0,
    THURM_BUTTON_MIDDLE = 1,
    THURM_BUTTON_RIGHT = 2,
    THURM_BUTTON_BACK = 3,
    THURM_BUTTON_FORWARD = 4,
    THURM_BUTTON_NONE = 5,
};

typedef struct {
    uint8_t kind;
    uint8_t button;
    uint8_t mods;
    uint8_t clicks; /* 1, 2 (word) or 3 (line) */
    uint16_t col;   /* viewport cell */
    uint16_t row;
    bool right_half; /* pointer on the right half of the cell */
    uint32_t x;      /* pixels inside the pane */
    uint32_t y;
} thurm_mouse_event;

/* Mouse reporting or selection handling (Shift forces selection while an app grabs the mouse). */
void thurm_mouse(thurm_client *client, thurm_pane_id pane, const thurm_mouse_event *event);

/* Scroll wheel, in whole lines (positive = towards older output). Reported to mouse-grabbing
 * apps, turned into arrow keys on the alternate screen, or scrolls the scrollback. */
void thurm_wheel(thurm_client *client, thurm_pane_id pane, int32_t lines, uint16_t col,
                 uint16_t row, uint8_t mods);

/* Whether the pane's local terminal copy has an active selection. Does not lock the pane or perform RPC. */
bool thurm_has_selection(thurm_client *client, thurm_pane_id pane);

/* ---------------------------------------------------------------------------------------
 * Screen contents.
 * ------------------------------------------------------------------------------------- */

/* Cell flags. */
enum {
    THURM_CELL_BOLD = 1 << 0,
    THURM_CELL_ITALIC = 1 << 1,
    THURM_CELL_UNDERLINE = 1 << 2,
    THURM_CELL_DOUBLE_UNDERLINE = 1 << 3,
    THURM_CELL_UNDERCURL = 1 << 4,
    THURM_CELL_DOTTED_UNDERLINE = 1 << 5,
    THURM_CELL_DASHED_UNDERLINE = 1 << 6,
    THURM_CELL_STRIKEOUT = 1 << 7,
    THURM_CELL_WIDE = 1 << 8,        /* first half of a double-width char */
    THURM_CELL_WIDE_SPACER = 1 << 9, /* second half: draw nothing */
    THURM_CELL_HIDDEN = 1 << 10,
    THURM_CELL_SELECTED = 1 << 11,
    THURM_CELL_SEARCH_MATCH = 1 << 12,
    THURM_CELL_DEFAULT_BG = 1 << 13, /* background is the default one (may be translucent) */
    THURM_CELL_DIM = 1 << 14,
    THURM_CELL_SEARCH_FOCUS = 1 << 15,
};

#define THURM_NO_COLOR 0xFF000000u

typedef struct {
    uint32_t ch; /* Unicode scalar; 0 or ' ' = blank */
    uint32_t fg; /* 0x00RRGGBB, already resolved (inverse/dim applied) */
    uint32_t bg;
    uint32_t ul; /* underline color, THURM_NO_COLOR = use fg */
    uint16_t flags;
    uint16_t link; /* hyperlink index + 1, 0 = none */
} thurm_cell;

enum {
    THURM_CURSOR_BLOCK = 0,
    THURM_CURSOR_UNDERLINE = 1,
    THURM_CURSOR_BEAM = 2,
    THURM_CURSOR_HOLLOW_BLOCK = 3,
    THURM_CURSOR_HIDDEN = 4,
};

typedef struct {
    uint16_t cols;
    uint16_t rows;
    uint16_t cursor_col;
    uint16_t cursor_row;
    uint8_t cursor_shape;
    bool cursor_blinking;
    bool cursor_wide;
    uint32_t display_offset; /* > 0 while scrolled back */
    uint32_t history_size;
    uint32_t modes; /* TermMode bits, see THURM_MODE_* */
    uint32_t foreground;
    uint32_t background;
    uint32_t cursor_color;
    uint32_t cursor_text_color;
    uint32_t selection_fg;
    uint32_t selection_bg;
    /* Incremented on every applied frame; skip re-rendering when unchanged. */
    uint64_t generation;
    /* Bitmask of rows changed since the previous thurm_grid_lock for this pane
     * (bit i = row i, rows >= 64 fold into bit 63). All ones after a full refresh. */
    uint64_t dirty_rows;
    size_t image_count;
    size_t link_count;
    /* Rows moved down (negative: up) since the previous thurm_grid_lock because the
     * scrollback position changed: row r shows what row r - shift showed. `dirty_rows` is
     * already expressed in the new positions. */
    int32_t shift;
    /* A history line above the viewport is available (thurm_grid_peek). */
    bool has_peek;
    /* Optional explicit TUI scroll-region hint (OSC 7502). `scroll_hint_seq` is 0 when none. */
    uint64_t scroll_hint_seq;
    uint16_t scroll_hint_top;
    uint16_t scroll_hint_bottom;
    uint16_t scroll_hint_left;
    uint16_t scroll_hint_right;
    int16_t scroll_hint_delta;
    /* Monotonic within a cached grid; reset cached keys when the grid or
     * connection is replaced. Changes to command block state are published
     * outside synchronized updates. Running duration_ms is computed on read
     * and does not advance this counter. For viewport-relative block rows
     * (thurm_pane_blocks_json), also key on display_offset and
     * THURM_MODE_ALT_SCREEN. */
    uint64_t blocks_generation;
} thurm_grid_info;

enum {
    THURM_MODE_SHOW_CURSOR = 1 << 0,
    THURM_MODE_APP_CURSOR = 1 << 1,
    THURM_MODE_MOUSE_REPORT_CLICK = 1 << 3,
    THURM_MODE_BRACKETED_PASTE = 1 << 4,
    THURM_MODE_MOUSE_MOTION = 1 << 6,
    THURM_MODE_FOCUS_IN_OUT = 1 << 11,
    THURM_MODE_ALT_SCREEN = 1 << 12,
    THURM_MODE_MOUSE_DRAG = 1 << 13,
    THURM_MODE_MOUSE_ANY = (1 << 3) | (1 << 6) | (1 << 13),
};

typedef struct {
    uint32_t image;
    uint32_t placement;
    int32_t row; /* viewport row of the top-left cell, may be negative */
    int32_t col;
    uint32_t x_offset; /* pixels inside the top-left cell */
    uint32_t y_offset;
    uint32_t src_x;
    uint32_t src_y;
    uint32_t src_w;
    uint32_t src_h;
    uint32_t cols; /* destination size in cells */
    uint32_t rows;
    int32_t z; /* < 0 below text, >= 0 above */
    uint32_t dst_w; /* destination size in pixels when non-zero (overrides cols/rows) */
    uint32_t dst_h;
} thurm_image_placement;

/* Lock the pane's grid for reading. On success fills `info`, points `cells` at
 * rows*cols cells in row-major order and returns true. Must be paired with
 * thurm_grid_unlock(). Returns false when no frame has been received yet. */
bool thurm_grid_lock(thurm_client *client, thurm_pane_id pane, thurm_grid_info *info,
                     const thurm_cell **cells);

/* Like thurm_grid_lock, for callers sharing a pane across multiple readers (e.g. a main
 * terminal view and a miniature tile): pass the `generation` this reader last drew (or 0 on
 * its first lock). If frames were skipped or another reader already consumed dirty bits since
 * `last_generation`, `info->dirty_rows` is returned as UINT64_MAX and `info->shift` as 0 so
 * this reader repaints every row instead of missing changes. Must be paired with
 * thurm_grid_unlock(). */
bool thurm_grid_lock_for(thurm_client *client, thurm_pane_id pane, uint64_t last_generation,
                         thurm_grid_info *info, const thurm_cell **cells);

/* Grid accessors below (`thurm_grid_cluster`, `thurm_grid_clusters`, `thurm_grid_peek`,
 * `thurm_grid_peek_cluster`, `thurm_grid_link`, `thurm_grid_images`) use the backwards-compatible
 * `(client, pane)` signature and reflect the current (most recently locked) grid for `pane`.
 * Any previously locked retired grids (e.g., displaced across `PaneClosed` and pane-ID reuse
 * while an earlier reader still holds `cells` or borrowed pointers) remain pinned and memory-safe
 * until all overlapping readers call `thurm_grid_unlock()`. */

/* While locked: the full grapheme cluster at (row, col) when it has combining characters
 * (emoji ZWJ sequences, accents), else NULL. */
const char *thurm_grid_cluster(thurm_client *client, thurm_pane_id pane, uint16_t row,
                               uint16_t col);

/* While locked: the history line just above the viewport, for smooth scrolling. Points
 * `cells` at it and returns its length (cols), or 0 when there is none. */
size_t thurm_grid_peek(thurm_client *client, thurm_pane_id pane, const thurm_cell **cells);

/* While locked: grapheme cluster of the peek line at `col`, else NULL. */
const char *thurm_grid_peek_cluster(thurm_client *client, thurm_pane_id pane, uint16_t col);

typedef struct {
    uint16_t row;
    uint16_t col;
    const char *text; /* valid while locked */
} thurm_cluster;

/* While locked: every grapheme cluster in the grid. Copies up to `max` into `out` and returns
 * the total (call with max = 0 to size the buffer). Cheaper than thurm_grid_cluster per cell. */
size_t thurm_grid_clusters(thurm_client *client, thurm_pane_id pane, thurm_cluster *out, size_t max);

/* While locked: hyperlink URI for `link - 1`. */
const char *thurm_grid_link(thurm_client *client, thurm_pane_id pane, uint16_t index);

/* While locked: copy up to `max` image placements into `out`, returns the number copied. */
size_t thurm_grid_images(thurm_client *client, thurm_pane_id pane, thurm_image_placement *out,
                         size_t max);

void thurm_grid_unlock(thurm_client *client, thurm_pane_id pane);

/* Inform the pane's local copy whether a trackpad smooth-scroll gesture is active so the
 * peek row above the viewport can be skipped at display_offset == 0 when idle. */
void thurm_grid_set_smooth_scroll(thurm_client *client, thurm_pane_id pane, bool active);

/* RGBA8 (straight alpha) pixels of a kitty graphics image. Borrowed until
 * thurm_image_unlock(). Returns false if the image is not (yet) known. */
bool thurm_image_lock(thurm_client *client, thurm_pane_id pane, uint32_t image,
                      uint32_t *width, uint32_t *height, const uint8_t **rgba);
void thurm_image_unlock(thurm_client *client, thurm_pane_id pane, uint32_t image);
/* Identifies the pixels currently stored for `image`: it changes when the image is
 * replaced under the same id. 0 if the image is not (yet) known. */
uint64_t thurm_image_serial(thurm_client *client, thurm_pane_id pane, uint32_t image);

/* ---------------------------------------------------------------------------------------
 * Keyboard Copy Mode.
 * ------------------------------------------------------------------------------------- */

/* Enter Vim-style keyboard Copy Mode on `pane` (or return the active snapshot if already
 * active). Returns a JSON object:
 *   {"active":true,"selection_kind":null|"char"|"line"|"block",
 *    "pending":"none"|"g"|"f"|"F"|"t"|"T"|"search_forward"|"search_backward",
 *    "count":number|null,"search_query":"...","search_forward":bool,
 *    "match_count":number,"focused_match_index":number|null,
 *    "cursor_row":number,"cursor_col":number,"total_rows":number,
 *    "viewport_top_row":number,"viewport_rows":number,"cols":number}
 * or NULL if `client` is NULL or `pane` has no local terminal state. Free with
 * thurm_string_free(). */
char *thurm_pane_copy_mode_enter(thurm_client *client, thurm_pane_id pane);

/* Exit keyboard Copy Mode on `pane` if active. Returns true if Copy Mode was active. */
bool thurm_pane_copy_mode_exit(thurm_client *client, thurm_pane_id pane);

/* Current Copy Mode snapshot JSON for `pane` (same schema as thurm_pane_copy_mode_enter),
 * or NULL when Copy Mode is inactive or `pane` is unavailable. Free with thurm_string_free(). */
char *thurm_pane_copy_mode_state(thurm_client *client, thurm_pane_id pane);

/* Dispatch a JSON-encoded `KeyEvent` (`{"key":{"Char":"j"}|{"Named":"Escape"},"mods":0,
 * "action":"Press","text":"j","shifted":null,"base_layout":null}`) to `pane`'s active Copy
 * Mode session. Returns JSON:
 *   {"outcome":"ignored"|"handled"|"exit"|"yank","yanked":"..."?,"snapshot":{...}?}
 * or NULL on NULL/invalid arguments. Free with thurm_string_free(). */
char *thurm_pane_copy_mode_key(thurm_client *client, thurm_pane_id pane, const char *key_json);

/* ---------------------------------------------------------------------------------------
 * Semantic Command Blocks (OSC 133 / 633).
 * ------------------------------------------------------------------------------------- */

/* Enable or disable command-block JSON snapshot capture during `thurm_grid_lock` for `client`
 * (per-client setting, default true). While disabled, `thurm_grid_lock` skips `command_blocks()`
 * capture and clears cached payloads without affecting grids or flow cards, and
 * `thurm_pane_blocks_json_sync` returns 0 with NULL output; `thurm_pane_blocks_json` remains
 * available for live reads. Re-enabling invalidates capture keys and backfills idle framed panes
 * whose live terminal state still matches the published grid. Panes whose grid is currently
 * locked, inside a synchronized update, or ahead of the last published grid defer capture to a
 * later grid publication. */
void thurm_set_blocks_capture_enabled(thurm_client *client, bool enabled);

/* Command block metadata array for `pane` as JSON:
 *   [{"id":1,"phase":"finished"|"running"|"prompt","command":"...","exit_code":0|null,
 *     "duration_ms":123|null,"folded":false,"total_output_lines":40,"hidden_output_lines":0,
 *     "prompt_abs_row":10,"command_abs_row":10,"output_abs_row":11,"end_abs_row":50,
 *     "viewport_prompt_row":-5,"viewport_end_row":35}, ...]
 * `command` has SGR 8 concealed text blanked and control sequences stripped.
 * Returns NULL if `client` is NULL, `pane` has no local terminal state, or the pane is on
 * the alternate screen. Free with `thurm_string_free()`. */
char *thurm_pane_blocks_json(thurm_client *client, thurm_pane_id pane);

/* Synchronized-output-aware variant of `thurm_pane_blocks_json` paired with the published
 * grid for `pane` at `expected_blocks_generation`.
 *
 * When `allow_cached_snapshot` is true (generation/viewport-changed fetches), if background PTY
 * output has already advanced live terminal state after the grid was locked, returns the paired
 * block metadata captured under the same terminal lock as that grid snapshot so overlays and
 * hit-testing stay matched to the displayed grid. When `allow_cached_snapshot` is false
 * (elapsed-time-only refreshes on an unchanged key), requires live terminal state to still match
 * the published grid outside synchronized updates.
 *
 * Returns:
 *   1: fetched; `*out_json` receives a NUL-terminated JSON array (free with `thurm_string_free()`)
 *   0: unavailable, evicted, alt-screen, or invalid arguments; `*out_json` is NULL
 *  -1: deferred because no matching grid has been published yet, or `allow_cached_snapshot` is
 *      false while the terminal is inside a synchronized update or live terminal block state
 *      has moved ahead of the published grid at `expected_blocks_generation`; `*out_json` is
 *      NULL and callers should preserve their existing cached blocks and fetch key. */
int32_t thurm_pane_blocks_json_sync(thurm_client *client, thurm_pane_id pane,
                                    uint64_t expected_blocks_generation,
                                    bool allow_cached_snapshot, char **out_json);

/* Toggle scrollback fold state for `block_id` on `pane`. Returns 1 if now folded, 0 if now
 * unfolded, or -1 if `client`/`pane`/`block_id` is invalid, on alternate screen, or the block
 * is not foldable. Schedules a frame callback when state changes. */
int32_t thurm_pane_block_toggle_fold(thurm_client *client, thurm_pane_id pane, uint64_t block_id);

/* Explicitly set scrollback fold state for `block_id` on `pane`. Returns true if fold state
 * changed (and schedules a frame callback), false otherwise. */
bool thurm_pane_block_set_folded(thurm_client *client, thurm_pane_id pane, uint64_t block_id,
                                 bool folded);

/* Extract `A_HIDDEN`-blanked plain output text for `block_id` on `pane`. `max_bytes == 0`
 * defaults to 512 KiB and all inputs clamp to 512 KiB. Returns NULL if unavailable or on the
 * alternate screen. Free with `thurm_string_free()`. */
char *thurm_pane_block_output_text(thurm_client *client, thurm_pane_id pane, uint64_t block_id,
                                   size_t max_bytes);

/* Extract bounded, sanitized, `A_HIDDEN`-blanked failure context JSON for `block_id` on `pane`:
 *   {"id":1,"command":"...","exit_code":2|null,"duration_ms":123|null,"cwd":"..."|null,
 *    "output_tail":"...","truncated":bool}
 * Returns NULL if unavailable or on the alternate screen. Free with `thurm_string_free()`. */
char *thurm_pane_block_failure_context_json(thurm_client *client, thurm_pane_id pane,
                                            uint64_t block_id);

/* Per-client publication change token for flow cards on `pane`, paired with the latest
 * published grid snapshot; compare for equality. A fresh nonzero token is allocated whenever
 * the published flow state changes (including when a full attach replaces the local terminal
 * instance). Returns 0 if `client` is NULL, `pane` has no published local terminal snapshot,
 * or the published snapshot is on the alternate screen. */
uint64_t thurm_pane_flow_generation(thurm_client *client, thurm_pane_id pane);

/* Snapshot of live anchored in-band rich flow output cards paired with the latest published
 * grid snapshot on `pane` as a JSON array:
 *   [{"id":"..."|null,"seq":1,"title":"..."|null,"icon":"..."|null,
 *     "nodes":[...],"abs_row":12,"viewport_row":4|null}, ...]
 * Returns NULL if `client` is NULL, `pane` has no published local terminal snapshot, or the
 * published snapshot is on the alternate screen. Free with `thurm_string_free()`. */
char *thurm_pane_flow_cards_json(thurm_client *client, thurm_pane_id pane);

/* ---------------------------------------------------------------------------------------
 * Configuration.
 * ------------------------------------------------------------------------------------- */

/* Load ~/.config/thurm/config.toml (creating a commented default on first run) and return
 * the UI JSON: {"config":{...},"theme":{...},"theme_spec":{"light":"...","dark":"..."},
 * "themes":[{"name":"...","dark":true},...],"font_features":[...],"agent_presets":[...],
 * "config_path":"...","program_icons":{"neovim":"M...",...}} or {"error":"...","config":{defaults...},...}. `theme` is resolved for
 * the `dark` system appearance. Free the result. */
char *thurm_config_json(bool dark);

/* Theme `name` (a theme name or file) as JSON, like "theme" in thurm_config_json, or NULL when
 * there is no such theme. For drawing theme previews without showing the theme. Free the
 * result. */
char *thurm_theme_json(const char *name);

/* Show every pane in theme `name` (a theme name or file) without saving it; NULL goes back to
 * the configured theme. Returns the theme shown as JSON (like "theme" in thurm_config_json), or
 * NULL for an unknown theme (nothing changes). Free the result. */
char *thurm_preview_theme(thurm_client *client, const char *name);

/* Show every pane in the in-memory Theme JSON without saving to disk; NULL restores the
 * configured theme. Returns the active theme JSON, or NULL if `theme_json` is invalid. Free
 * the result. */
char *thurm_preview_theme_json(thurm_client *client, const char *theme_json);

/* Atomically save a custom Theme JSON into `<config_dir>/themes/<name>.toml`. Returns NULL on
 * success, or an error string (free with thurm_string_free()). */
char *thurm_save_custom_theme(const char *theme_json);

/* Use theme `spec` (a name or "light:NAME,dark:NAME") in place of the config file's for the rest
 * of this process, when the file cannot record it; NULL goes back to the file's. Reload the
 * config and the engines afterwards. Returns NULL, or why `spec` is not a theme. Free the
 * result. */
char *thurm_set_session_theme(const char *spec);

/* Stop the running daemon even if it speaks another protocol version (SIGTERM: it saves the
 * session first). Blocks until it exited. Use when Hello is refused after an update. */
bool thurm_terminate_daemon(void);

/* Replace the running daemon with `daemon_path` in place: it execs the new binary and keeps
 * every pane's process. 0: the daemon now runs this build; 1: it predates in-place upgrades
 * (use thurm_terminate_daemon); 2: failed. Blocks up to ~15 s. */
int32_t thurm_upgrade_daemon(const char *daemon_path);

/* This build's identifier, compared with the "build" of the Hello response. Static string. */
const char *thurm_build_id(void);

/* Protocol version to send in the Hello request. */
uint32_t thurm_protocol_version(void);

/* Cached Response::Hello JSON from the initial handshake, or NULL. Free the result. */
char *thurm_hello_json(thurm_client *client);

/* Path of the config file. Free the result. */
char *thurm_config_path(void);

/* The settings window's view of the config as JSON: every setting with its value, default,
 * source ("default", "file" or "overlay"), comment and range or choices, the sections, the
 * files, and the warnings and error of loading. Free the result. */
char *thurm_settings_json(void);

/* Sets the setting `key` (dotted, such as "font.size") to `json` (a JSON value) in
 * settings.toml, which wins over config.toml; a `json` of null resets it. Returns NULL, or why
 * it was refused. Free the result. Reload the config afterwards. */
char *thurm_settings_set(const char *key, const char *json);

/* Sets or clears one [keybindings] entry (`chord` -> `action`) in settings.toml; an `action`
 * of NULL removes the override from settings.toml. Returns NULL, or why it was refused. Free
 * the result. Reload the config afterwards. */
char *thurm_settings_set_keybinding(const char *chord, const char *action);

/* Path of settings.toml, created with a header when it does not exist. Free the result. */
char *thurm_settings_overlay_path(void);

/* Returns the effective `[agents.policy]` configuration and lock/floor metadata as JSON:
 *   {"default":"ask"|"escalate"|"deny","audit_enabled":bool,"audit_max_entries":number,
 *    "source":"default"|"file"|"overlay","locked_default":"escalate"|"deny"|null,
 *    "file_deny_rules":[...],"rules":[...]}
 * Free the returned string with `thurm_string_free()`. */
char *thurm_agent_policy_json(void);

/* Validates and atomically saves `[agents.policy]` JSON (`{"default","audit_enabled",
 * "audit_max_entries","rules"}`) into `settings.toml` (0600, O_NOFOLLOW, honoring
 * `config.toml` floors and immutable `deny` rules). Returns NULL on success, or a
 * heap-allocated UTF-8 error string to free with `thurm_string_free()`. Reload the daemon
 * config (`ReloadConfig`) afterwards. Unsupported on mobile (returns an error string). */
char *thurm_agent_policy_save(const char *json);

/* ---------------------------------------------------------------------------------------
 * Remote workspaces (`[[remote]]` in the config).
 * ------------------------------------------------------------------------------------- */

/* A host's tunnel state changed: {"name":"devbox","host":"devbox","phase":"connected"|
 * "connecting"|"reconnecting"|"needs_attention"|"not_installed"|"upgrade_needed"|"disabled"|
 * "stopped","message":...,"socket":"<local socket>","retry_at":<unix s>|null,
 * "remote_build":...,"remote_protocol":...,"upgrade_available":bool,"os":...,"arch":...,
 * "linger":...}. Runs on a background thread. Connect with thurm_connect_socket(socket)
 * once the phase is "connected"; the tunnel reconnects by itself otherwise. */
typedef void (*thurm_remote_status_cb)(void *ctx, const char *json);

/* Start a supervised ssh tunnel per enabled [[remote]]. Background retries never install
 * anything on a host. */
void thurm_remotes_start(thurm_remote_status_cb on_status, void *ctx);
/* Pick up added, removed or changed [[remote]] entries. */
void thurm_remotes_sync(void);
/* Close every tunnel (the remote daemons keep their panes). */
void thurm_remotes_stop(void);
/* Retry `name` (NULL: all) now; with `restart`, also replace a tunnel that stopped answering
 * without cancelling an already-in-flight connect attempt. */
void thurm_remote_kick(const char *name, bool restart);
/* Retry `name` (NULL: all) now after wake, network recovery, or explicit user retry.
 * For SSH tunnels: wakes backoff, probes connected tunnels, and cancels any in-flight SSH connect
 * attempt (including WireGuard pool waits). For tailnet relays: wakes backoff and probes connected
 * relays (in-flight tailnet dials are not cancelled). For direct hosts: re-emits Ready for
 * Offline/Ready entries (leaving Connecting, Connected, and global NeedsAttention untouched). */
void thurm_remote_reset(const char *name);

/* One remote operation, JSON in and out ({"error":"..."} on failure). Free the result.
 * Operations that talk to a host run ssh and block: call them off the main thread.
 *   {"op":"status"}                                       [status, ...]
 *   {"op":"plan","name":"devbox","bins":"<Helpers dir>"}  {"methods":["copy"|"download"|"nix"],
 *        "labels":[...],"problem":...,"installed":bool,"host":{...},"daemon":{"running":bool,
 *        "protocol":n,"build":...,"hot_upgrade":bool}|null}
 *   {"op":"install","name":"devbox","method":"download","bins":"..."}   {"build":...,...}
 *   {"op":"upgrade_daemon","name":"devbox","allow_restart":false}
 *        {"ok":true,"output":...} or {"ok":false,"would_stop_panes":true,"protocol":n}
 *   {"op":"add","name":"devbox","target":"me@devbox"}     {"name":...,"host":{...}} (checks ssh,
 *        writes [[remote]]; installing is doctor_fix "thurm")
 *   {"op":"add","name":"bastion","target":"bastion","tailnet":"<peer|url>"|""}
 *        {"name":...,"tailnet":{"url","via":"node"|"system","protocol","build"}} (checks the
 *        daemon over the tailnet, not ssh; "" reaches the target's host by name)
 *   {"op":"add_direct","name":"lab","address":"me@lab:2222","transport":"mosh"}
 *        {"name":"lab","mode":"direct"} (adds a `mode = "direct"` SSH/Mosh host without daemon)
 *   {"op":"add_iroh","name":"studio","endpoint_id":"<64-hex>","relay_url"?:"https://...","host"?:"me@studio"}
 *        {"name":"studio","iroh":{"endpoint_id":"...","relay_url":...}}
 *   {"op":"remove","name":"devbox"}                       "Ok" (removes the [[remote]])
 *   {"op":"set","name":"devbox","key":"enabled","value":false}   "Ok" (key: "host", "enabled",
 *        "clipboard_read", "forward_links", "tailnet", "icon", "wireguard", "iroh", "mode",
 *        "transport", "user", "identity_file", "mosh_server", "mosh_ports", or "host_keys")
 *   {"op":"doctor","name":"devbox","bins":"..."}          {"plan":{...},"checks":[{"id":...,
 *        "title":...,"state":"ok"|"warn"|"fail"|"skip","detail":...,"fix":{"label":...,
 *        "confirm":...|null}|null,"terminal":"<script>"|null}, ...]}
 *   {"op":"doctor_fix","name":"devbox","id":"linger","bins":"...","allow_restart":false}
 *        {"output":...}
 *   {"op":"terminal_argv","name":"devbox","script":"..."}  ["ssh", ..., "-t", ...] (run it in a pane)
 *   {"op":"allow_clipboard","name":"devbox"}              "Ok" (clipboard_read = "always")
 *   {"op":"clipboard_read","host":"devbox"|null}          "allow" | "deny" | "ask"
 *   {"op":"clipboard_write","host":"devbox"|null}         "allow" | "deny"
 *   {"op":"link","host":"devbox"|null,"url":"..."}        {"action":"open"|"ask"|"ignore"} or
 *                                                         {"action":"copy_path","path":"..."}
 *   {"op":"open_app","host":"devbox"|null,"app":"zed","url":"file:///..."}
 *                                                         {"url":"zed://ssh/..."} or {"error":"..."}
 *   {"op":"handoff_prepare","host":"devbox","path":"<repo>","branch":null}   handoff
 *   {"op":"handoff_set_pane","id":"...","pane":7}          handoff
 *   {"op":"handoff_fetch","id":"..."}                     handoff (fetched, fetch_error)
 *   {"op":"handoff_check","id":"..."}                     {"uncommitted":bool,"unfetched":bool,...}
 *   {"op":"handoff_cleanup","id":"...","force":false}     {"branch_deleted":bool,"message":...,"deferred":bool}
 *   {"op":"handoff_defer","id":"..."}                     handoff (pending_cleanup)
 *   {"op":"handoff_list"}                                 [handoff, ...]
 *   {"op":"task_trust_project","path":"<dir>"}            {"has_config":bool,"trusted":bool,
 *        "sha256":...|null,"backend":"auto"|...,"base":...|null,"setup":[...],"teardown":[...],
 *        "cache_symlinks":[...],"warnings":[...]}
 *   {"op":"task_set_trusted","path":"<dir>","sha256":"<hex>"}   "Ok"
 *   {"op":"task_prepare","host":"local"|"<remote>","path":"<dir>","branch":...|null,
 *        "base":...|null,"backend":...|null,"preset":...|null,"prompt":...|null,
 *        "compare_group":...|null,"trust":bool,"no_setup":bool}   TaskRecord
 *   {"op":"task_set_pane","id":"<task_id>","pane":7|null}   TaskRecord
 *   {"op":"task_list"}                                    [TaskRecord, ...]
 *   {"op":"task_diff","id":"<task_id>"}                   TaskDiffResult
 *   {"op":"task_merge","id":"<task_id>","strategy":"merge"|"squash"|"ff-only",
 *        "target_branch":...|null,"force":bool}           TaskMergeOutcome
 *   {"op":"task_cleanup","id":"<task_id>","force":bool,"run_teardown":bool,
 *        "defer_on_offline":bool}                         CleanupOutcome
 *   {"op":"handoff_bundle_build","input":{...}}           HandoffBundleOutput
 *   {"op":"pairing_hosts"}                                [{"name","host","port","user",
 *        "host_keys":["SHA256:..."],"socket"|null,"proxy"?,"iroh"?,"error"?,"daemon_id"?,"sync_key"?}, ...]
 *        (enabled hosts; an entry with "error" can't go in the iOS pairing code unless tailnet/iroh)
 *   {"op":"discover_tailnet","include_non_thurm"?:bool,"include_offline"?:bool,"include_plain"?:bool,"timeout_ms"?:u32}
 *        [{"name","dns_name","addrs":[...],"online":bool,"status":"ready"|"protocol_mismatch"|"not_thurm"|"offline",
 *          "url":string|null,"via":"node"|"system"|null,"protocol":u32|null,"build":string|null,
 *          "daemon_id":string|null,"already_saved":bool,"detail":string|null}, ...]
 *   {"op":"host_book_get"}                                SignedHostBook JSON (local Mac daemon)
 *   {"op":"host_book_sync_from_config"}                   SignedHostBook JSON after ReloadConfig
 *   {"op":"host_book_adopt","record":<SyncedHostRecord>}  {"name","adopted":true,"daemon_id"?}
 *   {"op":"authorize_device","name":"devbox","key":"ecdsa-sha2-nistp256 ... thurm-ios:iPhone",
 *    "replace"?:true}   with false, another key under the name stays: "would_replace":true
 *        {"device":"iPhone"}, or {"error":...,"not_writable":true,"line":"<to add by hand>",
 *        "nixos":"<snippet>"|null}
 *   {"op":"authorize_iroh_peer","name":"devbox","device":"iPhone","endpoint_id":"<64-hex>"}
 *        {"device":"iPhone","endpoint_id":"...","status":<IrohStatus>}
 *   {"op":"revoke_device","name":"devbox","device":"iPhone"}   "Ok"
 *   {"op":"paired_devices","name":"devbox","keys"?:bool}   ["iPhone", ...], or with "keys":true
 *        [{"device":"iPhone","key":"ecdsa-sha2-nistp256 <base64>"}, ...] (type and blob, no comment)
 * A handoff: {"id":"devbox/<repo id>/<slug>","host":...,"repo":"<local path>","branch":
 * "agent/<slug>","worktree":"<remote path>","git_remote":"thurm-devbox","pane":n|null,...} */
char *thurm_remote_call(const char *json);

/* Add a `[[remote]]` host with an optional WireGuard tunnel profile name (`wireguard` may be
 * NULL or empty for a direct SSH or Tailscale host). Blocks while probing the host; call off
 * the main thread. Returns JSON (same shape as `thurm_remote_call` op `"add"`, free with
 * `thurm_string_free()`). */
char *thurm_remote_add_with_wireguard(const char *name, const char *address,
                                      const char *wireguard);

/* Connect in-process over SSH/Mosh to a configured `mode = "direct"` `[[remote]]` named
 * `host_name` (`passphrase` may be NULL). Blocks while resolving and handshaking; call off the
 * main thread. On failure returns NULL with `*err` set to JSON `{"kind","message","fingerprint"?}`
 * (free with `thurm_string_free()`). */
thurm_client *thurm_direct_connect_host(const char *host_name, const char *client_name,
                                        const char *passphrase, thurm_event_cb on_event,
                                        thurm_frame_cb on_frame, void *ctx, char **err);

/* Like `thurm_direct_connect_host`, with optional capability opt-in flags
 * (`THURM_CONNECT_FLAG_*`). */
thurm_client *thurm_direct_connect_host_with_flags(const char *host_name, const char *client_name,
                                                   const char *passphrase, uint64_t flags,
                                                   thurm_event_cb on_event,
                                                   thurm_frame_cb on_frame, void *ctx, char **err);

/* Probe the SSH host key of `address` (`user`, `wireguard_profile`, `host_keys_json` may be
 * NULL) during KEX without running userauth. Blocks; call off the main thread. Returns heap-
 * allocated JSON `{"algorithm","fingerprint","host","port","user","trusted",
 * "known_hosts_fingerprints"}` (free with `thurm_string_free()`), or NULL with `*err` set to
 * JSON `{"kind","message","fingerprint"?}`. */
char *thurm_direct_probe_host_json(const char *address, const char *user,
                                   const char *wireguard_profile, const char *host_keys_json,
                                   char **err);

/* Create or update `[wireguard.<name>]` in `settings.toml` (enforcing 0600 permissions via
 * `fchmod` before `fsync` + atomic rename when inline secrets are present) and resync remote
 * supervisors. Blocks; call off the main thread. `profile_json` is a JSON WireGuard profile
 * object. When `preserve_existing_secrets` is true, omitted or `"[REDACTED]"` `private_key` /
 * `preshared_key` fields preserve the existing stored keys (pass `"preshared_key": ""` or
 * `"clear_preshared_key": true` to remove a preshared key or `preshared_key_file`). Returns NULL
 * on success, or a heap-allocated error string (free with `thurm_string_free()`). */
char *thurm_wireguard_save(const char *name, const char *profile_json,
                           bool preserve_existing_secrets);

/* Import a standard `wg-quick` `.conf` file at `conf_path` into `[wireguard.<name>]` in
 * `settings.toml` and resync remote supervisors. Blocks; call off the main thread. When
 * `reference_file` is true, validates the `.conf` file (must be regular, user-owned, 0600/0400,
 * <= 64 KiB) and stores `config_file = "<conf_path>"` without duplicating secrets; when false,
 * walks components without following untrusted symlinks (regular user-owned non-group/world-
 * writable file <= 64 KiB), validates it, and stores inline fields in 0600 `settings.toml`.
 * Returns NULL on success, or an error string (free with `thurm_string_free()`). */
char *thurm_wireguard_import_conf(const char *name, const char *conf_path, bool reference_file);

/* Remove `[wireguard.<name>]` (or, when defined in a read-only `config.toml` and overridden in
 * `settings.toml`, reset only the `settings.toml` override) and resync remote supervisors.
 * Blocks; call off the main thread. Refuses cleanly if full removal would orphan a `[[remote]]`
 * host or if `name` is defined only in a read-only `config.toml`. Returns NULL on success, or an
 * error string (free with `thurm_string_free()`). */
char *thurm_wireguard_remove(const char *name);

/* ---------------------------------------------------------------------------------------
 * The iOS app (built with the `mobile` feature): paired hosts over an in-process ssh session,
 * and hosts without Thurm.
 * ------------------------------------------------------------------------------------- */

/* The device's ssh key, held by the app (a Secure Enclave P-256 key). `sign` writes the
 * 64-byte r||s ECDSA/SHA-256 signature of `data` to `sig` and returns true, or false when the
 * user declined. Called on a background thread; may block (Face ID). */
typedef struct {
    void *ctx;
    const uint8_t *public_sec1; /* uncompressed SEC1 point, 65 bytes */
    size_t public_len;
    bool (*sign)(void *ctx, const uint8_t *data, size_t len, uint8_t *sig);
} thurm_device_key;

/* Optional teardown hook for `thurm_device_key.ctx`. When passed to a `*_with_key_drop`
 * connect function (non-NULL), Rust guarantees `key_drop(key.ctx)` is invoked exactly once on
 * an arbitrary thread once Rust releases its last reference to `key` (covering early validation
 * errors, failed connects after any background signing/dial threads finish, or after
 * `thurm_disconnect`). */
typedef void (*thurm_key_drop_cb)(void *ctx);

/* Cancellation handle for in-flight connects and interactive SSH authentication.
 * Thread-safe and non-blocking to cancel. `thurm_cancel_token_free` must only be called after
 * any connect call borrowing `token` has returned. */
typedef struct thurm_cancel_token thurm_cancel_token;
thurm_cancel_token *thurm_cancel_token_new(void);
void thurm_cancel_token_cancel(thurm_cancel_token *token);
void thurm_cancel_token_free(thurm_cancel_token *token);

/* Opaque builder for responses inside `thurm_auth_prompt_cb`. */
typedef struct thurm_prompt_reply thurm_prompt_reply;

/* Appends one UTF-8 response (`len` bytes, non-NULL even when `len == 0` for an empty
 * answer). Rust copies and zeroizes the bytes when finished. */
bool thurm_prompt_reply_push(thurm_prompt_reply *reply, const uint8_t *utf8, size_t len);

/* Interactive auth callback invoked on a background connect thread for password,
 * keyboard-interactive, or encrypted-key passphrase prompts.
 * `request_json` (borrowed):
 *   {"kind":"password"|"keyboard_interactive"|"passphrase",
 *    "name":"...","instructions":"...",
 *    "prompts":[{"prompt":"...","echo":false}, ...]}
 * Push one entry per prompt via `thurm_prompt_reply_push` and return true, or false to cancel. */
typedef bool (*thurm_auth_prompt_cb)(void *auth_ctx, const char *request_json,
                                     thurm_prompt_reply *reply);

/* Non-blocking notification invoked on a background connect thread when Tailscale SSH supplies
 * a validated `https://` check/approval URL. Return promptly after dispatching UI presentation;
 * the SSH session remains open while awaiting approval or `cancel`. */
typedef void (*thurm_auth_url_cb)(void *auth_ctx, const char *url);

/* Optional teardown hook for `thurm_ssh_auth.auth_ctx`, invoked once when Rust releases its
 * last reference (including early validation errors and detached auth threads). */
typedef void (*thurm_auth_drop_cb)(void *auth_ctx);

/* Authentication options for `thurm_ssh_connect*_with_auth` and
 * `thurm_direct_connect*_with_auth`. Zero-initialize before setting fields.
 * For secret byte slices (`password`, `private_key_pem`, `key_passphrase`): NULL means absent;
 * non-NULL means present (`len` bytes), borrowed only for the duration of the connect call.
 * `password`, `private_key_pem`, `key_passphrase`, and `on_prompt` are only permitted on
 * `thurm_direct_connect*_with_auth` and are rejected on managed `thurm_ssh_connect*` hosts. */
typedef struct {
    void *auth_ctx;
    thurm_auth_drop_cb auth_drop;
    thurm_auth_prompt_cb on_prompt;
    thurm_auth_url_cb on_check_url;
    const thurm_cancel_token *cancel;
    const uint8_t *password;
    size_t password_len;
    const uint8_t *private_key_pem;
    size_t private_key_pem_len;
    const uint8_t *key_passphrase;
    size_t key_passphrase_len;
    bool allow_tailscale_ssh;
    bool skip_device_key;
} thurm_ssh_auth;

/* Connect to a paired host's daemon as a mobile client: ssh (host keys pinned), start the
 * daemon when none runs, Hello. `target_json`:
 *   {"host":"mac.tailnet.ts.net","port":22,"user":"me","host_keys":["SHA256:..."],
 *    "socket":null,"allow_tailscale_ssh"?:false,"wireguard"?:{...}}
 * Blocks while connecting: call it off the main thread. Returns NULL on failure with `err`
 * set (free it): JSON {"kind","message","fingerprint"?,"url"?}, `kind` being "key_rejected" (the
 * host does not have the device's key yet), "not_installed" (no thurm there), "unknown_host_key"
 * (unpinned target; with "fingerprint" set), "host_key_changed" (with "fingerprint" set to the
 * key the host presented), "unsupported_host_key" (host presented an OpenSSH certificate, no
 * fingerprint), "tailscale_check_required" (with "url" set), "auth_cancelled", "auth_failed",
 * "protocol_mismatch" or "failed".
 * Otherwise a client used like thurm_connect's. thurm_disconnect also closes the ssh session. */
thurm_client *thurm_ssh_connect(const char *target_json, thurm_device_key key,
                                const char *client_name, thurm_event_cb on_event,
                                thurm_frame_cb on_frame, void *ctx, char **err);
thurm_client *thurm_ssh_connect_with_key_drop(const char *target_json, thurm_device_key key,
                                              thurm_key_drop_cb key_drop,
                                              const char *client_name, thurm_event_cb on_event,
                                              thurm_frame_cb on_frame, void *ctx, char **err);
thurm_client *thurm_ssh_connect_with_auth(const char *target_json, thurm_device_key key,
                                          thurm_key_drop_cb key_drop, const thurm_ssh_auth *auth,
                                          const char *client_name, thurm_event_cb on_event,
                                          thurm_frame_cb on_frame, void *ctx, char **err);

/* Like `thurm_ssh_connect` / `thurm_ssh_connect_with_key_drop`, over an already-connected
 * stream socket `fd` (for example from an embedded Tailscale dial). Takes ownership of `fd`
 * unconditionally (`fd < 0` fails closed; otherwise closed when the connection ends or on
 * error). */
thurm_client *thurm_ssh_connect_fd(int fd, const char *target_json, thurm_device_key key,
                                   const char *client_name, thurm_event_cb on_event,
                                   thurm_frame_cb on_frame, void *ctx, char **err);
thurm_client *thurm_ssh_connect_fd_with_key_drop(int fd, const char *target_json,
                                                 thurm_device_key key,
                                                 thurm_key_drop_cb key_drop,
                                                 const char *client_name,
                                                 thurm_event_cb on_event,
                                                 thurm_frame_cb on_frame, void *ctx, char **err);
thurm_client *thurm_ssh_connect_fd_with_auth(int fd, const char *target_json,
                                             thurm_device_key key, thurm_key_drop_cb key_drop,
                                             const thurm_ssh_auth *auth, const char *client_name,
                                             thurm_event_cb on_event, thurm_frame_cb on_frame,
                                             void *ctx, char **err);

/* The device key as an authorized_keys line ending in `comment`, for pairing. Free the result;
 * NULL when the key is unusable. */
char *thurm_ssh_authorized_key(thurm_device_key key, const char *comment);

/* Validates an imported Ed25519 or ECDSA private key (OpenSSH / PEM / PKCS#8).
 * Returns heap-allocated JSON {"algorithm":"...","fingerprint":"SHA256:...","public_key":"..."}
 * (free with `thurm_string_free`), or NULL with `err` set to JSON
 * {"kind":"passphrase_required"|"bad_passphrase"|"unsupported_key"|"invalid_key","message":"..."}. */
char *thurm_ssh_inspect_private_key(const uint8_t *pem, size_t pem_len,
                                    const uint8_t *passphrase, size_t passphrase_len,
                                    char **err);

/* Connect to a daemon served over Tailscale as a mobile client. `url` is the pairing code's
 * tailnet address, strictly `wss://<device>.<tailnet>.ts.net/v1/connect` (cleartext `ws://` is
 * rejected; use thurm_tailnet_connect_plain for Tailscale IP literals); the phone's Tailscale app
 * carries it, and the daemon admits this device by its Tailscale account. Blocks for at most a
 * few seconds (an unreachable address fails fast, to fall back to ssh): call it off the main
 * thread. Returns NULL on failure with `err` set (free it); otherwise a client used like
 * thurm_connect's, freed with thurm_disconnect. */
thurm_client *thurm_tailnet_connect(const char *url, const char *client_name,
                                    thurm_event_cb on_event, thurm_frame_cb on_frame, void *ctx,
                                    char **err);

/* Like thurm_tailnet_connect, for a daemon's plain listener over the system Tailscale VPN.
 * Strictly requires a `ws://` URL whose host is a Tailscale IP literal (IPv4 CGNAT
 * 100.64.0.0/10 or IPv6 ULA fd7a:115c:a1e0::/48) AND an active system Tailscale tunnel interface;
 * binds the socket directly to that tunnel interface (IP_BOUND_IF/IPV6_BOUND_IF/SO_BINDTODEVICE)
 * and fails closed when the VPN is disconnected or ambiguous. */
thurm_client *thurm_tailnet_connect_plain(const char *url, const char *client_name,
                                          thurm_event_cb on_event, thurm_frame_cb on_frame,
                                          void *ctx, char **err);

/* Like thurm_tailnet_connect, over `fd`: a stream socket the app already connected to the
 * daemon's device on port 443 with Tailscale embedded in the app (TailscaleKit's
 * tailscale_dial). `url` names the daemon; its host is checked against the certificate. Takes
 * `fd` over: closed when the connection ends, or at once when connecting fails. */
thurm_client *thurm_tailnet_connect_fd(int fd, const char *url, const char *client_name,
                                       thurm_event_cb on_event, thurm_frame_cb on_frame, void *ctx,
                                       char **err);

/* Like thurm_tailnet_connect_fd, but `url` may be ws:// as well as wss://: for a daemon
 * whose plain listener (tailscale.plain_listen) the tailnet's WireGuard reaches, such as a
 * headscale node without HTTPS certificates. WireGuard encrypts that hop and the daemon
 * admits the caller by its tailnet identity, so the socket and ownership are as for
 * thurm_tailnet_connect_fd: `fd` is taken over, and closed when the connection ends or at
 * once when connecting fails. Only pass a socket that the tailnet dialed to the URL's host. */
thurm_client *thurm_tailnet_connect_plain_fd(int fd, const char *url, const char *client_name,
                                             thurm_event_cb on_event, thurm_frame_cb on_frame,
                                             void *ctx, char **err);

/* Callback used by `thurm_tailnet_connect_fd_with_dialer` and
 * `thurm_tailnet_connect_plain_fd_with_dialer` to open additional stream sockets to the host
 * for secondary streams (transfers and port forwarding). Returns a newly owned fd (>= 0) on
 * success, or -1 on failure with an optional UTF-8 error message written to `err_buf`. */
typedef int (*thurm_tailnet_dial_fd_cb)(void *ctx, char *err_buf, size_t err_cap);
typedef void (*thurm_tailnet_dial_drop_cb)(void *ctx);

/* Like `thurm_tailnet_connect_fd`, plus a secondary-stream dialer (`dial_fd`, `dial_ctx`,
 * `dial_drop`). When `dial_drop` is non-NULL, Rust invokes `dial_drop(dial_ctx)` exactly once
 * when releasing its last reference to the dialer (including early errors and disconnect). */
thurm_client *thurm_tailnet_connect_fd_with_dialer(
    int fd, const char *url, thurm_tailnet_dial_fd_cb dial_fd, void *dial_ctx,
    thurm_tailnet_dial_drop_cb dial_drop, const char *client_name, thurm_event_cb on_event,
    thurm_frame_cb on_frame, void *ctx, char **err);

/* Like `thurm_tailnet_connect_plain_fd`, plus a secondary-stream dialer (`dial_fd`,
 * `dial_ctx`, `dial_drop`). */
thurm_client *thurm_tailnet_connect_plain_fd_with_dialer(
    int fd, const char *url, thurm_tailnet_dial_fd_cb dial_fd, void *dial_ctx,
    thurm_tailnet_dial_drop_cb dial_drop, const char *client_name, thurm_event_cb on_event,
    thurm_frame_cb on_frame, void *ctx, char **err);

/* Probe a remote tailnet Thurm daemon over `wss://.../v1/connect` without retaining any
 * persistent client connection or background threads. Rejects non-`wss://`, non-443 ports,
 * IP literals, localhost/local hosts, userinfo/query/fragment, and non-`/v1/connect` paths.
 * `timeout_ms == 0` uses the default (3000 ms; clamped 500..=8000 ms). Blocks while probing;
 * call off the main thread. Returns heap-allocated JSON
 * `{"status":"ready"|"protocol_mismatch"|"not_thurm"|"unreachable",...}` (free with
 * `thurm_string_free()`). */
char *thurm_tailnet_probe(const char *url, uint32_t timeout_ms);

/* Like `thurm_tailnet_probe`, over an already-dialed embedded-tsnet stream `fd` (`wss://` on
 * port 443 or `ws://` on explicit port 7297, exact path `/v1/connect`). Takes ownership of `fd`
 * and always closes it before returning. Blocks while probing; call off the main thread.
 * Returns heap-allocated JSON freed with `thurm_string_free()`. */
char *thurm_tailnet_probe_fd(int fd, const char *url, uint32_t timeout_ms);

/* Connect to a host without Thurm: a daemon in the app serves it, whose panes are shells on
 * the host (CreatePane opens one), over mosh or ssh. `target_json`:
 *   {"host":"server.example.com","port":22,"user":"me","host_keys":["SHA256:..."],
 *    "mode":"mosh","mosh_server":null,"mosh_ports":null,"allow_tailscale_ssh"?:false,
 *    "ssh_compression"?:true,"wireguard"?:{...}}
 * `mode`: "mosh" (falls back to ssh when mosh can't start), "mosh_only" or "ssh". Blocks while
 * connecting: call it off the main thread. Returns NULL on failure with `err` set (free it), a
 * JSON object {"kind","message","fingerprint","url"?}: kind "unknown_host_key" (ask the user to
 * trust `fingerprint`, then connect with it in host_keys), "host_key_changed",
 * "unsupported_host_key", "key_rejected", "password_rejected", "imported_key_rejected",
 * "passphrase_required", "bad_passphrase", "unsupported_key", "invalid_key",
 * "tailscale_check_required", "auth_cancelled", "auth_failed" or "failed". Otherwise a client
 * used like thurm_connect's; thurm_disconnect also ends the host's shells. */
thurm_client *thurm_direct_connect(const char *target_json, thurm_device_key key,
                                   const char *client_name, thurm_event_cb on_event,
                                   thurm_frame_cb on_frame, void *ctx, char **err);
thurm_client *thurm_direct_connect_with_key_drop(const char *target_json, thurm_device_key key,
                                                 thurm_key_drop_cb key_drop,
                                                 const char *client_name, thurm_event_cb on_event,
                                                 thurm_frame_cb on_frame, void *ctx, char **err);
thurm_client *thurm_direct_connect_with_auth(const char *target_json, thurm_device_key key,
                                             thurm_key_drop_cb key_drop,
                                             const thurm_ssh_auth *auth, const char *client_name,
                                             thurm_event_cb on_event, thurm_frame_cb on_frame,
                                             void *ctx, char **err);

/* Like `thurm_direct_connect` / `thurm_direct_connect_with_key_drop`, over an already-connected
 * stream socket `fd` (for example from an embedded Tailscale dial). Takes ownership of `fd`
 * unconditionally (`fd < 0` fails closed) and never falls back to raw OS TCP/UDP outside `fd`. */
thurm_client *thurm_direct_connect_fd(int fd, const char *target_json, thurm_device_key key,
                                      const char *client_name, thurm_event_cb on_event,
                                      thurm_frame_cb on_frame, void *ctx, char **err);
thurm_client *thurm_direct_connect_fd_with_key_drop(int fd, const char *target_json,
                                                    thurm_device_key key,
                                                    thurm_key_drop_cb key_drop,
                                                    const char *client_name,
                                                    thurm_event_cb on_event,
                                                    thurm_frame_cb on_frame, void *ctx, char **err);
thurm_client *thurm_direct_connect_fd_with_auth(int fd, const char *target_json,
                                                thurm_device_key key, thurm_key_drop_cb key_drop,
                                                const thurm_ssh_auth *auth,
                                                const char *client_name, thurm_event_cb on_event,
                                                thurm_frame_cb on_frame, void *ctx, char **err);

/* The network changed or the app came back to the foreground: a client backed by
 * `thurm-direct` moves its mosh sessions to new sockets at once. Does nothing for other
 * clients. */
void thurm_direct_wake(thurm_client *client);

/* Validate a WireGuard configuration (`wg-quick` `.conf` document or JSON object).
 * Returns heap-allocated sanitized metadata JSON (free with `thurm_string_free()`), never
 * exposing `private_key` or `preshared_key`, or NULL with `err` set to
 * {"kind":"invalid_config","message":"..."}. */
char *thurm_wg_inspect_config(const char *config_or_json, char **err);

/* Drop all pooled userspace WireGuard tunnels (for example on backgrounding or profile edit). */
void thurm_wg_pool_clear(void);

/* ---------------------------------------------------------------------------------------
 * Iroh peer-to-peer QUIC transport (cross-platform lifecycle + mobile client connect).
 * ------------------------------------------------------------------------------------- */

/* Generate a fresh 32-byte Ed25519 secret key seed into `out_seed_32`. Returns false if
 * `out_seed_32` is NULL. */
bool thurm_iroh_generate_seed(uint8_t *out_seed_32);

/* Initialize (or reuse if already initialized with the same seed) the process-wide Iroh client
 * endpoint backed by the 32-byte Ed25519 seed `seed_32` (`seed_len` must be 32). On success,
 * writes the canonical 64-character lowercase hex EndpointId to `*out_endpoint_id` (if non-NULL;
 * free with `thurm_string_free()`) and returns true. On failure, writes a UTF-8 error message to
 * `*err` (if non-NULL; free with `thurm_string_free()`) and returns false. */
bool thurm_iroh_init(const uint8_t *seed_32, size_t seed_len, char **out_endpoint_id, char **err);

/* Connect to a paired daemon over Iroh peer-to-peer QUIC (mobile feature; requires prior
 * `thurm_iroh_init`). `target_json`:
 *   {"endpoint_id":"<64-char-hex>","relay_url"?:"https://...","timeout_ms"?:15000}
 * Honors optional `cancel` (may be NULL). Attaches an `IrohStreamOpener` for port forwarding and
 * file transfers. Blocks while connecting; call off the main thread. Returns NULL with `*err`
 * set on failure (free with `thurm_string_free()`). */
thurm_client *thurm_iroh_connect(const char *target_json, const char *client_name,
                                 const thurm_cancel_token *cancel, thurm_event_cb on_event,
                                 thurm_frame_cb on_frame, void *ctx, char **err);

/* Notify active Iroh client endpoints (mobile client and, on desktop, `thurm-remote`'s shared
 * client) that the host network path changed (wake from sleep or interface switch). */
void thurm_iroh_network_change(void);

/* Explicitly shut down and clear the seed-initialized FFI Iroh client endpoint so the next
 * `thurm_iroh_init` binds fresh sockets and relay connections (e.g., on mobile background
 * suspension or endpoint recovery). This closes all streams on that endpoint, including
 * active sessions, port forwards, and file transfers. Reinitialize and reconnect to resume;
 * existing handles do not switch endpoints. The desktop workspace pool is unaffected.
 * Idempotent; call off the main thread. */
void thurm_iroh_shutdown(void);

/* Close and evict the seed-initialized FFI client's pooled connection to `endpoint_id`
 * (64-char lowercase hex). Does not affect the desktop workspace pool. Safe to call with NULL
 * or an unrecognized id. */
void thurm_iroh_disconnect_peer(const char *endpoint_id);

/* Detach the seed-initialized FFI client's pooled connection slot for `endpoint_id` without
 * closing active QUIC streams, so existing streams stay alive while subsequent dials establish
 * a fresh connection (e.g. with an updated relay hint). Safe to call with NULL or an
 * unrecognized id. */
void thurm_iroh_detach_peer(const char *endpoint_id);

/* Return this machine's local Iroh client EndpointId (64-char lowercase hex; free with
 * `thurm_string_free()`), or NULL with `*err` set on failure. On desktop, reads or creates
 * `<config_dir>/iroh-client.key` (`0600`). */
char *thurm_iroh_client_endpoint_id(char **err);

/* ---------------------------------------------------------------------------------------
 * One-scan pairing. The host showing a pairing code runs a short-lived Iroh endpoint of its
 * own, separate from the daemon's; the phone that scanned the code connects to it, asks to be
 * added, and hears how that goes.
 *
 * Callbacks get one JSON object (`{"event": ...}`), valid during the call, on a thread of the
 * pairing's own, one at a time. The first can come before start or connect returned. `ctx` must
 * stay valid until stop or close returned, which callbacks must not call. Stop and close free
 * their argument: no other call may use it at the same time or later.
 * ------------------------------------------------------------------------------------- */
typedef void (*thurm_pair_cb)(void *ctx, const char *json);
typedef struct thurm_pair_host thurm_pair_host;
typedef struct thurm_pair_phone thurm_pair_phone;

/* Start the host's side. `config_json`: {"relay_url"?: "https://...", "offline"?: false}
 * (`offline` skips relays, for tests). Returns at once, or NULL with `*err` set (free with
 * `thurm_string_free()`). Events:
 *   {"event":"code","pair":{"id","relay"?,"secret"},"shown_for":240,"relay_refused":false}
 *       show it as a short code via `thurm_pair_short_code()` (see its format contract below); it
 *       replaces any earlier code. Links to copy carry the whole payload instead, "v":1 with
 *       `pair`, which apps that only know "v":1 can use without it. `relay_refused`: the relay
 *       at `relay_url` refused the pairing endpoint, whose id is new each time, so the code uses
 *       n0's relays. Tell the user. It does not say whether that relay lets the phone in
 *   {"event":"withdrawn"}   the code shown stopped working before its time: hide it. Another
 *       "code" or "ended" follows
 *   {"event":"connected","offer":3|null}
 *       a phone presented the code. `offer` is the id of the payload being sent to it, null
 *       without one; it does not mean the phone has read it
 *   {"event":"request","request":7,"registration":"...","replace":false,"endpoint_id":"..."}
 *       the phone asks to be added
 *   {"event":"disconnected"}   it left before approval and its request is void; then either
 *       "connected" (it is back) or a new code follows
 *   {"event":"second_device"}  another device presented the code after a phone was approved
 *       with it, reported once: warn the user, who may have approved the wrong one
 *   {"event":"ended","reason":"offline"|"refused"|"two_devices"|"broken"}
 *       no code works until "new_code". "refused": `relay_url` refused, and n0's did not answer */
thurm_pair_host *thurm_pair_host_start(const char *config_json, thurm_pair_cb cb, void *ctx,
                                       char **err);

/* Send one command:
 *   {"cmd":"new_code"}
 *   {"cmd":"offer","id":3,"payload":{...}}   the "v":1 payload phones get when they connect; set it
 *       before showing a short code, and when it changes, each time with a new id. False when too long (60 KiB)
 *   {"cmd":"ask","request":7}                                   tell the phone the user is asked
 *   {"cmd":"name_taken","request":7,"suggested":"iPhone-2"}     voids the request
 *   {"cmd":"approve","request":7}   {"cmd":"decline","request":7}
 *   {"cmd":"progress","request":7,"host":"mac","state":"adding"|"added"|"manual"|"failed","message"?:"..."}
 *   {"cmd":"done","request":7,"hosts":[{"host","state","message"?}]}
 *   {"cmd":"fail","request":7,"message":"..."}
 * "progress" and "done" are for an approved request, "fail" for any current one; with another id
 * they do nothing. "new_code" also drops whatever is going on.
 * "ask", "name_taken", "approve" and "decline" return false when the request is void: add the
 * phone only after "approve" returned true. */
bool thurm_pair_host_command(const thurm_pair_host *host, const char *command_json);

/* End the code, close the endpoint and free `host`. What was already sent, such as "done", still
 * reaches the phone. No callback runs after this returns. Can
 * block for a few seconds: call off the main thread. */
void thurm_pair_host_stop(thurm_pair_host *host);

/* Encodes a short pairing code (`THURM://PAIR/<base32>`) from the host's display name and a
 * `code` event's `pair` JSON object. Falls back to the v2 JSON `thurm://pair?d=` link when the
 * name is empty/whitespace-only or exceeds 512 UTF-8 bytes, or when the relay (after stripping
 * `https://` and any host-only trailing `/`) exceeds 255 UTF-8 bytes. Returns a heap string
 * (free with `thurm_string_free()`), or NULL with `*err` set on invalid input. */
char *thurm_pair_short_code(const char *name, const char *pair_json, char **err);

/* Connect to the host of a scanned code with the identity given to `thurm_iroh_init`.
 * `pair_json` is the payload's `pair` object. Returns at once, or NULL with `*err` set. Events:
 *   {"event":"message","message":{"type": ...}} with type
 *       "ready" (payload?)      the code is right; register once the user confirms. `payload`
 *                               is the host's pairing payload, which a short code leaves out
 *       "waiting_for_approval"  the host's user is asked
 *       "name_taken" (suggested)  register again under another name, or with `replace`
 *       "progress" (host, state, message?)
 *       "done" (hosts), "declined", "failed" (message)
 *     ignore types and states you do not know
 *   {"event":"closed","reason":"finished"|"bad_code"|"refused"|"two_devices"|"unsupported"|
 *                              "ended"|"unreachable"|"lost"}   always last; after "lost" the
 *       same phone may connect with the same code again */
thurm_pair_phone *thurm_pair_phone_connect(const char *pair_json, thurm_pair_cb cb, void *ctx,
                                           char **err);

/* Ask to be added. `registration` is the text the app offers for pasting: an SSH key line, a
 * `thurm-iroh:` line, or both. True means it is on its way, not that it arrived; false that it
 * cannot be sent (NULL, over 8 KiB, or the connection ended). */
bool thurm_pair_phone_register(const thurm_pair_phone *phone, const char *registration,
                               bool replace);

/* Close the connection and free `phone`. No callback runs after this returns. */
void thurm_pair_phone_close(thurm_pair_phone *phone);

/* Port forwarding for mobile connections. Network and listener lifecycle calls are non-blocking:
 * open/close dispatch on background workers, and status/connection updates are emitted through
 * `cb` set by `thurm_forwards_set_cb`. */
void thurm_forwards_set_cb(thurm_remote_status_cb cb, void *ctx);

/* Register `client` as the active transport endpoint for `host` (no-op when `client` carries
 * no secondary stream opener, such as direct connections or dialer-less FD connections). */
void thurm_forwards_attach_client(thurm_client *client, const char *host);

/* Notify port forwards that connection `connection_id` to `host` disconnected. Clears the
 * endpoint only if its epoch matches `connection_id` so stale disconnects never clear a newer
 * reconnected client; closes active sockets while keeping loopback listeners open. */
void thurm_forwards_host_disconnected(const char *host, uint64_t connection_id);

/* Notify port forwards that `host` moved or was removed/re-paired: closes all open forwards
 * and active connections for `host` and clears its endpoint registration. */
void thurm_forwards_host_moved(const char *host);

/* Relay a daemon `PortsChanged` event (`ports_json` is a JSON array of `PortEntry` objects). */
void thurm_forwards_ports_changed(const char *host, uint64_t pane, const char *ports_json,
                                  bool complete);

/* Relay the daemon's current pane list (`ListPanes`) for `host`. */
void thurm_forwards_host_panes(const char *host, const uint64_t *panes, size_t count);

/* Asynchronously open (or reuse) a loopback forward to `port` (or `url`'s loopback port) on
 * `host`, listening on `local_port` (0 for automatic). Invokes `cb(ctx, json)` with
 * `{"id","host","remote_port","local_port","url","new"}` or `{"error":"..."}` (free `json`
 * with `thurm_string_free()`). */
void thurm_forward_open_async(thurm_client *client, const char *host, uint16_t port,
                              const char *url, uint16_t local_port, thurm_response_cb cb,
                              void *ctx);

/* Asynchronously open (or reuse) an exact-port temporary sign-in loopback forward to `port` on
 * `host`. `client` must already be registered for `host` via `thurm_forwards_attach_client()`
 * (detached or replaced connections are rejected without reattaching). `loopback` is `"any"` (or
 * NULL/empty), `"v4"`, or `"v6"`.
 *
 * Newly created sign-in listeners (`"new":true`) expire automatically after the callback server
 * exits or a bounded TTL. When an existing regular forward already listens on the exact port, it
 * is reused with `"new":false` and remains permanent — callers must not close a `"new":false`
 * listener as sign-in cleanup.
 *
 * Invokes `cb(ctx, json)` with `{"id","host","remote_port","local_port","url","new"}` or
 * `{"error":"..."}` (free `json` with `thurm_string_free()`). Argument validation or queue
 * submission errors may invoke `cb` inline on the calling thread before this function returns;
 * queued operations invoke `cb` on a background worker thread. */
void thurm_forward_open_temporary_async(thurm_client *client, const char *host, uint16_t port,
                                        const char *loopback, thurm_response_cb cb, void *ctx);

/* Asynchronously close forward `id`. Invokes `cb(ctx, json)` with the closed forward JSON or
 * `{"error":"..."}` (free `json` with `thurm_string_free()`). */
void thurm_forward_close_async(uint64_t id, thurm_response_cb cb, void *ctx);

/* Current open forwards as a JSON array (free with `thurm_string_free()`). */
char *thurm_forward_list(void);

/* Forward `id` as JSON, or `{"error":"..."}` once closed (free with `thurm_string_free()`). */
char *thurm_forward_get(uint64_t id);

/* Known listening ports for `host`'s panes as a JSON array (free with `thurm_string_free()`). */
char *thurm_forward_known_ports(const char *host);

/* Returns the port (> 0) if `url` is an http/https link to loopback (`localhost`, `127.0.0.1`,
 * `[::1]`, `0.0.0.0`, or `*.localhost`), or 0 otherwise. */
int32_t thurm_local_url_port(const char *url);

/* Inspects an external http/https URL for an OAuth loopback callback parameter. Returns heap-
 * allocated JSON `{"port":1..65535,"loopback":"any"|"v4"|"v6","host":"localhost"|"127.0.0.1"|"[::1]"}`
 * (free with `thurm_string_free()`), or NULL if `url` is not a supported OAuth callback URL. */
char *thurm_oauth_callback_target(const char *url);

#ifdef __cplusplus
}
#endif

#endif /* THURM_H */
