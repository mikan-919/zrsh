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
set -- abc de; echo "${#1} ${#2} ${#?}"
set -- 1 2 3 4 5 6 7 8 9 10 11 12; echo "${##} ${###} ${##1} ${###1} ${#:-x}"
(set -u; echo ${#undef}) 2>/dev/null || echo "nounset length"
(set -u; set --; echo $1) 2>/dev/null || echo "nounset positional"
# The closing brace is found skipping quoted strings; inside double
# quotes single quotes quote only in the word of # ## % %%.
u= v='}' w='a}b'; echo ${u:-'}'} "${v%'}'}x" "${v#'}'}" ${w%'}'*} "${u:-${v#'}'}}"
echo "${u:-'}'}" "${u:-"}"}"
# `$*` with an operator is the "$*" join: null with IFS empty and only
# empty parameters.
(set -- "" ""; IFS=; echo "[${*:-m}] [${*:+p}] [${*-m}]"; IFS=:; set -- a b; echo "${*%b} [${*:-m}]")
