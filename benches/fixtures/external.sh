# Fork-heavy fixture: one external command per iteration.
i=0
while [ $i -lt 30 ]; do
  /bin/true
  i=$((i + 1))
done
echo finished
