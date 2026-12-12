#!/bin/bash
# The long checks of a change to the translator, on a Mac with Docker (R259): the
# three works (three.py) as an Ivy Bridge and as a Haswell, what each leaves to
# the interpreter, `--jit-check` over them and over cc1, and the suites as a
# Haswell.
#
#     tools/works/checks.sh BIN W REF OUT
#
# BIN  a directory holding `r64m` built for arm64 Linux, the build to be checked
# W    the works' data and keys (`three.py make W`)
# REF  what the works are to say: native-compress.txt and native-crypto.txt (the
#      arm64 image's own output), ivy-numbers.txt and haswell-numbers.txt (the
#      last card's)
# OUT  where the logs go
#
# The six works run one at a time, since they are timed; the lists and the checks
# four side by side (each is one thread); the suites `JOBS` files of cases at a
# time (4 if not said). The suites are of the working tree, which is to be the
# source BIN was built from. A file of cases that fails beside others is run again
# alone: some cases count what is done in a time by the clock, and with the
# machine full that is less (R259). Both are said, and it is a failure only if it
# fails alone too. `STAGES` says which of "works lists checks suites" to run (all
# if not said). The last lines say what agreed and how long it took; it ends with
# 0 only if everything did.
set -u
BIN=$(cd "$1" && pwd); W=$(cd "$2" && pwd); REF=$(cd "$3" && pwd); mkdir -p "$4"; OUT=$(cd "$4" && pwd)
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
JOBS=${JOBS:-4}
STAGES=${STAGES:-works lists checks suites}
stage() { case " $STAGES " in *" $1 "*) return 0 ;; esac; return 1; }
CC1=/usr/local/libexec/gcc/x86_64-linux-gnu/14.3.0/cc1
began=$(date +%s)
bad=0
say() { echo "$*" | tee -a "$OUT/summary.txt"; }
: >> "$OUT/summary.txt"
say "---- $(date '+%Y-%m-%d %H:%M'): $STAGES"

# r64m in the works' image: the seconds it may take, "ivy" or "haswell", r64m's
# options, the work.
work() {
    local limit=$1 cpu=$2 options=$3 kind=$4 as=()
    [ "$cpu" = haswell ] && as=(-e R64M_CPU=haswell)
    perl -e 'alarm shift; exec @ARGV' "$limit" docker run --rm --platform linux/amd64 \
        -v "$BIN":/r:ro -v "$ROOT/tools/works":/t:ro -v "$W":/w \
        -e R64M_CACHE=off -e OPENBLAS_NUM_THREADS=1 -e PYTHONHASHSEED=0 ${as[@]+"${as[@]}"} \
        --entrypoint /r/r64m r64m-numpy:amd64 $options /usr/local/bin/python3 /t/three.py "$kind" /w
}
reference() {
    case $2 in numbers) echo "$REF/$1-numbers.txt" ;; *) echo "$REF/native-$2.txt" ;; esac
}
# One line for an output: the same as its reference, or not.
same() {
    if [ "$2" = 0 ] && cmp -s "$3" "$4"; then say "$1: the same"; else say "$1: NOT THE SAME (exit $2)"; bad=1; fi
}

# The works, timed, one at a time.
stage works && for kind in compress crypto numbers; do
    for cpu in ivy haswell; do
        t=$(python3 -c 'import time; print(time.time())')
        work 1200 $cpu --jit-stats $kind > "$OUT/$cpu-$kind.txt" 2> "$OUT/$cpu-$kind.err"; code=$?
        took=$(python3 -c "import time; print(round(time.time() - $t, 1))")
        same "$kind as $cpu, $took s" $code "$OUT/$cpu-$kind.txt" "$(reference $cpu $kind)"
        grep -h 'where no block begins\|in generated code' "$OUT/$cpu-$kind.err" | sed 's/^r64m: jit: /    /' | tee -a "$OUT/summary.txt"
    done
done

