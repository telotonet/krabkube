#!/bin/bash
NODE=${KRAB_NODE_SSH:?ssh alias of the node}
SSHO="-o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o ExitOnForwardFailure=yes -o ControlPath=none"
ssh -N $SSHO -L 127.0.0.1:18080:127.0.0.1:18080 -L 127.0.0.1:18081:127.0.0.1:18081 "$NODE" &
PID=$!
trap 'kill $PID 2>/dev/null' EXIT INT TERM
sleep 3
echo "Dashboard: http://localhost:18080   Site: http://localhost:18081"
echo "Keep this window open. Ctrl+C closes the tunnel."
wait
