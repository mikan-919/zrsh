# trap: listing, reset by an unsigned integer, bare exit inside a trap
trap 'echo it'"'"'s' INT
trap '' QUIT
trap
trap 0 INT QUIT; trap; echo "reset done"
(trap 'true; exit' EXIT; exit 3); echo "exit in trap $?"
(f() { true; exit; }; trap f EXIT; false); echo "exit in function in trap $?"
(trap '(exit 4); echo "inner $?"' EXIT; exit 5); echo "subshell in trap $?"
(trap " 4 " EXIT) 2>/dev/null; echo "action ' 4 ' $?"
(trap -1 EXIT; echo not reached) 2>/dev/null; echo "bad option $?"
