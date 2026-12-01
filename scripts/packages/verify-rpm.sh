#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -ne 1 ]; then
    echo "usage: $0 <path-to-rpm>" >&2
    exit 1
fi

RPM="$(realpath "$1")"

rpm -Kv --nosignature "$RPM"
rpm -qip "$RPM"
rpm -qp --qf '[%{FILEMODES:perms} %{FILENAMES}\n]' "$RPM"
rpm -qRp "$RPM"
rpm -qRp "$RPM" | grep -qx 'bash >= 4.0.0'
rpm -qRp "$RPM" | grep -q 'libc\.so\.6'

dnf install -y --nogpgcheck "$RPM"

test -x /usr/bin/sample-app
test "$(stat -c '%a' /usr/bin/sample-app)" = "755"
test "$(/usr/bin/sample-app)" = "sample-app ok"

test "$(stat -c '%a' /usr/share/sample-app/sample.txt)" = "644"
grep -qx 'hello from sample-app' /usr/share/sample-app/sample.txt

test -x /usr/share/sample-app/helper.sh
test "$(stat -c '%a' /usr/share/sample-app/helper.sh)" = "755"
test "$(/usr/share/sample-app/helper.sh)" = "helper ok"

test "$(stat -c '%a' /etc/sample-app/sample.conf)" = "640"
grep -qx 'enabled = true' /etc/sample-app/sample.conf

dnf remove -y sample-app
test ! -e /usr/bin/sample-app
test ! -e /usr/share/sample-app/helper.sh
test ! -e /etc/sample-app/sample.conf
