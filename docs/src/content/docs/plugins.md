---
title: Plugins and scripting
---

Thurm's daemon keeps a list of actions. An action has a name. The command
palette lists it, a key can run it, and the CLI and scripts can call it. Your
`[[commands]]` are actions, the app's menu items are actions (`split_down`,
`new_tab`, ...), and plugins add more. Plugins can also bind keys, react to
events, open panes, run programs and ask you questions.

There are three ways to extend Thurm:

| | What it is | Where |
| --- | --- | --- |
| `init.lua` | Lua that runs in the daemon whenever it starts or reloads | `~/.config/thurm/init.lua` |
| A plugin | A Lua plugin, or a program in any language, that the daemon runs and restarts | `~/.config/thurm/plugins/NAME/` |
| A script | Lua that runs once, to its end | `thurm do FILE` |

Everything here runs with your user's rights. Install only plugins you trust.

## A first init.lua

```lua
-- ~/.config/thurm/init.lua

-- An action: in the palette and Shell > Commands, and `thurm action run git.status`.
thurm.action{
  name = "git.status",
  title = "Git status",
  category = "Git",
  run = function(ctx)
    local info = thurm.info(ctx.pane)
    local r = thurm.exec({ "git", "status", "--short" }, { cwd = info.cwd })
    if not r.ok then error("git status failed: " .. r.stderr) end
    thurm.ui.toast(r.stdout ~= "" and r.stdout or "clean", ctx.pane)
  end,
}

-- A key for it, and a key for a function of your own.
thurm.bind("cmd+shift+g", "git.status")
thurm.bind("cmd+shift+y", function(ctx)
  thurm.split("right", { command = { "lazygit" }, target = ctx.pane })
end)

-- Something to do when an agent finishes.
thurm.on("agent_finished", function(ev)
  if not (ev.pane.cwd or ""):find("/work/") then return end
  thurm.exec({ "say", "agent done" })
end)
```

Thurm runs this file when the daemon starts, and again on **Reload Configuration**
(`thurm reload`). If it raises an error, Thurm shows the error with its file and
line over the focused pane, and `thurm plugin logs init` keeps a copy. Run
`thurm plugin types` once to get completion and checks for the `thurm` API in
editors that use lua-language-server.

Settings stay in `config.toml`; Lua is for behavior.

## Actions and keys

```sh
thurm action list                      # every action, who provides it, its key
thurm action run git.status            # for this pane
thurm action run git.checkout '{"branch":"main"}'
thurm action run split_down --pane 4   # the app's own actions too
```

The command palette and **Shell > Commands** show the actions from
`[[commands]]` and plugins. An action's `category` puts it in a submenu. A key
bound with `thurm.bind`, or by a plugin program, works like a
`[keybindings]` entry. When the key is bound to one of the app's actions, it
runs that action and the menu shows the key. The action's own key keeps
working, as with `[keybindings]`. When the key is bound to a plugin's action,
it runs that action. If two bindings use the same key, the later one wins. A
binding is removed when its plugin stops. A key bound with arguments, as in
`thurm.bind(key, action, args)`, passes them to a plugin's action.
`[[commands]]` entries and the app's own actions take no arguments. A
`[[commands]]` entry ignores the arguments and runs as it is. For the app's
own actions, the app ignores such a key.

## Events

`thurm.on(name, fn)` calls `fn` with a table. The table has `event`, the event
name. For an event about a pane, it also has `pane`, in the form
`thurm info --json` shows.

