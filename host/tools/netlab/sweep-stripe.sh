#!/bin/bash
# Striping vs plain hybrid across Wi-Fi stall rates (mean ms between stalls; 0 = none).
# sweep-stripe.sh PREFIX [EVERY...]
cd "$(dirname "$0")"
P=${1:-sw}; shift
EVERY=${@:-0 10000 2000 500 200}
export SIM_ARGS="--pen-hz 240"
for e in $EVERY; do
  if [ $e = 0 ]; then S="--stall-prob 0"; else S="--stall-every $e --stall 10-40"; fi
  for st in off on; do
    WIFI_PROF="--profile wifi $S" ./run.sh $P-$e-$st usb+wifi video ${SECS:-20} --stripe $st >/dev/null 2>&1
  done
done
