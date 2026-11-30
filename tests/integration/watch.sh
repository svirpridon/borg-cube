#!/bin/sh
# watch.sh <dir> [--environ]
# Sample every process's command line every 50 ms until <dir>/stop exists;
# with --environ, also every readable process environment. Reading another
# user's environ needs ptrace rights, which podman doesn't grant even to
# root, so run the --environ watcher as the user whose processes matter.
# Output: <dir>/cmdline, <dir>/environ
d=$1
mkdir -p "$d"
rm -f "$d/stop" "$d/cmdline" "$d/environ"
while [ ! -e "$d/stop" ]; do
  for p in /proc/[0-9]*; do
    tr '\0' ' ' < "$p/cmdline" 2>/dev/null && echo
  done >> "$d/cmdline"
  if [ "${2-}" = --environ ]; then
    for p in /proc/[0-9]*; do
      tr '\0' '\n' < "$p/environ" 2>/dev/null
    done >> "$d/environ"
  fi
  sleep 0.05
done
