#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -ne 1 ]; then
    echo "usage: $0 <path-to-deb>" >&2
    exit 1
fi

DEB="$(realpath "$1")"

dpkg-deb -I "$DEB"
dpkg-deb -c "$DEB"
dpkg-deb -f "$DEB" Depends | grep -q 'bash (>= 4.0.0)'
dpkg-deb -I "$DEB" conffiles | grep -qx '/etc/sample-app/sample.conf'

sudo apt-get install -y "$DEB"

test -x /usr/bin/sample-app
test "$(stat -c '%a' /usr/bin/sample-app)" = "755"
test "$(/usr/bin/sample-app)" = "sample-app ok"

test "$(stat -c '%a' /usr/share/sample-app/sample.txt)" = "644"
grep -qx 'hello from sample-app' /usr/share/sample-app/sample.txt

test -x /usr/share/sample-app/helper.sh
test "$(stat -c '%a' /usr/share/sample-app/helper.sh)" = "755"
test "$(/usr/share/sample-app/helper.sh)" = "helper ok"

test "$(stat -c '%a' /etc/sample-app/sample.conf)" = "640"
sudo grep -qx 'enabled = true' /etc/sample-app/sample.conf

# Unlike `-r`, this also removes configuration files.
sudo dpkg -P sample-app
test ! -e /usr/bin/sample-app
test ! -e /usr/share/sample-app/helper.sh
test ! -e /etc/sample-app/sample.conf
