# Thurm bash integration: OSC 133 prompt marks, OSC 7 working directory.
#
# Capture and remove one-shot program resume handoff variables before user startup files run
# so subshells or multiplexers launched from startup files never inherit them. Untraced: under
# `set -x` (or `SHELLOPTS=xtrace`) a trace would print the ticket.
_thurm_resume_xtrace=""
if [[ $- == *x* ]]; then
  _thurm_resume_xtrace=1
  if [[ $- == *r* ]]; then
    builtin set +x
  else
    { builtin set +x; } 2>/dev/null || builtin set +x
  fi
fi
if [[ -n "${THURM_RESUME_TICKET-}" && -n "${THURM_RESUME_EXEC-}" ]]; then
  _thurm_resume_ticket="$THURM_RESUME_TICKET"
  _thurm_resume_exec="$THURM_RESUME_EXEC"
fi
builtin unset THURM_RESUME_TICKET THURM_RESUME_EXEC THURM_RESUME_INIT
if [[ -n $_thurm_resume_xtrace ]]; then builtin set -x; fi
builtin unset _thurm_resume_xtrace
#
# Bash is started as `bash --rcfile <this file> -i`. Emulate the usual startup files first.
if [[ -n "${THURM_BASH_LOGIN-}" ]]; then
  builtin unset THURM_BASH_LOGIN
  [[ -r /etc/profile ]] && builtin source /etc/profile
  for _thurm_f in ~/.bash_profile ~/.bash_login ~/.profile; do
    if [[ -r "$_thurm_f" ]]; then builtin source "$_thurm_f"; break; fi
  done
  builtin unset _thurm_f
else
  # --rcfile skips the system-wide bashrc too (Debian: bash-completion, command-not-found).
  [[ -r /etc/bash.bashrc ]] && builtin source /etc/bash.bashrc
  [[ -r ~/.bashrc ]] && builtin source ~/.bashrc
fi

