#!/bin/bash
# The runtime invokes Bash directly; no package downloads are needed.
set -eu
total=0
routes=0
longest=0
winner=""
while IFS="|" read -r name distance; do
    routes=$((routes + 1))
    total=$((total + distance))
    if (( distance > longest )); then
        longest=$distance
        winner=$name
    fi
done < distances.txt
printf 'Run Any Repo • Bash\n%d routes, %d km in total.\nLongest route: %s.\n' "$routes" "$total" "$winner"
