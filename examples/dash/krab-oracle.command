#!/bin/bash
IP=129.221.219.102
IF=$(route -n get $IP 2>/dev/null | awk '/interface:/{print $2}')
SRC=$(ipconfig getifaddr "${IF:-en0}")
SSHO="-o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o ExitOnForwardFailure=yes -o ControlPath=none"
PIDS=()
trap 'kill "${PIDS[@]}" 2>/dev/null' EXIT INT TERM
listening() { lsof -nP -iTCP:"$1" -sTCP:LISTEN >/dev/null 2>&1; }
if ! listening 16410; then
  ssh -N $SSHO -L 127.0.0.1:16410:127.0.0.1:16410 remote-work &
  PIDS+=($!)
fi
sleep 2
ssh -N $SSHO -o BindAddress="$SRC" -R 127.0.0.1:16410:127.0.0.1:16410 oracle-1 &
PIDS+=($!)
if ! listening 18080; then
  ssh -N $SSHO -o BindAddress="$SRC" -L 127.0.0.1:18080:127.0.0.1:18080 oracle-1 &
  PIDS+=($!)
fi
if ! listening 18081; then
  ssh -N $SSHO -o BindAddress="$SRC" -L 127.0.0.1:18081:127.0.0.1:18081 oracle-1 &
  PIDS+=($!)
fi
sleep 3
open http://localhost:18080
echo "Dashboard: http://localhost:18080   Site: http://localhost:18081"
echo "Keep this window open. Ctrl+C closes the tunnels."
wait