if [[ -z "${_THURM_BASH_LOADED-}" ]]; then
  _THURM_BASH_LOADED=1
  _thurm_executing=""
  _thurm_in_prompt=""
  _thurm_ret=0
  # Turns tracing off, the toggle itself unseen where it can be. Tracing must go off even when
  # the redirection fails (restricted bash refuses it, `/dev/null` may not open): the toggle
  # then shows, the token never does. Restricted bash skips the redirection, not to print
  # its refusal at every prompt.
  _thurm_untrace() {
    if [[ $- == *r* ]]; then
      builtin set +x
    else
      { builtin set +x; } 2>/dev/null || builtin set +x
    fi
  }

  # Proves to Thurm that the $PATH report comes from this shell, not from program output.
  # Kept out of the environment of the programs the shell runs.
  # Untraced: under `set -x` (or `bash -x`) the trace would print the token.
  _thurm_token_xtrace=""
  if [[ $- == *x* ]]; then _thurm_token_xtrace=1; _thurm_untrace; fi
  _thurm_token=${THURM_SHELL_TOKEN-}
  builtin unset THURM_SHELL_TOKEN
  if [[ -n $_thurm_token_xtrace ]]; then builtin set -x; fi
  builtin unset _thurm_token_xtrace

  # Make the bundled `thurm` CLI reachable (appended, so an installed one wins).
  if [[ -n "${THURM_BIN_DIR-}" && ":$PATH:" != *":$THURM_BIN_DIR:"* ]]; then
    export PATH="$PATH:$THURM_BIN_DIR"
  fi
  # Clipboard tools that reach the app's clipboard: first on PATH, after the startup files
  # above and prompt hooks (direnv, mise) made their changes; off it when those set a display.
  _thurm_ensure_clip_shims() {
    [[ -n "${THURM_CLIP_SHIMS-}" ]] || return 0
    # Restricted bash forbids changing PATH once startup files finish.
    [[ $- == *r* ]] && return 0
    # Guard empty or unset PATH before toggling nocasematch or referencing $PATH under set -u.
    if [[ -z "${PATH-}" ]]; then
      [[ -z "${DISPLAY-}${WAYLAND_DISPLAY-}" ]] && export PATH="$THURM_CLIP_SHIMS"
      return 0
    fi
    # Bash < 4.4 checks `==` case-insensitively under `nocasematch` while `//` stays
    # case-sensitive (hanging the loop below); 4.4+ would strip differently-cased entries.
    local _thurm_ncm=0
    if builtin shopt -q nocasematch 2>/dev/null; then
      _thurm_ncm=1
      builtin shopt -u nocasematch
    fi
    local _thurm_p=":$PATH:"
    # Again until none is left: two entries side by side share the colon between them.
    while [[ "$_thurm_p" == *":$THURM_CLIP_SHIMS:"* ]]; do
      _thurm_p=${_thurm_p//":$THURM_CLIP_SHIMS:"/:}
    done
    _thurm_p=${_thurm_p#:}
    _thurm_p=${_thurm_p%:}
    if [[ -z "${DISPLAY-}${WAYLAND_DISPLAY-}" ]]; then
      # Nothing left but an empty entry (the current directory), as in PATH=: — kept.
      if [[ -n "$_thurm_p" || ":$PATH:" == *"::"* ]]; then
        _thurm_p="$THURM_CLIP_SHIMS:$_thurm_p"
      else
        _thurm_p=$THURM_CLIP_SHIMS
      fi
    elif [[ -z "$_thurm_p" && ":$PATH:" != *"::"* ]]; then
      # A display, and nothing but the shims on PATH: keep PATH rather than leaving PATH=""
      # (which searches only the current working directory).
      _thurm_p=$PATH
    fi
    if [[ "$_thurm_p" != "$PATH" ]]; then
      export PATH="$_thurm_p"
    fi
    if (( _thurm_ncm )); then builtin shopt -s nocasematch; fi
  }
  _thurm_ensure_clip_shims

  _thurm_urlencode() {
    local LC_ALL=C s="$1" out="" hex="" c i
    local len=${#s}
    for (( i = 0; i < len; i++ )); do
      c="${s:i:1}"
      case "$c" in
        [a-zA-Z0-9/._~-]) out+="$c" ;;
        *)
          builtin printf -v hex '%02X' "'$c"
          out+="%${hex: -2}"
          ;;
      esac
    done
    _thurm_encoded="$out"
  }

  _thurm_prompt_start() {
    _thurm_ret=$?
    _thurm_in_prompt=1
    # The prompt commands after this one still see the command's status.
    return "$_thurm_ret"
  }

  # $PATH for Thurm's tab completion (only when it changed). Untraced, like the token's capture.
  _thurm_report_path() {
    local xtrace=""
    if [[ $- == *x* ]]; then xtrace=1; _thurm_untrace; fi
    if [[ -n "$_thurm_token" && "$PATH" != "${_thurm_last_path-}" ]]; then
      builtin printf '\e]633;P;ThurmPath=%s:%s\a' "$_thurm_token" "${PATH//;/\\x3b}"
      _thurm_last_path=$PATH
    fi
    if [[ -n $xtrace ]]; then builtin set -x; fi
  }

  _thurm_prompt_end() {
    if [[ -n "$_thurm_executing" ]]; then
      builtin printf '\e]133;D;%s\a' "$_thurm_ret"
    fi
    _thurm_executing=""
    _thurm_ensure_clip_shims
    local _thurm_encoded=""
    _thurm_urlencode "$PWD"
    builtin printf '\e]7;file://%s%s\a' "$HOSTNAME" "$_thurm_encoded"
    _thurm_report_path
    # The ticket is a bearer secret: untraced under a `set -x` from .bashrc (tested by
    # substitution, which a trace shows instead of the value). The helper runs in a subshell
    # that turns tracing off for itself, so this shell's own xtrace is never touched: Ctrl-C
    # on the resumed job unwinds this function, and nothing after the job would run to turn
    # tracing back on. The ticket is marked used before the job starts; an interrupt leaves
    # the clearing to the next prompt, which never tries it again.
    if [[ -n "${_thurm_resume_ticket:+1}" && -n "${_thurm_resume_exec:+1}" ]]; then
      if [[ -z "${_thurm_resume_started-}" ]]; then
        _thurm_resume_started=1
        # A failed resume (gone program, unreachable daemon) must not end the shell under
        # `set -e`: the prompt still comes.
        (
          builtin set +x
          builtin exec "$_thurm_resume_exec" --exec-resume "$_thurm_resume_ticket"
        ) || :
      fi
      builtin unset _thurm_resume_ticket _thurm_resume_exec _thurm_resume_started
    fi
    builtin printf '\e]133;A\a'
    if [[ "$PS1" != *'133;B'* ]]; then
      PS1="${PS1}"'\[\e]133;B\a\]'
    fi
    _thurm_in_prompt=""
  }

  _thurm_preexec() {
    [[ -n "$_thurm_in_prompt" || -n "${COMP_LINE-}" ]] && return
    # The DEBUG trap also fires for PROMPT_COMMAND itself: not a command (an empty Enter
    # would otherwise report one, with the previous exit status).
    [[ "${BASH_COMMAND-}" == _thurm_prompt_start* ]] && return
    # Bash 5.1+ can append entries to the PROMPT_COMMAND array after _thurm_prompt_end.
    if [[ -z "${bash_preexec_imported-}${__bp_imported-}" ]] && (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
      local _thurm_pc
      for _thurm_pc in "${PROMPT_COMMAND[@]}"; do
        [[ -n "$_thurm_pc" && "${BASH_COMMAND-}" == "$_thurm_pc" ]] && return
      done
    fi
    # Repair even if an earlier hook ran after _thurm_prompt_end (including compound
    # PROMPT_COMMAND entries or bash-preexec hooks).
    _thurm_ensure_clip_shims
    if [[ -z "$_thurm_executing" ]]; then
      _thurm_executing=1
      # The command line (bash-preexec's, else the first command), which names the program
      # it starts.
      local line=${1-${BASH_COMMAND-}}
      line=${line%%$'\n'*}
      line=${line//\\/\\\\}
      line=${line//;/\\x3b}
      line=${line//[[:cntrl:]]/ }
      builtin printf '\e]633;E;%s\a' "$line"
      builtin printf '\e]133;C\a'
    fi
  }

  if [[ -n "${bash_preexec_imported-}${__bp_imported-}" ]]; then
    # bash-preexec (atuin, starship...) owns the DEBUG trap: take part in it instead.
    # Its dispatcher has run by the time a precmd hook does: the command's status is the
    # one it saved.
    _thurm_bp_prompt_start() {
      _thurm_ret=${__bp_last_ret_value-$?}
      _thurm_in_prompt=1
    }
    precmd_functions=(_thurm_bp_prompt_start "${precmd_functions[@]}" _thurm_prompt_end)
    preexec_functions+=(_thurm_preexec)
  else
    if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
      # bash 5.1+ runs every element of a PROMPT_COMMAND array (systemd's OSC 3008 profile
      # script appends one): the prompt ends after the last, or the DEBUG trap takes the
      # later ones for the user's command.
      PROMPT_COMMAND[0]="_thurm_prompt_start${PROMPT_COMMAND[0]:+;${PROMPT_COMMAND[0]}}"
      PROMPT_COMMAND+=(_thurm_prompt_end)
    else
      PROMPT_COMMAND="_thurm_prompt_start${PROMPT_COMMAND:+;$PROMPT_COMMAND};_thurm_prompt_end"
    fi
    # Keep a DEBUG trap the user's config set, running it first so it still sees the
    # previous command's $?.
    _thurm_prev_debug=$(builtin trap -p DEBUG)
    _thurm_prev_debug=${_thurm_prev_debug#"trap -- '"}
    _thurm_prev_debug=${_thurm_prev_debug%"' DEBUG"}
    _thurm_prev_debug=${_thurm_prev_debug//"'\\''"/"'"}
    if [[ -n "$_thurm_prev_debug" ]]; then
      _thurm_debug() {
        builtin eval "$_thurm_prev_debug"
        _thurm_preexec
      }
      builtin trap '_thurm_debug' DEBUG
    else
      builtin trap '_thurm_preexec' DEBUG
    fi
  fi

  # Opt-in ACP chat interception for interactive agent CLIs (`THURM_ACP_AUTO=1`).
  # Bypassed whenever `THURM_PLAIN=1`, stdin/stdout is not a TTY, or the CLI is listed
  # in `THURM_ACP_KEEP_TUI`.
  _thurm_acp_dispatch() {
    local cli="$1"
    shift
    if [[ "${THURM_ACP_AUTO-}" != 1 || "${THURM_PLAIN-}" == 1 || ! -t 0 || ! -t 1 ]]; then
      command "$cli" "$@"
      return $?
    fi
    local _thurm_keep="${THURM_ACP_KEEP_TUI-}"
    if [[ ",${_thurm_keep// /,}," == *",$cli,"* ]]; then
      command "$cli" "$@"
      return $?
    fi
    if command -v thurm >/dev/null 2>&1; then
      # `thurm acp --typed` opens the ACP pane itself and execs the native CLI on
      # unavailable/unsupported daemon states; return its status unchanged.
      command thurm acp "$cli" --typed="$cli" -- "$@"
      return $?
    else
      command "$cli" "$@"
    fi
  }

  if [[ "${THURM_ACP_AUTO-}" == 1 && "${THURM_PLAIN-}" != 1 ]]; then
    for _thurm_cli in claude codex copilot agy; do
      if ! declare -F "$_thurm_cli" >/dev/null 2>&1; then
        case "$_thurm_cli" in
          claude) function claude { _thurm_acp_dispatch claude "$@"; } ;;
          codex) function codex { _thurm_acp_dispatch codex "$@"; } ;;
          copilot) function copilot { _thurm_acp_dispatch copilot "$@"; } ;;
          agy) function agy { _thurm_acp_dispatch agy "$@"; } ;;
        esac
      fi
    done
    builtin unset _thurm_cli
  fi
fi
