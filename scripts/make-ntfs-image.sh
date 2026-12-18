#!/bin/sh
# Makes a small NTFS image with awkward contents (a big folder, hard links, a file with so many names that its
# record overflows into extension records, Unicode, deleted files, sparse and resident data) for the MFT reader's
# test. Run in WSL as root (needs ntfs-3g):  sh scripts/make-ntfs-image.sh /mnt/c/.../test.img
# Writes <img> and <img>.expect (find's view of the contents: "<type> <size> <path>").
set -e
IMG="$1"
MNT=/tmp/sf-ntfs-mnt
rm -f "$IMG"
truncate -s 96M "$IMG"
mkntfs -F -q -f -s 512 -c 4096 "$IMG"
mkdir -p "$MNT"
ntfs-3g "$IMG" "$MNT"
cd "$MNT"
mkdir -p Windows/System32 Users/Alex/Docs "Program Files/App" Links Deleted
printf 'hi' > Windows/win.ini
head -c 50000 /dev/urandom > Windows/System32/notepad.exe
printf 'x' > Users/Alex/a.txt
i=1; while [ $i -le 3000 ]; do printf "$i" > Users/Alex/Docs/file_$i.txt; i=$((i+1)); done
ln Users/Alex/a.txt Users/Alex/Docs/hardlink.txt
printf 'e' > "Users/Alex/naïve café ☕.txt"
touch Links/base
i=1; while [ $i -le 120 ]; do ln Links/base "Links/a_rather_long_link_name_to_fill_the_record_$i"; i=$((i+1)); done
printf 'gone' > Deleted/gone.txt; rm -r Deleted
truncate -s 100000000 "Program Files/App/sparse.bin"
mkdir -p deep/a/b/c/d/e/f/g/h/i/j
printf 'deep' > deep/a/b/c/d/e/f/g/h/i/j/leaf.dat
find . -mindepth 1 -printf '%y %s %P\n' | sed 's/^d [0-9]* /d 0 /' > "$IMG.expect"
cd /
umount "$MNT"
echo "made $IMG ($(wc -l < "$IMG.expect") entries)"
