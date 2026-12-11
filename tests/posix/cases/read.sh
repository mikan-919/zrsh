# read and field splitting
IFS=: read a b <<X
p:q:r
X
echo "[$a][$b]"
read a b <<X
  one   two  three  
X
echo "[$a][$b]"
read a b c <<X
solo
X
echo "st=$? [$a][$b][$c]"
read -r x <<'X'
raw\ value
X
echo "[$x]"
printf 'no-newline' | (read v; echo "st=$? [$v]")
printf 'l1 a\nl2\n' | while read k v; do echo "k=$k v=$v"; done
v='a::b:'; IFS=:; set -- $v; echo "$# [$1][$2][$3]"
v=':x'; set -- $v; echo "$# [$1][$2]"
printf 'a:b\nc' | { read -d : x; echo "st=$? [$x]"; read -r y; echo "st=$? [$y]"; }
printf 'p\0q' | { read -d '' x; echo "st=$? [$x]"; }
(read 1x </dev/null) 2>/dev/null; echo "bad name $?"
