# Builtin-heavy loop: no external processes.
i=0
while [ $i -lt 200 ]; do
  x=$((i + 1))
  if [ $x -gt 100 ]; then
    echo loop > /dev/null
  fi
  i=$x
done
echo finished
