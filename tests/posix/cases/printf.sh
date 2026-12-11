# printf
printf '%5s|%-3s|%03d\n' ab c 7
printf '%s-%d\n' x 5 y 6
printf '%x %X %o %#x %#o\n' 255 255 8 255 8
printf '%+d % d %5.3d %-5d|\n' 5 5 7 3
printf '%.2f %e %g %g %g %10.3f|\n' 3.14159 12345.678 0.0001 123456789 100 2.5
printf '%c%c\n' hello world
printf '%b\n' 'a\tb\101'
printf '%d\n' "'A"
printf '%*d|%-*d|\n' 4 1 3 2
printf '%.3s\n' abcdef
printf '%s\n' a b c
printf '%%\n'
printf -- '-%s-%s-\n' 'a b' 'x y'
printf '%d\n' 3abc 2>/dev/null; echo "st=$?"
printf '[%b]\n' 'ab\ncd\cxy'; echo
printf '[%#.0f][%#o][%#x]\n' 3 8 255
printf '%2$s %1$s\n' a b c d
printf '[%1$*2$s]\n' x 4
printf '%3$s|' a b c d e f; echo
printf '\x41|\x4a|%b|\n' '\x42'; echo '\x43'
