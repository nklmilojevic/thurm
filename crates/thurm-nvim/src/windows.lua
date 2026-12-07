-- thurm-nvim inside Neovim. Every window a pane shows is external; each tab page keeps one
-- hidden ordinary "anchor" window, so Neovim's own layout never empties. Run once with
-- nvim_exec_lua(chan, cols, rows); returns { first window, its anchor, its tabpage }.
local chan, cols, rows = ...
local api = vim.api
local M = {}
_G.thurm_nvim = M

-- tab page -> its anchor window
local anchors = {}
-- anchors currently scheduled to close on secondary tab teardown
local closing_anchors = {}
-- window -> its logical tabpage (Neovim attaches all external windows to curtab, so
-- api.nvim_win_get_tabpage(external_win) follows curtab rather than the window's own tab)
local win_tabs = {}
-- the window last reported as current
local last
local group = api.nvim_create_augroup('thurm_nvim', {})

local function is_anchor(win)
  if closing_anchors[win] then return true end
  for _, a in pairs(anchors) do
    if a == win then return true end
  end
  return false
end

local function anchor_of(tab)
  local a = anchors[tab]
  if a and api.nvim_win_is_valid(a) then return a end
  anchors[tab] = nil
end

-- A window a pane shows: external, or ordinary and not an anchor (not adopted yet).
local function shown(win)
  if not api.nvim_win_is_valid(win) or is_anchor(win) then return false end
  local c = api.nvim_win_get_config(win)
  return c.external or c.relative == ''
end

local function tab_of(win)
  local t = win_tabs[win]
  if t and api.nvim_tabpage_is_valid(t) then return t end
  if api.nvim_win_is_valid(win) then
    t = api.nvim_win_get_tabpage(win)
    win_tabs[win] = t
    return t
  end
end

function M.tab_of(win)
  return tab_of(win)
end

local function others_shown_in_tab(win, tab)
  if not tab or not api.nvim_tabpage_is_valid(tab) then return false end
  for _, w in ipairs(api.nvim_list_wins()) do
    if w ~= win and shown(w) and tab_of(w) == tab then return true end
  end
  return false
end

local function others_shown_anywhere(win)
  for _, w in ipairs(api.nvim_list_wins()) do
    if w ~= win and shown(w) then return true end
  end
  return false
end

local function other_shown_win(win, exclude_tab)
  for _, w in ipairs(api.nvim_list_wins()) do
    if w ~= win and shown(w) then
      local t = tab_of(w)
      if not exclude_tab or t ~= exclude_tab then
        return w, t
      end
    end
  end
end

local making_anchor = false
local moving_to_tab = false
local rescuing_tabs = false
local rescued_closing = {}
local closing_anchor_tabs = {}
local split_from_override = nil

--- Focuses `win` in Neovim, switching Neovim's active tabpage to `win`'s logical tab first.
function M.focus_win(win)
  if not api.nvim_win_is_valid(win) then return end
  local t = tab_of(win)
  if t and api.nvim_tabpage_is_valid(t) and t ~= api.nvim_get_current_tabpage() then
    pcall(api.nvim_set_current_tabpage, t)
  end
  if api.nvim_win_is_valid(win) then
    pcall(api.nvim_set_current_win, win)
  end
end

--- Sizes external `win` to `w` x `h` cells of text.
function M.size(win, w, h)
  if not shown(win) or not api.nvim_win_get_config(win).external then return end
  w, h = math.max(w, 1), math.max(h, 1)
  -- every resize redraws the window
  if api.nvim_win_get_width(win) == w and api.nvim_win_get_height(win) == h then return end
  api.nvim_win_set_config(win, { width = w, height = h })
end

--- Makes ordinary `win` external at `w` x `h`, giving its tab page an anchor first.
function M.adopt(win, w, h)
  if not shown(win) or api.nvim_win_get_config(win).external then return end
  local tab = tab_of(win)
  if not anchor_of(tab) then
    local buf = api.nvim_create_buf(false, true)
    vim.bo[buf].bufhidden = 'wipe'
    making_anchor = true
    local anchor = api.nvim_open_win(buf, false, { split = 'left', win = win })
    making_anchor = false
    anchors[tab] = anchor
    vim.rpcnotify(chan, 'thurm_anchor', anchor, true)
  end
  vim.rpcnotify(chan, 'thurm_win_tab', win, tab)
  api.nvim_win_set_config(win, { external = true, width = math.max(w, 1), height = math.max(h, 1) })
end

--- Closes `win`, whose pane went away. Unsaved changes stay in its buffer.
function M.close(win)
  if api.nvim_win_is_valid(win) then pcall(api.nvim_win_close, win, true) end
end

--- Splits `win` vertically or horizontally, respecting `before` regardless of splitright/splitbelow.
function M.split_win(win, vertical, before)
  if not api.nvim_win_is_valid(win) then return end
  local target_tab = tab_of(win)
  if target_tab and api.nvim_tabpage_is_valid(target_tab) and target_tab ~= api.nvim_get_current_tabpage() then
    pcall(api.nvim_set_current_tabpage, target_tab)
  end
  local cmd = vertical and 'vsplit' or 'split'
  local split_mod = before and 'aboveleft' or 'belowright'
  local new_win
  split_from_override = win
  local ok, err = pcall(api.nvim_win_call, win, function()
    vim.cmd({ cmd = cmd, mods = { split = split_mod } })
    new_win = api.nvim_get_current_win()
  end)
  split_from_override = nil
  if not ok then error(err) end
  if new_win and api.nvim_win_is_valid(new_win) then
    if target_tab then win_tabs[new_win] = target_tab end
    pcall(api.nvim_set_current_win, new_win)
  end
end

local function expand_tilde(p)
  local home = vim.env.HOME or vim.fn.expand('~')
  if p == '~' then return home end
  if p:sub(1, 2) == '~/' then return home .. p:sub(2) end
  return p
end

--- Opens `path` at optional 1-based `line` in a new split off `win` without Ex/flag parsing.
function M.open_file(win, path, line, vertical, before, cwd)
  if not api.nvim_win_is_valid(win) then return end
  if type(path) ~= 'string' or path == '' then return end
  local target_tab = tab_of(win)
  if target_tab and api.nvim_tabpage_is_valid(target_tab) and target_tab ~= api.nvim_get_current_tabpage() then
    pcall(api.nvim_set_current_tabpage, target_tab)
  end
  local resolved = expand_tilde(path)
  if resolved:sub(1, 1) ~= '/' and type(cwd) == 'string' and cwd ~= '' then
    local base = expand_tilde(cwd)
    if base:sub(-1) == '/' then
      resolved = base .. resolved
    else
      resolved = base .. '/' .. resolved
    end
  end
  local cmd = vertical and 'vsplit' or 'split'
  local split_mod = before and 'aboveleft' or 'belowright'
  local new_win
  split_from_override = win
  local ok, err = pcall(api.nvim_win_call, win, function()
    vim.cmd({ cmd = cmd, mods = { split = split_mod } })
    new_win = api.nvim_get_current_win()
    local buf = vim.fn.bufadd(resolved)
    vim.bo[buf].buflisted = true
    api.nvim_win_set_buf(new_win, buf)
    vim.fn.bufload(buf)
    if type(line) == 'number' and line >= 1 then
      local count = api.nvim_buf_line_count(buf)
      local target_line = math.min(math.max(math.floor(line), 1), math.max(count, 1))
      pcall(api.nvim_win_set_cursor, new_win, { target_line, 0 })
    end
  end)
  split_from_override = nil
  if not ok then error(err) end
  if new_win and api.nvim_win_is_valid(new_win) then
    if target_tab then win_tabs[new_win] = target_tab end
    pcall(api.nvim_set_current_win, new_win)
  end
end

-- What Neovim shows when 'statusline' is empty (its default, with 'ruler').
local default_statusline = '%<%f %h%w%m%r%=%-14.(%l,%c%V%) %P'

local hl_cache = {}
local function hl_attrs(name)
  local a = hl_cache[name]
  if a then return a end
  a = api.nvim_get_hl(0, { name = name, link = false, create = false })
  hl_cache[name] = a
  return a
end
api.nvim_create_autocmd('ColorScheme', { group = group, callback = function() hl_cache = {} end })

-- `str` from nvim_eval_statusline as cells: { { text, width, highlight attributes }, ... },
-- each highlight running from its start byte to the next one's.
local function cells_of(str, highlights)
  local out = {}
  local hl, next_hl = nil, 1
  local byte = 0
  for _, ch in ipairs(vim.fn.split(str, '\\zs')) do
    while highlights[next_hl] and highlights[next_hl].start <= byte do
      hl = hl_attrs(highlights[next_hl].group)
      next_hl = next_hl + 1
    end
    local width = vim.fn.strdisplaywidth(ch)
    if width == 0 and #out > 0 then
      -- A combining character: it belongs to the cell before.
      out[#out][1] = out[#out][1] .. ch
    else
      table.insert(out, { ch, width, hl or vim.empty_dict() })
    end
    byte = byte + #ch
  end
  return out
end

--- The statuslines of `wins` at `widths`: per window, nil when it shows none, else its cells
--- (see cells_of).
--- Note: Neovim sets `w_status_height = 0` on `external = true` windows, so without
--- `ext_messages` stock Neovim's `win_redr_ruler` still renders `'ruler'` on the cmdline
--- `msg_grid` row unless `laststatus == 3` or `noruler` is set. We intentionally do not
--- override `vim.o.ruler` or `vim.o.laststatus` here because Neovim's default `'statusline'`
--- reads `&ruler` and `laststatus == 0`/`1` (single window) rely on the cmdline ruler.
function M.statuslines(wins, widths)
  local ls = vim.o.laststatus
  local out = {}
  local cur_tab = tab_of(api.nvim_get_current_win())
  local count = 0
  for _, w in ipairs(api.nvim_list_wins()) do
    if shown(w) and tab_of(w) == cur_tab then count = count + 1 end
  end
  for i, win in ipairs(wins) do
    local show = api.nvim_win_is_valid(win) and (ls >= 2 or (ls == 1 and count > 1))
    if show then
      local fmt = vim.wo[win].statusline
      if fmt == '' then fmt = default_statusline end
      local ok, r = pcall(api.nvim_eval_statusline, fmt, { winid = win, maxwidth = widths[i], highlights = true })
      if ok then
        out[i] = cells_of(r.str, r.highlights or {})
      else
        out[i] = vim.NIL
      end
    else
      out[i] = vim.NIL
    end
  end
  return out
end

-- The layout node holding `win`: 'row' or 'col', and whether `win` comes first.
local function placement(win)
  local function find(node)
    if node[1] == 'leaf' then return end
    for i, c in ipairs(node[2]) do
      if c[1] == 'leaf' and c[2] == win then return node[1], i == 1 end
      local dir, first = find(c)
      if dir then return dir, first end
    end
  end
  return find(vim.fn.winlayout(api.nvim_tabpage_get_number(api.nvim_win_get_tabpage(win))))
end

-- The window being left: when a window is new, the one that was split. (The alternate window,
-- `winnr('#')`, is the one before that.)
local left
api.nvim_create_autocmd('WinLeave', {
  group = group,
  callback = function()
    if rescuing_tabs then return end
    left = api.nvim_get_current_win()
  end,
})

-- Before the new window is adopted, so its pane opens where Neovim put the window.
api.nvim_create_autocmd('WinNew', {
  group = group,
  callback = function()
    if making_anchor or moving_to_tab then return end
    local win = api.nvim_get_current_win()
    local tab = api.nvim_win_get_tabpage(win)
    if not is_anchor(win) then
      win_tabs[win] = tab
    end
    local dir, first = placement(win)
    if not dir then
      if shown(win) then
        vim.rpcnotify(chan, 'thurm_win_tab', win, tab)
      end
      return
    end
    local from = (split_from_override and api.nvim_win_is_valid(split_from_override)) and split_from_override
      or (left and left ~= win and api.nvim_win_is_valid(left)) and left
      or vim.fn.win_getid(vim.fn.winnr('#'))
    if shown(from) and tab_of(from) then
      tab = tab_of(from)
      win_tabs[win] = tab
    end
    -- Splitting an external window loses its scroll: carry it over.
    if shown(from) and api.nvim_win_get_buf(from) == api.nvim_win_get_buf(win) then
      local view = api.nvim_win_call(from, vim.fn.winsaveview)
      vim.fn.winrestview(view)
    end
    vim.rpcnotify(chan, 'thurm_split', win, dir == 'row', first, shown(from) and from or 0, tab)
  end,
})

local pending = false
local function report()
  pending = false
  local cur = api.nvim_get_current_win()
  if is_anchor(cur) then
    -- Never shown: move on the way <C-w>w or <C-w>W was going.
    local cur_tab = api.nvim_get_current_tabpage()
    local wins = {}
    for _, w in ipairs(api.nvim_list_wins()) do
      if shown(w) and tab_of(w) == cur_tab then table.insert(wins, w) end
    end
    if #wins == 0 then
      wins = vim.tbl_filter(shown, api.nvim_list_wins())
    end
    if #wins == 0 then return end
    local prev = vim.fn.win_getid(vim.fn.winnr('#'))
    local to = (last and shown(last)) and last or wins[1]
    if prev == wins[#wins] then
      to = wins[1]
    elseif prev == wins[1] then
      to = wins[#wins]
    end
    api.nvim_set_current_win(to)
    return
  end
  -- A float shows in the pane it floats over, which keeps the focus.
  if api.nvim_win_get_config(cur).relative ~= '' then
    vim.rpcnotify(chan, 'thurm_float', cur)
    return
  end
  last = cur
  vim.rpcnotify(chan, 'thurm_win', cur)
end

-- After the command that moved, so :windo and the like report once.
local function schedule_report()
  if pending then return end
  pending = true
  vim.schedule(report)
end
api.nvim_create_autocmd('WinEnter', {
  group = group,
  callback = function()
    if moving_to_tab or rescuing_tabs then return end
    schedule_report()
  end,
})

--- Moves `old_win` to a new Neovim tabpage without triggering split/reopen side effects.
function M.move_to_tab(old_win)
  if not api.nvim_win_is_valid(old_win) then return nil end
  local old_tab = tab_of(old_win)
  if not others_shown_in_tab(old_win, old_tab) then return nil end
  local view = api.nvim_win_call(old_win, vim.fn.winsaveview)
  local w = api.nvim_win_get_width(old_win)
  local h = api.nvim_win_get_height(old_win)
  local new_win, new_tab
  moving_to_tab = true
  local ok, err = pcall(function()
    api.nvim_set_current_win(old_win)
    vim.cmd('tab split')
    new_win = api.nvim_get_current_win()
    new_tab = api.nvim_win_get_tabpage(new_win)
    win_tabs[new_win] = new_tab
    M.adopt(new_win, w, h)
    api.nvim_win_call(new_win, function() vim.fn.winrestview(view) end)
    pcall(api.nvim_win_close, old_win, true)
    win_tabs[old_win] = nil
    api.nvim_set_current_win(new_win)
  end)
  moving_to_tab = false
  schedule_report()
  if not ok then error(err) end
  return { new_win, new_tab }
end

-- A picker's prompt in a float, before the picker takes the focus (Snacks draws all its
-- windows first): the daemon gives it a card from the start, so it never shows in its pane.
api.nvim_create_autocmd('BufWinEnter', {
  group = group,
  callback = function(a)
    local win = api.nvim_get_current_win()
    if api.nvim_win_get_buf(win) ~= a.buf or vim.bo[a.buf].buftype ~= 'prompt' then return end
    local config = api.nvim_win_get_config(win)
    if config.relative ~= '' and config.focusable ~= false then
      vim.rpcnotify(chan, 'thurm_picker', win)
    end
  end,
})

-- :q in the very last shown window quits Neovim: make it the tab's only ordinary window first.
-- If Neovim then refuses (unsaved changes), the daemon adopts it again. Secondary tabs keep
-- E37 checking natively and clean up their anchor in WinClosed when :q succeeds.
api.nvim_create_autocmd('QuitPre', {
  group = group,
  callback = function()
    local cur = api.nvim_get_current_win()
    local tab = tab_of(cur)
    local anchor = anchor_of(tab)
    if not anchor or not shown(cur) or others_shown_anywhere(cur) then return end
    local w, h = api.nvim_win_get_width(cur), api.nvim_win_get_height(cur)
    api.nvim_win_set_config(cur, { split = 'left', win = anchor })
    anchors[tab] = nil
    vim.rpcnotify(chan, 'thurm_anchor', anchor, false)
    api.nvim_win_close(anchor, true)
    -- Still here afterwards: Neovim refused to quit (unsaved changes). Back to external.
    vim.schedule(function()
      if api.nvim_win_is_valid(cur) and not api.nvim_win_get_config(cur).external then M.adopt(cur, w, h) end
    end)
  end,
})

-- Closing the last shown window of a secondary tab switches away so Neovim moves external
-- windows off that tabpage, then closes its anchor cleanly without leaving a scratch tab;
-- closing the very last shown window in Neovim reopens it in the same pane.
api.nvim_create_autocmd('WinClosed', {
  group = group,
  callback = function(ev)
    local win = tonumber(ev.match)
    if win then closing_anchors[win] = nil end
    if win and rescued_closing[win] then
      win_tabs[win] = nil
      return
    end
    if vim.v.exiting ~= vim.NIL or moving_to_tab or rescuing_tabs or not shown(win) then
      if win then win_tabs[win] = nil end
      return
    end
    local tab = tab_of(win)
    local other_win, other_tab = other_shown_win(win, tab)
    if last and last ~= win and shown(last) and tab_of(last) ~= tab then
      other_win = last
      other_tab = tab_of(last)
    end
    local has_same_tab = others_shown_in_tab(win, tab)
    local has_any = others_shown_anywhere(win)
    local c = api.nvim_win_get_config(win)
    win_tabs[win] = nil
    if has_same_tab or not c.external then return end
    if has_any then
      local a = anchor_of(tab)
      anchors[tab] = nil
      if a then
        closing_anchors[a] = true
        vim.rpcnotify(chan, 'thurm_anchor', a, false)
      end
      vim.schedule(function()
        local cur_tab = api.nvim_get_current_tabpage()
        local cur_win = api.nvim_get_current_win()
        if cur_tab == tab then
          if other_tab and api.nvim_tabpage_is_valid(other_tab) then
            pcall(api.nvim_set_current_tabpage, other_tab)
          end
          if other_win and api.nvim_win_is_valid(other_win) then
            pcall(api.nvim_set_current_win, other_win)
          end
        elseif not shown(cur_win) then
          if other_win and api.nvim_win_is_valid(other_win) then
            pcall(api.nvim_set_current_win, other_win)
          end
        end
        if a then
          closing_anchors[a] = nil
          if api.nvim_win_is_valid(a) then
            closing_anchor_tabs[tab] = true
            pcall(api.nvim_win_close, a, true)
            closing_anchor_tabs[tab] = nil
          end
        end
      end)
      return
    end
    local buf = api.nvim_win_get_buf(win)
    local view = api.nvim_win_call(win, vim.fn.winsaveview)
    vim.rpcnotify(chan, 'thurm_reopen', win)
    vim.schedule(function()
      if not api.nvim_buf_is_valid(buf) then buf = api.nvim_create_buf(true, false) end
      local new = api.nvim_open_win(buf, true, { external = true, width = c.width, height = c.height })
      if tab and api.nvim_tabpage_is_valid(tab) then
        win_tabs[new] = tab
      end
      api.nvim_win_call(new, function() vim.fn.winrestview(view) end)
    end)
  end,
})

-- :tabclose / :tabonly protection: Neovim attaches all external windows to curtab, so closing a
-- tabpage destroys external windows mapped in `win_tabs` to other logical tabs (and E242 forbids
-- splitting windows inside TabClosedPre). Snapshot other tabs' external windows in TabClosedPre,
-- emit `thurm_reopen` before `win_close` flushes so `daemon.rs` keeps their Thurm panes alive,
-- and reopen them in `TabClosed` (or `vim.schedule` fallback) with `thurm_reopen_to` so each
-- pane rebinds deterministically 1-to-1 to its exact `PaneId`.
local rescued_windows = {}
local rescue_scheduled = false
local anchor_swaps = {}

local function with_hidden(fn)
  local prev = vim.o.hidden
  vim.o.hidden = true
  local ok, err = pcall(fn)
  vim.o.hidden = prev
  if not ok then error(err) end
end

local function restore_rescued()
  rescue_scheduled = false
  if #rescued_windows == 0 and #anchor_swaps == 0 then return end
  local swaps = anchor_swaps
  anchor_swaps = {}
  local list = rescued_windows
  rescued_windows = {}
  rescuing_tabs = true
  local focus_win = nil
  local bufs_to_restore = {}
  local discard_candidates = {}

  -- Reopen rescued windows FIRST (with hidden=true & bufhidden='hide') before detaching
  -- `sw.anchor` from `sw.buf` or deleting discarded buffers, so shared or `bufhidden =
  -- 'delete'/'wipe'` buffers are never wiped before later rescued windows re-attach them.
  with_hidden(function()
    for _, item in ipairs(list) do
      rescued_closing[item.win] = nil
      if item.buf and api.nvim_buf_is_valid(item.buf) and item.bufhidden ~= nil then
        vim.bo[item.buf].bufhidden = 'hide'
        table.insert(bufs_to_restore, { buf = item.buf, bufhidden = item.bufhidden })
      end
      if api.nvim_win_is_valid(item.win) and item.tab and api.nvim_tabpage_is_valid(item.tab) then
        if item.buf and api.nvim_buf_is_valid(item.buf) and api.nvim_win_get_buf(item.win) ~= item.buf then
          pcall(api.nvim_win_set_buf, item.win, item.buf)
          if item.view then
            pcall(api.nvim_win_call, item.win, function() vim.fn.winrestview(item.view) end)
          end
        end
        if item.was_cur then focus_win = item.win end
        vim.rpcnotify(chan, 'thurm_reopen_cancel', item.win)
      elseif item.tab and api.nvim_tabpage_is_valid(item.tab) then
        local buf = item.buf
        if not buf or not api.nvim_buf_is_valid(buf) then
          buf = api.nvim_create_buf(true, false)
        end
        local enter = item.was_cur
        local new_win = api.nvim_open_win(buf, enter, {
          external = true,
          width = math.max(item.width, 1),
          height = math.max(item.height, 1),
        })
        win_tabs[new_win] = item.tab
        if item.view then
          pcall(api.nvim_win_call, new_win, function() vim.fn.winrestview(item.view) end)
        end
        if item.was_cur then focus_win = new_win end
        vim.rpcnotify(chan, 'thurm_reopen_to', item.win, new_win, item.tab)
      else
        if api.nvim_win_is_valid(item.win) then
          win_tabs[item.win] = nil
          pcall(api.nvim_win_close, item.win, true)
        end
        if item.discard_if_closed and item.buf and api.nvim_buf_is_valid(item.buf) then
          table.insert(discard_candidates, item.buf)
        end
        vim.rpcnotify(chan, 'thurm_reopen_cancel', item.win)
      end
    end
    for _, sw in ipairs(swaps) do
      if api.nvim_win_is_valid(sw.anchor) and api.nvim_tabpage_is_valid(sw.tab) then
        local scratch = api.nvim_create_buf(false, true)
        vim.bo[scratch].bufhidden = 'wipe'
        pcall(api.nvim_win_set_buf, sw.anchor, scratch)
      end
    end
    for _, buf in ipairs(discard_candidates) do
      if api.nvim_buf_is_valid(buf) then
        local used = false
        for _, w in ipairs(api.nvim_list_wins()) do
          if api.nvim_win_get_buf(w) == buf then
            used = true
            break
          end
        end
        if not used then
          pcall(api.nvim_buf_delete, buf, { force = true })
        end
      end
    end
  end)

  for _, entry in ipairs(bufs_to_restore) do
    if api.nvim_buf_is_valid(entry.buf) then
      vim.bo[entry.buf].bufhidden = entry.bufhidden
    end
  end

  if focus_win and shown(focus_win) then
    local ft = tab_of(focus_win)
    if ft and api.nvim_tabpage_is_valid(ft) then
      pcall(api.nvim_set_current_tabpage, ft)
      pcall(api.nvim_set_current_win, focus_win)
    end
  elseif last and shown(last) then
    local lt = tab_of(last)
    if lt and api.nvim_tabpage_is_valid(lt) then
      pcall(api.nvim_set_current_tabpage, lt)
      pcall(api.nvim_set_current_win, last)
    end
  else
    local cur = api.nvim_get_current_win()
    if not shown(cur) then
      local cur_tab = api.nvim_get_current_tabpage()
      local fallback
      for _, w in ipairs(api.nvim_list_wins()) do
        if shown(w) and tab_of(w) == cur_tab then
          fallback = w
          break
        end
      end
      if not fallback then
        fallback = vim.tbl_filter(shown, api.nvim_list_wins())[1]
      end
      if fallback then
        pcall(api.nvim_set_current_win, fallback)
      end
    end
  end
  rescuing_tabs = false
  schedule_report()
end

local function may_block_close(buf)
  if not vim.bo[buf].modified then return false end
  local bh = vim.bo[buf].bufhidden
  return not vim.o.hidden or bh == 'delete' or bh == 'wipe' or bh == 'unload'
end

api.nvim_create_autocmd('TabClosedPre', {
  group = group,
  callback = function()
    local closing_tab = api.nvim_get_current_tabpage()
    if closing_anchor_tabs[closing_tab] then return end
    local cur_win = api.nvim_get_current_win()
    local closing_anchor = anchor_of(closing_tab)
    local moved_dirty_to_anchor = false
    local surviving_bufs = {}
    local wins = api.nvim_list_wins()
    for _, w in ipairs(wins) do
      if shown(w) then
        local t = tab_of(w)
        if t and t ~= closing_tab and api.nvim_tabpage_is_valid(t) then
          surviving_bufs[api.nvim_win_get_buf(w)] = true
        end
      end
    end
    local count = 0
    for _, w in ipairs(wins) do
      if shown(w) then
        local c = api.nvim_win_get_config(w)
        if c.external then
          local t = tab_of(w)
          local buf = api.nvim_win_get_buf(w)
          local bh = vim.bo[buf].bufhidden
          local view = api.nvim_win_call(w, vim.fn.winsaveview)
          local width = c.width or api.nvim_win_get_width(w)
          local height = c.height or api.nvim_win_get_height(w)
          if t and t ~= closing_tab and api.nvim_tabpage_is_valid(t) then
            -- Swap out other tabs' buffers so `tabpage_close` never sees their dirty buffers
            -- (preventing spurious E445) and reopen them cleanly in TabClosed.
            local scratch = api.nvim_create_buf(false, true)
            vim.bo[scratch].bufhidden = 'wipe'
            with_hidden(function()
              vim.bo[buf].bufhidden = 'hide'
              pcall(api.nvim_win_set_buf, w, scratch)
              vim.bo[buf].bufhidden = bh
            end)
            rescued_closing[w] = true
            vim.rpcnotify(chan, 'thurm_reopen', w)
            table.insert(rescued_windows, {
              win = w,
              tab = t,
              buf = buf,
              bufhidden = bh,
              width = width,
              height = height,
              view = view,
              was_cur = (w == cur_win or w == last),
            })
            count = count + 1
          elseif t == closing_tab and closing_anchor and may_block_close(buf) then
            local scratch = api.nvim_create_buf(false, true)
            vim.bo[scratch].bufhidden = 'wipe'
            local shared = surviving_bufs[buf] == true
            with_hidden(function()
              vim.bo[buf].bufhidden = 'hide'
              if not shared and not moved_dirty_to_anchor then
                moved_dirty_to_anchor = true
                pcall(api.nvim_win_set_buf, closing_anchor, buf)
                table.insert(anchor_swaps, {
                  anchor = closing_anchor,
                  tab = closing_tab,
                  buf = buf,
                  bufhidden = bh,
                })
              end
              pcall(api.nvim_win_set_buf, w, scratch)
              vim.bo[buf].bufhidden = bh
            end)
            rescued_closing[w] = true
            vim.rpcnotify(chan, 'thurm_reopen', w)
            table.insert(rescued_windows, {
              win = w,
              tab = closing_tab,
              buf = buf,
              bufhidden = bh,
              width = width,
              height = height,
              view = view,
              was_cur = (w == cur_win or w == last),
              discard_if_closed = not shared,
            })
            count = count + 1
          end
        end
      end
    end
    if not rescue_scheduled and count > 0 then
      rescue_scheduled = true
      vim.schedule(restore_rescued)
    end
  end,
})

api.nvim_create_autocmd('TabClosed', {
  group = group,
  callback = function()
    for t, a in pairs(anchors) do
      if not api.nvim_tabpage_is_valid(t) then
        anchors[t] = nil
        closing_anchors[a] = nil
        vim.rpcnotify(chan, 'thurm_anchor', a, false)
      end
    end
    -- For :tabonly, external windows belonging to a closed background tab may still sit on
    -- curtab: close them so only surviving logical tabs' windows remain.
    rescuing_tabs = true
    for _, w in ipairs(api.nvim_list_wins()) do
      if shown(w) then
        local t = win_tabs[w]
        if t and not api.nvim_tabpage_is_valid(t) then
          win_tabs[w] = nil
          pcall(api.nvim_win_close, w, true)
        end
      end
    end
    rescuing_tabs = false
    for w, t in pairs(win_tabs) do
      if not api.nvim_win_is_valid(w) or not api.nvim_tabpage_is_valid(t) then
        win_tabs[w] = nil
      end
    end
    restore_rescued()
  end,
})

-- Normal-mode <expr> keymaps forwarding <C-w> layout actions to Thurm in tiled windows while
-- preserving native Neovim <C-w> behavior inside floating windows and anchors.
local function wincmd_map(lhs, action, dir, fallback)
  vim.keymap.set('n', lhs, function()
    local win = api.nvim_get_current_win()
    local cfg = api.nvim_win_get_config(win)
    if cfg.relative == '' and shown(win) and not is_anchor(win) then
      local count = vim.v.count
      vim.rpcnotify(chan, 'thurm_wincmd', action, dir, win, count)
      return count > 0 and '<Cmd><CR>' or '<Ignore>'
    end
    return '<C-w>' .. fallback
  end, { expr = true, silent = true })
end

wincmd_map('<C-w>h', 'focus', 'h', 'h')
wincmd_map('<C-w>j', 'focus', 'j', 'j')
wincmd_map('<C-w>k', 'focus', 'k', 'k')
wincmd_map('<C-w>l', 'focus', 'l', 'l')
wincmd_map('<C-w><C-h>', 'focus', 'h', '<C-h>')
wincmd_map('<C-w><C-j>', 'focus', 'j', '<C-j>')
wincmd_map('<C-w><C-k>', 'focus', 'k', '<C-k>')
wincmd_map('<C-w><C-l>', 'focus', 'l', '<C-l>')
wincmd_map('<C-w><Left>', 'focus', 'h', '<Left>')
wincmd_map('<C-w><Down>', 'focus', 'j', '<Down>')
wincmd_map('<C-w><Up>', 'focus', 'k', '<Up>')
wincmd_map('<C-w><Right>', 'focus', 'l', '<Right>')

wincmd_map('<C-w>H', 'move', 'h', 'H')
wincmd_map('<C-w>J', 'move', 'j', 'J')
wincmd_map('<C-w>K', 'move', 'k', 'K')
wincmd_map('<C-w>L', 'move', 'l', 'L')

wincmd_map('<C-w>|', 'resize', 'h', '|')
wincmd_map('<C-w>_', 'resize', 'v', '_')
wincmd_map('<C-w><C-_>', 'resize', 'v', '<C-_>')

wincmd_map('<C-w>x', 'swap', '', 'x')
wincmd_map('<C-w><C-x>', 'swap', '', '<C-x>')

wincmd_map('<C-w>r', 'rotate', '', 'r')
wincmd_map('<C-w><C-r>', 'rotate', '', '<C-r>')
wincmd_map('<C-w>R', 'rotate', 'rev', 'R')

wincmd_map('<C-w>=', 'equalize', '', '=')
wincmd_map('<C-w>T', 'tab', '', 'T')

local first = api.nvim_get_current_win()
local first_tab = api.nvim_win_get_tabpage(first)
win_tabs[first] = first_tab
for _, w in ipairs(api.nvim_list_wins()) do
  if w ~= first and shown(w) then
    local t = api.nvim_win_get_tabpage(w)
    win_tabs[w] = t
    vim.rpcnotify(chan, 'thurm_win_tab', w, t)
  end
end
M.adopt(first, cols, rows)
schedule_report()
return { first, anchor_of(first_tab), first_tab }
