# The Bochs reference

`cpp_orig/bochs` is the Bochs source this port mirrors. It is a checkout of
the `r3bb1t/Bochs` fork whose `master` tracks `bochs-emu/Bochs`; it is not part
of this repository (`/cpp_orig` is ignored), so this file pins it.

| | |
|---|---|
| Commit | `f87c5e226add9a319902fd3fce5a11a38f22b3f9` |
| Upstream date | 2026-10-03 |
| Previous reference | `9cd6d6353b21a1faa736590c1708c70d6d6eb730` (2026-07-28) |
| Port synced to | the previous reference; the 322 upstream commits since are not ported yet |

Until a commit is ported, the port can differ from the reference wherever that
commit changed Bochs. Three of those commits fix bugs this port recorded —
VRSQRT14's power-of-two case (`a0d1ee9a2`), KSHIFTLW and KSHIFTRW by 15
(`2c1dca87d`), and the quadword shifts by 64 (`be01ec83e`, `8908f189d`) — see
`upstream/bochs/issues.md` and divergences D8 and D9.

## Build options the port mirrors

The two Bochs builds kept beside the reference (`cpp_orig/bochs/build-mingw`,
`build-bench-nosmp`) are configured with `--enable-cpu-level=6
--enable-x86-64 --enable-vmx=2 --enable-svm --enable-avx --enable-evex
--enable-pci`. The port follows them, with six options ported ahead:

| Option | Reference build | Port |
|---|---|---|
| `BX_SUPPORT_EVEX` | 1 | implemented |
| `BX_SUPPORT_AMX` | 0 | not implemented; AMX and ACE encodings decode as #UD (`scripts/decoder/gen_opmap_evex.py` `REFERENCE_BUILD`, `scripts/decoder/gen_vex_slots.py`) |
| `BX_SUPPORT_CET` | 0 | ported ahead |
| `BX_SUPPORT_FRED` | 0 | ported ahead |
| `BX_SUPPORT_PKEYS` | 0 | ported ahead |
| `BX_SUPPORT_UINTR` | 0 | ported ahead |
| `BX_SUPPORT_SMP` | 0 | ported ahead (multiple processors) |
| `BX_SUPPORT_GEFORCE` | 0 | ported ahead (divergence D13) |

## Updating the reference

Compare revisions before updating the local checkout. Run these commands
from the rusty_box root with Git, Python 3 and a Bochs clone in `cpp_orig/bochs`.

```sh
git -C cpp_orig/bochs fetch https://github.com/bochs-emu/Bochs.git master
python3 upstream/bochs/inventory.py HEAD FETCH_HEAD
```

[The inventory tool](inventory.py) reads both commits from the Bochs checkout.
It prints a Markdown report to standard output. Pass `--checkout PATH` for a
different local clone. The tool leaves both working trees untouched.

1. Review the changed files by subsystem. The symbol matches suggest Rust
   locations to inspect. Check the exclusions against the build options above.
2. After reviewing the diff, update the Bochs checkout with a fast-forward to
   the exact revision you compared.
3. Run the [decoder generators](../../scripts/decoder/) and review their output.
   Track which commits have been ported and update the reference table.

The `X86Feature` order must match `cpu/decoder/features.h`.
`gen_opcode_isa.py` checks that order. When adding a feature, review the
generated tables and update the snapshot version for saved feature bits.
