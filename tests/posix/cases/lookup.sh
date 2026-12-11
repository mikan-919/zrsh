# command -v / -V, type and hash report how a name would run
f() { :; }
alias ll='ls -l'
for n in f ll if . echo; do command -v "$n"; command -V "$n"; type "$n"; done
command -v nosuch; echo "missing $?"
command -v ''; echo "empty $?"
hash -r; hash; echo "hash empty $?"
hash nosuch_zz 2>/dev/null; echo "hash missing $?"
