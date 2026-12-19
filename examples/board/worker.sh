#!/bin/sh
# A worker: claims open tasks one at a time and writes a result for each.
#
# usage: worker.sh <pinout> <target> <name> <claims file>
pinout=$1
target=$2
me=$3
claims=$4

board() {
    "$pinout" map "$target" board "$@"
}

# Wait for the application to be running: an exit while it is still
# starting would abort the startup, and a worker with nothing to do (a
# board resumed from a finished snapshot) exits at once.
until "$pinout" status "$target" --json 2>/dev/null |
    tr -d ' \n' | grep -q '"app":{[^}]*"state":"running"'; do
    sleep 0.05
done

# Wait for the word.
until board get go >/dev/null 2>&1; do
    sleep 0.05
done

while :; do
    open=$(board dump task/ 2>/dev/null | awk -F'\t' '$2 == "open" { print $1 }')
    [ -z "$open" ] && break
    for key in $open; do
        doc=$(board get "$key" --json 2>/dev/null) || continue
        case $doc in
        *'"value":"open"'*) ;;
        *) continue ;;
        esac
        token=$(printf '%s' "$doc" | sed -n 's/.*"token":\([0-9]*\).*/\1/p')
        # The claim: it succeeds for one worker only, the one whose token
        # is still the current one.
        if board update "$key" "$token" "claimed by $me" 2>/dev/null; then
            echo "$key $me" >>"$claims"
            sleep 0.05
            board put "result/${key#task/}" "$me solved ${key#task/}" 2>/dev/null
            board put "$key" "done by $me" 2>/dev/null
        fi
    done
done
echo "$me: no open task left"
