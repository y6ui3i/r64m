#!/bin/sh
# zlib 1.3.1 built by gcc alone; its own tests (example, minigzip, infcover);
# and the Lua sources' tar deflated at each level, by each strategy minigzip
# has (default, filtered, Huffman only, RLE), with
# the SHA-256 of each output and whether it comes back whole.
exec 2>&1
cd /tmp && tar xzf /s/zlib-1.3.1.tar.gz && cd zlib-1.3.1 || exit 90
for f in adler32 compress crc32 deflate gzclose gzlib gzread gzwrite infback inffast inflate inftrees trees uncompr zutil; do
  gcc -O2 -D_LARGEFILE64_SOURCE=1 -DHAVE_HIDDEN -c $f.c || exit 91
done
ar rc libz.a *.o || exit 91
for t in example minigzip infcover; do gcc -O2 -I. -o $t test/$t.c libz.a || exit 92; done
echo hello world | ./minigzip | ./minigzip -d; echo "minigzip: ? $?"
./example tmpst; echo "example: ? $?"
./infcover; echo "infcover: ? $?"
gzip -dc /s/lua-5.4.7.tar.gz > lua.tar
echo "input: $(sha256sum < lua.tar | cut -c1-64) $(wc -c < lua.tar)"
for s in "" -f -h -r; do
  for l in 1 2 3 4 5 6 7 8 9; do
    ./minigzip -$l $s < lua.tar > out.gz
    back=$(./minigzip -d < out.gz | sha256sum | cut -c1-16)
    echo "-$l $s: $(sha256sum < out.gz | cut -c1-16) $(wc -c < out.gz) back $back"
  done
done
