#!/usr/bin/env sh
# Monitor the resident memory of a Bun or Deno desktop server.
# Usage: ./scripts/memory-report.sh PID [interval_seconds]

set -eu

pid=${1:-}
interval=${2:-2}
case "$pid" in
  ''|*[!0-9]*) echo "Usage: $0 PID [interval_seconds]" >&2; exit 2 ;;
esac

if [ ! -d "/proc/$pid" ]; then
  echo "Process $pid was not found. Start the desktop server and retry." >&2
  exit 1
fi

echo "Monitoring PID $pid (Ctrl+C to stop). RSS is current resident memory; HWM is the process peak."
while [ -d "/proc/$pid" ]; do
  rss=$(awk '/^VmRSS:/ {print $2 " " $3}' "/proc/$pid/status" 2>/dev/null || true)
  hwm=$(awk '/^VmHWM:/ {print $2 " " $3}' "/proc/$pid/status" 2>/dev/null || true)
  command=$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)
  if [ -n "$rss" ]; then
    printf '%s  RSS=%s  HWM=%s  %s\n' "$(date '+%H:%M:%S')" "$rss" "${hwm:-unknown}" "$command"
  else
    ps -o pid=,rss=,args= -p "$pid" 2>/dev/null || true
  fi
  sleep "$interval"
done
echo "Process $pid exited."
