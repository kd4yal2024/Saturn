#!/bin/busybox sh
set -eu
bb=/bin/busybox
fail() {
    echo "XDMA_HARDENING_GUEST_FAIL $*"
    "$bb" dmesg
    "$bb" poweroff -f
    exit 1
}

"$bb" mount -t proc proc /proc
"$bb" mount -t sysfs sysfs /sys
"$bb" mount -t devtmpfs devtmpfs /dev
release=$("$bb" uname -r)
[ "$("$bb" uname -m)" = aarch64 ] || fail architecture
echo "XDMA_HARDENING_KERNEL $release"
for invalid in 0 268435456; do
    if "$bb" insmod /modules/xdma.ko "desc_blen_max=$invalid"; then
        fail "invalid length accepted $invalid"
    fi
done
case "$("$bb" cat /proc/cmdline)" in
    *xdma_length=min*) len=1 ;;
    *) len=268435455 ;;
esac
"$bb" insmod /modules/xdma.ko "desc_blen_max=$len" || fail driver-load
[ "$("$bb" cat /sys/module/xdma/parameters/desc_blen_max)" = "$len" ] || fail descriptor-length
"$bb" dmesg | "$bb" grep -Fq 'XDMA_HARDENING_OFFLINE PCI probe disabled' || fail binding-guard
if (echo 2048 >/sys/module/xdma/parameters/desc_blen_max) 2>/dev/null; then
    fail descriptor-length-is-writable
fi
for instance in /sys/bus/pci/drivers/xdma/????:*; do
    [ ! -e "$instance" ] || fail unexpected-pci-binding
done
"$bb" insmod /modules/xdma_hardening_fixture.ko || fail fixture
"$bb" dmesg | "$bb" grep -F XDMA_HARDENING_FIXTURE_PASS || fail missing-fixture-marker
echo "XDMA_HARDENING_GUEST_PASS release=$release length=$len"
"$bb" poweroff -f
