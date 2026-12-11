# command substitution
echo "$(echo "inner \"q\"")" "$(echo ")")" $(echo "(")
echo `echo a b` `echo \`echo nested\``
x=1; y=$(x=2; echo in); echo "x=$x y=$y"
z=$(exit 3); echo "st=$?"
a=$(false); echo "st=$?"
echo "[$(echo a | cat)] [$(printf 'x\ny\n' | sort -r | head -n 1)]"
printf '%s\n' "$(printf 'a\n\n\n')" | wc -l | tr -d ' '
echo $(echo '  spaced  out  ')
echo "x `echo \"hi\"`" x `echo \"hi\"`
(eval 'echo $(if true); echo after') 2>/dev/null; echo "syntax error in \$( ) $?"
(eval 'echo `echo "`; echo after') 2>/dev/null; echo "syntax error in backquotes $?"
(set -- "" ""; IFS=; printf '[%s]' a${*-m} "${*-m}"; set -- 'a b' c; IFS=:; printf '[%s]' "${*:-m}" ${@:-m}; echo)
echo "${u-a \
b}" ${u:-c \
d}
false; x=$(); echo "empty=$?"