| Event | When |
| --- | --- |
| `agent_working`, `agent_waiting`, `agent_blocked`, `agent_finished`, `agent_failed`, `agent_idle` | An agent enters that state |
| `command_finished` | A command at the prompt finished. The event has `exit_code` and `duration_secs`. The command line itself goes only to `[[on]]` hooks, because it may hold a secret |
| `pane_exited` | A pane's process exited. The event has `exit_code` |
| `pane_created`, `pane_closed` | A pane was created or closed. The event for a closed pane has `id` |
| `pane_changed` | A pane's title, directory, program or agent changed |
| `pane_focused` | A pane got the keyboard focus in an app |
| `bell`, `notification` | A program rang the bell, or sent a notification with `title` and `body`. These events and `pane_closed` carry the pane's `id`, not `pane` |
| `config_reloaded` | The configuration was reloaded |
| `ports_changed` | The TCP ports that a pane's programs listen on changed. The event has `ports`, the whole list, with `port`, `address`, `pid` and `command` for each. The list is empty once all the ports are gone. `complete` is false when Thurm could not read some of the pane's processes. The event carries the pane's `id`, and `pane` while the pane exists. A remote host's pane has `host` instead of `pane`. `initial` marks lists of servers that were already running. A plugin gets those lists when it subscribes, and a host's daemon sends them to the app when the app connects. Every other list is a change. When the app loses the host or quits, each of the host's panes gets an empty list with `complete` false and `gone`, because Thurm knows nothing of their ports then. Without `gone`, a list that is not `complete` may leave out servers that still run |
| `files_uploaded` | Files dropped or pasted on a pane arrived, and Thurm typed their paths there. The event has `paths` and the pane's `id` |
| `forward_opened`, `forward_closed` | The app opened or closed a forward of a remote host's port. The event has `id`, the forward's id that `thurm.forward.close` takes, not a pane's. It also has `host`, `remote_port`, `local_port` and `url`. The event for a closed forward has `why`, which is `closed`, `host` (the host was removed or disabled), `gone` (the port went away), `expired` (a temporary sign-in forward reached its idle TTL), or `app` (the app quit) |
| `NAME.anything` | A plugin's own event, sent with `thurm.emit` |
| `*` | Every event above |

`[[on]]` hooks still run on the first eight events.

The daemon watches its panes' ports only while there is a subscriber.
Subscribing to `ports_changed` by name starts the watch. Subscribing to `*`
alone does not. When a plugin subscribes, it first gets every pane's list,
empty lists included. Thurm marks these lists `initial` and sends them to that plugin
alone. The plugin also gets the remote hosts' lists that the app has passed on
so far, except for remote panes that plugins already heard listen on nothing.
Plugins that subscribed earlier do not get these lists again. A remote host's
ports and the forwards come from the app, so a plugin on this Mac hears them
while Thurm is open.

## The Lua API

Calls that wait, such as for a program, an action, the user or `sleep`, work in
the main chunk, in actions, in event handlers and in timers. Thurm runs each of
these in a coroutine and keeps working while it waits, so a slow handler does
not block your keys. Errors are raised. Catch them with `pcall` where you
expect them. An error includes the file and line it came from, which helps you
find a bug. To stop with a message for the user, such as for a missing file,
use `thurm.fail(message)`. It shows only the message. When an action fails in
either way, the app shows the message over the pane if the app ran the action.
`thurm action run` prints the message and exits with 1.

