# Fedora's systemd-tmpfiles and ours, each on a root of its own with the same start.
# After each step both have to have the same files, owners, modes and exit status.
shopt -s globstar dotglob
umask 022
theirs=/usr/libexec/systemd/systemd-tmpfiles
begin() { # directory
  mkdir -p "$1"/{etc,run/{e1,emptied/x/y,at-boot/x,trees/{a/b,c},ztree/in,new-before,is-a-directory},usr/lib/tmpfiles.d,usr/share/tree/sub}
  cp /etc/{passwd,group,machine-id,os-release} "$1/etc/"
  echo one >"$1/usr/share/tree/one"
  echo two >"$1/usr/share/tree/sub/two"
  ln -s one "$1/usr/share/tree/link"
  chmod 0751 "$1/usr/share/tree/sub"
  chown 74:74 "$1/usr/share/tree/one"
  cd "$1/run" || exit
  mkdir a a-directory
  for name in add a/again a/kept there emptied/x/f emptied/f at-boot/f gone-1 gone-2 trees/a/b/f z-a z-b z-c ztree/plain ztree/in/run e2 is-a-file; do echo old >"$name"; done
  chmod 0755 ztree/in/run
  chmod 0444 ztree/plain
  ln -s nowhere link-kept
  ln -s nowhere link-new
  for name in aged aged-first aged-default all aged-e1 aged-boot aged-tree; do
    mkdir -p "$name"/{old,new,line,only-this,kept-dir}
    for file in f old/f new/f line/f only-this/f kept-dir/f kept-f sticky; do echo x >"$name/$file"; done
    echo x >"$name/new/young"
    chmod 1644 "$name/sticky"
    ln -s nowhere "$name/link"
    touch -h -d '3 days ago' "$name"/{f,old/f,new/f,line/f,only-this/f,kept-dir/f,kept-f,sticky,link}
    touch -d '3 days ago' "$name"/{old,new,line,only-this,kept-dir}
  done
  cd /
  cp /usr/share/compare/compare.conf "$1/usr/lib/tmpfiles.d/"
}
look() { # directory
  cd "$1" || exit
  for name in run/** usr/share/tree/**; do
    stat -c '%N %F %a %u %g' "$name"
    [[ ! -f $name || -L $name ]] || cat "$name"
  done
  cd /
}
same=0
step() { # arguments
  local ours=0 fedoras=0
  systemd-tmpfiles --root=/tmp/ours "$@" 2>/tmp/ours.err || ours=$?
  "$theirs" --root=/tmp/theirs "$@" 2>/tmp/theirs.err || fedoras=$?
  look /tmp/ours >/tmp/ours.txt
  look /tmp/theirs >/tmp/theirs.txt
  if [[ $ours == "$fedoras" && $(</tmp/ours.txt) == "$(</tmp/theirs.txt)" ]]; then
    same=$((same + 1))
    echo "same after: $*, status $ours"
  else
    echo "DIFFERENT after: $*: status $ours, Fedora's $fedoras"
    mapfile -t left </tmp/ours.txt
    mapfile -t right </tmp/theirs.txt
    for line in "${left[@]}"; do [[ $'\n'$(</tmp/theirs.txt)$'\n' == *$'\n'"$line"$'\n'* ]] || echo "ours: $line"; done
    for line in "${right[@]}"; do [[ $'\n'$(</tmp/ours.txt)$'\n' == *$'\n'"$line"$'\n'* ]] || echo "Fedora's: $line"; done
    echo "-- ours says"; cat /tmp/ours.err
    echo "-- Fedora's says"; cat /tmp/theirs.err
  fi
}
rm -rf /tmp/ours /tmp/theirs
begin /tmp/ours
begin /tmp/theirs
step --create
step --create
step --create --remove --boot
step --create --prefix=/run/late --exclude-prefix=/run/a
step --clean
step --clean --boot
rm -rf /tmp/ours* /tmp/theirs*
echo "SAME: $same"
