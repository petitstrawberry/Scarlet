# Rewrite musl's arch/<arch>/bits/syscall.h.in so every __NR_ value is a
# decimal literal. syscall_arch.awk pastes the number into a function name,
# which needs a single token, not an expression such as
# (__NR_arch_specific_syscall + 15).

function value(text,    terms, n, i, sum, t) {
    gsub(/[()]/, "", text)
    n = split(text, terms, "+")
    sum = 0
    for (i = 1; i <= n; i++) {
        t = terms[i]
        gsub(/ /, "", t)
        if (t ~ /^[0-9]+$/) {
            sum += t
        } else if (t in known) {
            sum += known[t]
        } else {
            printf "syscall_numbers.awk: cannot evaluate %s\n", text > "/dev/stderr"
            exit 1
        }
    }
    return sum
}

/^#define __NR_/ {
    expr = $3
    for (i = 4; i <= NF; i++) {
        expr = expr " " $i
    }
    known[$2] = value(expr)
    print "#define " $2 " " known[$2]
    next
}

{ print }
