#!/bin/sh
# simple script
echo hello
if true; then echo yes; else echo no; fi
for x in a b c; do echo "$x"; done
case x in a*) echo aa; ;; b*) echo bb; ;; *) echo other; esac
greet() { echo hi; }
greet
{ echo inside; }
