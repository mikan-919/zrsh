# Quoting, escapes and line continuation
echo 'it''s' "nested \"quotes\"" \$esc a\*b
echo $'tab\there' $'it\'s'
echo con\
tinued
echo "dq\
cont"
x=a; echo "${x}b" "$x"c '$x'
echo a}b x{y {} \!
d=${TMPDIR:-/tmp}/zrsh-glob-$$; mkdir -p $d/d1/x $d/d2/x && cd $d || exit 1
touch a.C foo.- '[abc]' d1/x/f d2/x/f
echo *.[\-C] *.[[:punct:]] \[abc\] */x/f nomatch*
v='*.C'; echo $v "$v" [!a]*
echo *.[C\-D] *."["C-D] *.[\!x] *.[[:punct\:]]
f() { local foo=$1; echo "$foo"; }; f 'void  *'
cd / && rm -r $d
