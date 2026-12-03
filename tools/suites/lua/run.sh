#!/bin/sh
# Builds Lua 5.4.7 (by gcc alone: not every image has make) and its tests' C
# libraries, and runs each file of the suite alone, as all.lua would (its
# globals, Message, the C locale, no debug), with a pipe for standard input; for
# each, what it said with the lines that differ from run to run made plain, and
# how it ended. A file that fails then does not hide the files after it.
cd /tmp && tar xzf /s/lua-5.4.7.tar.gz && tar xzf /s/lua-5.4.7-tests.tar.gz || exit 90
cd lua-5.4.7/src
for f in l*.c; do [ "$f" = luac.c ] && continue; gcc -std=gnu99 -O2 -Wall -Wextra -DLUA_COMPAT_5_3 -DLUA_USE_LINUX -c "$f" || exit 91; done
gcc -o lua *.o -lm -Wl,-E -ldl || exit 91
cd /tmp/lua-5.4.7-tests/libs
for l in lib1 lib11 lib2 lib21; do gcc -Wall -std=gnu99 -O2 -I/tmp/lua-5.4.7/src -fPIC -shared -o $l.so $l.c || exit 92; done
gcc -Wall -std=gnu99 -O2 -I/tmp/lua-5.4.7/src -fPIC -shared -o lib2-v2.so lib22.c || exit 92
cd /tmp/lua-5.4.7-tests
plain() {
  grep -v -E '^time: |random seeds|total memory|total time|---- total|^\(strings: |current path|^\*\*\*\*[/.;]|^$|temporary program file|^test done on ' |
  sed -E -e 's/(short-circuit optimizations \()[0-9]+\)/\1N)/' -e 's/random range in [0-9]+ calls: .*/random range: N/' \
    -e 's/in [0-9.]+ msec\./in N msec./' -e 's/with [0-9]+ comparisons/with N comparisons/'
}
setup="_G.ARG = arg; T = nil; _soft = false; _port = false; _nomsg = false; function Message (m) print(m) end; assert(os.setlocale'C'); debug = nil"
start=$(date +%s)
for f in main gc db calls strings literals tpack attrib gengc locals constructs code big cstack nextvar pm utf8 api events vararg closure coroutine goto errors math sort bitwise verybig files; do
  echo "== $f.lua"
  : | timeout ${LUA_LIMIT:-600} ../lua-5.4.7/src/lua -e "$setup" $f.lua > out 2>&1
  code=$?
  plain < out
  echo "? $code"
done
end=$(date +%s)
echo "seconds: $((end - start))" >&2