| Function | Does |
| --- | --- |
| `thurm.action{name, title, description, category, hidden, keywords, args, run}` | Adds an action. `run(ctx, args)` returns its result. The command palette indexes `keywords`, a string or a list of words. `ctx` has `pane`, `origin` and `depth`, and more when the app runs it (below) |
| `thurm.unaction(name or names)` | Removes one or more actions this plugin registered |
| `thurm.run(name, args, pane)` | Runs any action and returns its result |
| `thurm.actions()` | Every action, binding, and modal keymap (`{ actions, bindings, modes }`) |
| `thurm.bind(key, action or fn, args)`, `thurm.unbind(key)` | Binds a chord or multi-key sequence (`"ctrl+a>c"`) |
| `thurm.mode(name_or_spec, spec?)`, `thurm.unmode(name)`, `thurm.enter_mode(name)`, `thurm.exit_mode()` | Defines, removes, enters, or exits a named modal keymap (`sticky`, `exclusive`, `timeout_ms`, `bindings`) |
| `thurm.on(event, fn)`, `thurm.emit(name, payload)` | Subscribes to events, or sends an event of your own |
| `thurm.panes()`, `thurm.info(pane)`, `thurm.focused()` | Returns all panes, one pane, or the focused pane |
| `thurm.open{command, cwd, env, agent, split, float, frame, cells, window, target, percent, background, hold}` | Opens a pane and returns its id. `frame` and `cells` place a floating pane (below) |
| `thurm.split(dir, opts)` | `thurm.open` with `split = dir` |
| `thurm.send(pane, text, {enter})`, `thurm.capture(pane, {lines, scrollback, ansi})` | Types into a pane, or reads its screen |
| `thurm.wait(pane, {match, idle, exit, agent, timeout})` | Waits for the prompt, a regex, quiet output, exit or a free agent. Returns `true`, or `false` and the reason. When waiting for `exit`, the exit code is the third value (`true, nil, code`) |
| `thurm.close(pane, {undoable_for_secs})`, `thurm.close_many(panes, {undoable_for_secs})`, `thurm.undo_close()`, `thurm.focus(pane)` | Closes one or more panes, and can keep them in daemon quarantine for `undoable_for_secs`, up to 600 s. Restores the caller's latest undoable close (`PaneInfo[]`). Focuses a pane |
| `thurm.todo.*` | Reads and changes a pane's checklist (`pane`) or a shared named checklist (`"name"`): `list_all()`, `get(target)`, `set(target, markdown\|spec)`, `clear(target)`, `mutate(target, op)`, `add_group`, `add_item`, `set_status`, `toggle`, `next`, `edit`, `remove`, `set_group_progress`, `rename_group`, `remove_group` |
| `thurm.agent.*` | Controls and inspects coding agents: `prompt(pane?, text, {wait, timeout, timeout_ms})`, `explain(pane?)`, `page(pane?, {before_seq, limit})` (alias `history`), `pending(pane?)`, `answer(pane?, decision, opts?)`, `interrupt(pane?)` |
| `thurm.git.diff(opts)`, `thurm.git.commits(opts)`, `thurm.git.status(pane?)` | Fetches scoped git diffs, recent commits, or cached working-tree status (`info.git`) |
| `thurm.ports(pane)` | Returns the ports the pane's programs listen on (`port`, `address`, `pid`, `command`), and whether Thurm could read all its processes. Without a pane, it returns every pane's ports as `{pane, ports, complete}`. It covers this Mac's panes only. A remote host's pane is known by its `ports_changed` event, where `id` is that host's pane id and `host` names the host |
| `thurm.forward.open(host, port, {browse})`, `thurm.forward.close(id)`, `thurm.forward.list()` | Opens a remote host's port on this Mac through the app, or finds the forward that already has it. Closes a forward, or lists them. A forward has `id`, `host`, `remote_port`, `local_port` and `url`, the link it was last opened for, on its local port. `browse` opens the URL too. A listed forward also has `connections`, the number of connections it carries now, when the app counts them. If the forward closed because its port went away, or moved to another local port, before the app could use it, the call fails and nothing is opened |
| `thurm.ui.toast(text, pane)` | Shows a short message over a pane |
| `thurm.ui.pick{title, placeholder, items, allow_other}` | Lets the user pick an item, a string or a table with `title`, `detail` and optional `search_text`. Returns the item and its index. Returns `(text, nil)` when `allow_other` is true and the user typed their own text. Otherwise returns `nil` |
| `thurm.ui.input{title, placeholder, value}`, `thurm.ui.confirm{title, body, ok, cancel}` | Asks for a line of text, or for yes or no |
| `thurm.ui.open(target, {pane, leaf})` | Opens a URL (`https://...`, `http://...`, `file://...`) or a host file path in the Thurm app that made the call. This includes remote clients, where Thurm forwards `localhost` ports for you. Returns `true` when opened, or `false` if cancelled |
| `thurm.ui.badge(spec)`, `thurm.ui.panel(spec)`, `thurm.ui.widgets(pane?)` | Registers declarative badges for the sidebar and header, and inspector panels. macOS, iOS/iPadOS and the Web client render them (`badge.clear`, `badge.clear_all`, `panel.clear`, `panel.clear_all`). `widgets()` returns the active badges and panels |
| `thurm.browser.*` | Controls native `WKWebView` browser previews, for `http` and `https` only: `open(url, opts?)`, `navigate(id_or_url, url_or_opts?, opts?)`, `reload(id_or_opts?, opts?)`, `close(id_or_opts?, opts?)`, `list()`, `screenshot(id_or_opts?, opts?)`, `console(id_or_opts?, opts?)`, `network(id_or_opts?, opts?)`, `eval(id_or_js, js_or_opts?, opts?)`, `click(id_or_selector, selector_or_opts?, opts?)`, `wait(id_or_opts, opts?)` |
| `thurm.exec(argv, {cwd, env, stdin, timeout})` | Runs a program to its end through your login shell. Returns `ok`, `code`, `stdout`, `stderr` and `timed_out`. A string runs with `sh -c` |
| `thurm.after(s, fn)`, `thurm.every(s, fn)`, `thurm.sleep(s)` | Timers. The first two return a handle with `cancel()`. A plugin may have 4096 timers set at a time |
| `thurm.fail(message)` | Stops with a message for the user, without the file and line an error adds |
| `thurm.call(method, params)`, `thurm.request(request)` | Calls any method of the API below, or sends any daemon request as JSON |
| `thurm.get(key)`, `thurm.set(key, value)` | Reads a setting from the local daemon (`settings.get`), or saves a scalar or array option (`SetSetting`) |
| `thurm.json.encode`, `thurm.json.decode`, `thurm.json.null`, `thurm.log(...)`, `thurm.warn(...)` | JSON and the plugin's log. Decoding keeps nulls as `thurm.json.null`. In the API's results, a null field is `nil` and a null in an array is `thurm.json.null`. `print` also writes to the log |
| `thurm.plugin`, `thurm.dir`, `thurm.settings`, `thurm.args`, `thurm.pane` | The plugin's name, directory and settings, and a script's arguments and pane |

