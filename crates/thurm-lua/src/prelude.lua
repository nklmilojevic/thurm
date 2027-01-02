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

function thurm.close(pane, opts)
  local usage = "usage: thurm.close(pane, { undoable_for_secs? })"
  check(type(pane) == "number" and math.type(pane) == "integer" and pane >= 0
    and (opts == nil or type(opts) == "table"), usage)
  if opts and opts.undoable_for_secs ~= nil then
    local secs = opts.undoable_for_secs
    check(type(secs) == "number" and math.type(secs) == "integer" and secs >= 0 and secs <= 600,
      "usage: undoable_for_secs must be an integer in 0..=600")
    request({ ClosePaneUndoable = { pane = pane, undoable_for_secs = secs } })
  else
    request({ ClosePane = { pane = pane } })
  end
end

function thurm.close_many(panes, opts)
  local usage = "usage: thurm.close_many(panes, { undoable_for_secs? })"
  check(type(panes) == "table" and (opts == nil or type(opts) == "table"), usage)
  local list = {}
  local seen = {}
  local n = #panes
  for k, _ in pairs(panes) do
    check(math.type(k) == "integer" and k >= 1 and k <= n, usage)
  end
  check(n >= 1, "usage: thurm.close_many requires at least one pane")
  for i = 1, n do
    local p = panes[i]
    check(type(p) == "number" and math.type(p) == "integer" and p >= 0 and not seen[p], usage)
    seen[p] = true
    list[i] = p
  end
  if opts and opts.undoable_for_secs ~= nil then
    local secs = opts.undoable_for_secs
    check(type(secs) == "number" and math.type(secs) == "integer" and secs >= 0 and secs <= 600,
      "usage: undoable_for_secs must be an integer in 0..=600")
    check(n <= 32, "usage: undoable close_many accepts at most 32 panes")
    request({ ClosePanesUndoable = { panes = P.array(list), undoable_for_secs = secs } })
  else
    for _, p in ipairs(list) do
      request({ ClosePane = { pane = p } })
    end
  end
end

function thurm.undo_close()
  local resp = request("UndoClose")
  if type(resp) == "table" and type(resp.UndoRestored) == "table" and type(resp.UndoRestored.panes) == "table" then
    return resp.UndoRestored.panes
  end
  return P.array({})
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

-- Agent helpers -------------------------------------------------------------------------------

thurm.agent = {}

function thurm.agent.pending(pane)
  return thurm.pending(pane)
end

function thurm.agent.interrupt(pane)
  return thurm.interrupt(pane)
end

function thurm.agent.answer(pane_or_opts, decision, opts)
  if type(pane_or_opts) == "table" and decision == nil and opts == nil then
    return thurm.answer(pane_or_opts)
  end
  local usage = "usage: thurm.agent.answer(pane?, \"allow_once\"|\"allow_for_session\"|\"deny\"|\"deny_with_reason\", { prompt?, reason? }?)"
  local pane = pane_or_opts
  if type(pane_or_opts) == "string" and opts == nil then
    if type(decision) == "table" then
      opts = decision
    elseif type(decision) == "string" then
      opts = { reason = decision }
    else
      check(decision == nil, usage)
    end
    decision = pane_or_opts
    pane = opts and opts.pane or nil
  end
  check(type(decision) == "string", usage)
  check(opts == nil or type(opts) == "table" or type(opts) == "string", usage)
  if type(opts) == "string" then
    opts = { reason = opts }
  end
  opts = opts or {}
  return thurm.answer({
    pane = pane ~= nil and pane or opts.pane,
    prompt = opts.prompt,
    action = decision,
    reason = opts.reason,
  })
end

local function is_finite_num(v)
  return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

local function is_nonneg_int(v)
  return type(v) == "number" and math.type(v) == "integer" and v >= 0
end

local function has_only_allowed_prompt_controls(s)
  if utf8.len(s) == nil then
    return false
  end
  for _, cp in utf8.codes(s) do
    local is_ctrl = (cp >= 0x00 and cp <= 0x1F) or cp == 0x7F or (cp >= 0x80 and cp <= 0x9F)
    if is_ctrl and cp ~= 0x0A and cp ~= 0x09 then
      return false
    end
  end
  return true
end

function thurm.agent.prompt(pane_or_opts, text, opts)
  local usage = "usage: thurm.agent.prompt(pane?, text, { wait?, timeout?, timeout_ms? })"
  local pane, prompt_text, o
  if type(pane_or_opts) == "table" and text == nil and opts == nil then
    o = pane_or_opts
    pane = o.pane
    prompt_text = o.text
  elseif type(pane_or_opts) == "string" and (text == nil or type(text) == "table") and opts == nil then
    pane = nil
    prompt_text = pane_or_opts
    o = text or {}
  else
    check(opts == nil or type(opts) == "table", usage)
    pane = pane_or_opts
    prompt_text = text
    o = opts or {}
  end
  pane = resolve_pane(pane, usage)
  check(type(prompt_text) == "string" and prompt_text:match("%S") ~= nil and has_only_allowed_prompt_controls(prompt_text),
    "usage: prompt must contain text and no control characters other than newline or tab")
  check(o.wait == nil or type(o.wait) == "boolean", usage)
  check(not (o.timeout ~= nil and o.timeout_ms ~= nil), usage)
  local timeout_ms = 30000
  if o.timeout ~= nil then
    check(is_finite_num(o.timeout) and o.timeout > 0, usage)
    timeout_ms = math.floor(o.timeout * 1000 + 0.5)
  elseif o.timeout_ms ~= nil then
    check(is_nonneg_int(o.timeout_ms), usage)
    timeout_ms = o.timeout_ms
  end
  check(timeout_ms >= 1 and timeout_ms <= 86400000,
    "usage: prompt timeout_ms must be between 1 and 86400000")
  local resp = request({ AgentPrompt = {
    pane = pane,
    text = prompt_text,
    wait = o.wait == true,
    timeout_ms = timeout_ms,
  } })
  return type(resp) == "table" and resp.AgentPrompt or resp
