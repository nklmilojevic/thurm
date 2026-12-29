-- workspace-pulse: live sidebar/header badge and inspector panel summarizing Git status,
-- Todo checklist progress, and Agent detection for the active pane.
--
-- Install it by linking this directory into your plugins directory, then reload:
--
--   ln -s "$PWD/examples/plugins/workspace-pulse" ~/.config/thurm/plugins/workspace-pulse
--   thurm reload
--
-- Optional settings in config.toml:
--
--   [plugins.settings]
--   workspace-pulse = { refresh_seconds = 5 }

local BADGE_ID = "pulse-status"
local PANEL_ID = "workspace-pulse"

local refresh_seconds = tonumber(thurm.settings.refresh_seconds) or 5.0
if refresh_seconds < 0.5 then
  refresh_seconds = 0.5
end

local active_pane = nil

local function sanitize_single_line(s, max_bytes)
  if type(s) ~= "string" then
    return ""
  end
  local out = {}
  local bytes = 0
  for _, cp in utf8.codes(s) do
    local is_ctrl = (cp >= 0x00 and cp <= 0x1F) or cp == 0x7F or (cp >= 0x80 and cp <= 0x9F)
    local is_bidi = cp == 0x2028
      or cp == 0x2029
      or (cp >= 0x202A and cp <= 0x202E)
      or (cp >= 0x2066 and cp <= 0x2069)
      or cp == 0x061C
      or cp == 0x200E
      or cp == 0x200F
    local ch
    if is_ctrl or is_bidi then
      ch = " "
    else
      ch = utf8.char(cp)
    end
    if bytes + #ch > max_bytes then
      break
    end
    out[#out + 1] = ch
    bytes = bytes + #ch
  end
  return table.concat(out):gsub("%s+", " "):gsub("^%s*(.-)%s*$", "%1")
end

local function clamp_bytes(s, max_bytes)
  if type(s) ~= "string" then
    return ""
  end
  if #s <= max_bytes then
    return s
  end
  local out = {}
  local bytes = 0
  for _, cp in utf8.codes(s) do
    local ch = utf8.char(cp)
    if bytes + #ch > max_bytes - 3 then
      break
    end
    out[#out + 1] = ch
    bytes = bytes + #ch
  end
  return table.concat(out) .. "..."
end

local function summarize_todos(todo_list)
  local done_count = 0
  local active_count = 0
  local total_count = 0
  local items = {}
  if type(todo_list) == "table" and type(todo_list.groups) == "table" then
    for _, group in ipairs(todo_list.groups) do
      if type(group.items) == "table" then
        for _, item in ipairs(group.items) do
          total_count = total_count + 1
          local status = item.status or "pending"
          if status == "done" then
            done_count = done_count + 1
          elseif status == "active" then
            active_count = active_count + 1
          end
          items[#items + 1] = {
            id = item.id,
            text = item.text or "",
            status = status,
            group = group.title or "",
          }
        end
      end
    end
  end
  local progress = 0.0
  if total_count > 0 then
    progress = math.min(1.0, (done_count + 0.5 * active_count) / total_count)
  end
  return {
    done = done_count,
    active = active_count,
    total = total_count,
    progress = progress,
    items = items,
  }
end

local function safe_toast(text, pane)
  pcall(thurm.ui.toast, text, pane)
end

local function refresh_pane(pane)
  if type(pane) ~= "number" then
    return
  end

  local ok_git, git = pcall(thurm.git.status, pane)
  if not ok_git then
    git = nil
  end

  local ok_todo, todo_list = pcall(thurm.todo.get, pane)
  if not ok_todo then
    todo_list = nil
  end

  local ok_exp, explain = pcall(thurm.agent.explain, pane)
  if not ok_exp then
    explain = nil
  end

  local commits = {}
  if type(git) == "table" then
    local ok_commits, raw_commits = pcall(thurm.git.commits, { pane = pane, limit = 4 })
    if ok_commits and type(raw_commits) == "table" then
      commits = raw_commits
    end
  end

  local todos = summarize_todos(todo_list)

  -- Build compact badge label and semantic tone.
  local badge_parts = {}
  local badge_tone = "neutral"
  if type(git) == "table" and type(git.branch) == "string" and git.branch ~= "" then
    local branch = sanitize_single_line(git.branch, 32)
    local added = tonumber(git.added) or 0
    local removed = tonumber(git.removed) or 0
    if added > 0 or removed > 0 then
      badge_parts[#badge_parts + 1] = string.format("%s (+%d/-%d)", branch, added, removed)
      badge_tone = "warning"
    else
      badge_parts[#badge_parts + 1] = branch
      badge_tone = "accent"
    end
  end
  if todos.total > 0 then
    badge_parts[#badge_parts + 1] = string.format("%d/%d", todos.done, todos.total)
    if todos.done == todos.total and badge_tone == "neutral" then
      badge_tone = "success"
    end
  end

  local agent_status = type(explain) == "table" and type(explain.state) == "table" and explain.state.status or nil
  if agent_status == "NeedsInput" or agent_status == "Error" then
    badge_tone = "danger"
  elseif agent_status == "Working" and badge_tone == "neutral" then
    badge_tone = "accent"
  end

  local badge_text = #badge_parts > 0 and table.concat(badge_parts, " · ") or "idle"
  badge_text = clamp_bytes(sanitize_single_line(badge_text, 64), 64)
  if badge_text == "" then
    badge_text = "pulse"
  end

  local tooltip = string.format(
    "Todos: %d/%d done | Agent: %s",
    todos.done,
    todos.total,
    tostring(agent_status or "none")
  )
  if type(git) == "table" and type(git.branch) == "string" then
    tooltip = "Branch: " .. sanitize_single_line(git.branch, 64) .. " | " .. tooltip
  end

  thurm.ui.badge({
    id = BADGE_ID,
    pane = pane,
    text = badge_text,
    icon = "waveform.path.ecg",
    tone = badge_tone,
    tooltip = clamp_bytes(sanitize_single_line(tooltip, 256), 256),
    target = "both",
    order = 10,
  })

  -- Build list items combining active/pending todos and recent commits.
  local list_items = {}
  for _, item in ipairs(todos.items) do
    if #list_items >= 6 then
      break
    end
    local tone = "neutral"
    if item.status == "done" then
      tone = "success"
    elseif item.status == "active" then
      tone = "accent"
    end
    list_items[#list_items + 1] = {
      id = "todo-" .. tostring(item.id or #list_items + 1),
      title = clamp_bytes(sanitize_single_line(item.text, 256), 256),
      subtitle = item.group ~= "" and clamp_bytes(sanitize_single_line(item.group, 256), 256) or nil,
      badge = item.status,
      icon = item.status == "done" and "checkmark.circle" or "circle",
      tone = tone,
    }
  end
  for _, c in ipairs(commits) do
    if #list_items >= 10 then
      break
    end
    list_items[#list_items + 1] = {
      id = "commit-" .. sanitize_single_line(tostring(c.short_oid or #list_items), 32),
      title = clamp_bytes(sanitize_single_line(c.summary or "", 256), 256),
      subtitle = clamp_bytes(sanitize_single_line(c.author or "", 256), 256),
      badge = sanitize_single_line(tostring(c.short_oid or ""), 32),
      icon = "point.topleft.down.curvedto.point.bottomright.up",
      tone = "neutral",
    }
  end

  local branch_val = (type(git) == "table" and git.branch ~= "" and git.branch) or "not a git repo"
  local diff_val = "clean"
  if type(git) == "table" then
    diff_val = string.format("+%d / -%d", tonumber(git.added) or 0, tonumber(git.removed) or 0)
  else
    diff_val = "n/a"
  end
  local agent_val = agent_status or "none"
  local source_val = (type(explain) == "table" and explain.source and explain.source ~= "" and explain.source) or "none"

  local notes = {
    "### Workspace Pulse",
    "- Pane **" .. tostring(pane) .. "** status refreshed.",
  }
  if type(git) == "table" and type(git.root) == "string" and git.root ~= "" then
    notes[#notes + 1] = "- Repo root: `" .. sanitize_single_line(git.root, 200) .. "`"
  end

  thurm.ui.panel({
    id = PANEL_ID,
    pane = pane,
    title = "Workspace Pulse",
    icon = "waveform.path.ecg",
    order = 1,
    nodes = {
      {
        kind = "section",
        title = "Overview",
        children = {
          {
            kind = "row",
            children = {
              {
                kind = "progress",
                value = todos.progress,
                max = 1.0,
                label = "Todos",
                sublabel = string.format("%d/%d done", todos.done, todos.total),
                style = "ring",
                tone = todos.total > 0 and todos.done == todos.total and "success" or "accent",
              },
              {
                kind = "text",
                text = agent_status == "Working" and "Agent actively working" or "Workspace ready",
                tone = agent_status == "NeedsInput" and "warning" or "neutral",
                style = "caption",
              },
            },
          },
        },
      },
      {
        kind = "section",
        title = "Git & Agent",
        children = {
          {
            kind = "key_value",
            key = "Branch",
            value = clamp_bytes(sanitize_single_line(branch_val, 256), 256),
            tone = type(git) == "table" and "accent" or "neutral",
            monospace = true,
          },
          {
            kind = "key_value",
            key = "Diff",
            value = diff_val,
            tone = type(git) == "table" and ((git.added or 0) + (git.removed or 0) > 0) and "warning" or "neutral",
            monospace = true,
          },
          {
            kind = "key_value",
            key = "Agent",
            value = clamp_bytes(sanitize_single_line(agent_val, 256), 256),
            tone = agent_status == "Working" and "accent" or (agent_status == "Error" and "danger" or "neutral"),
          },
          {
            kind = "key_value",
            key = "Detection",
            value = clamp_bytes(sanitize_single_line(source_val, 256), 256),
            monospace = true,
          },
        },
      },
      {
        kind = "list",
        title = "Todos & Commits",
        empty_text = "No todos or recent commits",
        items = list_items,
      },
      {
        kind = "markdown",
        text = clamp_bytes(table.concat(notes, "\n"), 2048),
      },
      {
        kind = "row",
        children = {
          {
            kind = "button",
            id = "add-todo",
            label = "Add Follow-up Todo",
            icon = "plus.circle",
            style = "primary",
            on_click = function(ev)
              local target = ev.pane or pane
              local ok, res = pcall(thurm.todo.add_item, target, "Follow up on workspace check", "Pulse")
              if ok then
                safe_toast("Added follow-up todo #" .. tostring(res and res.added_id or ""), target)
                pcall(refresh_pane, target)
              else
                safe_toast("Todo error: " .. tostring(res), target)
              end
            end,
          },
          {
            kind = "button",
            id = "explain-agent",
            label = "Explain Agent",
            icon = "sparkles",
            style = "secondary",
            on_click = function(ev)
              local target = ev.pane or pane
              local ok, exp = pcall(thurm.agent.explain, target)
              if ok and type(exp) == "table" then
                local status = exp.state and exp.state.status or "none"
                safe_toast("Agent: " .. tostring(status) .. " (" .. tostring(exp.source or "none") .. ")", target)
              end
              pcall(refresh_pane, target)
            end,
          },
          {
            kind = "button",
            id = "test-scratch-undo",
            label = "Test Scratch Undo",
            icon = "arrow.uturn.backward",
            style = "secondary",
            on_click = function(ev)
              local target = ev.pane or pane
              local scratch = thurm.open({
                command = { "/bin/sh", "-c", "sleep 30" },
                background = true,
                detached = true,
              })
              thurm.close(scratch, { undoable_for_secs = 15 })
              local restored = thurm.undo_close()
              local restored_id = restored[1] and restored[1].id or scratch
              safe_toast("Restored scratch pane " .. tostring(restored_id), target)
              pcall(thurm.close, restored_id)
            end,
          },
        },
      },
    },
  })
end

thurm.on("pane_focused", function(ev)
  local pane = ev.pane and ev.pane.id or ev.id
  if type(pane) == "number" then
    active_pane = pane
    pcall(refresh_pane, pane)
  end
end)

thurm.on("pane_changed", function(ev)
  local pane = ev.pane and ev.pane.id or ev.id
  if type(pane) == "number" then
    if active_pane == nil then
      active_pane = pane
    end
    pcall(refresh_pane, pane)
  end
end)

thurm.on("pane_closed", function(ev)
  local closed_id = ev.id or (ev.pane and ev.pane.id)
  if type(closed_id) ~= "number" then
    return
  end
  if active_pane == closed_id then
    active_pane = nil
  end
  pcall(thurm.ui.badge.clear, BADGE_ID, closed_id)
  pcall(thurm.ui.panel.clear, PANEL_ID, closed_id)
end)

thurm.every(refresh_seconds, function()
  local pane = active_pane or thurm.focused()
  if type(pane) == "number" then
    active_pane = pane
    pcall(refresh_pane, pane)
  end
end)

local initial = thurm.pane or thurm.focused()
if type(initial) == "number" then
  active_pane = initial
  pcall(refresh_pane, initial)
end
