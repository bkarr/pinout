#!/bin/sh
# The planner: adds tasks to the board. `add` writes only a key that is
# not there yet, so a board resumed from a snapshot keeps what it has.
#
# usage: planner.sh <pinout> <target>
pinout=$1
target=$2
for n in 7 8 9; do
    "$pinout" map "$target" board add "task/$n" open 2>/dev/null
done
echo "planner: tasks are on the board"

# Exit only once the application is running: an exit while it is still
# starting would abort the startup, and three map writes can be done
# before pinout has seen the planner start.
until "$pinout" status "$target" --json 2>/dev/null |
    tr -d ' \n' | grep -q '"app":{[^}]*"state":"running"'; do
    sleep 0.05
done
