# Uniterm Bash completion. Load with: eval "$(ut --completions bash)"
# Names on stdout are data. Older binaries can print help before returning an
# error, so accept the output only after a successful query.
_uniterm_add_names()
{
    local kind=$1 prefix=$2 reserved=$3 word candidates
    candidates=$(command "${COMP_WORDS[0]}" --completion-candidates "$kind" 2>/dev/null) || return 0
    while IFS= read -r word; do
        [[ -n $word && $word != *[!a-zA-Z0-9._-]* && $word == "$prefix"* ]] || continue
        if ((COMP_CWORD == 1)) && [[ $word == -* || " $reserved " == *" $word "* ]]; then continue; fi
        [[ $word != --all || $kind == workspaces ]] || continue
        COMPREPLY+=("$word")
    done <<< "$candidates"
}

_uniterm_complete()
{
    local cur=${COMP_WORDS[COMP_CWORD]-} cmd=${COMP_WORDS[1]-} prev=${COMP_WORDS[COMP_CWORD-1]}
    local verbs='attach workspace project tab pane agent machine servers remote inbox files switcher today overwatch privacy config migrate instruction run artifact waiting delegate relay workflow serve new-workspace ls kill update doctor help'
    local aliases='a att ws p machines board timeline watcher instructions steer runs artifacts wait delegation new new-session list'
    local internal='remote-bridge remote-check inbox-peer machine-catalog'
    local words='' dynamic='' paths='' scoped='' word i
    local -a pos=()
    local IFS=$' \t\n'
    COMPREPLY=()

    case $cmd in
        ws) cmd=workspace ;; p) cmd=project ;; a|att) cmd=attach ;; machines) cmd=machine ;;
        board) cmd=inbox ;; timeline) cmd=today ;; watcher) cmd=overwatch ;;
        instructions|steer) cmd=instruction ;; runs) cmd=run ;; artifacts) cmd=artifact ;;
        wait) cmd=waiting ;; delegation) cmd=delegate ;;
    esac
    case $cmd in
        doctor|project|tab|pane|agent|servers|inbox|files|switcher|today|overwatch|instruction|run|artifact|waiting|delegate) scoped=yes ;;
    esac

    if [[ $cmd == update && $COMP_CWORD -gt 2 && ( ${COMP_WORDS[2]-} == --status || ${COMP_WORDS[2]-} == --activate-server ) ]]; then
        scoped=yes
    fi

    # Only consume scope flags for commands that accept them. Ignore words
    # after the cursor, including when editing an existing command in place.
    for ((i=2; i<COMP_CWORD; i++)); do
        word=${COMP_WORDS[i]}
        if [[ $cmd == inbox && $word == -- ]]; then return 0; fi
        if [[ $scoped && ( $word == -w || $word == --workspace ) ]]; then
            i=$((i+1))
        else
            pos+=("$word")
        fi
    done
    local sub=${pos[0]-} n=${#pos[@]}
    if ((COMP_CWORD == 1)); then
        if [[ $cur == -* ]]; then
            words='--help --version --completions --remote --skill'
        else
            words=$verbs
            dynamic=workspaces
        fi
    elif [[ $scoped && ( $prev == -w || $prev == --workspace ) ]]; then
        dynamic=sockets
    elif [[ $cur == -* && $scoped ]]; then
        words='-w --workspace'
        case "$cmd/$sub" in
            project/add|project/new) if ((n == 3)); then words+=' --background'; fi ;;
            pane/split|tab/new) words+=' --background' ;;
            doctor/inventory) words+=' --offline --oldest --json' ;;
            doctor/close) words+=' --confirm --allow-legacy-close --json' ;;
            doctor/repair) words+=' --json --version' ;;
            doctor/*) words+=' --json' ;;
            update/--status) words+=' --json' ;;
            update/--activate-server) words+=' --version --json' ;;
            pane/list|agent/list|agent/explain|waiting/list|run/list|artifact/list) words+=' --json' ;;
        esac
    elif ((n == 0)); then
        case $cmd in
            workspace) words='list default new switch attach rename stop forget' ;;
            project) words='list add directory switch rename move remove worktree' ;;
            tab) words='new focus rename move close paste prompt submit' ;;
            pane) words='list focus split close move stack layout read send-keys paste prompt submit wait-output metadata' ;;
            agent) words='list start prompt send-keys read wait watch attach explain auto-approve connector manifests' ;;
            machine) words='list add edit rename enable disable remove status sessions connect reconnect' ;;
            inbox) words='discover list read post reply comment watch ack claim release pause resume clear revoke credential link links unlink sources remove-source help' ;;
            files) words=sort ;;
            config) words=check ;;
            migrate) words=from-desktop ;;
            instruction) words='list add replace cancel send-now' ;;
            run) words='list fork' ;;
            artifact) words=list ;;
            waiting) words='list focus answer approve dismiss stop resume rollback' ;;
            delegate) words='arm disarm status explain' ;;
            relay|workflow) words=submit ;;
            today) words='open list note focus resume watch manager prompt' ;;
            overwatch) words='open status configure model select on off retry chat context prune' ;;
            privacy) words='keygen status protect' ;;
            doctor) words='repair inventory close' ;;
            update) words='--check --status --activate-server --version --json' ;;
            attach|kill) dynamic=sockets ;;
            help) words=$verbs ;;
            --completions) words=bash ;;
            --skill) words='monitoring manage-uniterm' ;;
        esac
    else
        case "$cmd/$sub/$n" in
            workspace/switch/1|workspace/attach/1|workspace/default/1|workspace/set-default/1|workspace/rename/1|privacy/status/1|privacy/protect/1) dynamic=workspaces ;;
            workspace/stop/1|workspace/kill/1|workspace/remove/1) dynamic=sockets ;;
            workspace/forget/1) dynamic=stopped ;;
            machine/edit/1|machine/rename/1|machine/enable/1|machine/disable/1|machine/remove/1|machine/status/1|machine/sessions/1|machine/connect/1|machine/reconnect/1|inbox/link/1) dynamic=servers ;;
            project/worktree/1) words='list add open remove cleanup' ;;
            project/move/2) words='up down top bottom' ;;
            tab/move/1|tab/move/3) words='left right' ;;
            pane/layout/2) words='split dwindle scrolling' ;;
            files/sort/1) words='name recency' ;;
            agent/auto-approve/1) words='on off status' ;;
            agent/connector/1) words='status install remove auto-update' ;;
            agent/manifests/1) words=validate ;;
            project/add/2|project/new/2|project/directory/2) paths=-d ;;
            config/check/1|privacy/protect/2|privacy/keygen/1|agent/manifests/2) paths=-f ;;
        esac
    fi

    for word in $words; do
        [[ $word != "$cur"* ]] || COMPREPLY+=("$word")
    done
    if [[ $dynamic ]]; then
        _uniterm_add_names "$dynamic" "$cur" "$verbs $aliases $internal"
    elif [[ $paths ]]; then
        if type compopt >/dev/null 2>&1; then compopt -o filenames 2>/dev/null || :; fi
        while IFS= read -r word; do COMPREPLY+=("$word"); done < <(compgen "$paths" -- "$cur")
    fi
    return 0
}
# The native Windows binary registers this smaller grammar for Git Bash.
_uniterm_complete_windows()
{
    local cur=${COMP_WORDS[COMP_CWORD]-} cmd=${COMP_WORDS[1]-} prev=${COMP_WORDS[COMP_CWORD-1]}
    local verbs='attach new ls kill pane serve wsl help' words='' kind='' word
    local IFS=$' \t\n'
    COMPREPLY=()
    if ((COMP_CWORD == 1)); then
        if [[ $cur == -* ]]; then words='--version --help --completions'; else words=$verbs; kind=workspaces; fi
    elif ((COMP_CWORD == 2)); then
        case $cmd in
            attach|att|a|kill) kind=sockets ;;
            pane) words='read send submit' ;;
            ls|list) words=--json ;;
            new|new-session|new-workspace) words='-d --detach' ;;
            wsl) words=--distribution ;;
            --completions) words=bash ;;
        esac
    elif [[ $cmd == pane ]]; then
        if [[ $prev == -w || $prev == --workspace ]]; then kind=sockets
        elif ((COMP_CWORD == 3)); then words=1
        elif [[ $cur == -* ]]; then
            case ${COMP_WORDS[2]} in
                read) words='--lines --json -w --workspace' ;;
                submit) words='-w --workspace' ;;
                send|send-keys) if ((COMP_CWORD >= 5)); then words='-w --workspace'; fi ;;
            esac
        fi
    fi
    for word in $words; do [[ $word != "$cur"* ]] || COMPREPLY+=("$word"); done
    if [[ $kind ]]; then
        _uniterm_add_names "$kind" "$cur" "$verbs a att list new-session new-workspace machine-catalog remote-check remote-bridge inbox agent project machine servers settings workspace update task workflow relay"
    fi
    return 0
}
complete -F _uniterm_complete ut uniterm
