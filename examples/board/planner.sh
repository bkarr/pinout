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
