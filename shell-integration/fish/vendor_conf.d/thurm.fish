# Thurm fish integration: OSC 133 prompt marks, OSC 7 working directory.
if set -q THURM_ORIG_XDG_DATA_DIRS
    if test -n "$THURM_ORIG_XDG_DATA_DIRS"
        set -gx XDG_DATA_DIRS $THURM_ORIG_XDG_DATA_DIRS
    else
        set -e XDG_DATA_DIRS
    end
    set -e THURM_ORIG_XDG_DATA_DIRS
end

# One-shot program resume after a restart (Thurm session restore): scrub any inherited
# handoff variables before config.fish runs so nothing it starts inherits them. Untraced:
# with $fish_trace set, tracing stays off for this block.
begin
    set -l fish_trace
    set -e THURM_RESUME_TICKET THURM_RESUME_EXEC THURM_RESUME_INIT
end

if status is-interactive; and not set -q __thurm_fish_loaded
    set -g __thurm_fish_loaded 1
    # Proves to Thurm that the $PATH report comes from this shell, not from program output.
    # Kept out of the environment of the programs the shell runs.
    # Untraced: with $fish_trace set the trace would print the token (an empty local turns
    # tracing off for this block only).
    begin
        set -l fish_trace
        set -g __thurm_token "$THURM_SHELL_TOKEN"
        set -e THURM_SHELL_TOKEN
    end

    # Make the bundled `thurm` CLI reachable (appended, so an installed one wins).
    if set -q THURM_BIN_DIR; and not contains -- $THURM_BIN_DIR $PATH
        set -gx PATH $PATH $THURM_BIN_DIR
    end
    # Clipboard tools that reach the app's clipboard: first on PATH at the first prompt, once
    # config.fish (which runs after this file) has made its changes; off it when that set a
    # display.
    function __thurm_report_path
        # $PATH for Thurm's tab completion (only when it changed). Untraced, like the token's
        # capture.
        begin
            set -l fish_trace
            set -l path (string join : -- $PATH)
            if test -n "$__thurm_token"; and test "$path" != "$__thurm_last_path"
                printf '\e]633;P;ThurmPath=%s:%s\a' $__thurm_token (string replace -a ';' '\\x3b' -- $path)
                set -g __thurm_last_path $path
            end
        end
    end
    if set -q THURM_CLIP_SHIMS; and test -n "$THURM_CLIP_SHIMS"; and not string match -q '*:*' -- "$THURM_CLIP_SHIMS"
        function __thurm_ensure_clip_shims
            set -q THURM_CLIP_SHIMS; and test -n "$THURM_CLIP_SHIMS"; and not string match -q '*:*' -- "$THURM_CLIP_SHIMS"; or return
            # Compared as text: the path may hold characters a pattern would read as a glob.
            set -l rest
            set -l found 0
            set -l dup 0
            for p in $PATH
                if test "$p" = "$THURM_CLIP_SHIMS"
                    if test "$found" = 0
                        set found 1
                    else
                        set dup 1
                    end
                else
                    set -a rest $p
                end
            end
            if test -z "$DISPLAY$WAYLAND_DISPLAY"
                if test "$found" = 0; or test "$dup" = 1; or test "$PATH[1]" != "$THURM_CLIP_SHIMS"
                    set -gx PATH $THURM_CLIP_SHIMS $rest
                end
            else if test "$found" = 1; and set -q rest[1]
                # With a display and nothing but the shims on PATH, keep PATH rather than leaving
                # PATH="" (which searches only the current working directory).
                set -gx PATH $rest
            end
        end
        function __thurm_clip_shims --on-event fish_prompt
            # Re-register prompt and preexec handlers after config.fish finishes loading so
            # startup direnv/mise handlers (including eval_after_arrow preexec hooks) run first.
            functions -e __thurm_clip_shims
            function __thurm_clip_shims --on-event fish_prompt
                __thurm_ensure_clip_shims
                set -q __thurm_resuming; or __thurm_report_path
            end
            if not functions -q __thurm_clip_shims_preexec
                function __thurm_clip_shims_preexec --on-event fish_preexec
                    __thurm_ensure_clip_shims
                end
            end
            __thurm_ensure_clip_shims
            set -q __thurm_resuming; or __thurm_report_path
        end
    end

    function __thurm_prompt --on-event fish_prompt
        # A restore's resume runs the prompt handlers ahead of the program: not a prompt yet.
        set -q __thurm_resuming; and return
        if functions -q __thurm_ensure_clip_shims
            __thurm_ensure_clip_shims
        end
        printf '\e]7;file://%s%s\a' $hostname (string escape --style=url -- $PWD)
        __thurm_report_path
        # fish redraws its prompt on resize: Thurm clears the old one first (no copies).
        printf '\e]133;A;redraw=1\a'
    end

    function __thurm_preexec --on-event fish_preexec
        # The command line (its first), which names the program it starts: an alias's too.
        set -l line (string split -m1 \n -- $argv[1])[1]
        set line (string replace -a '\\' '\\\\' -- $line | string replace -a ';' '\\x3b' | string replace -ra '[\x00-\x1f]' ' ')
        printf '\e]633;E;%s\a' "$line"
        printf '\e]133;C\a'
    end

    function __thurm_postexec --on-event fish_postexec
        printf '\e]133;D;%s\a' $status
    end
