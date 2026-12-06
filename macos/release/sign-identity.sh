#!/usr/bin/env bash
# Resolve and validate the macOS code-signing identity for macos/build.sh and
# macos/package-dmg.sh. Sourced by those scripts; compatible with macOS /bin/bash 3.2.
#
# Precedence (local builds, distribution=0):
#   1. THURM_SIGN_IDENTITY env var ("-" forces ad-hoc signing)
#   2. First non-empty, non-comment line in macos/.sign-identity ("-" forces ad-hoc)
#   3. Unambiguous valid certificate from the keychain (skipped in CI):
#      - 1 valid "Developer ID Application:" certificate, else
#      - 1 valid "Apple Development:" certificate
#   4. Ad-hoc signing
#
# Distribution builds (distribution=1) never auto-detect and require an explicit
# THURM_SIGN_IDENTITY or macos/.sign-identity resolving unambiguously to a valid
# "Developer ID Application:" certificate.

_sign_trim() {
    local s="${1//$'\r'/}"
    s="${s#"${s%%[![:space:]]*}"}"
    s="${s%"${s##*[![:space:]]}"}"
    printf '%s' "$s"
}

_sign_read_file() {
    local path="$1"
    local line trimmed
    [[ -n "$path" && -f "$path" ]] || return 0
    while IFS= read -r line || [[ -n "$line" ]]; do
        trimmed="$(_sign_trim "$line")"
        [[ -n "$trimmed" ]] || continue
        [[ "$trimmed" != \#* ]] || continue
        printf '%s' "$trimmed"
        return 0
    done < "$path"
}

_sign_is_ci() {
    local val
    for val in "${GITHUB_ACTIONS:-}" "${CI:-}"; do
        case "$(printf '%s' "$val" | tr '[:upper:]' '[:lower:]')" in
            ""|0|false) ;;
            *) return 0 ;;
        esac
    done
    return 1
}

# Sets SIGN_IDENTITY, SIGN_IDENTITY_LABEL, SIGN_IDENTITY_SOURCE, and SIGN_IDENTITY_NOTE.
# Returns non-zero with an error message on stderr when validation fails.
resolve_sign_identity() {
    local sign_file="${1:-}"
    local distribution="${2:-0}"

    SIGN_IDENTITY=""
    SIGN_IDENTITY_LABEL=""
    SIGN_IDENTITY_SOURCE=""
    SIGN_IDENTITY_NOTE=""

    local raw=""
    raw="$(_sign_trim "${THURM_SIGN_IDENTITY:-}")"
    if [[ -n "$raw" ]]; then
        if [[ "$raw" == "-" ]]; then
            SIGN_IDENTITY_SOURCE="adhoc"
            SIGN_IDENTITY_NOTE="forced via THURM_SIGN_IDENTITY=-"
        elif [[ "$raw" == -* ]]; then
            printf 'error: Invalid THURM_SIGN_IDENTITY %s (use '\''-'\'' for ad-hoc signing)\n' "$raw" >&2
            return 1
        else
            SIGN_IDENTITY="$raw"
            SIGN_IDENTITY_LABEL="$raw"
            SIGN_IDENTITY_SOURCE="env"
        fi
    elif [[ -n "$sign_file" && -f "$sign_file" ]]; then
        raw="$(_sign_read_file "$sign_file")"
        if [[ -n "$raw" ]]; then
            if [[ "$raw" == "-" ]]; then
                SIGN_IDENTITY_SOURCE="adhoc"
                SIGN_IDENTITY_NOTE="forced via $(basename "$sign_file")"
            elif [[ "$raw" == -* ]]; then
                printf 'error: Invalid signing identity %s in %s (use '\''-'\'' for ad-hoc signing)\n' "$raw" "$sign_file" >&2
                return 1
            else
                SIGN_IDENTITY="$raw"
                SIGN_IDENTITY_LABEL="$raw"
                SIGN_IDENTITY_SOURCE="file"
            fi
        fi
    fi

    # Strict regex for valid `security find-identity -v -p codesigning` lines.
    # Requiring end-of-line after the closing quote excludes lines with trailing
    # status annotations such as `(CSSMERR_TP_CERT_REVOKED)`.
    local entry_re='^[[:space:]]*[0-9]+\)[[:space:]]+([0-9A-Fa-f]{40})[[:space:]]+"([^"]+)"[[:space:]]*$'

    if [[ "$distribution" == "1" ]]; then
        if [[ -z "$SIGN_IDENTITY" ]]; then
            printf 'error: Set THURM_SIGN_IDENTITY to a Developer ID Application certificate\n' >&2
            return 1
        fi
        if ! command -v security >/dev/null 2>&1; then
            printf 'error: Distribution requires the macOS security tool to verify the signing identity\n' >&2
            return 1
        fi

        local identities=""
        identities="$(security find-identity -v -p codesigning 2>/dev/null)" || identities=""

        local id_upper
        id_upper="$(printf '%s' "$SIGN_IDENTITY" | tr '[:lower:]' '[:upper:]')"

        local seen_hashes=$'\n'
        local any_matches=0
        local dev_id_matches=0
        local matched_sha=""
        local matched_name=""
        local line sha name
        while IFS= read -r line; do
            line="${line//$'\r'/}"
            [[ "$line" =~ $entry_re ]] || continue
            sha="$(printf '%s' "${BASH_REMATCH[1]}" | tr '[:lower:]' '[:upper:]')"
            name="${BASH_REMATCH[2]}"
            [[ "$seen_hashes" == *$'\n'"$sha"$'\n'* ]] && continue
            seen_hashes="${seen_hashes}${sha}"$'\n'

            if [[ "$id_upper" == "$sha" || "$name" == *"$SIGN_IDENTITY"* ]]; then
                any_matches=$((any_matches + 1))
                if [[ "$name" == "Developer ID Application:"* ]]; then
                    dev_id_matches=$((dev_id_matches + 1))
                    matched_sha="$sha"
                    matched_name="$name"
                fi
            fi
        done <<< "$identities"

        if [[ "$dev_id_matches" -eq 0 ]]; then
            printf 'error: Distribution requires a valid Developer ID Application identity\n' >&2
            return 1
        fi
        if [[ "$any_matches" -gt 1 ]]; then
            printf 'error: Signing identity '\''%s'\'' matches %d valid identities; specify the full name or 40-character SHA-1 hash\n' \
                "$SIGN_IDENTITY" "$any_matches" >&2
            return 1
        fi

        SIGN_IDENTITY="$matched_sha"
        SIGN_IDENTITY_LABEL="$matched_name"
        return 0
    fi

    # Local build: explicit identity (env or file) or explicit ad-hoc ("-") already decided.
    if [[ -n "$SIGN_IDENTITY_SOURCE" ]]; then
        return 0
    fi

    if _sign_is_ci; then
        SIGN_IDENTITY_SOURCE="adhoc"
        SIGN_IDENTITY_NOTE="CI environment; skipping keychain auto-detection"
        return 0
    fi

    if ! command -v security >/dev/null 2>&1; then
        SIGN_IDENTITY_SOURCE="adhoc"
        SIGN_IDENTITY_NOTE="security tool unavailable"
        return 0
    fi

    local identities=""
    identities="$(security find-identity -v -p codesigning 2>/dev/null)" || identities=""

    local seen_hashes=$'\n'
    local dev_id_count=0
    local dev_id_sha=""
    local dev_id_name=""
    local apple_dev_count=0
    local apple_dev_sha=""
    local apple_dev_name=""
    local line sha name
    while IFS= read -r line; do
        line="${line//$'\r'/}"
        [[ "$line" =~ $entry_re ]] || continue
        sha="$(printf '%s' "${BASH_REMATCH[1]}" | tr '[:lower:]' '[:upper:]')"
        name="${BASH_REMATCH[2]}"
        [[ "$seen_hashes" == *$'\n'"$sha"$'\n'* ]] && continue
        seen_hashes="${seen_hashes}${sha}"$'\n'

        if [[ "$name" == "Developer ID Application:"* ]]; then
            dev_id_count=$((dev_id_count + 1))
            if [[ "$dev_id_count" -eq 1 ]]; then
                dev_id_sha="$sha"
                dev_id_name="$name"
            fi
        elif [[ "$name" == "Apple Development:"* ]]; then
            apple_dev_count=$((apple_dev_count + 1))
            if [[ "$apple_dev_count" -eq 1 ]]; then
                apple_dev_sha="$sha"
                apple_dev_name="$name"
            fi
        fi
    done <<< "$identities"

    if [[ "$dev_id_count" -eq 1 ]]; then
        SIGN_IDENTITY="$dev_id_sha"
        SIGN_IDENTITY_LABEL="$dev_id_name"
        SIGN_IDENTITY_SOURCE="auto"
    elif [[ "$dev_id_count" -gt 1 ]]; then
        SIGN_IDENTITY_SOURCE="adhoc"
        SIGN_IDENTITY_NOTE="found $dev_id_count Developer ID Application identities; set macos/.sign-identity or THURM_SIGN_IDENTITY to choose one"
    elif [[ "$apple_dev_count" -eq 1 ]]; then
        SIGN_IDENTITY="$apple_dev_sha"
        SIGN_IDENTITY_LABEL="$apple_dev_name"
        SIGN_IDENTITY_SOURCE="auto"
    elif [[ "$apple_dev_count" -gt 1 ]]; then
        SIGN_IDENTITY_SOURCE="adhoc"
        SIGN_IDENTITY_NOTE="found $apple_dev_count Apple Development identities; set macos/.sign-identity or THURM_SIGN_IDENTITY to choose one"
    else
        SIGN_IDENTITY_SOURCE="adhoc"
        SIGN_IDENTITY_NOTE="no Developer ID Application or Apple Development identity found; set THURM_SIGN_IDENTITY or macos/.sign-identity for grants that survive rebuilds"
    fi
}
