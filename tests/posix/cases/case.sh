# case: order, alternation, fallthrough, pattern expansion
# `;&` is POSIX.1-2024; dash 0.5.13 rejects it, so case.expected is hand-checked.
case x in *) echo star;; x) echo x;; esac
case b in a|b) echo alt;& c) echo fell;; d) echo no;; esac
p='a*'; case abc in $p) echo patexp;; esac
case ab in "a*") echo bad;; (a*) echo glob;; esac
case "a*" in "a*") echo literal;; esac
case z in [xyz]) echo class;; esac
case y in
  x) echo no ;;
  y)
    echo multi
    ;;
esac
