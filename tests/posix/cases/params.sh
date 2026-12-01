# Parameter expansion operators and special parameters
unset u; e=; v=file.tar.gz
echo "${u:-def} ${u-d2} ${e:-ne} [${e-kept}] [${u:+a}] ${v:+set}"
echo "${v%.gz} ${v%%.*} ${v#*.} ${v##*.} ${#v}"
: ${w:=assigned}; echo "$w"
set -- a "b c" d; echo "$# $2"; shift; echo "$1|$*"
for x in "$@"; do echo "[$x]"; done
IFS=-; echo "$*"; IFS=' 	
'
y='a  b'; z=$y; echo "[$z]"
echo $(( ${#y} + 1 ))