end

function thurm.agent.explain(pane)
  pane = resolve_pane(pane, "usage: thurm.agent.explain(pane?)")
  local resp = request({ AgentExplain = { pane = pane } })
  return type(resp) == "table" and resp.AgentExplanation or nil
end

function thurm.agent.page(pane_or_opts, opts)
  local usage = "usage: thurm.agent.page(pane?, { before_seq?, limit? })"
  local pane = pane_or_opts
  if type(pane_or_opts) == "table" and opts == nil then
    opts = pane_or_opts
    pane = opts.pane
  end
  check(opts == nil or type(opts) == "table", usage)
  opts = opts or {}
  pane = resolve_pane(pane, usage)
  check(opts.before_seq == nil or is_nonneg_int(opts.before_seq), usage)
  check(opts.limit == nil or (is_nonneg_int(opts.limit) and opts.limit >= 1), usage)
  local resp = request({ AgentStreamPageV2 = {
    pane = pane,
    before_seq = opts.before_seq,
    limit = opts.limit,
  } })
  return type(resp) == "table" and resp.AgentStreamV2 or nil
end

thurm.agent.history = thurm.agent.page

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

function thurm.git.status(pane)
  pane = resolve_pane(pane, "usage: thurm.git.status(pane?)")
  local info = thurm.info(pane)
  if type(info) == "table" then
    return info.git
  end
  return nil
end

-- Todo checklists -----------------------------------------------------------------------------

thurm.todo = {}

local VALID_TODO_STATUS = { pending = true, active = true, done = true }

