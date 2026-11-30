# Pipeline fixture: several stages, last stage runs in the current shell.
i=0
while [ $i -lt 50 ]; do
  printf 'value-%s\n' $i | read v
  i=$((i + 1))
done
echo $v
