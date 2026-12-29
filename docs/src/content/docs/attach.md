---
title: Attach from a terminal
description: Control a persistent pane from a terminal or SSH session.
---

Use a terminal to control a pane without the desktop app:

```sh
thurm list
thurm attach --pane 7
```

For a pane on another host, run the command through SSH with a terminal:

```sh
ssh -t devbox thurm attach --pane 7
```

If the desktop app already has a tunnel to a configured host, you can also use
`thurm --remote devbox attach --pane 7`.

Press **Ctrl-]**, then **d**, to detach. The pane and its process continue to run.
Press **Ctrl-]** twice to send one Ctrl-] to the pane. Ctrl-C goes to the pane.

The command shows the current screen and the output that follows, including
applications that use the alternate screen. The pane follows the size of the attached terminal. Thurm
restores the previous pane size when you detach or the connection closes.

Only one terminal can control a pane at a time. While a terminal is attached,
the desktop app can show output, but its input and resize requests fail. Other commands that
send input also fail. Detach to give control back to the desktop app or scripts.

The command requires an ANSI terminal on both stdin and stdout. It rejects JSON
output, a pane that has exited, and attachment of a pane to itself. The daemon
must already be running. The command restores local terminal settings when you
detach, when the connection fails, and when it handles a termination signal. A
forced kill cannot run this cleanup.

`SIGTSTP` restores the local terminal and releases control of the pane before it
suspends the attachment process. After `SIGCONT`, the command connects again and
loads the current pane screen and terminal size. If another terminal controls the
pane, the connection fails and the local terminal stays restored.

This view shows text, colors, and cursor position. It does not support images,
hyperlinks, mouse reporting, or extended keyboard protocols. It does not send
clipboard requests to the local terminal. Use the desktop app for these functions.