local function validate_todo_name(name, usage)
  check(type(name) == "string" and utf8.len(name) ~= nil, usage)
  local trimmed = name:match("^%s*(.-)%s*$")
  check(trimmed ~= "" and trimmed == name,
    "usage: todo list name cannot be empty or have leading/trailing whitespace")
  check(#name <= 128, "usage: todo list name exceeds 128 bytes")
  check(not name:find("[/\\]"), "usage: todo list name contains disallowed characters")
  for _, cp in utf8.codes(name) do
    check(not is_control_cp(cp), "usage: todo list name contains disallowed characters")
  end
  return name
end

local function resolve_todo_target(target, usage)
  if target == nil then
    local pane = thurm.pane or thurm.focused()
    check(is_nonneg_int(pane), usage)
    return { pane = pane }
  elseif type(target) == "number" then
    check(is_nonneg_int(target), usage)
    return { pane = target }
  elseif type(target) == "string" then
    return { named = validate_todo_name(target, usage) }
  elseif type(target) == "table" then
    if target.pane ~= nil and target.named == nil then
      check(is_nonneg_int(target.pane), usage)
      return { pane = target.pane }
    elseif target.named ~= nil and target.pane == nil then
      return { named = validate_todo_name(target.named, usage) }
    end
  end
  check(false, usage)
end

local function normalize_todo_ids(ids_or_id, allow_empty, usage)
  local ids = {}
  if type(ids_or_id) == "number" then
    check(is_nonneg_int(ids_or_id) and ids_or_id >= 1, usage)
    ids[1] = ids_or_id
  elseif type(ids_or_id) == "table" then
    local n = #ids_or_id
    for k, _ in pairs(ids_or_id) do
      check(math.type(k) == "integer" and k >= 1 and k <= n, usage)
    end
    check(allow_empty or n >= 1, usage)
    for i = 1, n do
      local id = ids_or_id[i]
      check(is_nonneg_int(id) and id >= 1, usage)
      ids[i] = id
    end
  else
    check(false, usage)
  end
  return P.array(ids)
end

local function resolve_todo_group(group, usage)
  if is_nonneg_int(group) and group >= 1 then
    return tostring(group)
  end
  check(type(group) == "string" and group:match("%S") ~= nil, usage)
  return group
end

function thurm.todo.list_all()
  local resp = request("TodoListAll")
  if type(resp) == "table" and type(resp.TodoLists) == "table" then
    return resp.TodoLists
  end
  return P.array({})
end

function thurm.todo.get(target)
  local key = resolve_todo_target(target, "usage: thurm.todo.get(target)")
  local resp = request({ TodoGet = { list = key } })
  return type(resp) == "table" and resp.TodoList or nil
end

function thurm.todo.set(target, spec)
  local usage = "usage: thurm.todo.set(target, markdown | { title?, groups = { ... }, next_id? })"
  local key = resolve_todo_target(target, usage)
  local groups, next_id
  if type(spec) == "string" then
    groups = P.parse_todo_markdown(nil, spec)
  elseif type(spec) == "table" then
    check(spec.title == nil or type(spec.title) == "string", usage)
    check(type(spec.groups) == "table", usage)
    check(spec.next_id == nil or is_nonneg_int(spec.next_id), usage)
    next_id = spec.next_id
    local out_groups = {}
    local gn = #spec.groups
    for k, _ in pairs(spec.groups) do
      check(math.type(k) == "integer" and k >= 1 and k <= gn, usage)
    end
    for gi = 1, gn do
      local g = spec.groups[gi]
      check(type(g) == "table", usage)
      local title = g.title
      if title == nil and gi == 1 and gn == 1 and spec.title ~= nil then
        title = spec.title
      end
      check(title == nil or type(title) == "string", usage)
      check(g.progress == nil or (is_finite_num(g.progress) and g.progress >= 0 and g.progress <= 1), usage)
      local out_items = {}
      if g.items ~= nil then
        check(type(g.items) == "table", usage)
        local in_n = #g.items
        for k, _ in pairs(g.items) do
          check(math.type(k) == "integer" and k >= 1 and k <= in_n, usage)
        end
        for ii = 1, in_n do
          local it = g.items[ii]
          check(type(it) == "table" and type(it.text) == "string" and it.text:match("%S") ~= nil, usage)
          check(it.id == nil or is_nonneg_int(it.id), usage)
          check(it.status == nil or VALID_TODO_STATUS[it.status], usage)
          out_items[ii] = {
            id = it.id or 0,
            text = it.text,
            status = it.status or "pending",
          }
        end
      end
      out_groups[gi] = {
        title = title or "",
        progress = g.progress,
        items = P.array(out_items),
      }
    end
    groups = P.array(out_groups)
  else
    check(false, usage)
  end
  local resp = request({ TodoSet = { list = key, groups = groups, next_id = next_id } })
  return type(resp) == "table" and resp.TodoList or nil
end

function thurm.todo.clear(target)
  local key = resolve_todo_target(target, "usage: thurm.todo.clear(target)")
  request({ TodoClear = { list = key } })
  return nil
end

function thurm.todo.mutate(target, op)
  local usage = "usage: thurm.todo.mutate(target, op)"
  local key = resolve_todo_target(target, usage)
  check(op == "next" or type(op) == "table", usage)
  local resp = request({ TodoMutate = { list = key, op = op } })
  return type(resp) == "table" and resp.TodoMutated or nil
end

function thurm.todo.add_group(target, title)
  local usage = "usage: thurm.todo.add_group(target, title)"
  check(type(title) == "string", usage)
  return thurm.todo.mutate(target, { add_group = { title = title } })
end

function thurm.todo.add_item(target, text, opts)
  local usage = "usage: thurm.todo.add_item(target, text, opts?)"
  check(type(text) == "string" and text:match("%S") ~= nil, usage)
  local group = nil
  if type(opts) == "string" then
    group = opts
  elseif type(opts) == "table" then
    check(opts.group == nil or type(opts.group) == "string", usage)
    group = opts.group
  elseif opts ~= nil then
    check(false, usage)
  end
  return thurm.todo.mutate(target, { add_item = { group = group, text = text } })
end

function thurm.todo.set_status(target, ids_or_id, status)
  local usage = "usage: thurm.todo.set_status(target, ids_or_id, \"pending\"|\"active\"|\"done\")"
  check(VALID_TODO_STATUS[status], usage)
  local ids = normalize_todo_ids(ids_or_id, status == "done", usage)
  return thurm.todo.mutate(target, { set_status = { ids = ids, status = status } })
end

function thurm.todo.toggle(target, id)
  local usage = "usage: thurm.todo.toggle(target, id)"
  check(is_nonneg_int(id) and id >= 1, usage)
  return thurm.todo.mutate(target, { toggle_item = { id = id } })
end

function thurm.todo.next(target)
  return thurm.todo.mutate(target, "next")
end

function thurm.todo.edit(target, id, text)
  local usage = "usage: thurm.todo.edit(target, id, text)"
  check(is_nonneg_int(id) and id >= 1 and type(text) == "string" and text:match("%S") ~= nil, usage)
  return thurm.todo.mutate(target, { edit_item = { id = id, text = text } })
end

function thurm.todo.remove(target, ids_or_id)
  local usage = "usage: thurm.todo.remove(target, ids_or_id)"
  local ids = normalize_todo_ids(ids_or_id, false, usage)
  return thurm.todo.mutate(target, { remove_items = { ids = ids } })
end

function thurm.todo.set_group_progress(target, group, progress)
  local usage = "usage: thurm.todo.set_group_progress(target, group, progress?)"
  group = resolve_todo_group(group, usage)
  check(progress == nil or (is_finite_num(progress) and progress >= 0 and progress <= 1), usage)
  return thurm.todo.mutate(target, { set_group_progress = { group = group, progress = progress } })
end

function thurm.todo.rename_group(target, group, title)
  local usage = "usage: thurm.todo.rename_group(target, group, title)"
  group = resolve_todo_group(group, usage)
  check(type(title) == "string", usage)
  return thurm.todo.mutate(target, { rename_group = { group = group, title = title } })
end

function thurm.todo.remove_group(target, group)
  local usage = "usage: thurm.todo.remove_group(target, group)"
  group = resolve_todo_group(group, usage)
  return thurm.todo.mutate(target, { remove_group = { group = group } })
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
  local usage = "usage: thurm.ui.open(\"https://...\") or thurm.ui.open(\"src/main.rs\", { pane = ctx.pane, app = \"zed\" })"
  check(type(target) == "string" and target ~= ""
      and (opts == nil or type(opts) == "table"), usage)
  opts = opts or {}
  check(opts.pane == nil or (math.type(opts.pane) == "integer" and opts.pane >= 0), usage)
  check(opts.app == nil or type(opts.app) == "string", usage)
  local r = call("ui.open", with_invocation({
    target = target,
    pane = opts.pane,
    leaf = opts.leaf == true or nil,
    app = opts.app,
  }))
  if type(r) == "table" then
    return r.opened == true
  end
  return r == true
end

-- Declarative plugin badges and inspector panels ----------------------------------------------

local VALID_BADGE_TONES = { neutral = true, accent = true, success = true, warning = true, danger = true }
local VALID_BADGE_TARGETS = { both = true, sidebar = true, header = true }

thurm.ui.badge = {}

function thurm.ui.badge.set(spec)
  local usage = "usage: thurm.ui.badge.set{ id, text, pane?, icon?, tone?, tooltip?, target?, order? }"
  check(type(spec) == "table" and type(spec.id) == "string" and spec.id ~= "" and type(spec.text) == "string", usage)
  check(spec.pane == nil or is_nonneg_int(spec.pane), usage)
  check(spec.icon == nil or (type(spec.icon) == "string" and spec.icon ~= ""), usage)
  check(spec.tone == nil or VALID_BADGE_TONES[spec.tone], usage)
  check(spec.tooltip == nil or type(spec.tooltip) == "string", usage)
  check(spec.target == nil or VALID_BADGE_TARGETS[spec.target], usage)
  check(spec.order == nil or (type(spec.order) == "number" and math.type(spec.order) == "integer"), usage)
  return call("ui.badge.set", {
    id = spec.id,
    pane = spec.pane,
    text = spec.text,
    icon = spec.icon,
    tone = spec.tone,
    tooltip = spec.tooltip,
    target = spec.target,
    order = spec.order,
  })
end

function thurm.ui.badge.clear(id, pane)
  local usage = "usage: thurm.ui.badge.clear(id, pane?)"
  if type(id) == "table" and pane == nil then
    local opts = id
    check(opts.id == nil or (type(opts.id) == "string" and opts.id ~= ""), usage)
    check(opts.pane == nil or is_nonneg_int(opts.pane), usage)
    check(opts.all == nil or type(opts.all) == "boolean", usage)
    check(opts.all == true or opts.id ~= nil or opts.pane ~= nil, usage)
    return call("ui.badge.clear", {
      id = opts.id,
      pane = opts.pane,
      all = opts.all == true or nil,
    })
  end
  check((id == nil or (type(id) == "string" and id ~= ""))
    and (pane == nil or is_nonneg_int(pane))
    and (id ~= nil or pane ~= nil), usage)
  return call("ui.badge.clear", { id = id, pane = pane })
end

function thurm.ui.badge.clear_all()
  return call("ui.badge.clear", { all = true })
end

setmetatable(thurm.ui.badge, {
  __call = function(_, spec)
    return thurm.ui.badge.set(spec)
  end,
})

local panel_callbacks = {}

local function panel_key(panel_id, pane)
  if pane ~= nil then
    return panel_id .. "\0" .. tostring(pane)
  end
  return panel_id .. "\0"
end

local function copy_array(t, what)
  check(type(t) == "table", "usage: " .. what .. " must be an array")
  local n = #t
  for k, _ in pairs(t) do
    check(math.type(k) == "integer" and k >= 1 and k <= n, "usage: " .. what .. " must be an array")
  end
  local out = {}
  for i = 1, n do
    out[i] = t[i]
  end
  return out
end

local function walk_widget_nodes(nodes, seen_buttons, callbacks, usage)
  check(type(nodes) == "table", usage)
  local n = #nodes
  for k, _ in pairs(nodes) do
    check(math.type(k) == "integer" and k >= 1 and k <= n, usage)
  end
  local out = {}
  for i = 1, n do
    local node = nodes[i]
    check(type(node) == "table" and type(node.kind) == "string", usage)
    local copy = {}
    for k, v in pairs(node) do
      if k ~= "on_click" then
        copy[k] = v
      end
    end
    if node.kind == "section" or node.kind == "row" then
      copy.children = walk_widget_nodes(node.children or {}, seen_buttons, callbacks, usage)
    elseif node.kind == "list" then
      local items = {}
      if node.items ~= nil then
        items = copy_array(node.items, "list.items")
      end
      copy.items = P.array(items)
    elseif node.kind == "button" then
      check(type(node.id) == "string" and node.id ~= "", "usage: panel button requires non-empty id")
      check(not seen_buttons[node.id], "usage: duplicate button id in panel: " .. node.id)
      seen_buttons[node.id] = true
      check(not (node.action ~= nil and node.on_click ~= nil),
        "usage: panel button cannot set both action and on_click")
      if node.on_click ~= nil then
        check(callbacks ~= nil, "usage: block button cannot set on_click; handle clicks in block event()")
        check(type(node.on_click) == "function", "usage: button.on_click must be a function")
        callbacks[node.id] = node.on_click
      end
    elseif node.kind == "table" then
      if node.id ~= nil then
        check(type(node.id) == "string" and node.id ~= "", "usage: table.id must be a non-empty string")
      end
      if node.selectable == true then
        check(type(node.id) == "string" and node.id ~= "", "usage: selectable table requires non-empty id")
      end
      local cols = {}
      if node.columns ~= nil then
        cols = copy_array(node.columns, "table.columns")
      end
      local rows = {}
      if node.rows ~= nil then
        local raw_rows = copy_array(node.rows, "table.rows")
        for j = 1, #raw_rows do
          local r = raw_rows[j]
          check(type(r) == "table", "usage: table.rows entries must be tables")
          local rc = {}
          for k, v in pairs(r) do rc[k] = v end
          if r.cells ~= nil then
            rc.cells = P.array(copy_array(r.cells, "table.row.cells"))
          end
          rows[j] = rc
        end
      end
      copy.columns = P.array(cols)
      copy.rows = P.array(rows)
    elseif node.kind == "tabs" then
      local tabs = {}
      if node.tabs ~= nil then
        tabs = copy_array(node.tabs, "tabs.tabs")
      end
      copy.tabs = P.array(tabs)
    elseif node.kind == "stats" then
      local items = {}
      if node.items ~= nil then
        items = copy_array(node.items, "stats.items")
      end
      copy.items = P.array(items)
    end
    out[i] = copy
  end
  return P.array(out)
end

thurm.ui.panel = {}

function thurm.ui.panel.set(spec)
  local usage = "usage: thurm.ui.panel.set{ id, title, pane?, icon?, order?, nodes }"
  check(type(spec) == "table" and type(spec.id) == "string" and spec.id ~= "" and type(spec.title) == "string", usage)
  check(spec.pane == nil or is_nonneg_int(spec.pane), usage)
  check(spec.icon == nil or (type(spec.icon) == "string" and spec.icon ~= ""), usage)
  check(spec.order == nil or (type(spec.order) == "number" and math.type(spec.order) == "integer"), usage)
  local seen_buttons = {}
  local callbacks = {}
  local wire_nodes = walk_widget_nodes(spec.nodes or {}, seen_buttons, callbacks, usage)
  local res = call("ui.panel.set", {
    id = spec.id,
    pane = spec.pane,
    title = spec.title,
    icon = spec.icon,
    order = spec.order,
    nodes = wire_nodes,
  })
  local key = panel_key(spec.id, spec.pane)
  panel_callbacks[key] = next(callbacks) and callbacks or nil
  return res
end

local function clear_panel_callbacks_for_pane(pane)
  local suffix = "\0" .. tostring(pane)
  for k in pairs(panel_callbacks) do
    if k:sub(-#suffix) == suffix then
      panel_callbacks[k] = nil
    end
  end
end

function thurm.ui.panel.clear(id, pane)
  local usage = "usage: thurm.ui.panel.clear(id, pane?)"
  local params
  local clear_all_flag = false
  if type(id) == "table" and pane == nil then
    local opts = id
    check(opts.id == nil or (type(opts.id) == "string" and opts.id ~= ""), usage)
    check(opts.pane == nil or is_nonneg_int(opts.pane), usage)
    check(opts.all == nil or type(opts.all) == "boolean", usage)
    check(opts.all == true or opts.id ~= nil or opts.pane ~= nil, usage)
    clear_all_flag = opts.all == true
    id = opts.id
    pane = opts.pane
    params = {
      id = id,
      pane = pane,
      all = clear_all_flag or nil,
    }
  else
    check((id == nil or (type(id) == "string" and id ~= ""))
      and (pane == nil or is_nonneg_int(pane))
      and (id ~= nil or pane ~= nil), usage)
    params = { id = id, pane = pane }
  end
  local res = call("ui.panel.clear", params)
  if clear_all_flag and pane == nil then
    panel_callbacks = {}
  elseif clear_all_flag and pane ~= nil then
    clear_panel_callbacks_for_pane(pane)
  elseif id ~= nil then
    panel_callbacks[panel_key(id, pane)] = nil
  elseif pane ~= nil then
    clear_panel_callbacks_for_pane(pane)
  end
  return res
end

function thurm.ui.panel.clear_all()
  local res = call("ui.panel.clear", { all = true })
  panel_callbacks = {}
  return res
end

setmetatable(thurm.ui.panel, {
  __call = function(_, spec)
    return thurm.ui.panel.set(spec)
  end,
})

P.set_panel_action_hook(function(ev)
  if type(ev) ~= "table" then
    return
  end
  local panel_id = ev.panel_id
  local button_id = ev.button_id
  if type(panel_id) ~= "string" or type(button_id) ~= "string" then
    return
  end
  local fn = nil
  if ev.pane ~= nil then
    local cbs = panel_callbacks[panel_key(panel_id, ev.pane)]
    fn = cbs and cbs[button_id]
  end
  if fn == nil then
    local cbs = panel_callbacks[panel_key(panel_id, nil)]
    fn = cbs and cbs[button_id]
  end
  if type(fn) ~= "function" then
    return
  end
  local ok, err = pcall(fn, ev)
  if not ok then
    P.log("error", "panel action " .. panel_id .. "/" .. button_id .. ": " .. tostring(err))
  end
end)

function thurm.ui.widgets(pane)
  local usage = "usage: thurm.ui.widgets(pane?)"
  check(pane == nil or is_nonneg_int(pane), usage)
  return call("ui.widgets.list", { pane = pane })
end

-- Full-Pane Plugin Blocks ---------------------------------------------------------------------

local block_defs = {}
local block_instances = {}
local BLOCK_MAX_PENDING_INTERACTIONS = 128

thurm.block = {}

local function render_block_instance(inst)
  if inst.closed then
    return
  end
  if inst.rendering then
    -- Ignore re-entrant calls from inside the same view/render coroutine,
    -- but coalesce rerenders requested by another coroutine while a render is in flight.
    if coroutine.running() ~= inst.render_co then
      inst.render_pending = true
    end
    return
  end
  inst.rendering = true
  inst.render_co = coroutine.running()
  repeat
    inst.render_pending = false
    local ok, err = pcall(function()
      local def = inst.def
      local out = def.view(inst.state, inst.cx)
      if inst.closed or type(out) ~= "table" then
        return
      end
      local nodes = out.nodes
      local dock = out.dock
      local title = out.title
      local icon = out.icon
      if nodes == nil and out[1] ~= nil then
        nodes = out
        dock = nil
        title = nil
        icon = nil
      end
      local seen_buttons = {}
      local wire_nodes = walk_widget_nodes(nodes or {}, seen_buttons, nil, "usage: block view must return nodes array")
      local wire_dock = dock and walk_widget_nodes(dock, seen_buttons, nil, "usage: block dock must return nodes array") or P.array({})
      if inst.closed then
        return
      end
      call("blocks.render", {
        id = inst.id,
        title = title,
        icon = icon,
        nodes = wire_nodes,
        dock = wire_dock,
      })
    end)
    if not ok then
      if not inst.closed and inst.render_pending then
        P.log("error", "block render " .. inst.id .. ": " .. tostring(err))
      else
        inst.rendering = false
        inst.render_co = nil
        inst.render_pending = false
        error(err, 0)
      end
    end
  until inst.closed or not inst.render_pending
  inst.rendering = false
  inst.render_co = nil
end

local function save_block_instance(inst)
  if inst.closed then
    return
  end
  local def = inst.def
  if type(def.save) ~= "function" then
    return
  end
  if inst.saving then
    if coroutine.running() ~= inst.save_co then
      inst.save_pending = true
    end
    return
  end
  inst.saving = true
  inst.save_co = coroutine.running()
  repeat
    inst.save_pending = false
    local ok, err = pcall(function()
      local saved = def.save(inst.state)
      if inst.closed then
        return
      end
      call("blocks.state_save", {
        id = inst.id,
        state = saved == nil and thurm.json.null or saved,
      })
    end)
    if not ok then
      if not inst.closed and inst.save_pending then
        P.log("error", "block save " .. inst.id .. ": " .. tostring(err))
      else
        inst.saving = false
        inst.save_co = nil
        inst.save_pending = false
        error(err, 0)
      end
    end
  until inst.closed or not inst.save_pending
  inst.saving = false
  inst.save_co = nil
end

function thurm.block.define(id, def)
  local usage = "usage: thurm.block.define(id, { title, icon?, description?, init?, view, event?, key?, save?, unmount? })"
  check(type(id) == "string" and id ~= "" and type(def) == "table", usage)
  check(type(def.title) == "string" and type(def.view) == "function", usage)
  check(def.icon == nil or (type(def.icon) == "string" and def.icon ~= ""), usage)
  check(def.description == nil or type(def.description) == "string", usage)
  check(def.init == nil or type(def.init) == "function", usage)
  check(def.event == nil or type(def.event) == "function", usage)
  check(def.key == nil or type(def.key) == "function", usage)
  check(def.save == nil or type(def.save) == "function", usage)
  check(def.unmount == nil or type(def.unmount) == "function", usage)
  local prev = block_defs[id]
  block_defs[id] = def
  local ok, res = pcall(call, "blocks.define", {
    id = id,
    title = def.title,
    icon = def.icon,
    description = def.description,
    defer_input = true,
  })
  if not ok then
    block_defs[id] = prev
    error(res, 2)
  end
  return res
end

function thurm.block.undefine(id)
  check(type(id) == "string" and id ~= "", "usage: thurm.block.undefine(id)")
  local res = call("blocks.undefine", { id = id })
  block_defs[id] = nil
  return res
end

function thurm.block.types()
  return call("blocks.types", {})
end

function thurm.block.open(kind, opts)
  check(type(kind) == "string" and kind ~= "", "usage: thurm.block.open(kind, opts?)")
  opts = opts or {}
  check(type(opts) == "table", "usage: thurm.block.open(kind, opts?)")
  return call("blocks.open", {
    plugin = opts.plugin,
    kind = kind,
    id = opts.id,
    title = opts.title,
    pane = opts.pane,
    args = opts.args,
    split = opts.split,
    background = opts.background == true,
  })
end

function thurm.block.close(id)
  check(type(id) == "string" and id ~= "", "usage: thurm.block.close(id)")
  return call("blocks.close", { id = id })
end

function thurm.block.list()
  return call("blocks.list", {})
end
local lens_defs = {}

thurm.lens = {}

function thurm.lens.define(id, def)
  local usage = "usage: thurm.lens.define(id, { match = { ... }, title?, icon?, priority?, parse = function(run, lines) ... end })"
  check(type(id) == "string" and id ~= "" and type(def) == "table", usage)
  check(type(def.match) == "table" and #def.match > 0, usage)
  check(type(def.parse) == "function", usage)
  check(def.title == nil or type(def.title) == "string", usage)
  check(def.icon == nil or (type(def.icon) == "string" and def.icon ~= ""), usage)
  check(def.priority == nil or type(def.priority) == "number", usage)
  local patterns = {}
  for i = 1, #def.match do
    check(type(def.match[i]) == "string" and def.match[i] ~= "", usage)
    patterns[i] = def.match[i]
  end
  local prev = lens_defs[id]
  lens_defs[id] = def
  local ok, res = pcall(call, "lenses.define", {
    id = id,
    title = def.title or id,
    icon = def.icon,
    patterns = patterns,
    priority = def.priority or 0,
  })
  if not ok then
    lens_defs[id] = prev
    error(res, 2)
  end
  return res
end

function thurm.lens.undefine(id)
  check(type(id) == "string" and id ~= "", "usage: thurm.lens.undefine(id)")
  local res = call("lenses.undefine", { id = id })
  lens_defs[id] = nil
  return res
end

function thurm.lens.list()
  return call("lenses.list", {})
end

function thurm.lens.get(pane, block_id)
  check(type(pane) == "number", "usage: thurm.lens.get(pane, block_id?)")
  return call("lenses.get", { pane = pane, block_id = block_id })
end

P.set_lens_hook(function(payload)
  if type(payload) ~= "table" or type(payload.lens_id) ~= "string" then
    return
  end
  local def = lens_defs[payload.lens_id]
  if not def or type(def.parse) ~= "function" then
    return
  end
  local run = {
    pane = payload.pane,
    block_id = payload.block_id,
    lens_id = payload.lens_id,
    command = payload.command,
    exit_code = payload.exit_code,
  }
  local ok, nodes = pcall(def.parse, run, payload.lines or {})
  if not ok then
    P.log("error", "lens parse " .. payload.lens_id .. ": " .. tostring(nodes))
    return
  end
  if type(nodes) ~= "table" or #nodes == 0 then
    return
  end
  local title = def.title or payload.lens_id
  local rok, rerr = pcall(function()
    local wire_nodes = walk_widget_nodes(nodes, {}, nil, "usage: lens parse must return nodes array")
    call("lenses.render", {
      pane = payload.pane,
      block_id = payload.block_id,
      lens_id = payload.lens_id,
      title = title,
      nodes = wire_nodes,
    })
  end)
  if not rok then
    P.log("error", "lens render " .. payload.lens_id .. ": " .. tostring(rerr))
  end
end)


local function dispatch_block_interaction(inst, notice_name, payload)
  if inst.closed or block_instances[inst.id] ~= inst then
    return
  end
  if notice_name == "block_invoke_event" then
    if type(inst.def.event) ~= "function" then
      return
    end
    local ok, err = pcall(inst.def.event, inst.state, payload.event, inst.cx)
    if not ok then
      P.log("error", "block event " .. inst.id .. ": " .. tostring(err))
      return
    end
  elseif notice_name == "block_invoke_key" then
    if type(inst.def.key) ~= "function" then
      return
    end
    local ok, err = pcall(inst.def.key, inst.state, payload.key, inst.cx, payload.modifiers)
    if not ok then
      P.log("error", "block key " .. inst.id .. ": " .. tostring(err))
      return
    end
  else
    return
  end
  if inst.closed then
    return
  end
  local rok, rerr = pcall(render_block_instance, inst)
  if not rok then
    P.log("error", "block render " .. inst.id .. ": " .. tostring(rerr))
  end
end

local function drain_block_interactions(inst)
  if inst.dispatching or inst.initializing or inst.closed or block_instances[inst.id] ~= inst then
    return
  end
  inst.dispatching = true
  while not inst.closed and block_instances[inst.id] == inst do
    local q = inst.pending_interactions
    if not q or inst.pending_head > inst.pending_tail then
      break
    end
    local head = inst.pending_head
    local item = q[head]
    q[head] = nil
    head = head + 1
    if head > inst.pending_tail then
      inst.pending_head = 1
      inst.pending_tail = 0
    else
      inst.pending_head = head
    end
    dispatch_block_interaction(inst, item.notice_name, item.payload)
    if not inst.closed and block_instances[inst.id] == inst then
      pcall(call, "blocks.input_ack", {
        id = inst.id,
        generation = inst.generation,
        count = 1,
      })
    end
  end
  inst.dispatching = false
  if inst.closed or block_instances[inst.id] ~= inst then
    inst.pending_interactions = nil
    inst.pending_head = 1
    inst.pending_tail = 0
  end
end

P.set_block_hook(function(notice_name, payload)
  if type(payload) ~= "table" or type(payload.id) ~= "string" then
    return
  end
  local id = payload.id
  if notice_name == "block_invoke_init" then
    local def = block_defs[payload.kind]
    if not def then
      pcall(call, "blocks.init_failed", {
        id = id,
        generation = payload.generation,
        error = "unknown block type " .. tostring(payload.kind),
      })
      return
    end
    local inst = {
      id = id,
      generation = payload.generation,
      kind = payload.kind,
      def = def,
      state = {},
      closed = false,
      initializing = true,
      dispatching = false,
      pending_interactions = {},
      pending_head = 1,
      pending_tail = 0,
      rendering = false,
      render_co = nil,
      render_pending = false,
      saving = false,
      save_co = nil,
      save_pending = false,
    }
    inst.cx = {
      id = id,
      kind = payload.kind,
      pane = payload.pane,
      render = function() render_block_instance(inst) end,
      save = function() save_block_instance(inst) end,
    }
    -- Register before calling def.init so a close arriving while init yields marks inst.closed
    -- and interactions arriving while init yields are queued until init + initial render finish.
    block_instances[id] = inst
    if type(def.init) == "function" then
      local ok, st = pcall(def.init, inst.cx, payload.args, payload.saved)
      if not ok then
        inst.initializing = false
        inst.dispatching = false
        inst.pending_interactions = nil
        inst.pending_head = 1
        inst.pending_tail = 0
        if not inst.closed and block_instances[id] == inst then
          pcall(call, "blocks.init_failed", {
            id = id,
            generation = inst.generation,
            error = tostring(st),
          })
          if block_instances[id] == inst then
            block_instances[id] = nil
          end
        end
        P.log("error", "block init " .. id .. ": " .. tostring(st))
        return
      end
      if inst.closed then
        inst.initializing = false
        inst.dispatching = false
        inst.pending_interactions = nil
        inst.pending_head = 1
        inst.pending_tail = 0
        return
      end
      if st ~= nil then inst.state = st end
    end
    if inst.closed then
      inst.initializing = false
      inst.dispatching = false
      inst.pending_interactions = nil
      inst.pending_head = 1
      inst.pending_tail = 0
      return
    end
    local ok, err = pcall(render_block_instance, inst)
    if not ok then
      P.log("error", "block render " .. id .. ": " .. tostring(err))
    end
    -- Signal ready while inst.initializing is still true so any daemon-buffered startup items
    -- drained during/right after blocks.ready append to the same FIFO before replay begins.
    if not inst.closed and block_instances[id] == inst then
      pcall(call, "blocks.ready", { id = id, generation = inst.generation })
    end
    inst.initializing = false
    if not inst.closed and block_instances[id] == inst then
      drain_block_interactions(inst)
    else
      inst.pending_interactions = nil
      inst.pending_head = 1
      inst.pending_tail = 0
    end
  elseif notice_name == "block_invoke_event" or notice_name == "block_invoke_key" then
    local inst = block_instances[id]
    if not inst or inst.closed then
      return
    end
    if payload.generation ~= nil and inst.generation ~= nil and payload.generation ~= inst.generation then
      return
    end
    local q = inst.pending_interactions
    if q then
      local count = inst.pending_tail - inst.pending_head + 1
      if count < BLOCK_MAX_PENDING_INTERACTIONS then
        local tail = inst.pending_tail + 1
        inst.pending_tail = tail
        q[tail] = {
          notice_name = notice_name,
          payload = payload,
        }
      end
    end
    if inst.initializing or inst.dispatching then
      return
    end
    drain_block_interactions(inst)
  elseif notice_name == "block_invoke_close" then
    local inst = block_instances[id]
    block_instances[id] = nil
    if inst then
      inst.closed = true
      inst.initializing = false
      inst.dispatching = false
      inst.pending_interactions = nil
      inst.pending_head = 1
      inst.pending_tail = 0
      if type(inst.def.unmount) == "function" then
        local ok, err = pcall(inst.def.unmount, inst.state, inst.cx)
        if not ok then
          P.log("error", "block unmount " .. id .. ": " .. tostring(err))
        end
      end
    end
  end
end)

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
  local usage = "usage: thurm.browser.open(url, { id?, pane?, split?, float?, frame?, minimized?, tab?, background?, reuse?, hide_address_bar?, host? })"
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
  check(opts.hide_address_bar == nil or type(opts.hide_address_bar) == "boolean", usage)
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
    hide_address_bar = opts.hide_address_bar,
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
