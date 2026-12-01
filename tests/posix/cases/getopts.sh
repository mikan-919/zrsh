# getopts
while getopts ab:c opt -a -b val -ca -- rest; do echo "opt=$opt arg=${OPTARG-}"; done; echo "OPTIND=$OPTIND"
OPTIND=1; while getopts :x: o -x; do echo "o=$o OPTARG=$OPTARG"; done
set -- -q file; OPTIND=1; getopts q o; echo "o=$o $OPTIND"
