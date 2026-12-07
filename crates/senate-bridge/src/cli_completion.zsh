#compdef senate
function _clap_dynamic_completer_senate() {
    local _CLAP_COMPLETE_INDEX=$(expr $CURRENT - 1)
    local _CLAP_IFS=$'\n'

    local completions=("${(@f)$( \
        _CLAP_IFS="$_CLAP_IFS" \
        _CLAP_COMPLETE_INDEX="$_CLAP_COMPLETE_INDEX" \
        SENATE_COMPLETE="zsh" \
        senate -- "${words[@]}" 2>/dev/null \
    )}")

    if [[ -n $completions ]]; then
        local cur="${words[CURRENT]}"
        if [[ "$cur" == *"::"* ]]; then
            # The committee scope is already typed: strip `committee::` so the
            # menu shows senator names only and inserts directly after `::`.
            local scope="${cur%::*}::"
            local escaped_scope="${${scope//\\/\\\\}//:/\\:}"
            local -a scoped=()
            local completion
            for completion in "${completions[@]}"; do
                if [[ "$completion" == "${escaped_scope}"* ]]; then
                    scoped+=("${completion#${escaped_scope}}")
                else
                    scoped+=("$completion")
                fi
            done
            compset -P '*::'
            [[ -n $scoped ]] && _describe -V 'senators' scoped
            return
        fi

        local -a committees=()
        local -a dirs=()
        local -a other=()
        local completion cname cdesc
        for completion in "${completions[@]}"; do
            if [[ "$completion" == *"\\:\\:" ]]; then
                committees+=("${completion%\\:\\:}")
            elif [[ "$completion" == *"\\:\\::"* ]]; then
                cname="${completion%%\\:\\::*}"
                cdesc="${completion#*\\:\\::}"
                committees+=("$cname:$cdesc")
            elif [[ "$completion" == */ || "$completion" == */:* ]]; then
                local value="${completion%%:*}"
                local dir_no_slash="${value%/}"
                if [[ "$completion" == *:* ]]; then
                    local desc="${completion#*:}"
                    dirs+=("$dir_no_slash:$desc")
                else
                    dirs+=("$dir_no_slash")
                fi
            else
                other+=("$completion")
            fi
        done
        [[ -n $committees ]] && _describe -V 'committees' committees -S '::' -r ':'
        [[ -n $dirs ]] && _describe -V 'values' dirs -S '/' -r '/'
        [[ -n $other ]] && _describe -V 'values' other
    fi
}

compdef _clap_dynamic_completer_senate senate
