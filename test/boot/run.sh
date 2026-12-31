#!/usr/bin/env bash
# Boot rustysd in QEMU as the service manager of a small system:
#
#   test/boot/run.sh BINARY       an x86_64 rustysd
#
# PID 1 is init.rs. The units of sshd are those of this machine's openssh-server
# package, unchanged, and so is the one of tinycloudinit; tinycloudinit and stormdnf
# are those of StormCOS Lite (components.sh). check.py
# boots it, and looks at it over SSH and from the login on the second serial port.
#
# The kernel is that of this machine. The root is an initramfs.
set -euo pipefail
umask 022
binary=$(realpath "$1")
cd "$(dirname "$0")"
repo=$(cd ../.. && pwd)
mkdir -p "$repo/tmp"
work=$(mktemp -d "$repo/tmp/boot.XXXXXX")
# A socket's path has to be short.
sockets=$(mktemp -d)
trap 'rm -rf "$work" "$sockets"' EXIT

release=$(uname -r)
kernel=/lib/modules/$release/vmlinuz
[[ -r $kernel ]] || kernel=/boot/vmlinuz-$release
units=/usr/lib/systemd/system
for need in "$kernel" "/lib/modules/$release/modules.dep" /usr/sbin/sshd "$units/sshd.socket" "$units/sshd@.service"; do
  [[ -r $need ]] || { echo "boot test: $need is missing" >&2; exit 1; }
done
for tool in qemu-system-x86_64 xorriso cpio python3 ssh ssh-keygen ldd; do
  command -v "$tool" >/dev/null || { echo "boot test: $tool is missing" >&2; exit 1; }
done
echo "== boot test on Linux $release, $(rpm -q openssh-server 2>/dev/null || echo 'sshd of this machine') =="
./components.sh "$work/components"
components=$work/components/bin

tree=$work/root
mkdir -p "$tree"/var/{log/journal,tmp}
mkdir -p "$tree"/{etc/ssh,etc/yum.repos.d,etc/sysconfig,proc,sys,dev,run,tmp,root,modules,usr/bin,usr/lib64,usr/local/sbin} \
  "$tree"/usr/{libexec/openssh,share/empty.sshd} "$tree"/{var/lib,var/log,etc/systemd/system,usr/lib/systemd/system}
ln -s usr/bin "$tree/bin"
ln -s usr/bin "$tree/sbin"
ln -s bin "$tree/usr/sbin"
ln -s usr/lib64 "$tree/lib64"
ln -s usr/lib "$tree/lib"
ln -s ../run "$tree/var/run"
chmod 0711 "$tree/usr/share/empty.sshd"
chmod 0700 "$tree/root"
rustc --edition=2021 -D warnings --target x86_64-unknown-linux-musl -C opt-level=2 -C panic=abort \
  -C target-feature=+crt-static -C linker-flavor=ld.lld \
  -C linker="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/rust-lld" \
  init.rs -o "$tree/init"

copy() { # program: with its libraries
  local file=$1 library
  install -m 755 "$file" "$tree/usr/bin/"
  while read -r library; do
    [[ -e $tree/usr/lib64/$(basename "$library") ]] || install -m 755 "$library" "$tree/usr/lib64/"
  done < <(ldd "$file" 2>/dev/null | grep -oE '/[^ ]+\.so[^ ]*' || true)
}
for name in bash cat chmod chown cp env id kill ln logger ls mkdir mount nice rm sleep stat stty touch unshare sshd ssh-keygen; do
  file=$(PATH=/usr/bin:/usr/sbin type -P "$name") || { echo "boot test: $name is missing" >&2; exit 1; }
  copy "$file"
