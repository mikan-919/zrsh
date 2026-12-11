# asynchronous lists
(exit 3) & p=$!; wait $p; echo "st=$?"
f() { echo bg-fn; }; f & wait
sh -c 'exit 5' & wait $!; echo "ext=$?"
for i in 1; do sleep 1; done >/dev/null & jobs; kill %1; wait
