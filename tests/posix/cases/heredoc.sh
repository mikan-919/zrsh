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
cat <<A; cat <<-B
one
A
	two
	B
while read x <<E; [ "$x" = go ]; do echo body; break; done
go
E
f() { cat; } <<X
fn-redirect
X
f
echo "multi
line" <<Q; echo after-multi
ignored
Q
g() ( x=sub; echo $x ); g; echo "x=[${x-}]"
