#!/bin/sh
# x86Sim: the host_support wire test (host/simbridge/hswire.h against Apple's CoreSimulatorBridge's MIG stubs), built
# and run natively on Linux. Output in ${TMPDIR:-/tmp}.
set -e
X=$(cd "$(dirname "$0")/../.." && pwd)
O=$(mktemp -d "${TMPDIR:-/tmp}/simbridge-wire.XXXXXX"); trap 'rm -rf "$O"' EXIT
${CC:-cc} -O1 -Wall -Wextra -Wno-unused-parameter -I "$X/host/simbridge" -o "$O/wire_test" "$X/tests/simbridge/wire_test.c"
"$O/wire_test"
