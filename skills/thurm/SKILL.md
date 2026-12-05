---
name: thurm
description: Drive the Thurm terminal from inside a pane — open tabs and splits, run long commands in a separate pane, read other panes' output, wait for commands or other agents to finish, track multi-step plans in Thurm's live todo checklist, and notify the user. Use when running inside Thurm ($THURM_PANE_ID is set) and you need a second terminal, a dev server, a watcher, a visible multi-step checklist, or to coordinate with another agent.
metadata:
  thurm-stub: "2"
---
<!-- Installed by "thurm skill setup". Remove it with "thurm skill remove". -->

Run `thurm skill show` and follow the guide it prints. The guide comes from the installed
`thurm` CLI, so it describes the commands that version has. If `thurm` isn't on PATH, run
`"$THURM_BIN_DIR/thurm" skill show`.

Use your command tool for short checks. For long commands that need a terminal, use one
background split for related checks. Check the results, then close the pane. Open a new tab
when the user asks for one or the task needs a separate workspace. For multi-step tasks
(3+ steps, or when the user wants to follow progress), track your plan with `thurm todo`.

If the command fails, the installed Thurm predates the guide: start with `thurm info`, then
`thurm --help` and `thurm COMMAND --help`.
