# functions, scope, return, loops
f() { x=1; }; f; echo "x=$x"
g() { local y=1; h; echo "y-in-g=$y"; }; h() { y=2; }; g; echo "y=[$y]"
r() { return 4; }; r; echo "r=$?"
for i in 1 2 3; do for j in a b; do [ $j = b ] && break 2; echo $i$j; done; done
for i in 1 2; do for j in a b; do [ $j = a ] && continue 2; echo no; done; done; echo cont
i=0; until [ $i -ge 2 ]; do echo u$i; i=$((i+1)); done
k=3; while [ $k -gt 0 ]; do k=$((k-1)); [ $k -eq 1 ] && continue; echo $k; done
echo one; continue; break; echo two
for i in 1 2; do echo w$i; while break; do echo x; done; done
(exit 257); echo "e=$?"
echo $(case x in x) echo letter;; esac)
echo hi 1>&2 2>/dev/null | wc -l | tr -d ' '
(eval 'foo-bar() { :; }') 2>/dev/null; echo "bad name $?"
(eval '>/dev/null for i in 1; do echo $i; done') 2>/dev/null; echo "redirect before for $?"
(eval '{ :; } if true; then :; fi') 2>/dev/null; echo "if after group $?"
(readonly r=1; r=$(echo side) echo run; echo after) 2>/dev/null; echo "readonly prefix $?"
for i
in one two
do echo "$i"; done
for i in a do b; do printf '%s,' "$i"; done; echo
v=$(printf 'a\nb\001'); set | grep '^v='; eval "$(set | grep '^v=')"; [ "$v" = "$(printf 'a\nb\001')" ] && echo "round trip"
