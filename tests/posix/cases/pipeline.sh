# pipelines with compound stages
f() { i=0; while [ $i -lt 2000 ]; do echo line; i=$((i+1)); done; }
f | wc -l | tr -d ' '
printf 'a\nb\n' | while read x; do echo "<$x>"; done
{ echo g1; echo g2; } | cat
for i in 1 2 3; do echo $i; done | tail -n 1
x=1 | cat; echo "x=[$x]"
while :; do echo y; done | head -n 2
! true | false; echo "neg=$?"
true | false; echo "st=$?"
if true; then echo a; fi | sed s/a/b/
echo a |
  cat
