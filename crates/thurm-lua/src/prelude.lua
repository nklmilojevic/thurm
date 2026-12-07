-- The `thurm` table, built on the runtime's primitives (P). Every call that can wait yields
-- the coroutine the runtime runs the code in, so the daemon keeps going meanwhile.
local P = ...

local thurm = {
  plugin = P.plugin,
  dir = P.dir,
  settings = P.settings or {},
  args = P.args or {},
  pane = P.pane,
}

local function call(method, params)
  if P.blocks(method) then
    local ticket, why = P.start(method, params)
    if not ticket then
      error(why, 0)
    end
    local ok, result = coroutine.yield(ticket)
    if not ok then
      error(result, 0)
    end
    return result
  end
  local ok, result = P.call(method, params)
  if not ok then
    error(result, 0)
  end
  return result
end

thurm.call = call

local function with_invocation(tbl)
  local inv = P.invocation()
  if inv == nil then
    return tbl
  end
  local out = {}
  if type(tbl) == "table" then
    for k, v in pairs(tbl) do
      out[k] = v
    end
  end
  out.invocation = inv
  return out
end

function thurm.request(request)
  return call("request", with_invocation({ request = request }))
end

local function request(request)
  return thurm.request(request)
end

local function check(cond, usage)
  if not cond then
    error(usage, 3)
  end
end

-- Settings ------------------------------------------------------------------------------------

local function toml_escape_char(c)
  if c == "\\" then return "\\\\"
  elseif c == "\"" then return "\\\""
  elseif c == "\n" then return "\\n"
  elseif c == "\r" then return "\\r"
  elseif c == "\t" then return "\\t"
  else return string.format("\\u%04x", string.byte(c))
  end
end

local function toml_literal(value, depth)
  depth = depth or 0
  check(depth <= 4, "setting value nested too deeply")
  local t = type(value)
  if t == "boolean" then
    return value and "true" or "false"
  elseif t == "number" then
    check(value == value and value ~= math.huge and value ~= -math.huge,
      "usage: setting number must be finite")
    return tostring(value)
  elseif t == "string" then
    return "\"" .. value:gsub("[%z\1-\31\127\"\\]", toml_escape_char) .. "\""
  elseif t == "table" then
    local parts = {}
    local n = #value
    for k, _ in pairs(value) do
      check(math.type(k) == "integer" and k >= 1 and k <= n,
        "usage: thurm.set table value must be an array")
    end
    for i = 1, n do
      parts[i] = toml_literal(value[i], depth + 1)
    end
    return "[" .. table.concat(parts, ", ") .. "]"
  end
  check(false, "usage: thurm.set(\"key\", boolean|number|string|array)")
end

function thurm.get(key)
  check(type(key) == "string" and key ~= "", "usage: thurm.get(\"window.tab_style\")")
  return call("settings.get", { key = key }).value
end

function thurm.set(key, value)
  check(type(key) == "string" and key ~= "" and value ~= nil,
    "usage: thurm.set(\"window.focus_follows_mouse\", true)")
  local lit = toml_literal(value)
  return request({ SetSetting = { key = key, value = lit } }).Text
end

-- Actions -------------------------------------------------------------------------------------

