# Tilde expansion (POSIX 2.6.1): word start, and after : in assignments
HOME=/home/bar
echo ~ ~/x "~" \~ ${u:-~} "${u:-~}" a:~
x=~:~/a:b~:"~":~; echo "$x"
x=foo:~,; echo "$x"
x="~"; echo "$x"
x=${u-~:~}; echo "$x"
export z=a:~; echo "$z"
w=b:~ env | grep '^w='
x=$(echo c:~); echo "$x"