# What each leaves to the interpreter, four side by side.
if stage lists; then
    for one in "haswell crypto" "haswell compress" "ivy numbers" "haswell numbers"; do
        set -- $one
        (work 3000 $1 --jit-why $2 > /dev/null 2> "$OUT/why-$1-$2.err"; echo $? > "$OUT/why-$1-$2.exit") &
    done
    wait
    for one in haswell-crypto haswell-compress ivy-numbers haswell-numbers; do
        [ "$(cat "$OUT/why-$one.exit")" = 0 ] || { say "the list of $one: exit $(cat "$OUT/why-$one.exit")"; bad=1; }
    done
fi

# The checks against the interpreter, four side by side.
if stage checks; then
    for one in "haswell crypto" "ivy numbers" "haswell numbers"; do
        set -- $one
        (work 6000 $1 "--jit-check --jit-stats" $2 > "$OUT/check-$1-$2.txt" 2> "$OUT/check-$1-$2.err"; echo $? > "$OUT/check-$1-$2.exit") &
    done
    (perl -e 'alarm shift; exec @ARGV' 6000 docker run --rm --platform linux/amd64 -v "$BIN":/r:ro -e R64M_CACHE=off \
        --entrypoint /r/r64m r64m-cc1-glibc:amd64 --jit-check --jit-stats $CC1 -O2 -std=gnu17 -w -quiet /tmp/apply.i -o /dev/null \
        > "$OUT/check-cc1.log" 2>&1; echo $? > "$OUT/check-cc1.exit") &
    wait
    for one in "haswell crypto" "ivy numbers" "haswell numbers"; do
        set -- $one
        same "--jit-check of $2 as $1" "$(cat "$OUT/check-$1-$2.exit")" "$OUT/check-$1-$2.txt" "$(reference $1 $2)"
        grep -ho '[0-9]* checked,' "$OUT/check-$1-$2.err" | tail -1 | sed 's/^/    /' | tee -a "$OUT/summary.txt"
    done
    if [ "$(cat "$OUT/check-cc1.exit")" = 0 ]; then say "--jit-check of cc1: nothing found"; else say "--jit-check of cc1: exit $(cat "$OUT/check-cc1.exit")"; bad=1; fi
    grep -ho '[0-9]* checked,' "$OUT/check-cc1.log" | tail -1 | sed 's/^/    /' | tee -a "$OUT/summary.txt"
fi

# The suites as a Haswell; then alone, each file of cases that failed beside others
# (the suite that has it: "threads::" and its like are gcc's and glibc's).
suites_of() {
    while read -r file; do
        case $file in
        "") ;;
        busybox | shell | gcc | threads | shared | calls | memory) echo gcc glibc ;;
        debugger) echo debug ;;
        *) echo "$file" ;;
        esac
    done
}
suites() {
    (cd "$ROOT" && R64M_CPU=haswell cargo xtask container "$@") > "$log" 2>&1; code=$?
    totals=$(grep -h 'test result' "$log" | awk '{p += $4; f += $6; n++} END {print n " files, " p " passed, " f " failed"}')
}
if stage suites; then
    log="$OUT/container-haswell.log"
    suites --jobs "$JOBS"
    say "the suites as a Haswell, $JOBS at a time: $totals (exit $code)"
    if [ $code != 0 ]; then
        grep -h '^test .* FAILED$' "$log" | sed 's/^/    /' | tee -a "$OUT/summary.txt"
        again=$(grep -h '^xtask: failed:' "$log" | sed 's/^xtask: failed://' | tr ' ' '\n' | sed 's/::$//' | suites_of | tr ' ' '\n' | sort -u | xargs)
        if [ -z "$again" ]; then
            say "    and no file of cases is named: not run again"
            bad=1
        else
            log="$OUT/container-haswell-alone.log"
            # shellcheck disable=SC2086
            suites $again
            say "    alone ($again): $totals (exit $code)"
            if [ $code = 0 ]; then say "    FAILED BESIDE OTHERS, PASSED ALONE: to be named in the result"; else bad=1; fi
        fi
    fi
fi

say "took $(( ($(date +%s) - began) / 60 )) min; $([ $bad = 0 ] && echo everything agreed || echo SOMETHING DID NOT AGREE)"
exit $bad
