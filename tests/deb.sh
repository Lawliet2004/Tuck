#!/bin/sh
# .deb tests. They install and break real packages, so run them ONLY in a
# throwaway container, as root, with a tuck built with --features failpoints:
#   docker run --rm --network none -v "$PWD/tuck:/tuck:ro" \
#     -v "$PWD/tests/deb.sh:/t.sh:ro" debian:13 sh /t.sh /tuck [part]
# Parts: basic, fresh, upgrade, failing. Default: all. Each needs about a minute
# or less, and separate containers can run them side by side.
set -u
[ -f /.dockerenv ] || { echo "refusing to run outside a container"; exit 1; }
tuck=$1 part=${2:-all}
export HOME=/root TUCK_LOCK_TIMEOUT=20
mkdir -p /w /repo; cd /w || exit 1
arch=$(dpkg --print-architecture)
fails=0 passes=0
ok() { passes=$((passes + 1)); }
bad() { fails=$((fails + 1)); echo "FAIL [$t] $1"; sed 's/^/     | /' /w/log | tail -n 12; }
is() { if [ "$2" = "$3" ]; then ok; else bad "$1: wanted '$3', got '$2'"; fi; }
says() { if grep -qF -- "$1" /w/log; then ok; else bad "output lacks '$1'"; fi; }
here() { if [ -e "$1" ]; then ok; else bad "$1 is missing"; fi; }
gone() { if [ ! -e "$1" ]; then ok; else bad "$1 still exists"; fi; }
# state <pkg> -> "installed 1.0", or "none"
state() { dpkg-query -W -f '${db:Status-Status} ${Version}' "$1" 2>/dev/null | sed 's/^not-installed.*//' | grep . || echo none; }
run() { "$tuck" "$@" >/w/log 2>&1; rc=$?; }

