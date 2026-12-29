-- leaf: read documents, review diffs and PRs, sketch on a whiteboard, and open a
-- Kitty-graphics WebKit browser with Leaf (https://github.com/DeepanshuMishraa/leaf).
--
-- Bundled natively with Thurm: activates automatically whenever `leaf` is installed on
-- the host. Disable with `thurm plugin disable leaf`, or override by placing your own
-- plugin at `~/.config/thurm/plugins/leaf`.
--
-- Settings, in config.toml:
--
--   [plugins.settings.leaf]
--   bin = "leaf"                  -- or { "/path/to/leaf" }
--   placement = "auto"            -- "auto" (float over idle shell, split when busy), "split", or "float"
--   ask_key = "cmd+shift+a"       -- false binds none (bound while a document or diff is open)
--   keys = { open = "cmd+shift+o" }

local RECORD_DOC = "leaf/reader"
local RECORD_DIFF = "leaf/diff"
local WAKE = "\27[24~"

local SHELLS = {
  fish = true, zsh = true, bash = true, sh = true, dash = true,
  ksh = true, nu = true, elvish = true, xonsh = true, pwsh = true,
}

local REMOTE_CLIENTS = {
  ssh = true, autossh = true, mosh = true, ["mosh-client"] = true,
}

local settings = thurm.settings or {}
local bin = settings.bin or { "leaf" }
if type(bin) == "string" then
  bin = { bin }
end
local placement = settings.placement or "auto"
local ask_key = settings.ask_key
if ask_key == nil then
  ask_key = "cmd+shift+a"
end

local function trim(s)
  return (tostring(s or ""):gsub("^%s+", ""):gsub("%s+$", ""))
end

local function argv(...)
  local out = {}
  for _, part in ipairs(bin) do
    out[#out + 1] = part
  end
  for i = 1, select("#", ...) do
    local part = select(i, ...)
    if part ~= nil then
      out[#out + 1] = tostring(part)
    end
  end
  return out
end

local function exec_opts(timeout)
  local opts = { timeout = timeout or 15 }
  if type(settings.path) == "string" and settings.path ~= "" then
    opts.env = { PATH = settings.path }
  end
  return opts
end

local function leaf_json(...)
  local r = thurm.exec(argv(...), exec_opts(15))
  if r.timed_out then
    return nil, "leaf timed out"
  end
  if not r.ok then
    local why = trim(r.stderr)
    return nil, why ~= "" and why or "leaf exited with an error"
  end
  local ok, value = pcall(thurm.json.decode, r.stdout or "")
  if not ok or type(value) ~= "table" then
    return nil, "leaf returned invalid JSON"
  end
  return value
end

-- Check whether a pane belongs to this Mac (not a remote host or an ssh pane).
local function local_pane(ctx)
  if ctx.remote then
    thurm.fail("the pane is on " .. ctx.remote .. ", and this plugin runs Leaf on this machine")
  end
  if not ctx.pane then
    return nil, nil
  end
  local ok, info = pcall(thurm.info, ctx.pane)
  if not ok or type(info) ~= "table" then
    return nil, nil
  end
  local fg = info.foreground and info.foreground.name
  if fg and REMOTE_CLIENTS[fg] then
    thurm.fail("the pane runs " .. fg .. ", and this plugin runs Leaf on this machine")
  end
  return ctx.pane, info
end

local function pane_cwd(info)
  if type(info) == "table" and type(info.cwd) == "string" and info.cwd ~= "" then
    return info.cwd
  end
  return os.getenv("HOME")
end

-- OSC 7501 detection --------------------------------------------------------------------------

local function pane_leaf_kind(info)
  if type(info) ~= "table" or info.alive == false then
    return nil
  end
  local fg = type(info.foreground) == "table" and info.foreground.name or nil
  if fg ~= "leaf" then
    return nil
  end
  local programs = info.programs
  if type(programs) ~= "table" then
    return nil
  end
  local kind
  for _, rec in ipairs(programs) do
    if type(rec) == "table" then
      if rec.id == RECORD_DOC then
        kind = "document"
      elseif rec.id == RECORD_DIFF and kind == nil then
        kind = "diff"
      end
    end
  end
  return kind
end

-- Pane id -> "document" | "diff".
local tracked = {}

local function send_raw(pane, text)
  local bytes = { string.byte(text, 1, -1) }
  thurm.request({ Input = { pane = pane, data = bytes } })
end

local function tell(pane, line)
  local clean = tostring(line):gsub("[%c]", " ")
  local ok, err = pcall(send_raw, pane, WAKE .. clean .. "\r")
  if not ok then
    thurm.fail("could not reach the Leaf pane: " .. tostring(err))
  end
end

local function find_reader(ctx, allow_diff)
  local function matches(kind)
    return kind == "document" or (allow_diff and kind == "diff")
  end
  if ctx.pane then
    local ok, info = pcall(thurm.info, ctx.pane)
    if ok and matches(pane_leaf_kind(info)) then
      return ctx.pane
    end
  end
  local ok, panes = pcall(thurm.panes)
  if ok and type(panes) == "table" then
    for _, info in ipairs(panes) do
      if info.id ~= ctx.pane and matches(pane_leaf_kind(info)) then
        return info.id
      end
    end
  end
  return nil
end

-- Opening panes -------------------------------------------------------------------------------

local function open_beside(pane, cwd, command)
  if pane then
    return thurm.split("right", { command = command, cwd = cwd, target = pane })
  end
  return thurm.open({ command = command, cwd = cwd })
end

local function open_over(pane, info, cwd, command)
  local size = info and info.size
  if size and (size.cols or 0) >= 2 and (size.rows or 0) >= 1 then
    return thurm.open({
      command = command,
      cwd = cwd,
      target = pane,
      float = true,
      cells = { cols = size.cols, rows = size.rows, col = 0, row = 0 },
    })
  end
  return open_beside(pane, cwd, command)
end

-- Runs Leaf over the focused pane when it sits at an idle shell (or shows another Leaf
-- document), or splits right when the pane is busy with another program.
local function place(ctx, ...)
  local pane, info = local_pane(ctx)
  local cwd = pane_cwd(info)
  local command = argv(...)
  if not pane or placement == "split" then
    return open_beside(pane, cwd, command)
  end
  if placement == "float" then
    return open_over(pane, info, cwd, command)
  end
  local fg = info and info.foreground and info.foreground.name
  local clean_fg = fg and fg:gsub("^%-", "") or ""
  if clean_fg == "leaf" and pane_leaf_kind(info) ~= nil then
    pcall(tell, pane, "quit")
    return open_over(pane, info, cwd, command)
  end
  if (info and info.at_prompt) or SHELLS[clean_fg] or clean_fg == "" then
    return open_over(pane, info, cwd, command)
  end
  return open_beside(pane, cwd, command)
end

local function popover(ctx, command, cwd)
  local pane = ctx.pane
  return thurm.open({
    command = command,
    cwd = cwd,
    target = pane,
    float = true,
    frame = { 0.22, 0.1, 0.56, 0.62 },
  })
end

-- Palette pickers -----------------------------------------------------------------------------

local function to_pick_items(rows)
  local items = {}
  for i, row in ipairs(rows) do
    local subtitle = type(row.subtitle) == "string" and row.subtitle or ""
    local detail = type(row.detail) == "string" and row.detail or ""
    local shown_detail = detail
    if subtitle ~= "" and detail ~= "" then
      shown_detail = subtitle .. " · " .. detail
    elseif subtitle ~= "" then
      shown_detail = subtitle
    end
    local search_parts = {}
    if subtitle ~= "" then search_parts[#search_parts + 1] = subtitle end
    if type(row.id) == "string" and row.id ~= "" then search_parts[#search_parts + 1] = row.id end
    items[i] = {
      id = row.id,
      title = tostring(row.title or row.id or i),
      detail = shown_detail,
      search_text = #search_parts > 0 and table.concat(search_parts, " ") or nil,
    }
  end
  return items
end

-- Returns (picked_item_or_text, idx_or_nil, fallback_needed).
local function pick_list(opts)
  local ok, value, idx = pcall(thurm.ui.pick, opts)
  if not ok then
    thurm.warn("leaf: picker unavailable (" .. tostring(value) .. "), falling back to terminal picker")
    return nil, nil, true
  end
  return value, idx, false
end

local function ask_from(command, title, placeholder)
  local rows, err = leaf_json(command, "--list")
  if not rows then
    thurm.warn("leaf: could not list " .. command .. ": " .. tostring(err))
    return nil, true
  end
  local items = to_pick_items(rows)
  local picked, _, fallback = pick_list({
    title = title,
    placeholder = placeholder,
    items = items,
  })
  if fallback then
    return nil, true
  end
  return picked and picked.id or nil, false
end

local function pick_document(dir)
  local listing, err = leaf_json("open", "--list", dir, "--recent")
  if not listing then
    thurm.warn("leaf: could not list " .. tostring(dir) .. ": " .. tostring(err))
    return nil, true
  end
  local title = listing.title or dir
  while true do
    if listing.kind == "document" then
      return listing.target, false
    end
    local items = to_pick_items(listing.items or {})
    local picked, idx, fallback = pick_list({
      title = title,
      placeholder = "Filter, or type a path or a link",
      items = items,
      allow_other = true,
    })
    if fallback then
      return nil, true
    end
    if picked == nil then
      return nil, false
    end
    local next_path
    if idx == nil then
      -- Free-text path or URL submitted via allow_other.
      local text = trim(picked)
      if text == "" then
        return nil, false
      end
      if text:match("^[Hh][Tt][Tt][Pp][Ss]?://") then
        return text, false
      end
      local first = text:sub(1, 1)
      local base = (listing.dir or dir):gsub("/$", "")
      next_path = (first == "/" or first == "~") and text or (base .. "/" .. text)
    else
      local id = tostring(picked.id or "")
      if id:sub(1, 4) == "dir:" then
        next_path = id:sub(5)
      else
        return (id:gsub("^open:", "")), false
      end
    end
    local next_listing, next_err = leaf_json("open", "--list", next_path)
    if not next_listing then
      title = tostring(next_err):gsub("^leaf: ", "")
    else
      listing, title = next_listing, next_listing.title or next_path
    end
  end
end

-- Dynamic reader/diff actions -----------------------------------------------------------------

local NO_READER = "no document is open in a Leaf pane; open one with Leaf: Open Document"

local READING_SPECS = {
  {
    name = "leaf.play",
    title = "Read Aloud / Pause",
    command = "play",
    keywords = "leaf read aloud speech tts voice play pause resume listen",
    description = "Read the document aloud from the selection or top of screen; run again to pause.",
  },
  {
    name = "leaf.stop",
    title = "Stop Reading Aloud",
    command = "stop",
    keywords = "leaf read aloud speech tts voice stop silence quiet",
    description = "Stop reading aloud, remembering the current position.",
  },
  {
    name = "leaf.faster",
    title = "Read Faster",
    command = "faster",
    keywords = "leaf read aloud speech tts voice speed rate faster",
    description = "Read aloud a step faster.",
  },
  {
    name = "leaf.slower",
    title = "Read Slower",
    command = "slower",
    keywords = "leaf read aloud speech tts voice speed rate slower",
    description = "Read aloud a step slower.",
  },
  {
    name = "leaf.next_sentence",
    title = "Next Sentence",
    command = "next",
    keywords = "leaf read aloud speech tts voice skip forward next",
    description = "Skip ahead a sentence while reading aloud.",
  },
  {
    name = "leaf.previous_sentence",
    title = "Previous Sentence",
    command = "previous",
    keywords = "leaf read aloud speech tts voice back rewind previous",
    description = "Go back a sentence while reading aloud.",
  },
}

local READING_NAMES = {}
for i, spec in ipairs(READING_SPECS) do
  READING_NAMES[i] = spec.name
end
READING_NAMES[#READING_NAMES + 1] = "leaf.voice"

local active_ask = false
local active_reading = false

local function set_ask_actions(on)
  if on == active_ask then
    return
  end
  active_ask = on
  if on then
    thurm.action{
      name = "leaf.ask",
      title = "Ask Agent About Selection",
      description = "Ask your agent about the selection in a Leaf document or diff.",
      category = "Leaf",
      keywords = "leaf agent claude codex opencode gemini pi selection ask quote explain diff",
      args = {
        type = "object",
        properties = {
          question = { type = "string", description = "Optional question to send directly" },
        },
      },
      run = function(ctx, args)
        local question = type(args) == "table" and args.question or ""
        local reader = find_reader(ctx, true)
        if not reader then
          thurm.fail("no document or diff is open in a Leaf pane")
        end
        tell(reader, "ask " .. question)
        if question == "" then
          thurm.focus(reader)
        end
      end,
    }
    if ask_key then
      thurm.bind(ask_key, "leaf.ask")
    end
  else
    if ask_key then
      pcall(thurm.unbind, ask_key)
    end
    thurm.unaction("leaf.ask")
  end
end

local function set_reading_actions(on)
  if on == active_reading then
    return
  end
  active_reading = on
  if on then
    for _, spec in ipairs(READING_SPECS) do
      thurm.action{
        name = spec.name,
        title = spec.title,
        description = spec.description,
        category = "Leaf",
        keywords = spec.keywords,
        run = function(ctx)
          local reader = find_reader(ctx, false)
          if not reader then
            thurm.fail(NO_READER)
          end
          tell(reader, spec.command)
        end,
      }
    end
    thurm.action{
      name = "leaf.voice",
      title = "Change Voice…",
      description = "Pick who reads aloud, searchable by name, language or gender.",
      category = "Leaf",
      keywords = "leaf voice speech tts language accent picker",
      run = function(ctx)
        local reader = find_reader(ctx, false)
        if not reader then
          thurm.fail(NO_READER)
        end
        local picked, fallback = ask_from(
          "voices",
          "Read aloud in",
          "Search by name, language or gender"
        )
        if picked then
          tell(reader, "voice " .. picked)
          return
        end
        if fallback then
          popover(ctx, argv("voices"))
        end
      end,
    }
  else
    thurm.unaction(READING_NAMES)
  end
end

local function sync_dynamic_actions()
  local has_doc, has_diff = false, false
  for _, kind in pairs(tracked) do
    if kind == "document" then
      has_doc = true
    elseif kind == "diff" then
      has_diff = true
    end
  end
  set_ask_actions(has_doc or has_diff)
  set_reading_actions(has_doc)
end

-- Dither UI toggle & binary detection ---------------------------------------------------------

local dither_on = false
local activated = false

local function probe_leaf()
  local ok, r = pcall(thurm.exec, argv("ui"), exec_opts(5))
  if not ok or type(r) ~= "table" or r.timed_out then
    return false, false
  end
  if r.ok then
    return true, trim(r.stdout) == "dither"
  end
  -- Exit code 127 (or ENOENT) means the `leaf` binary is not installed; any other non-zero
  -- exit means `leaf` exists (for example an older release without `leaf ui`).
  local err = trim(r.stderr):lower()
  if r.code == 127 or err:find("not found", 1, true) or err:find("no such file", 1, true) then
    return false, false
  end
  return true, false
end

local function register_ui_toggle()
  thurm.action{
    name = "leaf.ui",
    title = dither_on and "Dither UI ✓" or "Dither UI (Off)",
    description = dither_on
      and "Dithered look is on. Run to switch to the classic look."
      or "Classic look is on. Run to turn on the dithered look.",
    category = "Leaf",
    keywords = "leaf dither ui look style classic toggle appearance theme",
    run = function()
      local r = thurm.exec(argv("ui", "toggle"), exec_opts(5))
      if not r.ok then
        thurm.fail("could not switch Leaf's look: " .. trim(r.stderr))
      end
      dither_on = not dither_on
      register_ui_toggle()
      return dither_on and "dither" or "classic"
    end,
  }
end

local function resolve_local_path(target, cwd)
  if type(target) ~= "string" or target == "" or target:match("^[%a][%w+.-]*://") then
    return nil
  end
  if target == "~" then
    return os.getenv("HOME")
  end
  if target:sub(1, 2) == "~/" then
    local home = os.getenv("HOME")
    return home and (home .. target:sub(2)) or nil
  end
  if target:sub(1, 1) == "/" then
    return target
  end
  if type(cwd) == "string" and cwd ~= "" then
    return cwd:gsub("/$", "") .. "/" .. target
  end
  return target
end

local function is_directory(path)
  if type(path) ~= "string" or path == "" then
    return false
  end
  local f, why = io.open(path, "r")
  if f then
    f:close()
    return false
  end
  if tostring(why or ""):find("not a regular file", 1, true) then
    local r = thurm.exec({ "test", "-d", path }, exec_opts(5))
    return r.ok == true
  end
  return false
end

-- Static actions ------------------------------------------------------------------------------

local function register_static_actions()
thurm.action{
  name = "leaf.open",
  title = "Open Document…",
  description = "Browse for a PDF, Markdown, EPUB, office file, image or URL and open it in Leaf.",
  category = "Leaf",
  keywords = "leaf pdf markdown epub word powerpoint excel slides spreadsheet read document article book file picker",
  args = {
    type = "object",
    properties = {
      target = { type = "string", description = "Path or URL to open" },
    },
  },
  run = function(ctx, args)
    local target = type(args) == "table" and args.target or ""
    local pane, info = local_pane(ctx)
    local cwd = pane_cwd(info)
    if target == "" then
      local picked, fallback = pick_document(cwd or "/")
      if picked == nil and not fallback then
        return nil
      end
      target = picked or ""
    else
      local resolved = resolve_local_path(target, cwd)
      if resolved and is_directory(resolved) then
        local picked, fallback = pick_document(resolved)
        if picked == nil and not fallback then
          return nil
        end
        target = picked or ""
        if target == "" then
          return { pane = open_beside(pane, resolved, argv("open")) }
        end
      end
    end
    if target == "" then
      return { pane = place(ctx, "open") }
    end
    return { pane = place(ctx, "open", target), target = target }
  end,
}

thurm.action{
  name = "leaf.browser",
  title = "Open Browser",
  description = "Open Leaf's Kitty-graphics WebKit browser in a pane beside this one.",
  category = "Leaf",
  keywords = "leaf browser web webkit safari website url localhost",
  args = {
    type = "object",
    properties = {
      url = { type = "string", description = "Initial URL to open" },
    },
  },
  run = function(ctx, args)
    local pane, info = local_pane(ctx)
    local url = type(args) == "table" and args.url or nil
    if url and url ~= "" then
      return { pane = open_beside(pane, pane_cwd(info), argv("browser", url)) }
    end
    return { pane = open_beside(pane, pane_cwd(info), argv("browser")) }
  end,
}

thurm.action{
  name = "leaf.board",
  title = "Open Whiteboard",
  description = "Start a new whiteboard or open an Excalidraw file in this pane's directory.",
  category = "Leaf",
  keywords = "leaf whiteboard board excalidraw sketch draw diagram canvas",
  args = {
    type = "object",
    properties = {
      target = { type = "string", description = "Optional .excalidraw file path" },
    },
  },
  run = function(ctx, args)
    local target = type(args) == "table" and args.target or nil
    if target and target ~= "" then
      return { pane = place(ctx, "board", target), target = target }
    end
    return { pane = place(ctx, "board") }
  end,
}

thurm.action{
  name = "leaf.diff",
  title = "Review Diff",
  description = "Review the working tree, a revision, a patch, or a GitHub link.",
  category = "Leaf",
  keywords = "leaf diff review pull request patch git changes",
  args = {
    type = "object",
    properties = {
      target = { type = "string", description = "Revision, patch file, or URL" },
    },
  },
  run = function(ctx, args)
    local target = type(args) == "table" and args.target or nil
    if target and target ~= "" then
      return { pane = place(ctx, "diff", target) }
    end
    return { pane = place(ctx, "diff") }
  end,
}

thurm.action{
  name = "leaf.review_staged",
  title = "Review Staged Changes",
  description = "Review what is staged for the next commit.",
  category = "Leaf",
  keywords = "leaf diff staged index commit review",
  run = function(ctx)
    return { pane = place(ctx, "diff", "--staged") }
  end,
}

thurm.action{
  name = "leaf.review_branch",
  title = "Review This Branch",
  description = "Review this branch against its base branch.",
  category = "Leaf",
  keywords = "leaf diff branch pull request pr review",
  run = function(ctx)
    return { pane = place(ctx, "diff", "--branch") }
  end,
}

thurm.action{
  name = "leaf.review_plan",
  title = "Review Plan…",
  description = "Review a Markdown plan block by block.",
  category = "Leaf",
  keywords = "leaf plan review margin spec design agent approve request changes",
  args = {
    type = "object",
    properties = {
      target = { type = "string", description = "Path to the Markdown plan" },
    },
  },
  run = function(ctx, args)
    local target = type(args) == "table" and args.target or ""
    if target == "" then
      local _, info = local_pane(ctx)
      local picked, fallback = pick_document(pane_cwd(info) or "/")
      if picked == nil and not fallback then
        return nil
      end
      target = picked or ""
      if target == "" then
        local entered = thurm.ui.input({ title = "Review Plan", placeholder = "Path to plan.md" })
        target = trim(entered)
        if target == "" then
          return nil
        end
      end
    end
    return { pane = place(ctx, "plan", target), target = target }
  end,
}

thurm.action{
  name = "leaf.review_changes",
  title = "Review Changes",
  description = "Review the working tree file by file from an overview.",
  category = "Leaf",
  keywords = "leaf review margin changes files agent approve request changes overview",
  args = {
    type = "object",
    properties = {
      target = { type = "string", description = "Optional revision or path" },
    },
  },
  run = function(ctx, args)
    local target = type(args) == "table" and args.target or nil
    if target and target ~= "" then
      return { pane = place(ctx, "review", target) }
    end
    return { pane = place(ctx, "review") }
  end,
}

thurm.action{
  name = "leaf.pr",
  title = "Pull Requests & Issues",
  description = "Browse open pull requests and issues, or open a specific PR/issue.",
  category = "Leaf",
  keywords = "leaf pr pull request issue issues github review merge squash rebase checks timeline",
  args = {
    type = "object",
    properties = {
      target = { type = "string", description = "PR number, owner/repo#number, or URL" },
    },
  },
  run = function(ctx, args)
    local target = type(args) == "table" and args.target or nil
    if target and target ~= "" then
      return { pane = place(ctx, "pr", target) }
    end
    return { pane = place(ctx, "pr") }
  end,
}

thurm.action{
  name = "leaf.agent",
  title = "Choose Agent…",
  description = "Pick which installed agent CLI receives questions from Leaf.",
  category = "Leaf",
  keywords = "leaf agent claude codex opencode gemini grok pi cursor default send ask picker",
  run = function(ctx)
    local _, info = local_pane(ctx)
    local picked, fallback = ask_from("agents", "Send questions to", "Search installed agents")
    if picked then
      local r = thurm.exec(argv("agents", "--set", picked), exec_opts(5))
      if not r.ok then
        thurm.fail("could not save the agent: " .. trim(r.stderr))
      end
      return picked
    end
    if fallback then
      popover(ctx, argv("agents"), pane_cwd(info))
    end
  end,
}

thurm.action{
  name = "leaf.reader_font",
  title = "Reader Font…",
  description = "Choose an installed font for reading documents in Leaf.",
  category = "Leaf",
  keywords = "leaf reader font typeface typography terminal",
  run = function(ctx)
    local _, info = local_pane(ctx)
    local picked, fallback = ask_from("font", "Reader font", "Search installed fonts")
    if picked then
      local r = thurm.exec(argv("font", "select", picked), exec_opts(15))
      if not r.ok then
        thurm.fail("could not save the reader font: " .. trim(r.stderr))
      end
      return picked
    end
    if fallback then
      popover(ctx, argv("font", "--pick"), pane_cwd(info))
    end
  end,
}
end

-- Startup & event wiring ----------------------------------------------------------------------

local function activate(initial_dither)
  if activated then
    return
  end
  activated = true
  register_static_actions()
  dither_on = initial_dither == true
  register_ui_toggle()
  if type(settings.keys) == "table" then
    for short, key in pairs(settings.keys) do
      if type(key) == "string" and key ~= "" then
        thurm.bind(key, "leaf." .. short)
      end
    end
  end
end

local available, initial_dither = probe_leaf()
if available then
  activate(initial_dither)
end

local ok_panes, initial_panes = pcall(thurm.panes)
if ok_panes and type(initial_panes) == "table" then
  for _, info in ipairs(initial_panes) do
    local kind = pane_leaf_kind(info)
    if kind then
      if not activated then
        activate(false)
      end
      tracked[info.id] = kind
    end
  end
  sync_dynamic_actions()
end

thurm.on("pane_changed", function(ev)
  local info = ev.pane
  if type(info) ~= "table" or info.id == nil then
    return
  end
  local kind = pane_leaf_kind(info)
  if kind and not activated then
    local ok, dither = probe_leaf()
    activate(ok and dither or false)
  end
  if tracked[info.id] ~= kind then
    tracked[info.id] = kind
    sync_dynamic_actions()
  end
end)

thurm.on("pane_closed", function(ev)
  if ev.id ~= nil and tracked[ev.id] ~= nil then
    tracked[ev.id] = nil
    sync_dynamic_actions()
  end
end)

thurm.on("pane_exited", function(ev)
  local id = ev.pane and ev.pane.id or ev.id
  if id ~= nil and tracked[id] ~= nil then
    tracked[id] = nil
    sync_dynamic_actions()
  end
end)
