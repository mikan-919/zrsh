# Parse-only fixture. Compare with `zrsh --parse-only` / `dash -n`.
if [ $x -gt 1 ]; then echo yes; else echo no; fi
for v in a b c; do echo $v; done
while [ $i -lt 3 ]; do i=$((i+1)); done
case $x in
  a) echo a ;;
  *) echo other ;;
esac
