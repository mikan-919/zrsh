# alias: defined on one line, used on later lines
# alias.expected: dash prints `alias e` as 'e=echo'; the POSIX/bash form e='echo' is used.
alias ll='echo listing '
alias e=echo
ll e
alias a=b b=echo
a chained
alias q='echo q;'
q echo after
f() { e in-func; }
f
echo $(e in-subst)
eval 'e in-eval'
alias e
unalias e; e 2>/dev/null || echo unaliased
