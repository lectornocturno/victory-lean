#!/bin/sh
# Builds the native helper: victory_linux.dll (PE, marked as Wine builtin) and
# victory_linux.so (unix library), both into $1 (default: ./out). At launch,
# WINEDLLPATH must name that folder; victory.exe loads the DLL by its full path
# from there (VICTORY_NATIVE_REMAP=1) and Wine pairs it with the .so.
# Links against Proton's ntdll.so (by soname only; no rpath).
# `build.sh <out> probe` also builds probe.exe, the standalone test.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=${1:-$here/out}
proton=${PROTON_DIR:-$HOME/.steam/steam/steamapps/common/Proton - Experimental}
ntdll_dir="$proton/files/lib/wine/x86_64-unix"
mkdir -p "$out"
x86_64-w64-mingw32-gcc -O2 -Wall -shared -nostartfiles -Wl,--entry,DllMain -o "$out/victory_linux.dll" \
    "$here/victory_linux_pe.c" -lkernel32
# Wine's builtin marker in the DOS stub (ntdll refuses an unmarked PE as builtin).
python3 - "$out/victory_linux.dll" <<'PY'
import struct, sys
p = sys.argv[1]; b = bytearray(open(p, 'rb').read())
assert struct.unpack_from('<I', b, 0x3c)[0] >= 0x60, 'PE header too close to fit the marker'
b[0x40:0x60] = b'Wine builtin DLL'.ljust(32, b'\0')
open(p, 'wb').write(b)
PY
gcc -O2 -Wall -Wno-format-truncation -shared -fPIC -fvisibility=hidden -o "$out/victory_linux.so" "$here/victory_linux_unix.c" \
    -L"$ntdll_dir" -l:ntdll.so -Wl,-z,defs -Wl,--no-undefined
if [ "${2:-}" = probe ]; then
    x86_64-w64-mingw32-gcc -O2 -Wall -I"$here" -o "$out/probe.exe" "$here/probe.c"
fi
echo "helper built in $out"
