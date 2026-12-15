"""Print a Markdown inventory of Bochs changes and matching Rust citations."""

import argparse
import collections
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def git(*args):
    try:
        return subprocess.check_output(
            ["git", "-C", str(REF), *args], encoding="utf-8", errors="replace"
        )
    except subprocess.CalledProcessError as error:
        raise SystemExit(error.returncode) from error


def commit(revision):
    return git("rev-parse", "--verify", "--end-of-options", revision + "^{commit}").strip()


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("old", help="base revision in the Bochs checkout")
parser.add_argument("new", help="target revision in the same checkout")
parser.add_argument("--checkout", type=Path, default=ROOT / "cpp_orig" / "bochs",
                    help="Bochs working tree (default: cpp_orig/bochs)")
args = parser.parse_args()
REF = args.checkout.resolve()
if not (REF / ".git").exists() or not (REF / "bochs" / "cpu").is_dir():
    parser.error(f"expected a Bochs checkout at {REF}")
OLD = commit(args.old)
NEW = commit(args.new)

# ---- what does not apply, and why --------------------------------------
NA = [
    (r"^\.github/", "upstream CI"),
    (r"^bochs/(gui|bx_debug|build|doc|docs-html|misc)/", "host GUI / debugger / packaging / docs"),
    (r"^bochs/(configure|configure\.ac|Makefile\.in|config\.h\.in|osdep\.(cc|h)|plugin\.(cc|h)|main\.cc|logio\.cc|bxthread\.h|win32usbres\.rc|bxdisasm\.cc|README|CHANGES|PARAM_TREE\.txt|\.bochsrc|config\.cc|param_names\.h|cpudb\.h)$", "host build / config / launcher"),
    (r"^bochs/cpu/decoder/disasm\.cc$", "disassembler (the port has none)"),
    (r"^bochs/iodev/(usb|sound|network)/", "device the port does not have"),
    (r"^bochs/iodev/(floppy|gameport|parallel)\.(cc|h)$|^bochs/iodev/display/svga_cirrus\.(cc|h)$|^bochs/iodev/hdimage/vvfat\.(cc|h)$",
     "device the port does not have"),
    (r"^bochs/iodev/extfpuirq\.(cc|h)$", "device the port does not have (pre-existing gap: no IRQ 13 FPU-error routing)"),
    (r"^bochs/memory/Makefile\.in$", "build file"),
    (r"^bochs/cpu/avx/(amx|amx_\w+|ace_\w+|fp8|bf8|hf8)\.(cc|h)$", "AMX/ACE (BX_SUPPORT_AMX 0 in the reference build)"),
    (r"^bochs/cpu/(Makefile\.in|todo)$", "build file / notes"),
    (r"^bochs/cpu/avx/Makefile\.in$|^bochs/cpu/fpu/Makefile\.in$|^bochs/cpu/softfloat3e/Makefile\.in$|^bochs/cpu/cpudb/Makefile\.in$", "build file"),
]
SHIPPED_MODELS = {"bochs/cpu/cpudb/intel/corei7_skylake-x.cc", "bochs/cpu/cpudb/amd/ryzen.cc"}
LATER = {"bochs/cpu/cpudb/intel/arrow_lake.cc": "step D (Arrow Lake model)",
         "bochs/cpu/uintr.cc": "step B (UINTR) for the functions the port lacks"}

def na_reason(path):
    for pat, why in NA:
        if re.search(pat, path):
            return why
    if path.startswith("bochs/cpu/cpudb/") and path not in SHIPPED_MODELS and not path.endswith(("Makefile.in",)) and path not in LATER:
        return "CPU model the port does not ship"
    return None

AREAS = [
    ("decoder", r"^bochs/cpu/decoder/"),
    ("cpu-models", r"^bochs/cpu/cpudb/|^bochs/cpu/cpuid\.(cc|h)$"),
    ("fpu", r"^bochs/cpu/fpu/|^bochs/cpu/i387\.h$"),
    ("softfloat", r"^bochs/cpu/softfloat3e/"),
    ("avx", r"^bochs/cpu/avx/|^bochs/cpu/simd_\w+\.h$|^bochs/cpu/xmm\.h$|^bochs/cpu/sse_\w+\.cc$|^bochs/cpu/cpu_templates_pfp\.h$|^bochs/cpu/wide_int\.(cc|h)$"),
    ("icache-trace", r"^bochs/cpu/icache\.(cc|h)$|^bochs/cpu/idiom\.cc$"),
    ("vmx-svm", r"^bochs/cpu/(vmx|vmcs|vmexit|vapic|svm)\.(cc|h)$"),
    ("cpu-core", r"^bochs/cpu/"),
    ("devices", r"^bochs/iodev/|^bochs/memory/|^bochs/pc_system\.(cc|h)$|^bochs/bochs\.h$"),
    ("bios", r"^bochs/bios/"),
    ("instrument", r"^bochs/instrument/"),
]
def area(path):
    for name, pat in AREAS:
        if re.search(pat, path):
            return name
    return "other"

