# Quoting, escapes and line continuation
echo 'it''s' "nested \"quotes\"" \$esc a\*b
echo $'tab\there' $'it\'s'
echo con\
tinued
echo "dq\
cont"
x=a; echo "${x}b" "$x"c '$x'
echo a}b x{y {} \!