# deb <output> <name> <version> <depends> [script=body ...]
deb() {
    out=$1 n=$2 v=$3 dep=$4; shift 4
    rm -rf /w/build; mkdir -p /w/build/DEBIAN /w/build/usr/bin /w/build/etc
    printf '#!/bin/sh\necho %s %s\n' "$n" "$v" >/w/build/usr/bin/"$n"; chmod 755 /w/build/usr/bin/"$n"
    echo "default $v" >/w/build/etc/"$n".conf; echo "/etc/$n.conf" >/w/build/DEBIAN/conffiles
    { echo "Package: $n"; echo "Version: $v"; echo "Architecture: ${A:-$arch}"
      echo "Maintainer: t <t@example.com>"; echo "Installed-Size: 10"
      [ -z "$dep" ] || echo "Depends: $dep"
      [ -z "${CONFLICTS:-}" ] || echo "Conflicts: $CONFLICTS"
      echo "Description: test"; } >/w/build/DEBIAN/control
    for s in "$@"; do
        printf '#!/bin/sh\n%s\n' "${s#*=}" >/w/build/DEBIAN/"${s%%=*}"; chmod 755 /w/build/DEBIAN/"${s%%=*}"
    done
    dpkg-deb -b /w/build "$out" >/dev/null || exit 1
}
index() {
    for f in /repo/*.deb; do
        dpkg-deb -f "$f"
        echo "Filename: ./${f##*/}"; echo "Size: $(wc -c <"$f")"
        echo "SHA256: $(sha256sum "$f" | cut -d' ' -f1)"; echo
    done >/repo/Packages
    apt-get update -qq >/dev/null 2>&1 || { echo "cannot index the test repo"; exit 1; }
}
clean() {
    unset TUCK_KILL_AT TUCK_FAIL_AT
    dpkg --purge --force-all app dep other user baddep >/dev/null 2>&1
    rm -rf /root/.local/share/tuck /root/.local/state/tuck
    rm -f /root/.local/bin/app /w/*.deb /w/held /etc/app.conf
}
settled() { # no trace of an unfinished transaction, and dpkg is healthy
    gone /root/.local/state/tuck/journal.json
    is "staging" "$(ls -A /root/.local/share/tuck/staging)" ""
    is "dpkg --audit" "$(dpkg --audit)" ""
}
# dpkg's lock is an fcntl lock, which perl-base can take.
hold() {
    perl -e 'use Fcntl; open(my $f, "+<", "/var/lib/dpkg/lock-frontend") or die; my $l = pack("s s x4 q q l x4", F_WRLCK, 0, 0, 0, 0); fcntl($f, F_SETLK, $l) or die; $| = 1; print "held\n"; sleep $ARGV[0];' "$1" >/w/held &
    for i in $(seq 50); do [ -s /w/held ] && return; sleep 0.1; done
    bad "could not take dpkg's lock"
}

# The container's own package sources can't be reached; use only the test repo.
mkdir -p /old-sources; mv /etc/apt/sources.list /etc/apt/sources.list.d/* /old-sources/ 2>/dev/null
echo "deb [trusted=yes] file:/repo ./" >/etc/apt/sources.list
deb /repo/dep.deb dep 1.0 ""
deb /repo/app1.deb app 1.0 ""
deb /repo/other.deb other 1.0 ""
deb /repo/baddep.deb baddep 1.0 "" "postinst=exit 1"
index

if [ $part = all ] || [ $part = basic ]; then
t="install, upgrade, remove"; clean
deb app.deb app 1.5 dep "postinst=echo configured"
run --dry-run app.deb; is rc $rc 0; says "Adds       1 it depends on: dep"; says "setup scripts as root"; is app "$(state app)" none; here app.deb
run -y app.deb; is rc $rc 0; says "Installed app. Run: app"; gone app.deb
is app "$(state app)" "installed 1.5"; is dep "$(state dep)" "installed 1.0"; is runs "$(app)" "app 1.5"; settled
run list; says "1.5"; run info app; says "managed by dpkg"; says "Brought   dep"
echo "my edit" >/etc/app.conf
deb app2.deb app 2.0 dep; run -y app2.deb; is rc $rc 0; is app "$(state app)" "installed 2.0"
is "edited settings survive" "$(cat /etc/app.conf)" "my edit"
deb app2.deb app 2.0 dep; run -y app2.deb; is rc $rc 0; says "Reinstalls"; gone app2.deb
deb old.deb app 1.7 ""; run -y old.deb; is rc $rc 1; says "newer than this file"; here old.deb
run rm -y app; is rc $rc 0; says "no longer needed: dep"; is app "$(state app)" "config-files 2.0"; settled
run list; says "No apps installed"

t="purge"; clean
deb app.deb app 1.5 ""; run -y app.deb; run rm -y --purge app; is rc $rc 0; is app "$(state app)" none; gone /etc/app.conf

t="refusals change nothing"; clean
before=$(dpkg-query -W | sort)
deb a.deb app 1.5 "no-such-package"; run -y a.deb; is rc $rc 1; says "no-such-package"; here a.deb
A=s390x; deb a.deb app 1.5 ""; A=; run -y a.deb; is rc $rc 1; says "is for s390x"
deb a.deb app 1.5 ""; size=$(wc -c <a.deb)
for cut in $((size / 2)) $((size - 20)); do
    head -c $cut a.deb >b.deb; run -y b.deb; is "rc, cut at $cut of $size" $rc 1; says "damaged"; here b.deb
done
run -y --name x a.deb; is rc $rc 1; says "don't apply"
run -y --sha256 00 a.deb; is rc $rc 1; says "does not match"
dpkg-query -W | sort >/w/log; is "package list" "$(echo "$before" | diff - /w/log)" ""
apt-get install -y -qq other >/dev/null 2>&1
CONFLICTS=other; deb c.deb app 1.5 ""; CONFLICTS=; run -y c.deb; is rc $rc 1; says "would remove other packages"; is other "$(state other)" "installed 1.0"; here c.deb
settled

t="failing postinst is undone"; clean
deb app.deb app 1.5 dep "postinst=exit 1"
run -y app.deb; is rc $rc 1; says "install failed and was undone"; here app.deb
is app "$(state app)" none; is dep "$(state dep)" none; settled

t="failing dependency is undone"; clean
deb app.deb app 1.5 "baddep"
run -y app.deb; is rc $rc 1; here app.deb; is app "$(state app)" none; is baddep "$(state baddep)" none; settled

t="undo keeps earlier settings"; clean
apt-get install -y -qq app=1.0 >/dev/null 2>&1; echo mine >/etc/app.conf; apt-get remove -y -qq app >/dev/null 2>&1
deb app.deb app 1.5 "" "postinst=exit 1"; run -y app.deb; is rc $rc 1
is app "$(state app | cut -d' ' -f1)" "config-files"; is settings "$(cat /etc/app.conf)" mine; settled

t="failed upgrade returns to the old version"; clean
cp /repo/app1.deb app1.deb; run -y app1.deb; is rc $rc 0
deb app.deb app 2.0 dep "postinst=exit 1"
run -y app.deb; is rc $rc 1; says "undone"; here app.deb
is app "$(state app)" "installed 1.0"; is dep "$(state dep)" none; is runs "$(app)" "app 1.0"; settled
run list; says "1.0"

t="failed upgrade that can't be undone says so"; clean
deb app.deb app 1.2 ""; run -y app.deb; is rc $rc 0
deb app2.deb app 2.0 "" "postinst=[ -e /fixed ]"
run --dry-run app2.deb; says "could not be undone"
run -y app2.deb; is rc $rc 3; says "sudo dpkg --configure -a"; here app2.deb
gone /root/.local/state/tuck/journal.json
run list; says "(broken)"
run -y app2.deb; is rc $rc 1; says "broken state"
touch /fixed; dpkg --configure -a >/dev/null 2>&1; rm /fixed   # the advice given
run list; says "2.0"; settled

t="failing preinst on upgrade"; clean
deb app.deb app 1.2 ""; run -y app.deb
deb app2.deb app 2.0 "" "preinst=exit 1"; run -y app2.deb
is rc $rc 1; is app "$(state app)" "installed 1.2"; here app2.deb; settled

t="removal safety"; clean
deb app.deb app 1.5 "" "prerm=[ -e /fixed ]"; run -y app.deb
deb user.deb user 1.0 app; dpkg -i user.deb >/dev/null 2>&1
run rm -y app; is rc $rc 1; says "other packages need this"; is app "$(state app)" "installed 1.5"
dpkg --purge user >/dev/null 2>&1
run rm -y app; [ $rc -ne 0 ]; is "failure reported" $? 0; run list; says "app"
touch /fixed; run rm -y app; is rc $rc 0; rm /fixed; run list; says "No apps"

t="changed outside tuck"; clean
deb app.deb app 1.5 ""; run -y app.deb; apt-get remove -y -qq app >/dev/null 2>&1
run list; says "(removed)"; run rm -y app; is rc $rc 0; run list; says "No apps"

t="same name as an archive app"; clean
mkdir -p x; printf '#!/bin/sh\necho tar\n' >x/app; chmod 755 x/app; tar cf app-1.0.tar x
cp app-1.0.tar keep.tar; run -y app-1.0.tar; is rc $rc 0
deb app.deb app 1.5 ""; run -y app.deb; is rc $rc 1; says "from an archive"; here app.deb
run rm -y app; run -y app.deb; is rc $rc 0
run -y --name app keep.tar; is rc $rc 1; says "from a .deb"; here keep.tar

t="lock released in time"; clean
deb app.deb app 1.5 ""; hold 3
run -y app.deb; is rc $rc 0; is app "$(state app)" "installed 1.5"; wait; settled
export TUCK_LOCK_TIMEOUT=1
t="lock never released"; clean
deb app.deb app 1.5 ""; hold 6
run -y app.deb; is rc $rc 1; is app "$(state app)" none; here app.deb; settled; wait
t="lock blocks a reinstall"; clean
deb app.deb app 1.5 ""; run -y app.deb; deb app.deb app 1.5 ""; hold 6
run -y app.deb; is rc $rc 1; here app.deb; is app "$(state app)" "installed 1.5"; settled; wait
export TUCK_LOCK_TIMEOUT=20

t="tuck killed while apt works on"; clean
deb app.deb app 1.5 dep "postinst=sleep 3"
"$tuck" -y app.deb >/dev/null 2>&1 & p=$!
for i in $(seq 100); do [ "$(state app | cut -d' ' -f1)" = half-configured ] && break; sleep 0.1; done
kill -9 $p; wait $p 2>/dev/null
run list; says "was interrupted"          # reading never repairs
run rm -y nothing; says "Waiting for an earlier apt run"; says "was finished"
is app "$(state app)" "installed 1.5"; gone app.deb; run list; says "1.5"; settled

fi

for op in fresh upgrade failing; do
    [ $part = all ] || [ $part = $op ] || continue
    for how in KILL FAIL; do
        at=0 undone=0 finished=0
        while :; do
            at=$((at + 1)); t="$op, $how at step $at"; clean
            [ $at -lt 40 ] || { bad "never finished"; break; }
            was=none; [ $op = fresh ] || { cp /repo/app1.deb app1.deb; run -y app1.deb; was="installed 1.0"; }
            script="postinst=true"; [ $op != failing ] || script="postinst=exit 1"
            deb app.deb app 2.0 dep "$script"
            export "TUCK_${how}_AT=$at"; run -y app.deb; first=$rc
            said=$(cat /w/log)
            unset TUCK_KILL_AT TUCK_FAIL_AT
            fired=0; [ $first -ne 137 ] || fired=1
            [ $how = KILL ] || { grep -q injected /w/log && fired=1; }
            run rm -y nothing
            now=$(state app)
            if [ "$now" = "installed 2.0" ] && [ $op != failing ]; then
                finished=$((finished + 1)); is dep "$(state dep)" "installed 1.0"
                # A failed install may still stand, but only if tuck said so.
                [ $first -eq 0 ] || [ $first -eq 137 ] || echo "$said" | grep -q "is installed, but"; is "told the truth" $? 0
                [ $how = FAIL ] || gone app.deb
                run list; says "2.0"
            else
                undone=$((undone + 1)); is app "$now" "$was"; is dep "$(state dep)" none; here app.deb
            fi
            settled
            [ $fired -eq 1 ] || break
        done
        t="$op $how"; [ $at -gt 3 ]; is "steps were hit" $? 0
        echo "     $op/$how: $((at - 1)) steps hit, $undone undone, $finished finished"
    done
done
echo "$passes checks passed, $fails failed"
[ $fails -eq 0 ]
