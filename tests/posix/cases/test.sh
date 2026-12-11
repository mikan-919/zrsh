# test / [
[ -z "" ] && [ -n x ] && [ 1 -lt 2 ] && [ a != b ] && echo t1
test -d / -a -f /etc/passwd && echo t2
[ ! -e /nonexistent ] && echo t3
[ -e /nonexistent -o -d / ] && echo t4
[ \( 1 -eq 1 \) -a ! \( a = b \) ] && echo t5
[ = ] && echo t6
[ -n ] && echo t7
[ ! ] && echo t8
[ x -eq 1 ] 2>/dev/null; echo "s=$?"
[ -z -a -a ]; echo "three args with -a $?"
[ '' -o x ]; echo "three args with -o $?"
