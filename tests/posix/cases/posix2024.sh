# POSIX.1-2024 (Issue 8) additions and cross-shell edge cases

# 1. Dollar-single-quotes ($'...'): \c', \c\\, hex, unicode, and literal unknown escapes
printf 'bel=%d fs=%d hex=%s uni=%s lit=%s\n' \
  "$(printf '%s' $'\c'' | wc -c)" \
  "$(printf '%s' $'\c\\' | wc -c)" \
  $'\x41\x42' \
  $'\u0043' \
  $'\z'

# 2. set -o pipefail
(
  set -o pipefail
  false | true
  echo "pipefail1=$?"
  true | true
  echo "pipefail2=$?"
)

# 3. case ;& fallthrough
case b in
  a) echo "hit-a" ;&
  b) echo "hit-b" ;&
  c) echo "hit-c" ;;
  *) echo "hit-star" ;;
esac

# 4. read -d '' (NUL delimiter)
printf 'alpha beta\0gamma\0' | {
  IFS=' ' read -r -d '' first second
  IFS= read -r -d '' third
  printf 'read=%s|%s|%s\n' "$first" "$second" "$third"
}

# 5. IFS whitespace is strictly space, tab, newline (not \r, \v, \f)
cr_word=$'one\rtwo\vthree\ffour'
set -- $cr_word
echo "ifs_count=$#"

# 6. Symbolic umask permcopy reads the initial mode of the string
(
  umask 0124
  umask a=,a=u
  umask
)

# 7. test >4-arg parenthesized expression and -a/-o disambiguation
[ \( ! -z non_empty \) -a \( a = a -o a = b \) ] && echo "test_paren=ok"

# 8. Arithmetic short-circuiting and double-quote-like expansion
x=0
echo "arith=$(( 0 && (x = 9) )),$(( 1 || (x = 9) )),$(( 1 ? 42 : (1 / 0) )),x=$x"

# 9. Trailing-blank alias chains across compound commands
alias F1='for '
alias F2='F1 '
alias V1='k '
alias IN1='in '
F2 V1 IN1 p q; do
  printf '%s;' "$k"
done
echo