When the app runs an action from a key, the palette or the menu, it runs the
action on the focused pane's daemon. That daemon is on this Mac or on a
connected `[[remote]]` host. `ctx` then includes `pane`, that daemon's pane id,
and `selection`, the text selected in the pane. It also includes `file`, the
file under the mouse pointer as the context menu's **Quick Look** finds it,
relative to the pane's directory unless absolute. If a local-only action runs
while a remote host's pane is focused, it runs on this Mac's daemon. `pane` is
then set to `nil`, because this daemon's pane ids mean nothing there, and
`remote` is set to the host's `[[remote]]` name.

Plugins installed on a remote host run on that host's daemon. When you focus
one of that host's panes, the command palette and **Shell > Commands** list
that host's actions and key bindings first, and keep unrelated local actions
as fallbacks. Any `thurm.ui.*` prompts, toasts, splits and floating panes that
the action triggers go back to the Thurm app that ran it.

A floating pane goes where new floating panes go, unless you place it. `frame
= {x, y, width, height}` places it in fractions of the tab's area, measured
from the top left corner. `cells = {cols = 60, rows = 20, col = 2, row = 1}`
gives it a terminal of that many cells. Its first cell is `col` columns right
of and `row` rows below the first cell of `target`. Either offset may be
negative, and the app keeps the card inside the tab. Either option floats the
pane. An app too old to place it floats it where new floating panes go. Set
`float = true` with them as well, because a Thurm from before `frame` and
`cells` ignores both and opens a tab when `float` is not set.

```lua
-- A card over the middle of the current pane, 60 by 20 cells.
local pane = thurm.focused()
local info = thurm.info(pane)
thurm.open{
  command = { "htop" },
  target = pane,
  float = true,
  cells = {
    cols = 60, rows = 20,
    col = (info.size.cols - 60) // 2, row = (info.size.rows - 20) // 2,
  },
}
```

