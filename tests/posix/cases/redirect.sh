# redirections and fds
cd "${TMPDIR:-/tmp}" || exit 1
d=zrsh-posix-redir-$$; mkdir $d && cd $d || exit 1
echo x 5>f5 > out; cat out; cat f5
{ echo to3 >&3; } 3>f3; sh -c 'echo ext3 >&3' 3>>f3; cat f3
exec 4>f4; echo via4 >&4; exec 4>&-; cat f4
exec 3<f3; read l <&3; echo "read3=$l"
ls /nonexistent-zrsh 2>&1 >/dev/null | wc -l | tr -d ' '
if true; then echo in; fi > c; cat c
>lead echo leading; cat lead
set -C; echo a > n; echo b > n 2>/dev/null || echo blocked; echo c >| n; cat n
cd .. && rm -r $d
type echo >/dev/full 2>/dev/null; echo "type to a full disk $?"
pwd >/dev/full 2>/dev/null; echo "pwd to a full disk $?"
eval 'echo x >/dev/full; true' 2>/dev/null; echo "eval keeps its status $?"
# A closed descriptor: reads and writes fail.
echo a 1>&- 2>/dev/null; echo "closed out $?"; read _ <&- 2>/dev/null; echo "closed in $?"
(exec 1>&-; echo hi 2>/dev/null; echo "exec closed $?" >&2) 2>&1
# `exec` in a subshell leaves the shell's descriptors alone.
(exec >/dev/null); echo "still out"; (exec 7>&1); echo x >&7 2>/dev/null || echo "fd 7 closed"
