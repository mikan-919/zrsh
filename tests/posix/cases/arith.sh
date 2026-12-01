# Arithmetic expansion
echo $((3 * (2 + 1) % 4)) $((1 << 3)) $((10 / 3)) $((-7 / 2)) $((0x1F)) $((010))
x=5; echo $((x += 2)) $x $((x > 6 ? 1 : 0)) $((!x)) $((~0))
echo $(( $(echo 4) + 1 )) $((1 == 1 && 2 != 3 || 0))
i=0; while [ $i -lt 3 ]; do i=$((i+1)); done; echo $i
