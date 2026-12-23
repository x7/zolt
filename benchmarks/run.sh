#!/bin/sh
# Compares Zolt with Node and C. Shows processor time in seconds, the best
# of three runs, which stays fair when the machine is busy with other things.
cd "$(dirname "$0")" || exit 1
zolt=../target/release/zolt
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

best() {
    for _ in 1 2 3; do
        { /usr/bin/time -p "$@" > "$work/output"; } 2>&1 | awk '/^(user|sys)/ { total += $2 } END { printf "%.2f\n", total }'
    done | sort -n | head -1
}

printf '%-10s %8s %8s %8s\n' "" zolt node c
for name in fib nbody trees sieve words; do
    $zolt build $name.zolt -o "$work/$name" > /dev/null || exit 1
    zolt_time=$(best "$work/$name")
    cp "$work/output" "$work/expected"
    node_time=$(best node $name.js)
    cmp -s "$work/output" "$work/expected" || echo "$name: node printed something else"
    c_time=-
    if [ -f $name.c ]; then
        cc -O2 $name.c -o "$work/$name-c" -lm
        c_time=$(best "$work/$name-c")
        cmp -s "$work/output" "$work/expected" || echo "$name: c printed something else"
    fi
    printf '%-10s %8s %8s %8s\n' $name "$zolt_time" "$node_time" "$c_time"
done
