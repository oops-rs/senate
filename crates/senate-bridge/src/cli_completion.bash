# Readline replaces only the suffix after a word break. Clap needs the
# complete argument, including adjacent ':' and '=' fragments on Bash 4+.
_senate_complete() {
    local rest=${COMP_LINE:0:COMP_POINT} piece prev='' prefix='' candidate
    local -a words=()
    local i n=0 adjacent
    for ((i=0; i<=COMP_CWORD; i++)); do
        piece=${COMP_WORDS[i]-}
        adjacent=true
        while [[ $rest == [[:space:]]* ]]; do
            rest=${rest:1}
            adjacent=false
        done
        if (( i == COMP_CWORD )); then
            piece=$rest
        else
            rest=${rest#*"$piece"}
        fi
        if (( n > 0 )) && [[ $adjacent == true && ( $piece == [:=]* || $prev == *[:=] ) ]]; then
            words[n-1]+=$piece
        else
            words[n++]=$piece
        fi
        prev=$piece
    done
    # $2 is the text Readline will replace (possibly empty after '::').
    local word=${words[n-1]} quoted=false
    if [[ $word == \""$2" || $word == \'"$2" ]]; then
        # Readline retains the opening quote while replacing its contents.
        word=$2
        words[n-1]=$2
        quoted=true
    fi
    if [[ $word == *"$2" ]]; then
        prefix=${word%"$2"}
    fi
    COMPREPLY=()
    while IFS= read -r candidate || [[ -n $candidate ]]; do
        candidate=${candidate#"$prefix"}
        if [[ $quoted == false ]]; then
            # In particular, the recipient '*' must survive shell expansion.
            printf -v candidate '%q' "$candidate"
        fi
        COMPREPLY+=("$candidate")
    done < <(_CLAP_IFS=$'\n' _CLAP_COMPLETE_INDEX=$((n-1)) SENATE_COMPLETE=bash senate -- "${words[@]}" 2>/dev/null)
    if [[ ${COMPREPLY[0]-} == *[=/:] ]]; then
        compopt -o nospace 2>/dev/null || :
    fi
}
complete -F _senate_complete senate
