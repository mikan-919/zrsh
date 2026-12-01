# subshells and traps
x=1; (x=2; echo "in=$x"); echo "out=$x"
(exit 7); echo "sub=$?"
(trap 'echo sub-exit' EXIT; echo in-sub); echo out
trap 'echo caught' USR1; kill -USR1 $$; echo after-signal
trap - USR1
trap 'echo top-exit' EXIT
echo body
