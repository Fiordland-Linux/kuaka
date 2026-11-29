#!/bin/bash
set -euo pipefail

src=${1:-dist/kuaka-helper}
root=$(mktemp -d)
trap '/usr/bin/rm -rf -- "$root"' EXIT
helper=$root/helper
lock=$root/db/db.lck
sync=$root/db/sync
log=$root/pacman.log
fails=0

sed -e "s|^readonly PACMAN=/usr/bin/pacman$|readonly PACMAN=$root/pacman|" \
  -e "s|^readonly LOCK=/var/lib/pacman/db.lck$|readonly LOCK=$lock|" \
  -e "s|^readonly SYNC=/var/lib/pacman/sync$|readonly SYNC=$sync|" \
  -e "s|/etc/fiordland/channel|$root/channel|g" \
  -e "s|^    flags=\$(upgrade_flags)$|    \"$root/hook\"; flags=\$(upgrade_flags)|" \
  "$src" > "$helper"
chmod +x "$helper"
for want in "PACMAN=$root/pacman" "LOCK=$lock" "SYNC=$sync" "$root/channel" "\"$root/hook\";"; do
  grep -qF -- "$want" "$helper" || { echo "could not patch helper for $want"; exit 1; }
done
if grep -q /var/lib/pacman "$helper"; then
  echo "patched helper still points at /var/lib/pacman"
  exit 1
fi

cat > "$root/pacman" <<EOF
#!/bin/bash
set -u
if ! (set -C; echo "pacman \$\$" > "$lock") 2>/dev/null; then
  echo "error: failed to init transaction (unable to lock database)"
  echo "nolock \$*" >> "$log"
  exit 1
fi
echo "locked \$*" >> "$log"
sleep "\${FAKE_HOLD:-0}"
if [ "\$(cat "$lock" 2>/dev/null)" != "pacman \$\$" ]; then
  echo "stolen" >> "$log"
  exit 9
fi
rm -f "$lock"
exit 0
EOF
chmod +x "$root/pacman"

reset() {
  /usr/bin/rm -rf -- "$root/db" "$log" "$root/channel"
  mkdir -p "$sync"
  printf '<html>502 bad gateway</html>' > "$sync/core.db.sig"
  printf '\x89PGP' > "$sync/extra.db.sig"
  printf 'true\n' > "$root/hook"
  chmod +x "$root/hook"
  : > "$log"
}

run() {
  set +e
  out=$("$helper" "$@" 2>&1)
  code=$?
  set -e
}

not() {
  ! "$@"
}

check() {
  local name=$1
  shift
  if "$@"; then
    echo "ok   $name"
  else
    echo "FAIL $name"
    echo "     code=$code out=$out"
    echo "     log: $(tr '\n' ';' < "$log")"
    fails=$((fails + 1))
  fi
}

reset
echo "other 4242" > "$lock"
run upgrade
check "existing lock is reported busy" [ "$code" -eq 3 ]
check "existing lock is left alone" [ "$(cat "$lock")" = "other 4242" ]
check "busy run does not start pacman" [ ! -s "$log" ]
check "busy run does not touch signatures" [ -f "$sync/core.db.sig" ]
check "busy message names admin recovery" grep -qF "administrator can remove" <<< "$out"

reset
ln -s /dev/null "$lock"
run upgrade
check "symlinked lock is busy" [ "$code" -eq 3 ]
check "symlinked lock is kept" [ -L "$lock" ]

reset
ln -s "$root/nowhere" "$lock"
run upgrade
check "dangling symlink lock is busy" [ "$code" -eq 3 ]
check "dangling symlink lock is kept" [ -L "$lock" ]
check "dangling symlink target is not created" [ ! -e "$root/nowhere" ]

reset
run upgrade
check "free database upgrades" [ "$code" -eq 0 ]
check "pacman got the lock after the helper released it" grep -qx "locked -Syu --noconfirm" "$log"
check "corrupt signature removed" [ ! -e "$sync/core.db.sig" ]
check "real signature kept" [ -f "$sync/extra.db.sig" ]
check "no lock left behind" [ ! -e "$lock" ]

reset
printf 'stable\n' > "$root/channel"
run upgrade
check "stable channel uses -Syuu" grep -qx "locked -Syuu --noconfirm" "$log"

reset
cat > "$root/hook" <<EOF
#!/bin/bash
[ -f "$lock" ] || exit 7
set +e
"$helper" upgrade > "$root/second.out" 2>&1
echo \$? > "$root/second.code"
exit 0
EOF
run upgrade
check "helper holds the lock while it clears signatures" [ "$code" -eq 0 ]
check "second client is refused while the lock is held" [ "$(cat "$root/second.code")" = 3 ]
check "only one pacman ran" [ "$(grep -c "^locked" "$log")" -eq 1 ]

reset
cat > "$root/hook" <<EOF
#!/bin/bash
rm -f "$lock"
echo "other 777" > "$lock"
EOF
run upgrade
check "lock that changed owner is not deleted" [ "$(cat "$lock" 2>/dev/null)" = "other 777" ]
check "upgrade fails while the new owner holds the lock" [ "$code" -eq 1 ]
check "pacman refuses the new owner's lock" grep -q "^nolock" "$log"

reset
cat > "$root/hook" <<'EOF'
#!/bin/bash
kill -TERM "$PPID"
EOF
run upgrade
check "terminated helper fails" [ "$code" -ne 0 ]
check "terminated helper releases its lock" [ ! -e "$lock" ]
check "terminated helper does not start pacman" [ ! -s "$log" ]

reset
export FAKE_HOLD=0.3
pids=()
for i in $(seq 1 12); do
  "$helper" upgrade > "$root/race.$i" 2>&1 &
  pids+=($!)
done
codes=()
for p in "${pids[@]}"; do
  set +e
  wait "$p"
  codes+=($?)
  set -e
done
unset FAKE_HOLD
code="${codes[*]}"
out=
check "racing clients never steal a live lock" not grep -q stolen "$log"
unexpected=$(printf '%s\n' "${codes[@]}" | grep -cvx '[013]' || true)
check "racing clients only succeed, report busy or fail to lock" [ "$unexpected" -eq 0 ]
check "racing clients leave no lock behind" [ ! -e "$lock" ]
check "at least one racing client upgraded" grep -q "^locked" "$log"

if [ "$fails" -ne 0 ]; then
  echo "$fails helper lock checks failed"
  exit 1
fi
echo "all helper lock checks passed"