# ---- commits per file ----------------------------------------------------
commits_of = collections.defaultdict(list)
subject = {}
cur = None
for line in git("log", "--reverse", "--name-only", "--format=== %h %s", f"{OLD}..{NEW}", "--").splitlines():
    if line.startswith("== "):
        sha, _, subj = line[3:].partition(" ")
        cur = sha
        subject[sha] = subj
    elif line.strip() and cur:
        commits_of[line.strip()].append(cur)

# ---- the port's citations of Bochs symbols --------------------------------
rust_files = [p for d in ("rusty_box/src", "rusty_box_decoder/src", "rusty_box_devices/src", "rusty_box_core/src")
              for p in (ROOT / d).rglob("*.rs") if ".tmp." not in p.name]
word_at = collections.defaultdict(list)
for p in sorted(rust_files):
    rel = p.relative_to(ROOT).as_posix()
    for n, text in enumerate(p.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
        for w in set(re.findall(r"[A-Za-z_]\w{3,}", text)):
            if len(word_at[w]) < 3 and not any(h.startswith(rel + ":") for h in word_at[w]):
                word_at[w].append(f"{rel}:{n}")
def cites(symbol):
    if not symbol or len(symbol) < 4:
        return []
    return word_at.get(symbol, [])

FUNC = re.compile(r"(?:BX_CPU_C|bx_\w+_c|bx_\w+_t|\w+_t)::(~?\w+)|^\s*(?:static\s+)?(?:BX_CPP_INLINE\s+)?[\w:<>\*\s]+?\b(\w+)\s*\(")
def func_of(text):
    m = FUNC.search(text or "")
    if not m:
        return ""
    symbol = m.group(1) or m.group(2)
    return "" if symbol in {"if", "for", "while", "switch", "sizeof"} else symbol

# ---- hunks ---------------------------------------------------------------
rows = collections.defaultdict(list)
na_files = collections.defaultdict(list)
diff = git("diff", "-U0", "--no-color", "--no-ext-diff", "--no-textconv",
           "--src-prefix=a/", "--dst-prefix=b/", OLD, NEW, "--")
path = None
binary = set()
for line in diff.splitlines():
    if line.startswith("diff --git "):
        path = line.split(" b/", 1)[-1]
        continue
    if line.startswith("Binary files"):
        binary.add(path)
        continue
    m = re.match(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@ ?(.*)$", line)
    if m and path:
        rem = int(m.group(2) or 1) if m.group(2) != "0" else 0
        add = int(m.group(4) or 1) if m.group(4) != "0" else 0
        rows[path].append([int(m.group(3)), func_of(m.group(5)), add, rem, []])
        continue
    if path and rows.get(path) and line[:1] in "+-" and not line.startswith(("+++", "---")):
        fn = func_of(line[1:])
        if fn and fn not in rows[path][-1][4]:
            rows[path][-1][4].append(fn)

out = []
out.append("# Bochs reference changes\n")
out.append(f"Bochs `{OLD[:9]}..{NEW[:9]}`. Line numbers refer to the target revision. "
           "The last column shows where Rust code names the symbol.\n")
summary = collections.Counter()
paths = sorted(rows.keys() | binary)
for p in paths:
    why = na_reason(p)
    if why:
        na_files[why].append(p)
        continue
    summary[area(p)] += 1

if na_files:
    out.append("## Excluded files\n")
for why, files in sorted(na_files.items()):
    out.append(f"- **{why}** ({len(files)} files): " + ", ".join(f"`{f}`" for f in files))
out.append("")
for name, _ in AREAS + [("other", "")]:
    files = [p for p in paths if not na_reason(p) and area(p) == name]
    if not files:
        continue
    out.append(f"## {name} ({len(files)})\n")
    for p in files:
        later = LATER.get(p)
        cs = commits_of.get(p, [])
        out.append(f"### `{p}`" + (f" — also feeds {later}" if later else ""))
        out.append(f"Commits ({len(cs)}): " + ", ".join(cs))
        if p in binary:
            out.append("- binary file changed\n")
            continue
        out.append("")
        out.append("| New line | Context | Symbols | +/- | Rust matches |")
        out.append("|---|---|---|---|---|")
        for ln, ctx, add, rem, fns in rows[p]:
            sym = (fns[0] if fns else ctx)
            c = cites(sym)
            out.append(f"| {ln} | {ctx} | {', '.join(fns[:3])} | +{add}/-{rem} | {'; '.join(c) if c else '—'} |")
        out.append("")
out.append("## Commits\n")
out.append("| commit | subject | files | status |")
out.append("|---|---|---|---|")
files_of = collections.defaultdict(list)
for f, cs in commits_of.items():
    for c in cs:
        files_of[c].append(f)
for sha in subject:
    fs = files_of.get(sha, [])
    if fs and all(na_reason(f) for f in fs):
        status = "N/A: " + "; ".join(sorted({na_reason(f) for f in fs}))
    else:
        status = "adopt: " + ", ".join(sorted({area(f) for f in fs if not na_reason(f)}))
    out.append(f"| {sha} | {subject[sha].replace('|', '/')[:120]} | {len(fs)} | {status} |")
print("\n".join(out))
print(f"\nSUMMARY applicable files per area: {dict(summary)}; N/A files: {sum(len(v) for v in na_files.values())}", file=sys.stderr)
