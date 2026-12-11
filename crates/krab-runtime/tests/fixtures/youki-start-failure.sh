#!/bin/sh
root=$2
shift 2
case "$1" in
create) printf '42\n' > "$5" ;;
start)
    test ! -e "$root/pid" && touch "$root/start-failed"
    exit 1 ;;
delete) test -e "$root/allow-delete" ;;
esac
