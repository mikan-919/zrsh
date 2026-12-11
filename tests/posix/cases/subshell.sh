# subshells and traps
x=1; (x=2; echo "in=$x"); echo "out=$x"
(exit 7); echo "sub=$?"
(trap 'echo sub-exit' EXIT; echo in-sub); echo out
trap 'echo caught' USR1; kill -USR1 $$; echo after-signal
trap - USR1
trap 'echo top-exit' EXIT
echo body
umask 022; umask -S; umask g-w,o-w; umask; umask u=rwx,g=rx,o=; umask; umask 077; umask g=u; umask
trap -- 'echo trap-list' USR2; trap | grep -c USR2; trap USR2; trap | grep -c USR2
true() { echo fn; }; : ok; eval 'echo special-first'
d=$(mktemp -d); (cd "$d" && rmdir "$d" && pwd | sed "s|^$d\$|removed dir kept|" && cd / && [ "$OLDPWD" = "$d" ] && echo "OLDPWD kept")
(umask 0124; umask -wx 2>/dev/null; echo "umask option $?"; umask; umask -- -wx; umask)
(cd -PL / && pwd -LP; pwd -x 2>/dev/null; echo "pwd bad option $?"; cd -Pe / && echo "cd -Pe $?")
