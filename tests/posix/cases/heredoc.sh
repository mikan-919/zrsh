# here-documents
v=1
cat <<EOF
$v "q" \$v $(echo s) $((1+1))
EOF
cat <<'EOF'
$v literal
EOF
cat <<-E
	tab stripped
	E
while read l; do echo "[$l]"; done <<EOF
a
b
EOF
echo after
