# Bytes that are not valid UTF-8 pass through unchanged.
hex() { od -An -tx1; }
x=$(printf '\377')
printf %s "$x" | hex
echo "$x" | hex
printf '%s|%b|%c\n' "a${x}b" "\0376" "$x" | hex
y=$(printf '\303')$(printf '\251')
printf %s "$y" | hex
[ "$y" = "$(printf '\303\251')" ] && echo joined-equal
case $x in ?) echo one-char ;; esac
z=$(printf 'a\377\376b')
printf %s "${z#a?}" "${z%?b}" | hex
printf '%s\n' "a${x}b c" | { read -r p q; printf %s "$p" | hex; }
# dash does not split on a non-ASCII IFS byte; bash and zrsh do.
IFS=$x; set -- $(printf 'u\377v'); echo "$# $1 $2"; unset IFS
dir=${TMPDIR:-/tmp}/zrsh-bytes-$$
mkdir "$dir" && : >"$dir/f$x"
for f in "$dir"/f*; do printf %s "${f##*/}" | hex; done
[ -f "$dir/f$x" ] && echo file-found
rm -r "$dir"
sh -c 'printf %s "$1"' sh "$x" | hex
X=$x sh -c 'printf %s "$X"' | hex
# NUL bytes are dropped: shell strings cannot hold them.
n=$(printf 'a\000b\000'); echo "${#n}"; printf %s "$n" | hex
printf '.\000.\n' | { read -r r; echo "${#r}"; }
printf '\000x\n' | { read -r r; printf %s "${r#?}" | hex; echo; }