`require` loads modules from the plugin's own directory. `io.popen`,
`os.execute` and `os.exit` are not available. Use `thurm.exec` instead. `io`
opens regular files only, because a FIFO or device could block every plugin.
There is no stdin to read. Thurm stops code that runs for 5 seconds without
waiting. A plugin may use at most 256 MiB, and a script at most 64 MiB.

## Scripts

`thurm do` runs a Lua file in the daemon to its end. It prints what the script
logs, and then what it returns. The script has the same API, with `thurm.args`,
and with the pane it was started from in `thurm.pane`. That value is `nil` with
`--remote`, because this machine's pane means nothing on the other host. Use
`thurm.focused()` or `thurm.panes()` there, as in this example:

```lua
-- review.lua: open the diff of every changed tracked file, staged or not, in a split
-- (new files git doesn't track yet are not in `git diff`).
local cwd = thurm.info(thurm.pane or thurm.focused()).cwd
local top = thurm.exec({ "git", "rev-parse", "--show-toplevel" }, { cwd = cwd })
if not top.ok then error("not in a git repository: " .. top.stderr) end
local root = top.stdout:gsub("%s+$", "")
-- -z: names as they are, NUL after each (a name may hold a newline).
local r = thurm.exec({ "git", "diff", "HEAD", "--name-only", "-z" }, { cwd = root })
if not r.ok then error(r.stderr) end
for file in r.stdout:gmatch("[^\0]+") do
  thurm.split("down", { command = { "git", "diff", "HEAD", "--", file }, cwd = root, hold = true })
end
return "opened diffs"
```

```sh
thurm do review.lua
echo 'return #thurm.panes()' | thurm do -
thurm --remote build do deploy.lua staging
```

Stopping `thurm do` with Ctrl-C stops the script. At most 8 scripts run at
once. With `--remote --with-modules`, Thurm also sends the `.lua` files beside
the script, a few levels deep, so `require` finds them on the other host.
Without it, Thurm sends only the script. A host that the app reaches over the
tailnet, not ssh, refuses scripts and actions. Only that machine's own clients
may run code there.

## Plugins

A plugin is one of these in `~/.config/thurm/plugins/`:

- a directory with a `plugin.toml`;
- a directory with an `init.lua` and no manifest;
- a single `NAME.lua`;
- a single executable file, run as a program.

Its name is the directory's or the file's name, without the extension.

```toml
# plugins/git-tools/plugin.toml
version = "1.0.0"
description = "Git actions"
main = "init.lua"          # a Lua plugin, or:
# exec = ["plugin.py"]     # a program; a first word naming a file here is relative to the plugin
```

```sh
thurm plugin new git-tools            # a Lua plugin to start from
thurm plugin new watcher --program    # a program plugin (a Python example)
thurm plugin install https://github.com/someone/thurm-git-tools
thurm plugin list
thurm plugin reload git-tools         # after editing it
thurm plugin logs git-tools
thurm plugin disable git-tools
thurm plugin update
thurm plugin remove git-tools
```

