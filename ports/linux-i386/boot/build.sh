#!/bin/sh
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
target_crate=$(CDPATH= cd -- "$here/.." && pwd)
out=${1:-$target_crate/target/linux-i386}
format=${2:-aout}
case "$format" in
    aout) linker="$here/aout.ld" ;;
    elf) linker="$here/elf.ld" ;;
    *) echo 'Usage: build.sh [OUTPUT_DIR] [aout|elf]' >&2; exit 2 ;;
esac
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
cd "$target_crate"
export CARGO_PROFILE_RELEASE_OPT_LEVEL=s
export CARGO_PROFILE_RELEASE_STRIP=none
export RUSTFLAGS="-C link-arg=-T$linker -C force-unwind-tables=no"
cargo -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
    -Z build-std-features=compiler-builtins-mem build \
    --release --manifest-path "$target_crate/Cargo.toml" \
    --target "$here/i386-anix.json" --target-dir "$out/target"
elf=$out/target/i386-anix/release/anix-tiny
if [ "$format" = elf ]; then
    cp -- "$elf" "$out/anix.elf"
    exit 0
fi
objcopy -O binary --only-section=.text "$elf" "$out/text.bin"
python3 - "$elf" "$out" <<'PY'
from pathlib import Path
import struct
import sys

elf = Path(sys.argv[1]).read_bytes()
out = Path(sys.argv[2])
header = struct.unpack_from('<16sHHIIIIIHHHHHH', elf)
magic, elf_type, machine, _, entry, _, shoff, _, _, _, _, shsize, shnum, shstrndx = header
if magic[:6] != b'\x7fELF\x01\x01' or (elf_type, machine, entry) != (2, 3, 0):
    raise SystemExit('Expected statically linked little-endian i386 ELF at entry zero')
sections = [struct.unpack_from('<10I', elf, shoff + i * shsize) for i in range(shnum)]
names = elf[sections[shstrndx][4]:]
def name(section):
    return names[section[0]:].split(b'\0', 1)[0]

text = (out / 'text.bin').read_bytes()
text_size = (len(text) + 4095) & ~4095
bss = next(section for section in sections if name(section) == b'.bss')
if bss[1] != 8 or bss[3] != text_size:
    raise SystemExit('Expected BSS to follow the page-aligned a.out text')
if any(section[2] & 2 and name(section) not in (b'.text', b'.bss') for section in sections):
    raise SystemExit('Unexpected allocated ELF section')
exec_header = struct.pack('<8I', 0x10b, text_size, 0, bss[5], 0, 0, 0, 0)
(out / 'anix.aout').write_bytes(exec_header.ljust(1024, b'\0') + text.ljust(text_size, b'\0'))
PY