done
for file in /usr/libexec/openssh/*; do
  copy "$file"
  mv "$tree/usr/bin/$(basename "$file")" "$tree/usr/libexec/openssh/"
done
ln -s bash "$tree/usr/bin/sh"
# systemd's own journald and journalctl: each side reads the files of the other. And its
# systemd-tmpfiles and systemd-analyze, which have to do the same as ours. They load
# what they need to decompress by themselves, so ldd does not name it.
mkdir -p "$tree/usr/libexec/systemd"
for file in /usr/bin/journalctl /usr/bin/systemd-tmpfiles /usr/bin/systemd-analyze /usr/lib/systemd/systemd-journald; do
  copy "$file"
  mv "$tree/usr/bin/$(basename "$file")" "$tree/usr/libexec/systemd/"
done
for library in liblz4.so.1 libzstd.so.1; do
  [[ -e $tree/usr/lib64/$library ]] || install -m 755 "/usr/lib64/$library" "$tree/usr/lib64/"
done
echo 00112233445566778899aabbccddeeff >"$tree/etc/machine-id"
install -m 755 "$binary" "$tree/usr/bin/rustysd"
ln -s rustysd "$tree/usr/bin/systemctl"
ln -s rustysd "$tree/usr/bin/journalctl"
ln -s rustysd "$tree/usr/bin/systemd-tmpfiles"
ln -s rustysd "$tree/usr/bin/systemd-analyze"
ln -s rustysd "$tree/usr/bin/rsdctl"
install -m 755 "$components/stormdnf" "$tree/usr/bin/"
install -m 755 "$components/tinycloudinit" "$tree/usr/local/sbin/"

# The units, and what is enabled.
cp -r "$units"/sshd* "$tree/usr/lib/systemd/system/"
cp "$units"/ssh-host-keys-migration.service "$tree/usr/lib/systemd/system/" 2>/dev/null || true
cp units/* "$components/tinycloudinit.service" "$tree/usr/lib/systemd/system/"
enable() { # unit target
  mkdir -p "$tree/etc/systemd/system/$2.wants"
  ln -s "/usr/lib/systemd/system/${1/@*./@.}" "$tree/etc/systemd/system/$2.wants/$1"
}
enable sshd.socket sockets.target
enable console-login@ttyS1.service getty.target
enable tinycloudinit-network.service network-online.target
enable no-network.service network-online.target
enable tinycloudinit.service multi-user.target
enable stormdnf-repolist.timer timers.target
enable needs-run.service multi-user.target

# The lines of Fedora's mysql-server and httpd, and some of every kind for both commands.
mkdir -p "$tree/usr/lib/tmpfiles.d" "$tree/usr/share/compare"
cp tmpfiles/mysql.conf tmpfiles/httpd.conf "$tree/usr/lib/tmpfiles.d/"
cp tmpfiles/compare.conf tmpfiles/compare.sh "$tree/usr/share/compare/"

cat >"$tree/etc/passwd" <<'P'
root:x:0:0:root:/root:/bin/bash
sshd:x:74:74:Privilege-separated SSH:/usr/share/empty.sshd:/usr/sbin/nologin
mysql:x:27:27:MySQL Server:/var/lib/mysql:/sbin/nologin
apache:x:48:48:Apache:/usr/share/httpd:/sbin/nologin
nobody:x:65534:65534:Kernel Overflow User:/:/usr/sbin/nologin
P
printf 'root:x:0:\ntty:x:5:\nsshd:x:74:\nmysql:x:27:\napache:x:48:\nnobody:x:65534:\n' >"$tree/etc/group"
printf 'NAME="Boot test"\nID=fedora\nVERSION_ID=43\n' >"$tree/etc/os-release"
printf 'UsePAM no\nAuthorizedKeysFile .ssh/authorized_keys\n' >"$tree/etc/ssh/sshd_config"
cat >"$tree/etc/yum.repos.d/test.repo" <<'R'
[boot-test]
name=Repository of the boot test
baseurl=https://repo.invalid/
enabled=1
gpgcheck=1
gpgkey=file:///etc/pki/rpm-gpg/none
R

# The drivers this machine's kernel has as modules, each after what it needs.
count=0
add_module() {
  local line file each
  line=$(grep -E "/$1\.ko[^:/]*:" "/lib/modules/$release/modules.dep") || return 0 # built in
  file=${line%%:*}
  for each in $(printf '%s\n' ${line#*:} | tac) "$file"; do
    grep -qxF "$each" "$work/added" 2>/dev/null && continue
    echo "$each" >>"$work/added"
    count=$((count + 1))
    case $each in
      *.xz) xz -dc "/lib/modules/$release/$each" ;;
      *.zst) zstd -qdc "/lib/modules/$release/$each" ;;
      *) cat "/lib/modules/$release/$each" ;;
    esac >"$tree/modules/$(printf %03d "$count").ko"
  done
}
for module in ahci sr_mod isofs e1000e evdev button; do add_module "$module"; done
(cd "$tree" && find . | cpio -o -H newc -R 0:0 --quiet) | gzip -1 >"$work/initramfs"

# The seed. The key is made for this run.
ssh-keygen -q -t ed25519 -N '' -C boot-test -f "$work/key"
mkdir "$work/cd"
printf 'instance-id: iid-boot-test\nlocal-hostname: boot-test\n' >"$work/cd/meta-data"
cat >"$work/cd/user-data" <<C
#cloud-config
users:
  - name: core
    lock_passwd: false
    passwd: "\$6\$EXAMPLE\$hash"
    shell: /bin/bash
    ssh_authorized_keys:
      - $(cat "$work/key.pub")
C
cat >"$work/cd/network-config" <<'C'
version: 2
ethernets:
  first:
    match: {macaddress: "52:54:00:00:00:01"}
    set-name: eth0
    addresses: [10.0.2.20/24]
    gateway4: 10.0.2.2
C
xorriso -as mkisofs -quiet -V cidata -J -r -o "$work/cidata.iso" "$work/cd" 2>/dev/null

python3 check.py --kernel "$kernel" --initramfs "$work/initramfs" --seed "$work/cidata.iso" \
  --key "$work/key" --sockets "$sockets"
