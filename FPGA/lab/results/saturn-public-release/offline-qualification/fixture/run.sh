#!/bin/bash
set -Eeuo pipefail
cd /var/tmp/saturn-offline-qualification
finish() {
    local status=$?
    if (( status == 0 )); then
        echo SATURN_IMAGE_FIXTURE_PASS
    else
        echo "SATURN_IMAGE_FIXTURE_FAILED status=$status"
    fi
    systemctl --force poweroff
}
trap finish EXIT
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
if compgen -G '/dev/xdma*' >/dev/null || [[ -e /dev/vfio/vfio ]]; then
    echo Unexpected hardware exposure
    exit 1
fi
uname -mr
cat /etc/os-release
getconf GNU_LIBC_VERSION
systemctl show -p Version --value
dpkg-query -W -f='${Package} ${Version}\n' libfftw3-double3 libopus0 libgcc-s1 libc6 || :
for version in signed-rc1 formatted; do
    hash="$(sha256sum "$version" | cut -d ' ' -f 1)"
    expected="$(cat "$version.sha256")"
    test "$hash" = "$expected"
    python3 check-runtime.py "$version" "$expected"
    "./$version" --native-build-info
done
mkdir -p /var/tmp/saturn-offline-tests
export TMPDIR=/var/tmp/saturn-offline-tests
install -d -m 0700 -o pi -g "$(id -gn pi)" /var/tmp/saturn-offline-user-tests
tar -xzf saturn-source.tar.gz
export PATH="$PWD/test-tools/usr/bin:$PATH"
export LD_LIBRARY_PATH="$PWD/test-tools/usr/lib/aarch64-linux-gnu"
jq --version
for name in test-saturn-transactional-restore.sh test-saturn-release-config.py; do
    case "$name" in *.sh) runner=bash ;; *.py) runner=python3 ;; esac
    if [[ "$name" == test-saturn-release-install.sh ]]; then
        "$runner" "saturn/tests/$name"
    else
        runuser -u pi -- env PATH="$PATH" LD_LIBRARY_PATH="$LD_LIBRARY_PATH" TMPDIR=/var/tmp/saturn-offline-user-tests "$runner" "saturn/tests/$name"
    fi
    printf 'SATURN_IMAGE_CASE_PASS %s\n' "$name"
done
