#!/bin/sh
set -eu
exec /usr/local/bin/krab net-clean --native-root /var/lib/krab/native "$@"