For a complete plugin to start from, see
[`examples/plugins/quicklook`](https://github.com/nklmilojevic/thurm/tree/main/examples/plugins/quicklook)
in Thurm's repository. It adds an action and a key (⌘Y) that preview a file
with macOS Quick Look in a floating pane. A small script that ships with the
plugin draws the preview with the kitty graphics protocol.
[`examples/plugins/dev-server`](https://github.com/nklmilojevic/thurm/tree/main/examples/plugins/dev-server)
subscribes to `ports_changed` and opens a dev server in the browser when the
server starts listening. For a remote host, it first forwards the port to this
Mac.
[`examples/plugins/leaf`](https://github.com/nklmilojevic/thurm/tree/main/examples/plugins/leaf)
ships with Thurm. It turns on when
[Leaf](https://github.com/DeepanshuMishraa/leaf) is installed on the host, on
this Mac or on a connected remote host. It detects the Leaf reader through
OSC 7501 at run time, and uses `thurm.unaction` and `allow_other` document
picking. When Leaf is active on a pane's host, the plugin is also the default
viewer for HTTP(S) links you click and for file previews. It sends GitHub PR
and issue URLs to `leaf.pr`, and remote `localhost` links still get a port
forward. File previews cover `.md`, `.pdf`, `.excalidraw`, `.diff`/`.patch`,
and other regular files. Quick Look and the default system browser stay
available in the context menu. Configure the plugin under
`[plugins.settings.leaf]`, disable it with `thurm plugin disable leaf`, or
override it with your own copy in `~/.config/thurm/plugins/leaf`.
[`examples/plugins/workspace-pulse`](https://github.com/nklmilojevic/thurm/tree/main/examples/plugins/workspace-pulse)
uses `thurm.git.status`, `thurm.todo`, `thurm.agent.explain`, and
`thurm.undo_close` with declarative `thurm.ui.badge` and `thurm.ui.panel`
widgets. It shows the branch, checklist progress and agent status in the
sidebar and inspector.

`install` clones the repository into the plugins directory. The plugin's name
drops a `thurm-` prefix, and `--name` sets another name. `disable` and `enable`
change `plugins.disabled` in `config.toml`:

```toml
[plugins]
enabled = true            # false runs no plugin, init.lua included
disabled = ["watcher"]

[plugins.settings]
git-tools = { remote = "origin", fetch_every = 300 }
```

A Lua plugin reads its settings from `thurm.settings`. A program plugin gets
them as JSON in `THURM_PLUGIN_SETTINGS`. Reloading the configuration starts new
plugins and plugins that failed to start. It stops removed and disabled
plugins, and restarts Lua plugins and plugins whose settings changed. If the
new code of a Lua plugin, or of `init.lua`, does not compile, the old code
keeps running. If the new code fails while it starts, Thurm runs the last code
that worked again. Thurm shows the error in both cases.

## Declarative badges and inspector panels

Plugins can publish declarative UI elements with size limits. macOS,
iOS/iPadOS and the Web client render them natively. The elements disappear
when the plugin stops, reloads or disconnects. For example:

```lua
thurm.ui.badge({
  id = "git-dirty",
  pane = pane,
  text = "main (+2)",
  icon = "point.topleft.down.curvedto.point.bottomright.up",
  tone = "accent", -- "neutral" | "accent" | "success" | "warning" | "danger"
  target = "both", -- "both" | "sidebar" | "header"
})

thurm.ui.panel({
  id = "pulse",
  pane = pane,
  title = "Workspace Pulse",
  icon = "waveform.path.ecg",
  nodes = {
    { kind = "progress", value = 0.75, max = 1.0, label = "Todos", style = "ring", tone = "success" },
    { kind = "key_value", key = "Branch", value = "main", monospace = true },
    { kind = "markdown", text = "### Notes\n- Check **CI**" },
    {
      kind = "button",
      id = "add-todo",
      label = "Add Follow-up",
      style = "primary",
      on_click = function(ev)
        thurm.todo.add_item(ev.pane, "Follow up")
      end,
    },
  },
})
```

The supported `WidgetNode` kinds are `section`, `row`, `text`, `markdown`,
`key_value`, `progress` (`ring` or `bar`), `list`, and `button`. A button runs
either a named `action` with optional `args`, or a Lua `on_click(ev)` closure
that Thurm calls asynchronously on click. Display strings are checked for
control and bidi characters. Widget trees have limits (`depth <= 6`, `<= 128`
nodes, `<= 64` list items), and each pane shows at most 4 badges.

## Program plugins

A program plugin can be written in any language. Thurm starts it in its
directory, through your login shell, with `THURM_SOCKET`, `THURM_PLUGIN`,
`THURM_PLUGIN_DIR` and `THURM_PLUGIN_SETTINGS` set. Thurm talks to it in
JSON-RPC 2.0 on its standard input and output, one message per line. Standard
error goes to the plugin's log.

- The plugin sends requests for the methods below. Each request gets an answer
  with its `id`.
- Events it subscribed to, and other notices, come as notifications:
  `{"jsonrpc":"2.0","method":"event","params":{"event":"bell","id":3}}`.
- To run one of the plugin's actions, Thurm sends a request. The plugin answers
  with the action's result or an error:
  `{"jsonrpc":"2.0","id":7,"method":"action.invoke","params":{"name":"x.y","args":null,"ctx":{"pane":3}}}`.
- The plugin should exit when its standard input closes. Thurm also sends
  SIGTERM, and SIGKILL 2 seconds later.

```text
→ {"jsonrpc":"2.0","id":1,"method":"actions.register","params":{"actions":[{"name":"watcher.scan","title":"Scan"}]}}
← {"jsonrpc":"2.0","id":1,"result":null}
→ {"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"names":["pane_created"]}}
← {"jsonrpc":"2.0","id":2,"result":null}
← {"jsonrpc":"2.0","id":7,"method":"action.invoke","params":{"name":"watcher.scan","args":null,"ctx":{"pane":3,"origin":"Thurm.app","depth":1}}}
→ {"jsonrpc":"2.0","id":7,"result":"scanned 12 files"}
```

Thurm restarts a program plugin that exits. If it ran for a minute, Thurm
restarts it at once. Otherwise Thurm waits first, and the wait doubles with
each quick exit, up to a minute. `thurm plugin
list` shows it as `failed`, with the reason.

## The extension API

Lua plugins (`thurm.call`), program plugins and other clients of the daemon's
socket (the `Ext` request) all use these methods. Parameters and results are
JSON.

| Method | Parameters | Result |
| --- | --- | --- |
| `request` | `{request}`, any daemon request as `thurm --json` would send it, except `Hello`, `Ext`, and the clipboard requests `ClipboardGet`, `ClipboardSet`, `ClipboardClear` and `ClipboardAnswer`. Send those as requests of their own | Its response |
| `actions.list` | | `{actions, bindings, modes}` |
| `actions.register` | `{actions: [{name, title, description, category, hidden, keywords, args}]}` | |
| `actions.unregister` | `{names}` | |
| `actions.run` | `{name, args, pane, no_pane, remote, selection, file}`; without `pane`, the focused pane is used unless `no_pane` is set. The other fields reach the action's `ctx` | The action's result |
| `keys.bind`, `keys.unbind` | `{key, action, args}`, `{key}` (supports multi-key sequences like `"ctrl+a>c"`) | |
| `modes.define`, `modes.remove`, `modes.enter`, `modes.exit` | `{name, title?, sticky?, exclusive?, timeout_ms?, bindings}`, `{name}`, `{name}`, `{}` | |
| `events.subscribe`, `events.unsubscribe` | `{names}` (`"*"` for all) | |
| `events.emit` | `{name, payload}`; the name has a dot | |
| `panes.open` | As `thurm.open` | `{pane, shown}` |
| `ui.toast` | `{text, pane}` | |
| `ui.pick` | `{title, placeholder, items: [{id, title, detail, search_text}], allow_other}` | `{index, id}`, `{text}` (with `allow_other`), or null |
| `ui.input`, `ui.confirm` | `{title, placeholder, value}`, `{title, body, ok, cancel}` | The text or null; true or false |
| `ui.open` | `{target, pane?, leaf?}` | `{opened: true\|false}` |
| `ui.badge.set`, `ui.badge.clear` | `{id, pane?, text, icon?, tone?, tooltip?, target?, order?}`, `{id?, pane?, all?}` | `{seq}`, `{removed}` |
| `ui.panel.set`, `ui.panel.clear` | `{id, pane?, title, icon?, order?, nodes}`, `{id?, pane?, all?}` | `{seq}`, `{removed}` |
| `ui.widgets.list` | `{pane?}` | `{badges, panels, seq}` |
| `ui.panel.action` | `{plugin, panel_id, button_id, pane?}` | `{ok: true, result\|dispatched}` |
| `exec` | `{argv, cwd, env, stdin, timeout_ms}` | `{ok, code, signal, stdout, stderr, timed_out}` |
| `log` | `{level, message}` | |
| `plugins.list` | | `[{name, kind, state, version, path, error, actions}]` |
| `plugins.reload`, `plugins.enable`, `plugins.disable`, `plugins.logs` | `{name}` (`lines` for logs) | |
| `script.run` | `{source, name, args, dir, pane}` | What the script returned |
| `ports.list` | `{pane}` (every pane without) | `[{pane, ports, complete}]` |
| `forwards.list` | | `[{id, host, remote_port, local_port, url, connections}]` (`connections` when the app counts them) |
| `forwards.open` | `{host, port, browse}` | The forward, with `new` when this call opened it |
| `forwards.close` | `{id}` | The forward |
| `forwards.report`, `ports.report` | Sent by the app only, with its forwards and a remote host's ports | |
| `browser.open`, `browser.navigate`, `browser.reload`, `browser.close`, `browser.list` | `{url, id?, pane?, split?, float?, frame?, minimized?, tab?, background?, reuse?, hide_address_bar?, host?}`, `{id?, pane?, url}`, `{id?, pane?, hard?}`, `{id?, pane?}`, `{}` | `BrowserInfo` (or list) |
| `browser.screenshot`, `browser.console`, `browser.network`, `browser.eval`, `browser.click`, `browser.wait` | `{id?, pane?, selector?, full_page?}`, `{id?, pane?, level?, limit?, clear?}`, `{id?, pane?, status?, failed?, limit?, clear?}`, `{id?, pane?, script}`, `{id?, pane?, selector, timeout_ms?}`, `{id?, pane?, selector?, visible?, text?, load?, url?, timeout_ms?}` | PNG base64, console/network entries, eval value, click/wait result |

For `browser.open`, `hide_address_bar: true` hides the browser toolbar, `false`
shows it, and omitting the option keeps the current visibility when reusing an
existing preview surface.

The `forwards` methods need the Thurm app open, because forwards live in the
app. Without the app, or with an app older than these methods, they fail with
an error that says so. Each app numbers its own forwards. With two apps open,
such as a development build beside the installed one, plugins see only the
forwards of the app that connected first, and open and close forwards through
it. When that app quits, plugins hear its forwards close and the other app's
forwards open.
If the caller of a `forwards.open` or `forwards.close` stopped waiting, because
the plugin stopped or the call timed out, the app skips the call when it learns
this before the call starts. A close starts as soon as the app receives it. If
the app learns this after an open has started, it opens no browser, and it
closes the forward it opened for that call. It keeps the forward if someone
else got it in the meantime, such as a plugin that waited or you opening its
link.

A plugin's actions, keys, subscriptions, and declarative badges and panels go
away when it stops. Over the tailnet, plain callers may only read
`actions.list`, `plugins.list`, and `ui.widgets.list`. A trusted remote Thurm
desktop app (`CAP_REMOTE_EXT_UI`) may also run installed actions
(`actions.run`), except the remote host's local desktop GUI actions. It may
also answer `ui.reply` and press panel buttons (`ui.panel.action`). Authorized
mobile and web UI clients (`CAP_MOBILE_EXT_UI` / `CAP_WIDGET_ACTIONS`) can
press panel buttons, but cannot change the host's desktop layout. Only this
machine's own clients and plugins may make plugin and widget changes (`exec`,
`script.run`, `actions.register`, `plugins.*`, `events.subscribe`,
`panes.open`, `ui.badge.*`, `ui.panel.set/clear`). The app never offers its
Secure Keyboard Entry switch as an action.
