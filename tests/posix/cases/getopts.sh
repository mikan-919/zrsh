# getopts
echo "initial OPTIND=$OPTIND"
while getopts ab:c opt -a -b val -ca -- rest; do echo "opt=$opt arg=${OPTARG-}"; done; echo "OPTIND=$OPTIND"
OPTIND=1; while getopts :x: o -x; do echo "o=$o OPTARG=$OPTARG"; done
set -- -q file; OPTIND=1; getopts q o; echo "o=$o $OPTIND"
getopts q o; echo "end $? OPTIND=$OPTIND"; set --; getopts q o; echo "no args $? OPTIND=$OPTIND"
(getopts q o- -q) 2>/dev/null; echo "bad name $?"
