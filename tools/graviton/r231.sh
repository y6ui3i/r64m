#!/bin/bash
# R231 on the Graviton: everything in turn, each part to its own file; ~/done-r231 at the end.
cd ~
sudo systemctl stop apt-daily.timer apt-daily-upgrade.timer unattended-upgrades
docker run --privileged --rm tonistiigi/binfmt:qemu-v9.2.2 --install amd64 > r231-setup.log 2>&1
head -3 /proc/sys/fs/binfmt_misc/qemu-x86_64 >> r231-setup.log
docker run --rm --platform linux/amd64 alpine:3.22.8 uname -m >> r231-setup.log 2>&1
cd ~/bin && R64M_ROOT=~/r64m ./xtask-r231 bench --this ./r64m-r231 --against qemu,native compile hello start sha256 aes > ~/r231-bench.log 2> ~/r231-bench.err; cd ~
sed 's/r64m-r198/r64m-r231/' tls.sh > tls-r231.sh; bash tls-r231.sh > r231-tls.log 2>&1
for r in gccroot pyroot; do sudo cp ~/bin/r64m-r231 ~/$r/r64m231; sudo mount -t proc proc ~/$r/proc; sudo mount --rbind /dev ~/$r/dev; done
sudo rm -rf ~/gccroot/tmp/r64mc231; sudo mkdir -p ~/gccroot/tmp/r64mc231
sudo env R64M_CACHE=/tmp/r64mc231 chroot ~/gccroot /r64m231 /usr/local/libexec/gcc/x86_64-linux-gnu/14.3.0/cc1 -quiet -O2 -std=gnu17 -w /tmp/apply.i -o /tmp/o.s
sudo python3 ~/cc1-turn2.py 15 /r64m231 /r64m231:R64M_CACHE=/tmp/r64mc231 /box64 /box64:HOME=/root,BOX64_DYNACACHE=1 > r231-cc1.log 2>&1
R64M=/r64m231 sudo -E python3 ~/beside-box64-r231.py > r231-box64.log 2>&1
for r in gccroot pyroot; do sudo umount -R ~/$r/dev; sudo umount ~/$r/proc; done
cd ~/bin && R64M_ROOT=~/r64m ./xtask-r231 bench --this ./r64m-r231 --against qemu,native build > ~/r231-build.log 2> ~/r231-build.err; cd ~
touch ~/done-r231
