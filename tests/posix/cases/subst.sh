# command substitution
echo "$(echo "inner \"q\"")" "$(echo ")")" $(echo "(")
echo `echo a b` `echo \`echo nested\``
x=1; y=$(x=2; echo in); echo "x=$x y=$y"
z=$(exit 3); echo "st=$?"
a=$(false); echo "st=$?"
echo "[$(echo a | cat)] [$(printf 'x\ny\n' | sort -r | head -n 1)]"
printf '%s\n' "$(printf 'a\n\n\n')" | wc -l | tr -d ' '
echo $(echo '  spaced  out  ')
