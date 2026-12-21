#!/bin/sh
# usage: krab-net-clean.sh [krab net-clean flags...]; the last --native-root
# wins, so on an agent node pass --native-root /var/lib/krab-agent/native
set -eu
exec /usr/local/bin/krab net-clean --native-root /var/lib/krab/native "$@"
