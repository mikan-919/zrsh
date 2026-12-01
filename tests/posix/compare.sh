#!/bin/sh
# Compare zrsh with other POSIX shells on tests/posix/cases/*.sh.
#
#   tests/posix/compare.sh            show cases where zrsh differs from dash
#                                     (and from bash --posix / busybox sh when
#                                     installed)
#   tests/posix/compare.sh --update   write cases/*.expected from dash
#
# Expected files hold stdout followed by "status=N". Review a regenerated
# file before committing it: where dash and POSIX (or the zrsh spec)
# disagree, the expected file is edited by hand.
set -u
here=$(cd "$(dirname "$0")" && pwd)
zrsh=${ZRSH:-$here/../../target/debug/zrsh}
run() { "$@" 2>/dev/null; echo "status=$?"; }
for case in "$here"/cases/*.sh; do
  name=$(basename "$case" .sh)
  if [ "${1-}" = --update ]; then
    run dash "$case" > "$here/cases/$name.expected"
    continue
  fi
  z=$(run "$zrsh" "$case")
  for sh in dash "bash --posix" "busybox sh"; do
    command -v ${sh%% *} >/dev/null 2>&1 || continue
    o=$(run $sh "$case")
    [ "$z" = "$o" ] || printf '== %s: zrsh differs from %s\n%s\n' "$name" "$sh" \
      "$(printf '%s\n' "$z" > /tmp/zrsh-cmp-z.$$; printf '%s\n' "$o" | diff /tmp/zrsh-cmp-z.$$ - ; rm -f /tmp/zrsh-cmp-z.$$)"
  done
done