local function normalize_keywords(kw)
  if type(kw) == "string" then
    local out = {}
    for word in kw:gmatch("%S+") do
      out[#out + 1] = word
    end
    return #out > 0 and out or nil
  elseif type(kw) == "table" then
    local out = {}
    for _, word in ipairs(kw) do
      if type(word) == "string" and word ~= "" then
        out[#out + 1] = word
      end
    end
    return #out > 0 and out or nil
  end
  return nil
end

function thurm.action(spec)
  check(type(spec) == "table" and type(spec.name) == "string" and type(spec.run) == "function",
    "usage: thurm.action{ name = \"x.y\", run = function(ctx, args) ... end }")
  call("actions.register", {
    actions = { {
      name = spec.name,
      title = spec.title,
      description = spec.description,
      category = spec.category,
      hidden = spec.hidden,
      keywords = normalize_keywords(spec.keywords),
      args = spec.args,
    } },
  })
  -- Only once the daemon took it: a refused name keeps whatever ran before.
  P.set_action(spec.name, spec.run)
end

function thurm.unaction(names)
  local list
  if type(names) == "string" then
    list = { names }
  elseif type(names) == "table" then
    list = {}
    for i, n in ipairs(names) do
      check(type(n) == "string", "usage: thurm.unaction(\"x.y\" or { \"x.y\", \"x.z\" })")
      list[i] = n
    end
  else
    check(false, "usage: thurm.unaction(\"x.y\" or { \"x.y\", \"x.z\" })")
  end
  if #list == 0 then
    return
  end
  call("actions.unregister", { names = list })
  for _, n in ipairs(list) do
    P.remove_action(n)
  end
end

function thurm.run(name, args, pane)
  return call("actions.run", {
    name = name, args = args, pane = pane, depth = P.depth(), invocation = P.invocation(),
  })
end

function thurm.actions()
  return call("actions.list")
end

local mode_actions = {}

local function unregister_actions(names)
  if not names or #names == 0 then
    return
  end
  pcall(call, "actions.unregister", { names = names })
  for _, act in ipairs(names) do
    P.remove_action(act)
  end
end

function thurm.bind(key, target, args)
  check(type(key) == "string" and (type(target) == "string" or type(target) == "function"),
    "usage: thurm.bind(\"cmd+shift+g\", \"action.name\" or function(ctx) ... end)")
  local name = target
  local registered_fn = false
  if type(target) == "function" then
    name = P.plugin .. ".key." .. P.next_id()
    call("actions.register", { actions = { { name = name, title = key, hidden = true } } })
    P.set_action(name, target)
    registered_fn = true
  end
  local ok, err = pcall(call, "keys.bind", { key = key, action = name, args = args })
  if not ok then
    if registered_fn then
      unregister_actions({ name })
    end
    error(err, 2)
  end
end

function thurm.unbind(key)
  call("keys.unbind", { key = key })
end

function thurm.mode(name_or_spec, spec)
  local name
  if type(name_or_spec) == "table" and spec == nil then
    spec = name_or_spec
    name = spec.name
  else
    name = name_or_spec
  end
  check(type(name) == "string" and type(spec) == "table",
    "usage: thurm.mode(\"resize\", { h = \"resize_left\", ... })")
  check(spec.title == nil or type(spec.title) == "string",
    "usage: mode title must be a string")

  local mode_option_keys = {
    name = true, title = true, sticky = true, exclusive = true, timeout_ms = true, bindings = true,
  }
  local raw_bindings = type(spec.bindings) == "table" and spec.bindings or spec
  local keys = {}
  for k in pairs(raw_bindings) do
    if type(spec.bindings) == "table" or not mode_option_keys[k] then
      check(type(k) == "string", "usage: mode binding keys must be strings")
      keys[#keys + 1] = k
    end
  end
  table.sort(keys)

  -- Validate every binding before registering any anonymous function actions.
  local parsed = {}
  local pending_actions = {}
  local pending_fns = {}
  for _, k in ipairs(keys) do
    local v = raw_bindings[k]
    if type(v) == "string" then
      parsed[#parsed + 1] = { key = k, action = v }
    elseif type(v) == "function" then
      local act = P.plugin .. ".key." .. P.next_id()
      pending_actions[#pending_actions + 1] = { name = act, title = k, hidden = true }
      pending_fns[#pending_fns + 1] = { name = act, fn = v }
      parsed[#parsed + 1] = { key = k, action = act }
    elseif type(v) == "table" then
      local target = v.action or v[1]
      local title = v.title
      check(title == nil or type(title) == "string", "usage: mode binding title must be a string")
      local fn = type(v.run) == "function" and v.run or (type(target) == "function" and target or nil)
      if fn then
        local act = P.plugin .. ".key." .. P.next_id()
        pending_actions[#pending_actions + 1] = { name = act, title = title or k, hidden = true }
        pending_fns[#pending_fns + 1] = { name = act, fn = fn }
        target = act
      end
      check(type(target) == "string",
        "usage: mode binding value must be an action name, function, or { action/run, title?, args? }")
      parsed[#parsed + 1] = { key = k, action = target, args = v.args, title = title }
    else
      check(false, "usage: mode binding value must be an action name, function, or table")
    end
  end

  local registered_names = {}
  if #pending_actions > 0 then
    call("actions.register", { actions = pending_actions })
    for _, item in ipairs(pending_fns) do
      P.set_action(item.name, item.fn)
      registered_names[#registered_names + 1] = item.name
    end
  end

  local ok, err = pcall(call, "modes.define", {
    name = name,
    title = spec.title,
    sticky = spec.sticky ~= false,
    exclusive = spec.exclusive ~= false,
    timeout_ms = spec.timeout_ms,
    bindings = parsed,
  })
  if not ok then
    unregister_actions(registered_names)
    error(err, 2)
  end

  local prev = mode_actions[name]
  mode_actions[name] = #registered_names > 0 and registered_names or nil
  if prev then
    unregister_actions(prev)
  end
end

function thurm.unmode(name)
  check(type(name) == "string", "usage: thurm.unmode(\"resize\")")
  call("modes.remove", { name = name })
  local prev = mode_actions[name]
  mode_actions[name] = nil
  unregister_actions(prev)
end

function thurm.enter_mode(name)
  check(type(name) == "string", "usage: thurm.enter_mode(\"resize\")")
  call("modes.enter", { name = name })
end

function thurm.exit_mode()
  call("modes.exit", {})
end

-- Events --------------------------------------------------------------------------------------

function thurm.on(event, fn)
  check(type(event) == "string" and type(fn) == "function",
    "usage: thurm.on(\"agent_finished\", function(ev) ... end)")
  -- Subscribed with the first handler: one the daemon refuses is not kept.
  if P.handlers(event) == 0 then
    call("events.subscribe", { names = { event } })
  end
  P.on(event, fn)
end

function thurm.emit(name, payload)
  call("events.emit", { name = name, payload = payload })
end

-- Panes ---------------------------------------------------------------------------------------

function thurm.panes()
  return request("ListPanes").Panes
end

function thurm.info(pane)
  return request({ PaneInfo = { pane = pane } }).PaneInfo
end

function thurm.focused()
  local history = request("FocusHistory").FocusHistory or {}
  for _, r in ipairs(history) do
    if r.focused then
      return r.pane
    end
  end
  return history[1] and history[1].pane
end

function thurm.open(opts)
  return call("panes.open", with_invocation(opts or {})).pane
end

function thurm.split(dir, opts)
  opts = opts or {}
  opts.split = dir or "right"
  return thurm.open(opts)
end

function thurm.send(pane, text, opts)
  opts = opts or {}
  local bytes = { string.byte(text, 1, -1) }
  if #bytes > 0 then
    request({ Input = { pane = pane, data = bytes } })
  end
  if opts.enter ~= false then
    -- Agent TUIs take a burst of input as a paste, and an Enter inside it as a newline.
    if #bytes > 0 then
      thurm.sleep(0.15)
    end
    request({ Input = { pane = pane, data = { 13 } } })
  end
end

function thurm.capture(pane, opts)
  opts = opts or {}
  return request({ Capture = { pane = pane, opts = {
    lines = opts.lines,
    scrollback = opts.scrollback == true,
    ansi = opts.ansi == true,
  } } }).Text
end

function thurm.close(pane)
  request({ ClosePane = { pane = pane } })
end

function thurm.focus(pane)
  request({ Ui = { Focus = { pane = pane } } })
end

local function resolve_pane(pane, usage)
  if pane == nil then
    pane = thurm.pane or thurm.focused()
  end
  check(type(pane) == "number" and math.type(pane) == "integer" and pane >= 0, usage)
  return pane
end

local function is_unicode_whitespace(cp)
  return cp == 0x20
    or (cp >= 0x09 and cp <= 0x0D)
    or cp == 0x85
    or cp == 0xA0
    or cp == 0x1680
    or (cp >= 0x2000 and cp <= 0x200A)
    or cp == 0x2028
    or cp == 0x2029
    or cp == 0x202F
    or cp == 0x205F
    or cp == 0x3000
end

local function sanitize_denial_reason(raw)
  check(type(raw) == "string", "usage: thurm.answer reason must be a string")
  local normalized = raw:gsub("\r\n", " "):gsub("[\r\n]", " ")
  check(utf8.len(normalized) ~= nil, "invalid denial reason")
  local first_pos = nil
  local last_end = 0
  for pos, cp in utf8.codes(normalized) do
    check(not ((cp >= 0x00 and cp <= 0x1F) or cp == 0x7F or (cp >= 0x80 and cp <= 0x9F)),
      "invalid denial reason")
    if not is_unicode_whitespace(cp) then
      if first_pos == nil then
        first_pos = pos
      end
      last_end = (utf8.offset(normalized, 2, pos) or (#normalized + 1)) - 1
    end
  end
  local trimmed = first_pos and normalized:sub(first_pos, last_end) or ""
  check(trimmed ~= "", "invalid denial reason")
  check(#trimmed <= 4096, "denial reason is too long")
  return trimmed
end

function thurm.pending(pane)
  pane = resolve_pane(pane, "usage: thurm.pending(pane?)")
  local resp = request({ GetPendingPrompt = { pane = pane } })
  if type(resp) ~= "table" then
    return nil
  end
  local p = resp.PendingPrompt
  if p == nil or p == thurm.json.null then
    return nil
  end
  return p
end

function thurm.answer(opts)
  check(type(opts) == "table",
    "usage: thurm.answer({ pane?, prompt?, action = \"allow_once\"|\"allow_for_session\"|\"deny\"|\"deny_with_reason\", reason? })")
  local pane = resolve_pane(opts.pane, "usage: thurm.answer pane must be a non-negative integer")
  local action = opts.action
  local wire_action
  if action == "allow_once" then
    wire_action = "AllowOnce"
  elseif action == "allow_for_session" then
    wire_action = "AllowForSession"
  elseif action == "deny" then
    wire_action = "Deny"
  elseif action == "deny_with_reason" then
    wire_action = { DenyWithReason = { reason = sanitize_denial_reason(opts.reason) } }
  else
    check(false,
      "usage: thurm.answer action must be allow_once, allow_for_session, deny, or deny_with_reason")
  end
  local prompt = opts.prompt
  if prompt == nil then
    local pending = thurm.pending(pane)
    if pending == nil then
      error("no pending permission prompt in pane " .. tostring(pane), 2)
    end
    prompt = pending.prompt
  end
  check(type(prompt) == "number" and math.type(prompt) == "integer" and prompt >= 0,
    "usage: thurm.answer prompt must be a non-negative integer")
  request({ AnswerPermissionWith = { pane = pane, prompt = prompt, action = wire_action } })
  return true
end

function thurm.interrupt(pane)
  pane = resolve_pane(pane, "usage: thurm.interrupt(pane?)")
  request({ InterruptAgent = { pane = pane } })
  return true
end

-- Git diff & commits --------------------------------------------------------------------------

thurm.git = {}

local function is_control_cp(cp)
  return (cp >= 0x00 and cp <= 0x1F) or cp == 0x7F or (cp >= 0x80 and cp <= 0x9F)
end

local function validate_commit_ref(rev)
  if rev == nil then
    return nil
  end
  check(type(rev) == "string" and utf8.len(rev) ~= nil, "Invalid commit reference.")
  local first_pos = nil
  local last_end = 0
  for pos, cp in utf8.codes(rev) do
    if not is_unicode_whitespace(cp) then
      if first_pos == nil then
        first_pos = pos
      end
      last_end = (utf8.offset(rev, 2, pos) or (#rev + 1)) - 1
    end
  end
  if first_pos == nil then
    return nil
  end
  local trimmed = rev:sub(first_pos, last_end)
  check(
    #trimmed <= 256
      and trimmed:sub(1, 1) ~= "-"
      and not trimmed:find("..", 1, true),
    "Invalid commit reference."
  )
  for _, cp in utf8.codes(trimmed) do
    check(not is_control_cp(cp) and not is_unicode_whitespace(cp), "Invalid commit reference.")
  end
  return trimmed
end

function thurm.git.diff(opts)
  local usage = "usage: thurm.git.diff({ pane = id, scope = 'working'|'staged'|'unstaged'|'commit', rev = '...' })"
  local pane
  local scope = "working"
  local rev = nil
  if opts == nil then
    pane = resolve_pane(nil, usage)
  elseif type(opts) == "number" then
    check(math.type(opts) == "integer" and opts >= 0, usage)
    pane = opts
  elseif type(opts) == "table" then
    pane = resolve_pane(opts.pane, usage)
    if opts.rev ~= nil then
      check(type(opts.rev) == "string", usage)
      rev = validate_commit_ref(opts.rev)
      if opts.scope == nil then
        scope = "commit"
      else
        check(opts.scope == "commit", usage)
        scope = "commit"
      end
    elseif opts.scope ~= nil then
      scope = opts.scope
    end
  else
    check(false, usage)
  end

  local wire_scope
  if scope == "working" or scope == "staged" or scope == "unstaged" then
    wire_scope = scope
  elseif scope == "commit" then
    wire_scope = { commit = { rev = rev } }
  else
    check(false, usage)
  end

  return request({ GitDiffScoped = { pane = pane, scope = wire_scope } }).GitDiff
end

function thurm.git.commits(opts)
  local usage = "usage: thurm.git.commits({ pane = id, limit = 1..50 })"
  local pane
  local limit = nil
  if opts == nil then
    pane = resolve_pane(nil, usage)
  elseif type(opts) == "number" then
    check(math.type(opts) == "integer" and opts >= 0, usage)
    pane = opts
  elseif type(opts) == "table" then
    pane = resolve_pane(opts.pane, usage)
    limit = opts.limit
    check(
      limit == nil or (type(limit) == "number" and math.type(limit) == "integer" and limit >= 1 and limit <= 50),
      usage
    )
  else
    check(false, usage)
  end

  return request({ GitCommits = { pane = pane, limit = limit } }).GitCommits
end

function thurm.wait(pane, opts)
  opts = opts or {}
  local until_
  if opts.match then
    until_ = { Match = { regex = opts.match } }
  elseif opts.idle then
    until_ = { Idle = { quiet_ms = math.floor(opts.idle * 1000) } }
  elseif opts.exit then
    until_ = "Exit"
  elseif opts.agent then
    until_ = "AgentFree"
  else
    until_ = "Prompt"
  end
  local r = request({ Wait = {
    pane = pane,
    ["until"] = until_,
    timeout_ms = opts.timeout and math.floor(opts.timeout * 1000) or nil,
  } }).Wait
  if r == "Satisfied" then
    return true
  elseif r == "Timeout" then
    return false, "timeout"
  end
  local code = r.Exited and r.Exited.code
  -- Waiting for the exit, the exit is what was waited for.
  if opts.exit then
    return true, nil, code
  end
  return false, "exited", code
end

-- Ports and forwards --------------------------------------------------------------------------

function thurm.ports(pane)
  check(pane == nil or (math.type(pane) == "integer" and pane >= 0),
    "usage: thurm.ports(pane) with a pane id, or thurm.ports() for every pane")
  local list = call("ports.list", { pane = pane })
  if pane == nil then
    return list
  end
  local entry = list[1]
  if entry == nil then
    -- Not looked at: nothing is known.
    return {}, false
  end
  return entry.ports, entry.complete
end

thurm.forward = {}

function thurm.forward.open(host, port, opts)
  check(type(host) == "string" and math.type(port) == "integer"
      and (opts == nil or type(opts) == "table"),
    "usage: thurm.forward.open(\"host\", 5173, { browse = true })")
  opts = opts or {}
  return call("forwards.open", { host = host, port = port, browse = opts.browse == true })
end

function thurm.forward.close(id)
  check(math.type(id) == "integer", "usage: thurm.forward.close(forward.id)")
  return call("forwards.close", { id = id })
end

function thurm.forward.list()
  return call("forwards.list")
end

-- The user ------------------------------------------------------------------------------------

thurm.ui = {}

function thurm.ui.toast(text, pane)
  call("ui.toast", with_invocation({ text = tostring(text), pane = pane }))
end

function thurm.ui.pick(opts)
  local allow_other = type(opts) == "table" and opts.allow_other == true
  check(type(opts) == "table" and (type(opts.items) == "table" or (opts.items == nil and allow_other)),
    "usage: thurm.ui.pick{ title = \"...\", items = { \"a\", { title = \"b\", detail = \"...\" } } }")
  local raw = opts.items or {}
  local items = {}
  for i, item in ipairs(raw) do
    if type(item) == "table" then
      items[i] = {
        id = i,
        title = tostring(item.title or item[1] or i),
        detail = item.detail or "",
        search_text = item.search_text ~= nil and tostring(item.search_text) or nil,
      }
    else
      items[i] = { id = i, title = tostring(item) }
    end
  end
  if #items == 0 and not allow_other then
    return nil
  end
  local r = call("ui.pick", with_invocation({
    title = opts.title,
    placeholder = opts.placeholder,
    items = #items > 0 and items or nil,
    allow_other = allow_other or nil,
  }))
  if r == nil then
    return nil
  end
  if r.index ~= nil then
    return raw[r.index + 1], r.index + 1
  end
  if r.text ~= nil then
    return r.text, nil
  end
  return nil
end

function thurm.ui.input(opts)
  if type(opts) == "string" then
    opts = { title = opts }
  end
  return call("ui.input", with_invocation(opts or {}))
end

function thurm.ui.confirm(opts)
  if type(opts) == "string" then
    opts = { title = opts }
  end
  return call("ui.confirm", with_invocation(opts or {})) == true
end

function thurm.ui.open(target, opts)
  check(type(target) == "string" and target ~= ""
      and (opts == nil or type(opts) == "table"),
    "usage: thurm.ui.open(\"https://...\", { pane = ctx.pane, leaf = false })")
  opts = opts or {}
  check(opts.pane == nil or (math.type(opts.pane) == "integer" and opts.pane >= 0),
    "usage: thurm.ui.open(\"https://...\", { pane = ctx.pane, leaf = false })")
  local r = call("ui.open", with_invocation({
    target = target,
    pane = opts.pane,
    leaf = opts.leaf == true or nil,
  }))
  if type(r) == "table" then
    return r.opened == true
  end
  return r == true
end

-- Browser -------------------------------------------------------------------------------------

thurm.browser = {}

local function check_browser_id_opt(id, usage)
  check(id == nil or (type(id) == "string" and id ~= ""), usage)
end

local function check_browser_pane_opt(pane, usage)
  check(pane == nil or (type(pane) == "number" and math.type(pane) == "integer" and pane >= 0), usage)
end

local function parse_browser_id_and_opts(id_or_opts, maybe_opts, usage)
  if id_or_opts == nil then
    check(maybe_opts == nil or type(maybe_opts) == "table", usage)
    local opts = maybe_opts or {}
    check_browser_id_opt(opts.id, usage)
    check_browser_pane_opt(opts.pane, usage)
    return opts.id, opts
  elseif type(id_or_opts) == "string" then
    check(id_or_opts ~= "", usage)
    check(maybe_opts == nil or type(maybe_opts) == "table", usage)
    local opts = maybe_opts or {}
    check_browser_id_opt(opts.id, usage)
    check_browser_pane_opt(opts.pane, usage)
    return id_or_opts, opts
  elseif type(id_or_opts) == "table" and maybe_opts == nil then
    check_browser_id_opt(id_or_opts.id, usage)
    check_browser_pane_opt(id_or_opts.pane, usage)
    return id_or_opts.id, id_or_opts
  else
    check(false, usage)
  end
end

local function parse_browser_id_arg_opts(id_or_arg, arg_or_opts, maybe_opts, usage)
  if type(arg_or_opts) == "string" then
    check(type(id_or_arg) == "string" and id_or_arg ~= "", usage)
    check(arg_or_opts ~= "", usage)
    check(maybe_opts == nil or type(maybe_opts) == "table", usage)
    local opts = maybe_opts or {}
    check_browser_pane_opt(opts.pane, usage)
    return id_or_arg, arg_or_opts, opts
  elseif arg_or_opts == nil or type(arg_or_opts) == "table" then
    check(type(id_or_arg) == "string" and id_or_arg ~= "", usage)
    check(maybe_opts == nil, usage)
    local opts = arg_or_opts or {}
    check_browser_id_opt(opts.id, usage)
    check_browser_pane_opt(opts.pane, usage)
    return opts.id, id_or_arg, opts
  else
    check(false, usage)
  end
end

local function browser_pane_for(id, opts)
  if opts.pane ~= nil then
    return opts.pane
  end
  if id == nil then
    return thurm.pane
  end
  return nil
end

local function browser_timeout_ms(opts, min_ms, usage)
  check(opts.timeout == nil or opts.timeout_ms == nil, usage)
  if opts.timeout ~= nil then
    check(type(opts.timeout) == "number"
      and opts.timeout == opts.timeout
      and opts.timeout ~= math.huge
      and opts.timeout ~= -math.huge, usage)
    if min_ms == 0 then
      check(opts.timeout >= 0, usage)
    else
      check(opts.timeout > 0, usage)
    end
    local ms = math.floor(opts.timeout * 1000 + 0.5)
    if ms < min_ms then ms = min_ms end
    if ms > 120000 then ms = 120000 end
    return ms
  elseif opts.timeout_ms ~= nil then
    check(type(opts.timeout_ms) == "number"
      and math.type(opts.timeout_ms) == "integer"
      and opts.timeout_ms >= min_ms, usage)
    local ms = opts.timeout_ms
    if ms > 120000 then ms = 120000 end
    return ms
  end
  return nil
end

function thurm.browser.open(url, opts)
  local usage = "usage: thurm.browser.open(url, { id?, pane?, split?, float?, frame?, minimized?, tab?, background?, reuse?, host? })"
  check(type(url) == "string" and url ~= "" and (opts == nil or type(opts) == "table"), usage)
  opts = opts or {}
  check_browser_id_opt(opts.id, usage)
  check_browser_pane_opt(opts.pane, usage)
  check(opts.split == nil or (opts.split == "right" or opts.split == "down" or opts.split == "left" or opts.split == "up"), usage)
  check(opts.float == nil or type(opts.float) == "boolean", usage)
  check(opts.minimized == nil or type(opts.minimized) == "boolean", usage)
  check(opts.tab == nil or type(opts.tab) == "boolean", usage)
  check(opts.background == nil or type(opts.background) == "boolean", usage)
  check(opts.reuse == nil or type(opts.reuse) == "boolean", usage)
  check(opts.host == nil or (type(opts.host) == "string" and opts.host ~= ""), usage)
  if opts.frame ~= nil then
    check(type(opts.frame) == "table" and #opts.frame == 4, usage)
    for k, _ in pairs(opts.frame) do
      check(math.type(k) == "integer" and k >= 1 and k <= 4, usage)
    end
    for i = 1, 4 do
      local v = opts.frame[i]
      check(type(v) == "number" and v == v and v >= 0 and v <= 1, usage)
    end
    check(opts.frame[3] > 0 and opts.frame[4] > 0, usage)
  end
  if opts.split ~= nil then
    check(opts.float ~= true and opts.minimized ~= true and opts.frame == nil and opts.tab ~= true,
      "usage: cannot combine split with float, minimized, frame, or tab")
  end
  if opts.tab == true then
    check(opts.float ~= true and opts.minimized ~= true and opts.frame == nil,
      "usage: cannot combine tab with float, minimized, or frame")
  end
  local pane = opts.pane ~= nil and opts.pane or thurm.pane
  return call("browser.open", with_invocation({
    url = url,
    id = opts.id,
    pane = pane,
    split = opts.split,
    float = opts.float == true or nil,
    frame = opts.frame,
    minimized = opts.minimized == true or nil,
    tab = opts.tab == true or nil,
    background = opts.background == true or nil,
    reuse = opts.reuse == true or nil,
    host = opts.host,
  }))
end

function thurm.browser.navigate(id_or_url, url_or_opts, maybe_opts)
  local usage = "usage: thurm.browser.navigate(id?, url, { id?, pane? })"
  local id, url, opts = parse_browser_id_arg_opts(id_or_url, url_or_opts, maybe_opts, usage)
  return call("browser.navigate", with_invocation({
    id = id,
    pane = browser_pane_for(id, opts),
    url = url,
  }))
end

function thurm.browser.reload(id_or_opts, maybe_opts)
  local usage = "usage: thurm.browser.reload(id?, { hard?, id?, pane? })"
  local id, opts = parse_browser_id_and_opts(id_or_opts, maybe_opts, usage)
  check(opts.hard == nil or type(opts.hard) == "boolean", usage)
  return call("browser.reload", with_invocation({
    id = id,
    pane = browser_pane_for(id, opts),
    hard = opts.hard == true or nil,
  }))
end

function thurm.browser.close(id_or_opts, maybe_opts)
  local usage = "usage: thurm.browser.close(id?, { id?, pane? })"
  local id, opts = parse_browser_id_and_opts(id_or_opts, maybe_opts, usage)
  return call("browser.close", with_invocation({
    id = id,
    pane = browser_pane_for(id, opts),
  }))
end

function thurm.browser.list()
  return call("browser.list", with_invocation({}))
end

function thurm.browser.screenshot(id_or_opts, maybe_opts)
  local usage = "usage: thurm.browser.screenshot(id?, { selector?, full_page?, id?, pane? })"
  local id, opts = parse_browser_id_and_opts(id_or_opts, maybe_opts, usage)
  check(opts.selector == nil or (type(opts.selector) == "string" and opts.selector ~= "" and #opts.selector <= 4096), usage)
  check(opts.full_page == nil or type(opts.full_page) == "boolean", usage)
  return call("browser.screenshot", with_invocation({
    id = id,
    pane = browser_pane_for(id, opts),
    selector = opts.selector,
    full_page = opts.full_page == true or nil,
  }))
end

function thurm.browser.console(id_or_opts, maybe_opts)
  local usage = "usage: thurm.browser.console(id?, { level?, limit?, clear?, id?, pane? })"
  local id, opts = parse_browser_id_and_opts(id_or_opts, maybe_opts, usage)
  check(opts.level == nil
    or (opts.level == "all" or opts.level == "log" or opts.level == "info"
      or opts.level == "warn" or opts.level == "error" or opts.level == "debug"), usage)
  check(opts.limit == nil or (type(opts.limit) == "number" and math.type(opts.limit) == "integer" and opts.limit >= 1), usage)
  check(opts.clear == nil or type(opts.clear) == "boolean", usage)
  local r = call("browser.console", with_invocation({
    id = id,
    pane = browser_pane_for(id, opts),
    level = opts.level,
    limit = opts.limit,
    clear = opts.clear == true or nil,
  }))
  if type(r) == "table" and type(r.entries) == "table" then
    return r.entries
  end
  if type(r) == "table" then
    return r
  end
  return {}
end

function thurm.browser.network(id_or_opts, maybe_opts)
  local usage = "usage: thurm.browser.network(id?, { status?, failed?, limit?, clear?, id?, pane? })"
  local id, opts = parse_browser_id_and_opts(id_or_opts, maybe_opts, usage)
  check(opts.status == nil or (type(opts.status) == "string" and opts.status ~= "" and #opts.status <= 32), usage)
  check(opts.failed == nil or type(opts.failed) == "boolean", usage)
  check(opts.limit == nil or (type(opts.limit) == "number" and math.type(opts.limit) == "integer" and opts.limit >= 1), usage)
  check(opts.clear == nil or type(opts.clear) == "boolean", usage)
  local r = call("browser.network", with_invocation({
    id = id,
    pane = browser_pane_for(id, opts),
    status = opts.status,
    failed = opts.failed == true or nil,
    limit = opts.limit,
    clear = opts.clear == true or nil,
  }))
  if type(r) == "table" and type(r.entries) == "table" then
    return r.entries
  end
  if type(r) == "table" then
    return r
  end
  return {}
end

function thurm.browser.eval(id_or_js, js_or_opts, maybe_opts)
  local usage = "usage: thurm.browser.eval(id?, script, { id?, pane? })"
  local id, script, opts = parse_browser_id_arg_opts(id_or_js, js_or_opts, maybe_opts, usage)
  check(#script <= 65536, "usage: browser eval script must be <= 65536 bytes")
  local r = call("browser.eval", with_invocation({
    id = id,
    pane = browser_pane_for(id, opts),
    script = script,
  }))
  if type(r) == "table" and (r.type ~= nil or r.value ~= nil) then
    return r.value
  end
  return r
end

function thurm.browser.click(id_or_selector, selector_or_opts, maybe_opts)
  local usage = "usage: thurm.browser.click(id?, selector, { timeout?, timeout_ms?, id?, pane? })"
  local id, selector, opts = parse_browser_id_arg_opts(id_or_selector, selector_or_opts, maybe_opts, usage)
  check(#selector <= 4096, usage)
  local timeout_ms = browser_timeout_ms(opts, 0, usage)
  return call("browser.click", with_invocation({
    id = id,
    pane = browser_pane_for(id, opts),
    selector = selector,
    timeout_ms = timeout_ms,
  }))
end

function thurm.browser.wait(id_or_opts, maybe_opts)
  local usage = "usage: thurm.browser.wait(id?, { selector?, visible?, text?, load?, url?, timeout?, timeout_ms?, id?, pane? })"
  local id, opts = parse_browser_id_and_opts(id_or_opts, maybe_opts, usage)
  check(opts.selector == nil or (type(opts.selector) == "string" and opts.selector ~= "" and #opts.selector <= 4096), usage)
  check(opts.visible == nil or type(opts.visible) == "boolean", usage)
  check(not (opts.visible == true and opts.selector == nil), usage)
  check(opts.text == nil or (type(opts.text) == "string" and opts.text ~= "" and #opts.text <= 4096), usage)
  check(opts.load == nil or type(opts.load) == "boolean", usage)
  check(opts.url == nil or (type(opts.url) == "string" and opts.url ~= "" and #opts.url <= 4096), usage)
  check(opts.selector ~= nil or opts.text ~= nil or opts.load == true or opts.url ~= nil,
    "usage: thurm.browser.wait requires at least one of selector, text, load, or url")
  local timeout_ms = browser_timeout_ms(opts, 1, usage)
  return call("browser.wait", with_invocation({
    id = id,
    pane = browser_pane_for(id, opts),
    selector = opts.selector,
    visible = opts.visible == true or nil,
    text = opts.text,
    load = opts.load == true or nil,
    url = opts.url,
    timeout_ms = timeout_ms,
  }))
end

-- Programs and time ---------------------------------------------------------------------------

function thurm.exec(argv, opts)
  opts = opts or {}
  if type(argv) == "string" then
    argv = { "sh", "-c", argv }
  end
  return call("exec", {
    argv = argv,
    cwd = opts.cwd,
    env = opts.env,
    stdin = opts.stdin,
    timeout_ms = opts.timeout and math.floor(opts.timeout * 1000) or nil,
  })
end

local function timer(id, why)
  if not id then
    error(why, 3)
  end
  return { id = id, cancel = function() P.cancel(id) end }
end

function thurm.after(secs, fn)
  check(type(secs) == "number" and type(fn) == "function", "usage: thurm.after(seconds, function() ... end)")
  return timer(P.timer(secs, fn, false))
end

function thurm.every(secs, fn)
  check(type(secs) == "number" and secs > 0 and type(fn) == "function",
    "usage: thurm.every(seconds, function() ... end)")
  return timer(P.timer(secs, fn, true))
end

function thurm.sleep(secs)
  local ticket, why = P.sleep(secs or 0)
  if not ticket then
    error(why, 0)
  end
  local ok, err = coroutine.yield(ticket)
  if not ok then
    error(err, 0)
  end
end

-- Odds and ends -------------------------------------------------------------------------------

-- Stops the action (or script, handler, timer) with a message for the user, shown as it is: an
-- error raised with `error` also says the file and line it came from.
function thurm.fail(message)
  P.fail(tostring(message))
end

-- decode keeps JSON nulls as thurm.json.null (arrays keep their length). In the API's own
-- results a null field is a missing one (nil), while a null in an array, at any depth, is
-- thurm.json.null, so the items after it keep their places.
thurm.json = { encode = P.json_encode, decode = P.json_decode, null = P.json_null }

local function line(...)
  local parts = {}
  for i = 1, select("#", ...) do
    parts[i] = tostring((select(i, ...)))
  end
  return table.concat(parts, " ")
end

function thurm.log(...)
  P.log("info", line(...))
end

function thurm.warn(...)
  P.log("warn", line(...))
end

print = thurm.log

local function refuse(name)
  return function()
    error(name .. " is not available in Thurm; use thurm.exec", 2)
  end
end
os.execute = refuse("os.execute")
os.exit = refuse("os.exit")
io.popen = refuse("io.popen")

-- Files are opened only when they are regular ones (or not there yet): opening a FIFO or a
-- device can block, and all plugins share one thread. The daemon opens them without blocking
-- and looks at what it opened. Nothing reads the daemon's stdin.
local io_open, io_input, io_output = io.open, io.input, io.output
function io.open(path, mode)
  if type(path) ~= "string" then
    error("bad argument #1 to 'open' (string expected)", 2)
  end
  if mode ~= nil and type(mode) ~= "string" then
    error("bad argument #2 to 'open' (string expected)", 2)
  end
  mode = mode or "r"
  local handle, why = P.open_regular(path, mode)
  if not handle then
    return nil, why
  end
  local guard <close> = handle
  -- The open descriptor's own path: a name swapped meanwhile changes nothing.
  local ok, f, err = pcall(io_open, guard:path(), mode)
  guard:close()
  if not ok then
    error(f, 2)
  end
  return f, err
end
function io.lines(path, ...)
  if path == nil then
    error("there is no stdin in Thurm", 2)
  end
  local f, why = io.open(path, "r")
  if not f then
    error(why, 2)
  end
  local next_line = f:lines(...)
  return function()
    local r = table.pack(next_line())
    if r[1] == nil then
      f:close()
    end
    return table.unpack(r, 1, r.n)
  end
end
local function use(set, mode)
  return function(f)
    if type(f) == "string" then
      local file, why = io.open(f, mode)
      if not file then
        error(why, 2)
      end
      f = file
    end
    return set(f)
  end
end
io.input = use(io_input, "r")
io.output = use(io_output, "w")
function io.read()
  error("there is no stdin in Thurm", 2)
end
-- Source as loadfile reads it: a first line starting with # is skipped (its newline stays,
-- so line numbers do too).
local function read_chunk(path)
  local src, why, missing = P.read_regular(path)
  if not src then
    return nil, why, missing
  end
  if src:sub(1, 1) == "#" then
    src = src:gsub("^#[^\n]*", "", 1)
  end
  return src
end
function loadfile(path, mode, ...)
  if type(path) ~= "string" then
    return nil, "there is no stdin in Thurm: loadfile needs a path"
  end
  local src, why = read_chunk(path)
  if not src then
    return nil, why
  end
  if select("#", ...) > 0 then
    return load(src, "@" .. path, mode or "bt", (...))
  end
  return load(src, "@" .. path, mode or "bt")
end
function dofile(path)
  local chunk, why = loadfile(path)
  if not chunk then
    error(why, 2)
  end
  return chunk()
end
-- require's own file searcher opens what it tries as it is: this one doesn't.
package.searchers[2] = function(name)
  local tried = {}
  local path = name:gsub("%.", "/")
  for template in package.path:gmatch("[^;]+") do
    local file = template:gsub("%?", function() return path end)
    local src, why, missing = read_chunk(file)
    if src then
      local chunk, err = load(src, "@" .. file)
      if not chunk then
        error(err, 0)
      end
      return chunk, file
    elseif not missing then
      error(why, 0)
    end
    tried[#tried + 1] = "\n\tno file '" .. file .. "'"
  end
  return table.concat(tried)
end

if P.dir then
  package.path = P.dir .. "/?.lua;" .. P.dir .. "/?/init.lua"
else
  package.path = ""
end
package.cpath = ""

-- Modules brought along (a script run on another host) come first.
table.insert(package.searchers, 2, function(name)
  local path = name:gsub("%.", "/")
  for _, file in ipairs({ path .. ".lua", path .. "/init.lua" }) do
    local source = P.modules[file]
    if source then
      local chunk, err = load(source, "@" .. file)
      if not chunk then
        error(err, 0)
      end
      return chunk, file
    end
  end
  return "\n\tno module brought along as '" .. path .. ".lua'"
end)

return thurm