end

# Run by the `-C` command Thurm starts a restored fish with, which sets `__thurm_resume_ready`
# and sources this file again after config.fish. It runs as a top-level command there: fish
# hands such a job the terminal (its process group in the foreground, the terminal's own modes)
# in every job-control mode, which it never does for a job an event handler starts, and it comes
# before fish's first prompt queries the terminal, whose answers would otherwise be read as
# input. The prompt handlers config.fish registered (direnv's, mise's) run first, so the program
# is looked up on the PATH they make; they run again at the first prompt. Thurm's own prompt
# mark waits for that prompt: the program's output is not a prompt to clear on resize.
if status is-interactive; and set -q __thurm_resume_ready
    set -e __thurm_resume_ready
    set -l __thurm_do_resume 0
    begin
        set -l fish_trace
        set -e __thurm_resume_ticket __thurm_resume_exec
        if set -q __thurm_resume_file; and test -n "$__thurm_resume_file"
            set -l rf $__thurm_resume_file
            set -e __thurm_resume_file
            if test -f "$rf"; and not test -L "$rf"
                set -l IFS
                set -l ticket
                set -l exec
                begin
                    read -z ticket
                    read -z exec
                end < "$rf"
                command rm -f -- "$rf"
                if test -n "$ticket"; and test -n "$exec"
                    set -g __thurm_resume_ticket "$ticket"
                    set -g __thurm_resume_exec "$exec"
                end
            end
        else
            set -e __thurm_resume_file
        end
        if test -n "$__thurm_resume_ticket"; and test -n "$__thurm_resume_exec"
            set __thurm_do_resume 1
        else
            set -e __thurm_resume_ticket __thurm_resume_exec
        end
    end
    if test "$__thurm_do_resume" = 1
        set -g __thurm_resuming 1
        emit fish_prompt
        set -e __thurm_resuming
        # config.fish prompt handlers (direnv, mise) ran after __thurm_clip_shims on the first
        # prompt and may have replaced PATH before the resumed program starts.
        if functions -q __thurm_ensure_clip_shims
            __thurm_ensure_clip_shims
        end
        # Its own process group, as for a command typed at a prompt, so Ctrl-Z stops it (fish
        # treats a `-C` command as non-interactive in its default job-control mode).
        set -l jc none
        status is-interactive-job-control; and set jc interactive
        status is-full-job-control; and set jc full
        status job-control full
        printf '\e]133;C\a'
        # Its own evaluation: a job ended by Ctrl-C or Ctrl-\ cancels the rest of the evaluation
        # it runs in, which must not be this one (the mark and the job-control mode after it).
        # Untraced, and expanding the two variables only inside the fixed eval string.
        begin
            set -l fish_trace
            set -l ticket $__thurm_resume_ticket
            set -l exec $__thurm_resume_exec
            set -e __thurm_resume_ticket __thurm_resume_exec
            builtin eval 'command $exec --exec-resume $ticket'
        end
        printf '\e]133;D;%s\a' $status
        status job-control $jc
    end
end

# Opt-in ACP chat interception for interactive agent CLIs (`THURM_ACP_AUTO=1`).
# Uses native fish functions (no POSIX quoting or eval). Bypassed when
# `THURM_PLAIN=1`, stdin/stdout is not a TTY, or the CLI is in `THURM_ACP_KEEP_TUI`.
if status is-interactive; and test "$THURM_ACP_AUTO" = 1; and test "$THURM_PLAIN" != 1
    function __thurm_acp_dispatch
        set -l cli $argv[1]
        set -e argv[1]
        if test "$THURM_ACP_AUTO" != 1; or test "$THURM_PLAIN" = 1; or not isatty stdin; or not isatty stdout
            command env -- $cli $argv
            return $status
        end
        if set -q THURM_ACP_KEEP_TUI
            set -l keep (string split -n ',' -- (string replace -a ' ' ',' -- "$THURM_ACP_KEEP_TUI"))
            if contains -- $cli $keep
                command env -- $cli $argv
                return $status
            end
        end
        if command -sq thurm
            command thurm acp $cli --typed=$cli -- $argv
            return $status
        else
            command env -- $cli $argv
        end
    end

    for __thurm_cli in claude codex copilot agy
        if not functions -q $__thurm_cli
            switch $__thurm_cli
                case claude
                    function claude --wraps claude
                        __thurm_acp_dispatch claude $argv
                    end
                case codex
                    function codex --wraps codex
                        __thurm_acp_dispatch codex $argv
                    end
                case copilot
                    function copilot --wraps copilot
                        __thurm_acp_dispatch copilot $argv
                    end
                case agy
                    function agy --wraps agy
                        __thurm_acp_dispatch agy $argv
                    end
            end
        end
    end
    set -e __thurm_cli
end
