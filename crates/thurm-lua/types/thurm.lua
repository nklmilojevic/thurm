---@meta thurm
-- Types of the `thurm` table that Thurm's Lua plugins, init.lua and `thurm do` scripts get,
-- for lua-language-server. Calls that wait (run a program, an action, ask the user, sleep)
-- work in the main chunk, actions, event handlers and timers. Errors are raised.

---@class thurm.Pane
---@field id integer
---@field title string
---@field cwd string?
---@field pid integer?
---@field alive boolean
---@field exit_code integer?
---@field at_prompt boolean
---@field agent table?
---@field size { cols: integer, rows: integer, cell_width: integer, cell_height: integer } Cells, and a cell's size in pixels.
---@field foreground { pid: integer, name: string, argv: string[] }? The program in the foreground.
---@field git thurm.GitInfo? Git status of the working directory, when inside a repository.

---@class thurm.GitInfo
---@field root string Work tree root.
---@field branch string Branch name, or short commit when detached.
---@field added integer Lines added vs HEAD.
---@field removed integer Lines removed vs HEAD.

---@class thurm.CloseOptions
---@field undoable_for_secs integer? Quarantine TTL in seconds (`0..=600`) for `thurm.undo_close()`.

---@class thurm.Context
---@field pane integer? The pane it runs for: the focused one, when a person asked.
---@field origin string Who asked: a client's name, `plugin:<name>`.
---@field depth integer How many actions deep it runs.
---@field remote string? The `[[remote]]` host whose pane the person is in; `pane` is then nil.
---@field selection string? The text selected in the pane, when an app runs it.
---@field file string? The file the mouse pointer is over in the pane, as written there (relative to the pane's directory unless absolute), when an app runs it.

---@class thurm.ActionSpec
---@field name string `group.verb`: letters, digits, `.`, `_`, `-`, `:` and spaces.
---@field title string? Shown in the command palette; the name when unset.
---@field description string?
---@field category string? Groups it in the menu, prefixes it in the palette.
---@field hidden boolean? Left out of the palette and the menu.
---@field keywords string|string[]? Extra search terms for the command palette.
---@field args table? A JSON Schema of what it takes.
---@field run fun(ctx: thurm.Context, args: any): any

---@class thurm.OpenOptions
---@field command string[]? Program and arguments; the shell when unset.
---@field cwd string?
---@field env table<string, string>?
---@field agent string? An agent preset to start instead of `command`.
---@field split "right"|"down"|"left"|"up"? Split `target` instead of opening a tab.
---@field float boolean? Float above `target`'s tab.
---@field frame number[]? Float at `{x, y, width, height}`: fractions of the tab's area, from its top left corner. Set `float` too, for a Thurm from before `frame`.
---@field cells thurm.FloatCells? Float with a terminal of this many cells, placed from `target`'s first cell. Set `float` too, for a Thurm from before `cells`.
---@field window boolean? In a new workspace.
---@field target integer? The pane to split or float over; the focused one when unset.
---@field percent integer? The new pane's share of a split.
---@field background boolean? Keep the focus where it is.
---@field hold boolean? Keep the pane open after its program exits.
---@field detached boolean? Do not show it: place it later.

---@class thurm.FloatCells
---@field cols integer Columns, at least 2.
---@field rows integer
---@field col integer? Its first cell this many columns right of `target`'s first cell (0); may be negative.
---@field row integer? And this many rows below it (0); may be negative.

---@class thurm.ExecResult
---@field ok boolean Exited with 0.
---@field code integer?
---@field signal integer?
---@field stdout string
---@field stderr string
---@field timed_out boolean

---@class thurm.Port
---@field port integer
---@field address string Where it listens: `127.0.0.1`, `::1`, `0.0.0.0`, `::`, `*` (every address, on macOS); empty when the system did not say.
---@field pid integer
---@field command string The listening process's command line.

---@class thurm.PendingPrompt
---@field pane integer
---@field prompt integer
---@field title string
---@field body string
---@field request string? Exact un-summarized tool/command request text from the agent hook, when available.

---@alias thurm.PermissionAction "allow_once"|"allow_for_session"|"deny"|"deny_with_reason"

---@class thurm.AnswerOptions
---@field pane integer? Defaults to `thurm.pane` or `thurm.focused()`.
---@field prompt integer? Defaults to the active pending prompt in `pane`.
---@field action thurm.PermissionAction
---@field reason string? Required when `action == "deny_with_reason"`.

---@class thurm.GitDiffFile
---@field path string
---@field old_path string?
---@field status "modified"|"added"|"deleted"|"renamed"|"untracked"|"unmerged"|"copied"|"type_changed"|"other"
---@field added integer
---@field removed integer
---@field patch string
---@field binary boolean
---@field truncated boolean

---@class thurm.GitDiff
---@field root string
---@field branch string
---@field files thurm.GitDiffFile[]
---@field truncated boolean

---@class thurm.GitCommitInfo
---@field oid string
---@field short_oid string
---@field summary string
---@field author string
---@field timestamp integer

---@class thurm.GitDiffOptions
---@field pane integer? Defaults to `thurm.pane` or `thurm.focused()`.
---@field scope ("working"|"staged"|"unstaged"|"commit")? Defaults to `"working"` (or `"commit"` when `rev` is provided).
---@field rev string? Commit revision when `scope == "commit"` (defaults to `"HEAD"`).

---@class thurm.GitCommitsOptions
---@field pane integer? Defaults to `thurm.pane` or `thurm.focused()`.
---@field limit integer? Maximum commits to return (`1..50`, daemon default `20`).

---@alias thurm.TodoStatus "pending"|"active"|"done"
---@alias thurm.TodoListKey { pane: integer }|{ named: string }
---@alias thurm.TodoTarget integer|string|thurm.TodoListKey

---@class thurm.TodoItem
---@field id integer
---@field text string
---@field status thurm.TodoStatus

---@class thurm.TodoGroup
---@field title string
---@field progress number?
---@field items thurm.TodoItem[]

---@class thurm.TodoList
---@field list thurm.TodoListKey
---@field groups thurm.TodoGroup[]
---@field next_id integer
---@field rev integer
---@field updated_at_ms integer

---@class thurm.TodoMutateResult
---@field list thurm.TodoList
---@field added_id integer?

---@class thurm.TodoSetSpec
---@field title string?
---@field next_id integer?
---@field groups { title: string?, progress: number?, items: { id: integer?, text: string, status: thurm.TodoStatus? }[]? }[]

---@alias thurm.AgentPromptOutcome "Submitted"|"Completed"|"NeedsInput"|"Timeout"|"Exited"

---@class thurm.AgentPromptOptions
---@field pane integer?
---@field text string?
---@field wait boolean? Wait for the agent turn to finish (default `false`).
---@field timeout number? Seconds before timing out (`> 0`).
---@field timeout_ms integer? Milliseconds before timing out (`1..=86400000`, default `30000`).

---@class thurm.AgentExplanation
---@field pane integer
---@field state table?
---@field foreground { pid: integer, name: string, argv: string[] }?
---@field source string
---@field rules string[]
---@field screen_tail string
---@field idle_ms integer
---@field idle_after_ms integer
---@field report_instance string?
---@field report_sequence integer?
---@field report_owner_pid integer?

---@class thurm.AgentStreamPageOptions
---@field pane integer?
---@field before_seq integer?
---@field limit integer?

---@class thurm.AgentStreamSnapshot
---@field pane integer
---@field supported boolean
---@field agent_kind string?
---@field session_id string?
---@field items table[]
---@field has_more boolean
---@field total_items integer

---@alias thurm.BadgeTone "neutral"|"accent"|"success"|"warning"|"danger"
---@alias thurm.BadgeTarget "both"|"sidebar"|"header"
---@alias thurm.TextStyle "body"|"caption"|"mono"
---@alias thurm.ProgressStyle "ring"|"bar"
---@alias thurm.ButtonStyle "secondary"|"primary"|"destructive"

---@class thurm.BadgeSpec
---@field id string ASCII `[a-zA-Z0-9._-]`, 1..=64 bytes.
---@field pane integer? Scoped pane ID, or nil for a global badge.
---@field text string Badge label (<= 64 bytes, single-line).
---@field icon string? Optional icon identifier (`[a-zA-Z0-9._-]`).
---@field tone thurm.BadgeTone? Semantic tone (default `"neutral"`).
---@field tooltip string? Hover tooltip (<= 256 bytes, single-line).
---@field target thurm.BadgeTarget? Where to show the badge (default `"both"`).
---@field order integer? Sort order (ascending).

---@class thurm.BadgeInfo : thurm.BadgeSpec
---@field plugin string
---@field updated_seq integer

---@class thurm.WidgetListItem
---@field id string?
---@field title string
---@field subtitle string?
---@field badge string?
---@field icon string?
---@field tone thurm.BadgeTone?

---@class thurm.PanelActionEvent
---@field plugin string
---@field panel_id string
---@field button_id string
---@field pane integer?
---@field source string

---@alias thurm.TableAlign "left"|"center"|"right"

---@class thurm.WidgetTableColumn
---@field id string
---@field label string
---@field align thurm.TableAlign?
---@field width_weight number?

---@class thurm.WidgetTableRow
---@field id string?
---@field cells string[]
---@field tone thurm.BadgeTone?

---@class thurm.WidgetTabItem
---@field id string
---@field label string
---@field icon string?
---@field badge string?

---@class thurm.WidgetStatItem
---@field label string
---@field value string
---@field delta string?
---@field tone thurm.BadgeTone?
---@field icon string?

---@class thurm.WidgetNode
---@field kind "section"|"row"|"text"|"markdown"|"key_value"|"progress"|"list"|"button"|"table"|"tabs"|"code"|"diff"|"stats"|"badge"|"input"
---@field title string?
---@field children thurm.WidgetNode[]?
---@field text string?
---@field tone thurm.BadgeTone?
---@field style (thurm.TextStyle|thurm.ProgressStyle|thurm.ButtonStyle)?
---@field multiline boolean?
---@field key string?
---@field value string?
---@field monospace boolean?
---@field max number?
---@field label string?
---@field sublabel string?
---@field items (thurm.WidgetListItem|thurm.WidgetStatItem)[]?
---@field empty_text string?
---@field id string? Identifier (required for `button`, `tabs`, `input`, and `table` when `selectable = true`).
---@field icon string?
---@field disabled boolean?
---@field action string?
---@field args any?
---@field on_click fun(ev: thurm.PanelActionEvent)? Inspector panels only (blocks handle clicks via `def.event`).
---@field columns thurm.WidgetTableColumn[]?
---@field rows thurm.WidgetTableRow[]?
---@field selectable boolean?
---@field selected_row string?
---@field tabs thurm.WidgetTabItem[]?
---@field active string?
---@field lang string?
---@field start_line integer?
---@field path string?
---@field placeholder string?
---@field submit_label string?

---@class thurm.PanelSpec
---@field id string ASCII `[a-zA-Z0-9._-]`, 1..=64 bytes.
---@field pane integer? Scoped pane ID, or nil for a global inspector panel.
---@field title string Panel tab title (<= 64 bytes, single-line).
---@field icon string? Optional icon identifier (`[a-zA-Z0-9._-]`).
---@field order integer? Sort order (ascending).
---@field nodes thurm.WidgetNode[]

---@class thurm.PanelInfo : thurm.PanelSpec
---@field plugin string
---@field updated_seq integer

---@class thurm.WidgetsSnapshot
---@field badges thurm.BadgeInfo[]
---@field panels thurm.PanelInfo[]
---@field seq integer

---@class thurm.PanePorts
---@field pane integer
---@field ports thurm.Port[]
---@field complete boolean False when part of the pane's processes could not be read.

---@class thurm.Forward
---@field id integer
---@field host string The `[[remote]]` host.
---@field remote_port integer
---@field local_port integer The port on this Mac's `127.0.0.1`.
---@field url string The link it was last opened for, on its local port (`http://localhost:<local_port>/app`); else `http://localhost:<local_port>/`.
---@field new boolean? From `thurm.forward.open`: it was opened now, rather than found open.

---@class thurm.BrowserInfo
---@field id string
---@field url string Loaded URL (may be the forwarded localhost URL when remote).
---@field logical_url string Logical `http`/`https` URL displayed in the address bar.
---@field title string?
---@field host string? Logical `[[remote]]` host, or nil when local.
---@field pane integer? Paired terminal/agent pane ID.
---@field mode "split"|"float"|"tab"
---@field minimized boolean
---@field hide_address_bar boolean
---@field forward table? Active port-forward lease info when tunneled.

---@class thurm.BrowserOpenOptions
---@field id string? Explicit browser surface ID (`1..=64` `[A-Za-z0-9_-]`).
---@field pane integer? Paired/target terminal pane ID (defaults to `thurm.pane`).
---@field split "right"|"down"|"left"|"up"? Split `pane` instead of floating or opening a tab.
---@field float boolean? Float above the tab's splits.
---@field frame number[]? Float frame `{x, y, width, height}` as fractions of the tab area (`0..=1`).
---@field minimized boolean? Start minimized to a chip in the tab.
---@field tab boolean? Open in a new tab.
---@field background boolean? Leave focus where it is.
---@field reuse boolean? Reuse an existing matching browser surface.
---@field hide_address_bar boolean? Hide the browser address bar and toolbar chrome.
---@field host string?

---@class thurm.BrowserTargetOptions
---@field id string?
---@field pane integer?

---@class thurm.BrowserReloadOptions
---@field id string?
---@field pane integer?
---@field hard boolean? Bypass caches (`reloadFromOrigin`).

---@class thurm.BrowserScreenshotOptions
---@field id string?
---@field pane integer?
---@field selector string? CSS selector to crop around.
---@field full_page boolean? Capture full scrollable page height (capped at 5 MiB PNG).

---@class thurm.BrowserScreenshot
---@field png_base64 string Base64-encoded PNG bytes (<= 5 MiB raw PNG).
---@field width integer
---@field height integer
---@field id string
---@field url string

---@class thurm.BrowserConsoleEntry
---@field level "log"|"info"|"warn"|"error"|"debug"
---@field message string
---@field source string?
---@field line integer?
---@field column integer?
---@field timestampMs number?

---@class thurm.BrowserConsoleOptions
---@field id string?
---@field pane integer?
---@field level ("all"|"log"|"info"|"warn"|"error"|"debug")?
---@field limit integer? Maximum entries (`1..=500`).
---@field clear boolean? Clear captured entries after reading.

---@class thurm.BrowserNetworkEntry
---@field method string
---@field url string
---@field status integer?
---@field durationMs number?
---@field resourceType string?
---@field error string?
---@field timestampMs number?

---@class thurm.BrowserNetworkOptions
---@field id string?
---@field pane integer?
---@field status string? HTTP status code or class (`"200"`, `"4xx"`, `"5xx"`, `"error"`).
---@field failed boolean?
---@field limit integer? Maximum entries (`1..=500`).
---@field clear boolean? Clear captured entries after reading.

---@class thurm.BrowserClickOptions
---@field id string?
---@field pane integer?
---@field timeout number? Seconds to wait before failing (`0..=120`).
---@field timeout_ms integer? Milliseconds to wait before failing (`0..=120000`).

---@class thurm.BrowserClickResult
---@field clicked boolean
---@field tag string?
---@field selector string

---@class thurm.BrowserWaitOptions
---@field id string?
---@field pane integer?
---@field selector string? Wait for CSS selector.
---@field visible boolean? With `selector`, require element visibility.
---@field text string? Wait until `document.body.innerText` contains this text.
---@field load boolean? Wait for document load completion.
---@field url string? Wait until current URL contains this substring.
---@field timeout number? Seconds before timing out (`> 0`, capped at `120`).
---@field timeout_ms integer? Milliseconds before timing out (`1..=120000`).

---@class thurm.BrowserWaitResult
---@field satisfied boolean
---@field url string?
---@field title string?
---@field timed_out boolean?

---@class thurm.Timer
---@field cancel fun()

---@class thurm.Event
---@field event string Its name.
---@field pane thurm.Pane? The pane it is about.
---@field id integer? The pane's id, where `pane` may be missing (pane_closed, bell, notification, ports_changed, files_uploaded); in forward_opened and forward_closed, the forward's (as `thurm.forward.close` takes it), not a pane's.
---@field host string? ports_changed of a remote host's pane (whose `id` is then that host's, not one `thurm.ports` takes), and forward events: the `[[remote]]` host.
---@field ports thurm.Port[]? ports_changed: every port the pane listens on now.
---@field complete boolean? ports_changed: false when part of the pane's processes could not be read (servers may be left out), or with `gone`.
---@field gone boolean? ports_changed of a remote host's pane: the app lost the host (or quit); nothing is known of its ports.
---@field initial boolean? ports_changed: listening already (sent when this plugin subscribed, or by a remote host's daemon as the app connected to it); any other list is a change.
---@field paths string[]? files_uploaded: where the files landed.
---@field remote_port integer? forward_opened, forward_closed.
---@field local_port integer? forward_opened, forward_closed.
---@field url string? forward_opened, forward_closed.
---@field why string? forward_closed: `closed`, `host`, `gone` (the port went away) or `app` (the app quit).

---@class thurm
---@field plugin string This plugin's name (`init` for init.lua, `script` for `thurm do`).
---@field dir string? Its directory, where `require` looks.
---@field settings table `[plugins.settings.<name>]` from config.toml.
---@field args string[] A script's arguments.
---@field pane integer? The pane a script was started from.
thurm = {}

--- Calls a method of the extension API.
---@param method string
---@param params table?
---@return any
function thurm.call(method, params) end

--- Sends any daemon request, as JSON: `thurm.request("ListPanes")`,
--- `thurm.request({ ClosePane = { pane = 3 } })`.
---@param request string|table
---@return any
function thurm.request(request) end

--- Reads a configuration setting by dotted key (e.g. `"window.tab_style"`).
---@param key string
---@return any
function thurm.get(key) end

--- Updates a configuration setting by dotted key (`"window.focus_follows_mouse"`, `true`)
--- and reloads the configuration. Local-only.
---@param key string
---@param value boolean|number|string|any[]
---@return string config_path
function thurm.set(key, value) end

--- Adds an action: the command palette lists it, keys and `thurm action run` run it.
---@param spec thurm.ActionSpec
function thurm.action(spec) end

--- Removes one or more actions this plugin registered.
---@param names string|string[]
function thurm.unaction(names) end

--- Runs an action (any plugin's, the app's, a `[[commands]]` entry) and returns its result.
---@param name string
---@param args any?
---@param pane integer?
---@return any
function thurm.run(name, args, pane) end

--- Every action, key binding, and modal keymap.
---@return { actions: table[], bindings: table[], modes: table[] }
function thurm.actions() end

--- Binds a key or sequence (`"cmd+shift+g"`, `"ctrl+a>c"`) to an action or a function.
---@param key string
---@param action string|fun(ctx: thurm.Context): any
---@param args any?
function thurm.bind(key, action, args) end

---@param key string
function thurm.unbind(key) end

---@class thurm.ModeBindingSpec
---@field action string?
---@field run (fun(ctx: thurm.Context): any)?
---@field title string?
---@field args any?

---@class thurm.ModeSpec
---@field name string?
---@field title string?
---@field sticky boolean?
---@field exclusive boolean?
---@field timeout_ms integer?
---@field bindings table<string, string|fun(ctx: thurm.Context): any|thurm.ModeBindingSpec>?

--- Defines a named modal keymap (`thurm.mode("resize", { h = "resize_left", ... })`).
---@param name_or_spec string|thurm.ModeSpec
---@param spec (thurm.ModeSpec|table<string, string|fun(ctx: thurm.Context): any|thurm.ModeBindingSpec>)?
function thurm.mode(name_or_spec, spec) end

---@param name string
function thurm.unmode(name) end

---@param name string
function thurm.enter_mode(name) end

function thurm.exit_mode() end

--- Runs `fn` on an event: agent_working, agent_waiting, agent_blocked, agent_finished,
--- agent_failed, agent_idle, command_finished, pane_exited, pane_created, pane_closed,
--- pane_changed, pane_focused, bell, notification, config_reloaded, ports_changed,
--- files_uploaded, forward_opened, forward_closed, a plugin's own (`git.changed`), or `*` for
--- all.
---@param event string
---@param fn fun(ev: thurm.Event)
function thurm.on(event, fn) end

--- Sends an event of this plugin's own; its name has a dot.
---@param name string
---@param payload table?
function thurm.emit(name, payload) end

---@return thurm.Pane[]
function thurm.panes() end

---@param pane integer
---@return thurm.Pane
function thurm.info(pane) end

--- The pane focused in the app now, else the one focused last.
---@return integer?
function thurm.focused() end

--- Opens a new pane; returns its id.
---@param opts thurm.OpenOptions?
---@return integer
function thurm.open(opts) end

--- `thurm.open` with `split = dir`.
---@param dir "right"|"down"|"left"|"up"?
---@param opts thurm.OpenOptions?
---@return integer
function thurm.split(dir, opts) end

--- Types `text` into a pane, then Enter unless `opts.enter == false`.
---@param pane integer
---@param text string
---@param opts { enter: boolean? }?
function thurm.send(pane, text, opts) end

--- The pane's screen as text.
---@param pane integer
---@param opts { lines: integer?, scrollback: boolean?, ansi: boolean? }?
---@return string
function thurm.capture(pane, opts) end

---@param pane integer
---@param opts thurm.CloseOptions?
function thurm.close(pane, opts) end

--- Closes multiple panes (atomically quarantined when `opts.undoable_for_secs` is set).
---@param panes integer[]
---@param opts thurm.CloseOptions?
function thurm.close_many(panes, opts) end

--- Restores the most recently closed undoable pane or pane group within this caller's scope.
---@return thurm.Pane[]
function thurm.undo_close() end

---@param pane integer
function thurm.focus(pane) end

--- Returns the pane's active untouched permission prompt (with verbatim `request` when available),
--- or `nil` when none is pending.
---@param pane integer? Defaults to `thurm.pane` or `thurm.focused()`.
---@return thurm.PendingPrompt?
function thurm.pending(pane) end

--- Answers an agent's active permission prompt with an extended action.
---@param opts thurm.AnswerOptions
---@return boolean
function thurm.answer(opts) end

--- Interrupts a currently working agent in `pane` with its native interrupt key sequence.
---@param pane integer? Defaults to `thurm.pane` or `thurm.focused()`.
---@return boolean
function thurm.interrupt(pane) end

thurm.agent = {}

--- Submits a prompt to the running agent in `pane`.
---@param pane_or_opts integer|string|thurm.AgentPromptOptions
---@param text (string|thurm.AgentPromptOptions)?
---@param opts thurm.AgentPromptOptions?
---@return thurm.AgentPromptOutcome
function thurm.agent.prompt(pane_or_opts, text, opts) end

--- Explains the agent detection state and rules for `pane`.
---@param pane integer? Defaults to `thurm.pane` or `thurm.focused()`.
---@return thurm.AgentExplanation
function thurm.agent.explain(pane) end

--- Fetches a page of structured v2 agent transcript entries for `pane`.
---@param pane_or_opts (integer|thurm.AgentStreamPageOptions)?
---@param opts thurm.AgentStreamPageOptions?
---@return thurm.AgentStreamSnapshot
function thurm.agent.page(pane_or_opts, opts) end

--- Alias of `thurm.agent.page`.
thurm.agent.history = thurm.agent.page

--- Returns the pane's active untouched permission prompt, or `nil` when none is pending.
---@param pane integer?
---@return thurm.PendingPrompt?
function thurm.agent.pending(pane) end

--- Answers an agent's active permission prompt.
---@param pane_or_opts integer|string|thurm.AnswerOptions
---@param decision (thurm.PermissionAction|{ prompt: integer?, reason: string? }|string)?
---@param opts ({ prompt: integer?, reason: string? }|string)?
---@return boolean
function thurm.agent.answer(pane_or_opts, decision, opts) end

--- Interrupts a currently working agent in `pane`.
---@param pane integer?
---@return boolean
function thurm.agent.interrupt(pane) end

thurm.git = {}

--- Fetches a scoped git diff for `opts` (a pane ID, an options table, or nil for the current pane's working diff).
---@param opts (integer|thurm.GitDiffOptions)?
---@return thurm.GitDiff
function thurm.git.diff(opts) end

--- Fetches recent git commits for `opts` (a pane ID, an options table, or nil for the current pane).
---@param opts (integer|thurm.GitCommitsOptions)?
---@return thurm.GitCommitInfo[]
function thurm.git.commits(opts) end

--- Returns cached git status (`info.git`) for `pane` (or the focused pane), or `nil`.
---@param pane integer?
---@return thurm.GitInfo?
function thurm.git.status(pane) end

thurm.todo = {}

--- Lists every non-empty todo checklist stored on the daemon.
---@return thurm.TodoList[]
function thurm.todo.list_all() end

--- Fetches a pane or named todo checklist, or `nil` when absent.
---@param target thurm.TodoTarget?
---@return thurm.TodoList?
function thurm.todo.get(target) end

--- Replaces a todo checklist from a Markdown string or structured group spec.
---@param target thurm.TodoTarget?
---@param spec string|thurm.TodoSetSpec
---@return thurm.TodoList?
function thurm.todo.set(target, spec) end

--- Clears (deletes) a todo checklist.
---@param target thurm.TodoTarget?
function thurm.todo.clear(target) end

--- Applies a raw `TodoOp` mutation to a todo checklist.
---@param target thurm.TodoTarget?
---@param op string|table
---@return thurm.TodoMutateResult
function thurm.todo.mutate(target, op) end

--- Adds a group to a todo checklist.
---@param target thurm.TodoTarget?
---@param title string
---@return thurm.TodoMutateResult
function thurm.todo.add_group(target, title) end

--- Adds a todo item to `target` (optionally inside `opts` group selector).
---@param target thurm.TodoTarget?
---@param text string
---@param opts (string|{ group: string? })?
---@return thurm.TodoMutateResult
function thurm.todo.add_item(target, text, opts) end

--- Sets the status of one or more todo items (`"pending"`, `"active"`, or `"done"`).
---@param target thurm.TodoTarget?
---@param ids_or_id integer|integer[]
---@param status thurm.TodoStatus
---@return thurm.TodoMutateResult
function thurm.todo.set_status(target, ids_or_id, status) end

--- Toggles a todo item between done and pending.
---@param target thurm.TodoTarget?
---@param id integer
---@return thurm.TodoMutateResult
function thurm.todo.toggle(target, id) end

--- Completes active items and advances to the next pending item.
---@param target thurm.TodoTarget?
---@return thurm.TodoMutateResult
function thurm.todo.next(target) end

--- Edits a todo item's text.
---@param target thurm.TodoTarget?
---@param id integer
---@param text string
---@return thurm.TodoMutateResult
function thurm.todo.edit(target, id, text) end

--- Removes one or more todo items by ID.
---@param target thurm.TodoTarget?
---@param ids_or_id integer|integer[]
---@return thurm.TodoMutateResult
function thurm.todo.remove(target, ids_or_id) end

--- Overrides a group's progress (`0.0..=1.0`) or clears the override when `nil`.
---@param target thurm.TodoTarget?
---@param group string|integer
---@param progress number?
---@return thurm.TodoMutateResult
function thurm.todo.set_group_progress(target, group, progress) end

--- Renames a todo group.
---@param target thurm.TodoTarget?
---@param group string|integer
---@param title string
---@return thurm.TodoMutateResult
function thurm.todo.rename_group(target, group, title) end

--- Removes a todo group.
---@param target thurm.TodoTarget?
---@param group string|integer
---@return thurm.TodoMutateResult
function thurm.todo.remove_group(target, group) end

--- Waits until the pane's command finishes (default), or `match` (a regex) shows, it is `idle`
--- for some seconds, its process `exit`s, or its `agent` is free. True when it came (with the
--- exit code, waiting for the exit); false and why ("timeout", "exited") otherwise.
---@param pane integer
---@param opts { match: string?, idle: number?, exit: boolean?, agent: boolean?, timeout: number? }?
---@return boolean ok, string? why, integer? exit_code
function thurm.wait(pane, opts) end

--- The TCP ports a pane's programs listen on, and whether all its processes could be read.
--- Without a pane, every pane's: `{ pane, ports, complete }` each. This Mac's panes only.
---@param pane integer
---@return thurm.Port[] ports, boolean complete
---@overload fun(): thurm.PanePorts[]
function thurm.ports(pane) end

thurm.forward = {}

--- Opens a remote host's port on this Mac through the app (or finds the forward that has it);
--- `browse` opens its URL in the browser too. Raises an error, opening nothing, when the
--- forward closed (or moved to another local port) before the app could use it.
---@param host string The `[[remote]]` host.
---@param port integer
---@param opts { browse: boolean? }?
---@return thurm.Forward
function thurm.forward.open(host, port, opts) end

--- Closes a forward.
---@param id integer
---@return thurm.Forward
function thurm.forward.close(id) end

--- Every forward the app has open.
---@return thurm.Forward[]
function thurm.forward.list() end

thurm.ui = {}

--- A short message over a pane (the focused one).
---@param text string
---@param pane integer?
function thurm.ui.toast(text, pane) end

--- The user picks an item; returns it and its index, or `(text, nil)` when `allow_other` is
--- true and the user submitted typed text, or `nil` when cancelled.
---@generic T
---@param opts { title: string?, placeholder: string?, items: T[]?, allow_other: boolean? }
---@return T|string|nil, integer?
function thurm.ui.pick(opts) end

--- The user types a line; nil when cancelled.
---@param opts string|{ title: string?, placeholder: string?, value: string? }
---@return string?
function thurm.ui.input(opts) end

---@param opts string|{ title: string?, body: string?, ok: string?, cancel: string? }
---@return boolean
function thurm.ui.confirm(opts) end

--- Opens a URL (`https://...`, `http://...`, `file://...`) or host file path in the calling
--- Thurm app (including remote clients, with automatic `localhost` port forwarding).
--- Set `opts.app = "zed"` to open a host file or directory path in local Zed.
--- Returns true when opened, false if the user cancelled a confirmation dialog.
---@param target string
---@param opts { pane: integer?, leaf: boolean?, app: string? }?
---@return boolean
function thurm.ui.open(target, opts) end

---@class thurm.UiBadgeApi
---@overload fun(spec: thurm.BadgeSpec): { seq: integer }
thurm.ui.badge = {}

--- Registers or updates a declarative plugin badge.
---@param spec thurm.BadgeSpec
---@return { seq: integer }
function thurm.ui.badge.set(spec) end

--- Clears a plugin badge (or all badges for `pane` when `id` is nil).
---@param id (string|{ id: string?, pane: integer?, all: boolean? })?
---@param pane integer?
---@return { removed: integer }
function thurm.ui.badge.clear(id, pane) end

--- Clears all badges owned by this plugin.
---@return { removed: integer }
function thurm.ui.badge.clear_all() end

---@class thurm.UiPanelApi
---@overload fun(spec: thurm.PanelSpec): { seq: integer }
thurm.ui.panel = {}

--- Registers or updates a declarative plugin inspector panel.
---@param spec thurm.PanelSpec
---@return { seq: integer }
function thurm.ui.panel.set(spec) end

--- Clears a plugin inspector panel (or all panels for `pane` when `id` is nil).
---@param id (string|{ id: string?, pane: integer?, all: boolean? })?
---@param pane integer?
---@return { removed: integer }
function thurm.ui.panel.clear(id, pane) end

--- Clears all inspector panels owned by this plugin.
---@return { removed: integer }
function thurm.ui.panel.clear_all() end

--- Lists active declarative badges and inspector panels.
---@param pane integer?
---@return thurm.WidgetsSnapshot
function thurm.ui.widgets(pane) end

--- Full-pane declarative plugin blocks.
thurm.block = {}

---@class thurm.BlockContext
---@field id string
---@field kind string
---@field pane? integer
---@field render fun(self: thurm.BlockContext)
---@field save fun(self: thurm.BlockContext)

---@class thurm.BlockViewResult
---@field title string?
---@field icon string?
---@field nodes thurm.WidgetNode[]?
---@field dock thurm.WidgetNode[]?

---@class thurm.BlockDef
---@field title string
---@field icon? string
---@field description? string
---@field init? fun(cx: thurm.BlockContext, args: any, saved: any): any
---@field view fun(state: any, cx: thurm.BlockContext): thurm.BlockViewResult|thurm.WidgetNode[]
---@field event? fun(state: any, ev: table, cx: thurm.BlockContext)
---@field key? fun(state: any, key: string, cx: thurm.BlockContext, modifiers?: string[])
---@field save? fun(state: any): any
---@field unmount? fun(state: any, cx: thurm.BlockContext)

---@param id string
---@param def thurm.BlockDef
function thurm.block.define(id, def) end

---@param id string
function thurm.block.undefine(id) end

---@return table[]
function thurm.block.types() end

---@param kind string
---@param opts? table
---@return table
function thurm.block.open(kind, opts) end

---@param id string
function thurm.block.close(id) end

---@return table[]
function thurm.block.list() end

--- Declarative command lenses over OSC 133 command blocks.
--- Lens views are read-only: interactive button nodes are rendered disabled.
thurm.lens = {}

---@class thurm.LensLink
---@field url string
---@field start_col integer
---@field end_col integer

---@class thurm.LensLine
---@field text string
---@field links? thurm.LensLink[]

---@class thurm.LensRun
---@field pane integer
---@field block_id integer
---@field lens_id string
---@field command string Executable basename only (arguments are never exposed to plugins).
---@field exit_code? integer

---@class thurm.LensDef
---@field match string[]
---@field title? string
---@field icon? string
---@field priority? integer
---@field parse fun(run: thurm.LensRun, lines: thurm.LensLine[]): thurm.WidgetNode[]|nil

---@param id string
---@param def thurm.LensDef
function thurm.lens.define(id, def) end

---@param id string
function thurm.lens.undefine(id) end

---@return table[]
function thurm.lens.list() end

---@param pane integer
---@param block_id? integer
---@return table[]
function thurm.lens.get(pane, block_id) end

thurm.browser = {}

--- Opens or focuses a native WKWebView browser preview surface (`http`/`https` only).
---@param url string
---@param opts thurm.BrowserOpenOptions?
---@return thurm.BrowserInfo
function thurm.browser.open(url, opts) end

--- Navigates an existing browser surface to `url` (`http`/`https` only).
---@param id_or_url string
---@param url_or_opts (string|thurm.BrowserTargetOptions)?
---@param opts thurm.BrowserTargetOptions?
---@return thurm.BrowserInfo
function thurm.browser.navigate(id_or_url, url_or_opts, opts) end

--- Reloads a browser surface.
---@param id_or_opts (string|thurm.BrowserReloadOptions)?
---@param opts thurm.BrowserReloadOptions?
---@return thurm.BrowserInfo
function thurm.browser.reload(id_or_opts, opts) end

--- Closes a browser surface.
---@param id_or_opts (string|thurm.BrowserTargetOptions)?
---@param opts thurm.BrowserTargetOptions?
---@return table
function thurm.browser.close(id_or_opts, opts) end

--- Lists open browser preview surfaces.
---@return thurm.BrowserInfo[]
function thurm.browser.list() end

--- Captures a PNG screenshot of a browser surface (viewport or CSS selector crop).
---@param id_or_opts (string|thurm.BrowserScreenshotOptions)?
---@param opts thurm.BrowserScreenshotOptions?
---@return thurm.BrowserScreenshot
function thurm.browser.screenshot(id_or_opts, opts) end

--- Reads (and optionally clears) captured console entries from a browser surface.
---@param id_or_opts (string|thurm.BrowserConsoleOptions)?
---@param opts thurm.BrowserConsoleOptions?
---@return thurm.BrowserConsoleEntry[]
function thurm.browser.console(id_or_opts, opts) end

--- Reads (and optionally clears) captured network entries from a browser surface.
---@param id_or_opts (string|thurm.BrowserNetworkOptions)?
---@param opts thurm.BrowserNetworkOptions?
---@return thurm.BrowserNetworkEntry[]
function thurm.browser.network(id_or_opts, opts) end

--- Evaluates JavaScript in a browser surface and returns the decoded result value.
---@param id_or_js string
---@param js_or_opts (string|thurm.BrowserTargetOptions)?
---@param opts thurm.BrowserTargetOptions?
---@return any
function thurm.browser.eval(id_or_js, js_or_opts, opts) end

--- Clicks the first element matching a CSS selector in a browser surface.
---@param id_or_selector string
---@param selector_or_opts (string|thurm.BrowserClickOptions)?
---@param opts thurm.BrowserClickOptions?
---@return thurm.BrowserClickResult
function thurm.browser.click(id_or_selector, selector_or_opts, opts) end

--- Waits for a selector, text, load, or URL condition in a browser surface.
---@param id_or_opts string|thurm.BrowserWaitOptions
---@param opts thurm.BrowserWaitOptions?
---@return thurm.BrowserWaitResult
function thurm.browser.wait(id_or_opts, opts) end

--- Runs a program to its end, through your login shell. A string runs with `sh -c`.
---@param argv string[]|string
---@param opts { cwd: string?, env: table<string, string>?, stdin: string?, timeout: number? }?
---@return thurm.ExecResult
function thurm.exec(argv, opts) end

---@param seconds number
---@param fn fun()
---@return thurm.Timer
function thurm.after(seconds, fn) end

---@param seconds number
---@param fn fun()
---@return thurm.Timer
function thurm.every(seconds, fn) end

---@param seconds number
function thurm.sleep(seconds) end

--- Stops the action, script, handler or timer with a message for the user, shown as it is
--- (`error` also says the file and line, which is for bugs).
---@param message any Shown with `tostring`.
function thurm.fail(message) end

thurm.json = {}

--- JSON's null in what `thurm.json.decode` gives (`[1, null, 3]` keeps three items). In the API's
--- own results a null field is nil, and a null in an array is this value.
thurm.json.null = nil

---@param value any
---@return string
function thurm.json.encode(value) end

---@param text string
---@return any
function thurm.json.decode(text) end

--- Writes a line to the plugin's log (a script's output).
---@param ... any
function thurm.log(...) end

---@param ... any
function thurm.warn(...) end
