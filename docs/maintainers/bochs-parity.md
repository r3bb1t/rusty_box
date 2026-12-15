# Declared Bochs parity divergences

Deviations from `cpp_orig/bochs/` are bugs. This file is the registry of the
handful that are **not** — each one deliberate, argued, and measured, so the
question does not have to be re-researched.

Doctrine: R7 (parity provenance) in `docs/maintainers/safety-doctrine.md`. Rules for adding
an entry:

- Cite the Bochs file + symbol the divergence departs from (never a line number).
- State what the guest can observe. If the answer is "nothing", say why.
- Record the measurement or constraint that justifies it. An entry with no
  evidence is a bug report, not a divergence.
- If closing it is merely expensive rather than impossible, price it here.

---

## D1 — A halted machine's virtual time is advanced by the scheduler, not by an in-CPU spin

**Bochs:** `cpu/event.cc handleWaitForEvent`. A single CPU idles inside the
function: `while (1) { …check wake conditions…; BX_TICKN(10); }`, returning to
`cpu_loop` only under `if (BX_SMP_PROCESSORS > 1)`.

**rusty_box:** `ExecCtx::handle_wait_for_event` (`cpu/event.rs`) always returns — Bochs's
`BX_SMP_PROCESSORS > 1` branch, taken unconditionally. `cpu_loop` returns to the
scheduler, which advances virtual time via
`Emulator::hlt_wait_step_ticks` (`emulator/scheduler.rs`) and re-enters. That
step runs to the *earliest exact timer deadline* rather than in ten-tick granules.

### What the guest observes

Nothing. Timers fire at their exact deadlines inside `tickn` whichever loop
advances the clock, and a fully idle machine has no other event source. Host
input is pumped before each halted step, so input latency is bounded by the next
timer deadline — on any booted machine the PIT, ~1 ms.

The same argument already governs the SMP fast-forward in
`can_fast_forward_bsp_hlt`, which skips the empty rounds Bochs grinds through
when every AP is idle.

### Why it is not closed: measured cost

Adopting Bochs's granularity is one expression —
`hlt_wait_step_ticks().min(10)`, which still never overshoots a nearer deadline.
It was implemented and measured (2026-08-15, release builds, same machine,
interleaved):

| workload | exact deadline | `.min(10)` granularity |
|---|---|---|
| `cargo test -p rusty_box --lib --features std` | 2.33 s / 2.39 s | **19.0 s** (~8×) |
| DLX Linux headless boot gate | ~55 s | **did not finish in 600 s** (>10×) |

The cost is structural, not incidental: Bochs's granule is an inner loop inside
the CPU and costs almost nothing, while here every granule is a full scheduler
round-trip (batch wiring set up and torn down). Ten-tick stepping therefore buys
a wake-check cadence no guest can observe at an order of magnitude on every real
workload, against an emulator already 1.92× behind Bochs.

**If the cadence is ever wanted cheaply**, the fix is not the cap: move the
granule loop inside `handle_wait_for_event` where Bochs keeps it (bounded, so
cooperative hosts still get control back), which restructures who owns time
advancement across the scheduler, the slowdown path and the SMP fast-forward.
Not attempted — it is a rework of the time model for no guest-visible gain.

### Why the spin cannot simply be adopted

`examples/rusty_box_web` drives the emulator cooperatively — a few
`Emulator::step` calls per frame, until the frame's budget is spent. A blocking
wait never yields to the browser event loop, so the tab
freezes and input can never arrive to end the wait. The egui GUI needs the same
frame pumping.

Researched 2026-08-15; blocking under WASM *is* achievable, at these prices:

- **Web Worker + `Atomics.wait`** (`wasm_thread`, `wasm_safe_thread`): blocking
  works off the main thread and panics on it. Needs `SharedArrayBuffer`, so
  COOP/COEP cross-origin isolation on every host serving the app (GitHub Pages
  cannot set headers; needs a service-worker shim), plus
  `-C target-feature=+atomics,+bulk-memory,+mutable-globals` and
  `-Z build-std=panic_abort,std` — `target_feature = "atomics"` on wasm32 is
  still nightly-only, so the `wasm target check` gate would move to nightly.
- **Binaryen Asyncify** (`wasm-opt --asyncify`): unwinds/rewinds the stack so
  blocking code yields. ~70% `.wasm` size growth; overhead near zero only when
  `--asyncify-ignore-indirect` is safe; reported Chrome stack-exhaustion issues.

Both make the emulator *able* to block without changing anything the guest can
observe, so neither is worth its price. Revisit only if a guest-visible timing
difference is ever demonstrated.

**Status:** open and deliberate. Reversing it means paying the table above.

---

## D2 — CPUID leaf 0xB sub-leaf 1 reports the core-level shift over the whole package

**Bochs:** `cpu/cpuid.cc bx_cpuid_t::get_std_cpuid_extended_topology_leaf`,
`case 1`: `leaf->eax = ilog2(ncores-1)+1` — the width of the core field alone.

**rusty_box:** `cpu/soft_int.rs`, `CPUID_TOPOLOGY_SUBLEAF_CORE`:
`bochs_topology_shift(package_logical_count())`, i.e. `ilog2(ncores*nthreads-1)+1`
— the width of the core field *plus* the SMT field. EBX, ECX and EDX match
upstream exactly; only EAX differs, and only when `nthreads > 1`.

### Why upstream is wrong here

Intel SDM Vol 2, CPUID leaf 0BH: EAX[4:0] at sub-leaf *m* is "the number of bits
to shift right on x2APIC ID to get a unique topology ID of the **next** level
type". The next level above *core* is the package, so the shift has to clear
both the SMT bits and the core bits. Linux consumes it exactly that way —
`detect_extended_topology` stores the core sub-leaf's EAX in a variable named
`core_plus_mask_width` ("core **plus**") and computes
`phys_proc_id = initial_apicid >> core_plus_mask_width`.

Bochs assigns APIC ids densely from the CPU index
(`cpu/apic.cc bx_local_apic_c::bx_local_apic_c`, `apic_id = id`), so on a
2 x 4 x 2 machine they pack as `socket:1 | core:2 | thread:1`. Shifting by the
core width alone leaves the top core bit inside the package id.

### What the guest observes

Measured by `cpuid_leaf_b_core_shift_separates_sockets_as_software_reads_it`
(`cpu/soft_int.rs`), which derives the package id for all 16 logical processors
the way Linux does. Upstream's formula yields:

| formula | package id per APIC id 0..15 | sockets seen |
|---|---|---|
| Bochs `ilog2(ncores-1)+1` | `0,0,0,0,1,1,1,1,2,2,2,2,3,3,3,3` | **4** |
| ours `ilog2(ncores*nthreads-1)+1` | `0,0,0,0,0,0,0,0,1,1,1,1,1,1,1,1` | 2 |

A 2-socket guest enumerating as 4 packages misplaces every scheduler and NUMA
decision built on `phys_proc_id`. The divergence is therefore also the *less*
detectable answer: real hardware follows the SDM, so matching Bochs would be the
fingerprint, not avoiding it.

The test fails against the upstream formula — swap
`package_logical_count()` for `n_cores()` to reproduce.

**Status:** open and deliberate. Single-threaded topologies (`nthreads == 1`)
are bit-identical to Bochs, so the divergence is invisible on the default
uniprocessor configuration and on every current boot gate. Written up for
upstream in `upstream/bochs/issues.md`.

---

## D3 — A fast REP string burst stops at the next timer deadline

**Bochs:** `cpu/io.cc FastRepINSW` / `FastRepOUTSW` bound a burst by ECX and
by the words that fit in the page — nothing else. Virtual time does not move
during the burst: `cpu/io.cc INSW32_YwDX` calls `BX_TICKN(wordCount-1)` only
*after* `FastRepINSW` returns. The `if (BX_CPU_THIS_PTR async_event) break;`
inside the inner loop therefore only catches an event that was already pending
on entry — a deadline that falls inside the burst cannot be reached, because the
clock that would reach it is frozen. `cpu/faststring.cc FastRepMOVSB` and
`FastRepSTOSB` / `FastRepSTOSW` / `FastRepSTOSD` do not have this gap: each caps
its count at `bx_pc_system.getNumCpuTicksLeftNextEvent()`.

**rusty_box:** `cpu/io.rs`, the three fast `REP INSW` loops (`rep_insw16`,
`rep_insw32`, `rep_insw64`), seed `event_words_remaining` from
`ticks_left_next_event()` and fold it into the per-chunk `min` — the cap
`faststring.cc` already applies to MOVS and STOS, which `cpu/string.rs
fast_rep_elements` mirrors. A burst therefore ends exactly on the deadline. The
clock still does not move inside it: each chunk's ticks beyond its first go to
`tick_surplus`, which the scheduler counts when it advances the PC-system clock
after the slice, and `tickn_fastrep` only asks whether the countdown would
expire, raising `STOP_TRACE` when it would. The slice ends, the timer fires on
its deadline, and the instruction resumes from its prefix with the count that is
left. `REP OUTSW` has no fast path here: it runs one element per iteration, so
an interrupt is taken between any two elements.

### What the guest observes

Interrupt latency. A `REP INSW` of 2048 words with a timer deadline 300 ticks
away delivers that interrupt 1748 ticks late under upstream's model and on time
here.

### Why the divergence is the correct side

x86 REP string instructions are architecturally interruptible *between
iterations*: RIP stays on the prefix and RCX/RSI/RDI carry the progress, so a
pending interrupt is taken at the next iteration boundary rather than deferred
to the end of the instruction. Real hardware therefore behaves as this port
does. Upstream's atomic burst is a speed shortcut whose cost is guest-visible
timing, which makes matching it the fingerprint rather than avoiding it — the
same reasoning as D2. Upstream's own MOVS and STOS fast paths already stop at
the next event, so the port's INSW loops follow the rule Bochs applies
everywhere else.

### Known cost, not yet paid down

The loop guard is `while cx != 0 && event_words_remaining != 0`, so when the
deadline has already been reached the fast path is skipped entirely and the
instruction falls back to per-element processing until the boundary is serviced.
A `.max(1)` floor would keep the fast path alive at a bounded one-element
overrun. Not applied: it changes boot-path timing and would need its own boot
gates plus an A/B, and the cliff is a throughput dip, not a correctness problem.

**Status:** open and deliberate. Written up for upstream in
`upstream/bochs/issues.md`.

---

## D4 — SYSRET writes the flat SS the SDM describes

**Bochs:** `cpu/proc_ctrl.cc SYSRET` updates the SS selector and writes
`valid`, `p`, `dpl`, `segment` and `type` into the cache, with the comment
"SS base, limit, attributes unchanged" — base, limit, D/B and G keep whatever
the previous stack segment held. That is AMD's reading of SYSRET (the APM
leaves the SS descriptor cache alone); Intel's SDM (vol. 2, SYSRET operation)
writes the whole flat segment: `SS.Base := 0; SS.Limit := FFFFFH; SS.B := 1;
SS.G := 1` alongside the type, DPL and P that Bochs does set.

**rusty_box:** `cpu/proc_ctrl.rs sysret` calls `setup_flat_ss(3)` in both the
64-bit and the compatibility arm — the same fixed flat setup this port's own
`SYSCALL` already performs (`setup_flat_ss(0)`), so the pair is symmetric and
Intel-correct. The modelled processor is an Intel one.

### What the guest observes

On the interpreter: a guest returning to 32-bit compatibility mode via SYSRET
gets the architectural 4-GiB flat stack segment instead of whichever limit the
previous SS happened to hold, so stack-limit checks after the return match
Intel silicon. In 64-bit mode nothing is observable — limits are not checked.

### Why the divergence is the correct side

Measured, not hypothetical: under the hypervisor engine, SS crosses the seam
as the full descriptor cache and the platform validates it against the
architecture's entry checks. Windows 7's first SYSRET to user mode inherited a
stack segment the platform's null-SS convention had left as effective limit
`0xFFFFFFFF` with byte granularity — a combination no descriptor can encode —
and `WHvRunVirtualProcessor` refused the processor outright
(`InvalidVpRegisterValue`, the state dump showing
`ss attr=0x00f3 limit=0xffffffff`). Intel's fixed flat write cannot produce an
unencodable segment, whatever SS held before.

### Price of closing it

Restoring Bochs's arms would re-introduce the un-enterable state under the
hypervisor engine and the wrong compat-mode stack limit under the interpreter;
there is nothing on the other side of the trade.

---

## D5 — Setting TF raises `async_event` without clearing the rest of the word

**Bochs:** `cpu/flag_ctrl_pro.cc setEFlags`: `if (get_TF()) async_event = 1;`,
and the `assert_TF` / `set_TF` accessors in `cpu/cpu.h` store the same
constant. An assignment, not an OR, over a word whose own declaration says it
is kept 32-bit so that `BX_ASYNC_EVENT_STOP_TRACE` (bit 31) fits in it — so
upstream's store already discards its own trace-stop hint. Upstream can afford
to: its `cpu_loop` asks the word only whether it is non-zero, and `1` answers
that exactly as `1 | (1 << 31)` does.

**rusty_box:** `cpu/flag_ctrl_pro.rs set_eflags_internal` and
`cpu/api_bridge.rs set_rflags_for_api` call `raise_async_event`, which is
`async_event |= 1`. The bit Bochs sets is set; the bits Bochs's store would
have cleared survive.

### What the guest observes

Under upstream's form, in this port: nothing a guest can observe at the
interpreter's site. At the API site there is one difference, on the hypervisor
engine, and it comes from a stall the bit causes there rather than from the
flags write (below). The reason differs by site, and one site also has a
host-side reach.

This port's word carries a bit Bochs has no counterpart for,
`BX_ASYNC_EVENT_SCHEDULER_BOUNDARY` (`cpu/cpu.rs`). `sync_lapic_events`
(`cpu/cpu.rs`) and `PcIo::sync_io_events` (`emulator/io.rs`) raise it when a
device has work only the machine's boundary can do: a completion timer armed
while answering a port write, a PAM flip, a relocated BAR. A literal `= 1`
under TF would zero it. Whether that matters depends on who reads the bit.

The interpreter's site, `set_eflags_internal`, has no reachable clobber, and its
`|=` is defensive. The trace loop leaves the trace the moment the word is
non-zero (`cpu_loop_n_impl`, the post-instruction `async_event != 0` break).
The loop head then hands the processor to the scheduler on the boundary bit
before another instruction runs. So no `POPF` or `IRET` can retire with the
bit already latched, and no single instruction both raises the bit and writes
TF.

The API site, `set_rflags_for_api`, is reached on the interpreter only from the
host, between slices. The callers that can carry TF are the public register
write (`api_bridge.rs`, `X86Reg::Rflags` and its narrower forms) and
`import_arch_state`. The slice loop takes the bit after every slice
(`take_scheduler_boundary_request`, `emulator/scheduler.rs`). But two setters
of the same API raise it again between slices, both through
`sync_lapic_events`: `set_cr8_for_api` and the `BX_MSR_TSC_DEADLINE`
(`IA32_TSC_DEADLINE`) arm of its MSR write. So a host that writes one of them and then writes RFLAGS with TF
set would, under the literal store, clear the request. The next slice would
then run instead of returning at its loop head for the boundary. That is a
sequence of host calls, not guest behaviour.

On the hypervisor engine the site is reached from guest code, on every exit.
`Servicer::answer` (`rusty_box_whp_engine/src/vcpu_thread.rs`) first takes the
exit header: `Exchange::take_header` (`exchange.rs`) →
`BxCpuC::take_exit_header` → `take_rip_and_flags` → `set_rflags_for_api`
(`cpu/arch_state.rs`). An errand whose exit class imports
`ArchGroups::RIP_RFLAGS` goes through it again (`Exchange::import_for` →
`import_arch_groups` → `take_rip_and_flags`). A stepping guest's header has TF
set. The bit can be on the shadow's word at that moment, because `answer` ends
every exit with `PcIo::sync_io_events`.

Nothing on that engine reads the bit as a request, though. The machine's
boundary runs whatever the word holds: at the head of every exit's service
(`device_thread::service_once` → `Emulator::service_device_time`), and at every
device deadline on the device thread. It drains the device-side queues
(`scheduler_boundary_work_pending`, `emulator/scheduler.rs`), never the
processor's word. `wants_a_machine_boundary` has no caller in
`rusty_box_whp_engine`. `WhpEngine::run_slice` refuses, so the only function
that takes the bit, the scheduler's `take_scheduler_boundary_request`, is
never reached there. On this engine the latched bit therefore delays no
device.

It does stop the shadow. The bit has one reader on that engine: the
interpreter loop head inside `PcIo::emulate_one` (`cpu_loop_n_impl`,
`cpu/cpu.rs`), which returns without executing anything while the bit is set.
`PcIo::finish_the_instruction` parks the bit around an errand's instruction
(`park_trace_bookkeeping`). `take_the_signalled_smi` (`vcpu_thread.rs`) and
`run_the_shadow_out_of_smm` (`engine.rs`) call `emulate_one` without parking
it. So while the bit is latched, `take_the_signalled_smi` returns before the
signalled SMI is processed and hands the processor back with the SMI still
pending on the shadow. Once a handler has been entered, a latched bit leaves
`run_the_shadow_out_of_smm` retiring nothing until `SMM_HANDLER_CEILING` ends
it with an error. `take_the_signalled_smi` runs `PcIo::sync_io_events` between
its two calls, which can latch the bit at exactly that point.

The two forms differ there only by accident. `Servicer::answer` writes the
exit header, and the flags with it, before that exit's `sync_io_events`. With
TF set, the literal store would clear a bit latched at an earlier exit, and
the system-management path would then run unless something latched the bit
again in between; `|=` keeps it. The stall belongs to the latch, not to the
flags write. It happens whatever TF holds, and neither form removes it.

Under this port's form: nothing that differs from Bochs. The word is non-zero
after the write, which is all Bochs's loop asks; `STOP_TRACE` surviving means
the trace is not chained across the flags write, and Bochs's loop does not
chain it either, because its word is non-zero too.

### Why the divergence is the correct side

The assignment is a Bochs idiom for "make the word non-zero", written when the
word held nothing else worth keeping. Read as that intent, `|= 1` is the
faithful port. Read as the literal store, it ports an upstream defect (the
bit-31 clobber is real there, merely harmless) onto a word that carries a bit
Bochs's word does not.

### Price of closing it

At the interpreter's site nothing a guest can see is bought either way: guest
code cannot reach a latched bit there. On the hypervisor engine the latched
bit delays no device but does stall the shadow's system-management paths
(above), and the literal store would lift that stall for a stepping guest
alone. That is chance, not a closure: the stall is the latch's, and neither
form removes it. What `|=` keeps is that a
TF write never lowers the boundary bit, which the interpreter's loop head and
its slice loop both rely on. Without it, every flags write would have to be
audited against them.

The other closure is to move trace bookkeeping and the scheduler boundary out
of `async_event` into a word of their own, so that `= 1` could be written
literally and mean what Bochs means. That is the OPEN QUESTION below, and it
touches every `async_event` site in `cpu/`.

**Status:** open and deliberate. The literal `= 1` stores that remain in this
port (`signal_event`, `unmask_event`, and the FRED, SVM and task-switch paths)
are Bochs-faithful, carry the same hazard, and are outside this entry.

---

## D6 — The 8259's INTR reaches a processor through LVT0, and the bootstrap processor comes out of reset holding the virtual wire

**Bochs:** `pc_system.cc bx_pc_system_c::raise_INTR` and `clear_INTR`, reached
from `iodev/pic.cc bx_pic_c::pic_service` through the `BX_RAISE_INTR` and
`BX_CLEAR_INTR` macros in `pc_system.h`. They call
`BX_CPU(BX_BOOTSTRAP_PROCESSOR)->raise_INTR()` and `clear_INTR()`, which
`cpu/event.cc` turns into `signal_event(BX_EVENT_PENDING_INTR)` and the
matching `clear_event` — straight at the processor's event word. Nothing on
that path reads `cpu/apic.cc`'s `lvt[APIC_LVT_LINT0]`. The local APIC's LINT0
entry (offset `BX_LAPIC_LVT_LINT0`, `0x350`) is written by the guest, saved,
restored and returned on a read, and consulted by nothing: in `apic.cc` it
appears only in the xAPIC and x2APIC register read and write handlers, the
masking loops of reset and software disable, and `register_state`.
`cpu/event.cc handleAsyncEvent` then calls `HandleExtInterrupt`, whose
`interrupt_acknowledge` takes the vector with `DEV_pic_iac()` on the strength
of the event bit alone.

Symmetrically, `bx_local_apic_c::reset` masks every LVT entry including LINT0,
and the BIOS in `bios/` never writes offset `0x350` — `rombios.h` does not even
name it. So under Bochs a guest boots with LINT0 masked and takes legacy
interrupts anyway, and the mask it writes later changes nothing.

**rusty_box:** `cpu/cpu.rs BxCpuC::set_legacy_intr_level` is the one place the
8259's level becomes a processor event, and it asks
`cpu/apic.rs BxLocalApic::lint0_admits_ext_int` first. The INTA in
`cpu/event.rs acknowledge_external_interrupt` asks the same question, because
that body is reachable with only a *LAPIC* event pending and would otherwise
walk around the raise-side gate. `BxLocalApic::preset_lint0` gives APIC id 0 —
and only id 0 — `LVT0 = 0x700` at reset and whenever its identity is assigned.

The predicate is KVM's `kvm_apic_accept_pic_intr` (`arch/x86/kvm/lapic.c`): a
hardware-disabled local APIC admits the line unconditionally, because the SDM
(Vol. 3, "Local APIC Status and Location") says LINT0 and LINT1 then behave as
the INTR and NMI pins of a processor with no APIC at all; an enabled one admits
it only through an unmasked LVT0 in ExtINT delivery mode. A software disable
needs no term of its own — it masks every LVT entry where it happens
(`write_spurious_interrupt_register`), so the mask bit already carries it.

**Provenance (R7):** two upstreams, for the two halves.

- The routing is the SDM's ("Local Vector Table", LVT0 gates the LINT0 pin) and
  KVM's `kvm_apic_accept_pic_intr`. Xen's `vlapic.c` and QEMU's TCG local APIC
  both apply the same gate.
- The preset is `KVM_X86_QUIRK_LINT0_REENABLED`, enabled by default and
  self-described upstream as a deliberate spec deviation, applied in
  `kvm_lapic_reset` to the reset BSP only. QEMU's `apic_reset_common` carried
  the same literal `0x700` until it was removed in 2015, which broke coreboot
  within days and is why KVM's quirk still exists.

The Bochs side of it is filed in `upstream/bochs/issues.md` ("The legacy
8259's INTR bypasses the local APIC, so LVT0 (LINT0) gates nothing").

### What the guest observes

Firmware that programs virtual wire mode itself — EDK2/OVMF, coreboot, SeaBIOS
— observes nothing: it writes `0x700` into LVT0 during POST, which is the value
already there.

What changes is the answer to a question Linux asks on every boot.
`arch/x86/kernel/apic/io_apic.c check_timer()` decides whether the I/O APIC's
timer route works by masking LINT0 (`disable_8259A_irq` / the `unlock_ExtINT`
sequence) and watching whether the tick survives. Under the Bochs rule the tick
survives no matter what, because the 8259 is still wired straight at the
processor — so a machine whose I/O APIC timer route is broken reports itself
healthy, and the real failure surfaces later and somewhere else. Under this
rule the mask is honoured, the probe gets its true answer, and Linux falls
through to the next attempt as it does on hardware.

The second half is what makes the mask survivable: a refused line is **not**
consumed. The 8259 keeps its level and its edge bookkeeping — `acknowledge_
external_interrupt` reconciles a deasserted pin only when the pin really is
low — so the interrupt the guest is owed arrives at the next boundary after it
restores the wire, rather than being lost to the mask.

Without the preset the same change would be catastrophic rather than merely
visible: the BIOS this port ships with never writes `0x350`, so an honoured
mask with a masked reset value means every guest is deaf to the 8259 for its
whole life.

One image is affected: a v3 snapshot written before this rule restores LVT0
verbatim (`BxLocalApic::restore_snapshot_v3_body`), and a guest saved before it
had programmed the register carries the old masked reset value. Restored now,
such a guest is deaf to the 8259 until it programs LINT0 itself. There is no
migration to write, because nothing in the image distinguishes "masked because
reset never preset it" from "masked because the guest masked it" — and the
second must be honoured. In practice the window is early boot only: a guest
that has finished `check_timer()` and moved to I/O APIC delivery has LINT0
masked and wants nothing from the 8259.

Application processors are unaffected in the direction that matters: their
LINT0 stays masked, which is what the SDM asks for (at most one processor
carries an ExtINT entry) and what Linux's `setup_local_APIC` programs anyway.
An AP that drains the bus latch mid-slice now declines the line instead of
taking it; the level is not spent, and the next scheduler boundary republishes
it onto the bootstrap processor, where the wire is.

### Why the divergence is the correct side

Bochs is wrong here in the plain sense: it models the register and ignores it.
Every other x86 emulator and hypervisor that models a local APIC at all applies
the gate, and the guest software that matters was written against machines that
do. Keeping Bochs's behaviour means keeping a hole that makes a broken I/O APIC
look healthy — which is a fault this port cannot afford, because the fast engine
is where I/O APIC routing is most likely to be wrong.

The preset is a deviation from the SDM's reset state and is registered as one.
It buys the same thing it buys KVM: firmware that predates virtual wire mode,
or omits it as this port's BIOS does, still gets its legacy interrupts. The
alternative — teaching `bios/rombios.c` to write `0x350` — is a change to
vendored upstream firmware that every future BIOS refresh would have to carry.

The two halves are one entry because neither is safe alone. The routing without
the preset makes every guest deaf; the preset without the routing is a value
nothing reads.

### Price of closing it

Reverting the routing restores the upstream hole and costs Linux its
`check_timer()` answer. Reverting the preset requires the firmware change above.

The one cost of keeping it: reset leaves `LVT0 = 0x700` while the local APIC is
still software-disabled, a state real hardware cannot be in — a software disable
forces every LVT mask bit set. KVM has exactly the same inconsistency, and for
the same reason: the masking lives in its `kvm_lapic_reg_write` `APIC_SPIV`
arm, and `kvm_lapic_reset` presets LVT0 and then calls `apic_set_spiv`
directly, bypassing it. This port's `BxLocalApic::reset` clears
`software_enabled` by assignment for the same reason, and
`a_software_disable_closes_the_wire_but_reset_does_not`
(`cpu/apic.rs`) is the test that pins the distinction. Once the guest performs
a real software disable, the wire closes as hardware would.

**Status:** open and deliberate; both engines. The fast engine asks the same
question of whoever owns LVT0 in its topology — the local APIC is the
hypervisor's there, so the answer comes from the shadow the fabric keeps
(`IrqFabric::lint0_admits_ext_int`, `iodev/irq.rs`), consulted in
`rusty_box_whp_engine/src/vcpu_thread.rs stage_the_legacy_interrupt`.

---

## D7 — The CPUID frequency leaves default to "not enumerated"

**Bochs:** `config.cc` declares `cpu: cpuid_freq=hardware|none|ips` with
`hardware` as its default, and `cpu/cpuid.cc bx_cpuid_t::get_freq_leaf_15` /
`get_freq_leaf_16` answer the model's hardware dump in that mode. For
`corei7_skylake_x` (`cpu/cpudb/intel/corei7_skylake-x.cc`) the dump is leaf
0x15 EAX/EBX/ECX = 2 / 292 / 0 and leaf 0x16 = 3500 / 4000 / 100 MHz. The
option reached upstream through PR #792, the fix for bochs-emu/Bochs#791.

**rusty_box:** `CpuidFreq` (`cpu/cpuid.rs`) defaults to `None`, and so do
`EmulatorConfig::default` (`emulator/mod.rs`) and the `rusty_box_gui` launcher
(`--cpuid-freq`, `[emulator] cpuid_freq`; `rusty_box_gui/src/config.rs`). Only
the default differs. Each mode gives Bochs's answer —
`Hardware` the dump, `None` all-zero leaves, `Ips` a 1/1 crystal ratio at `ips`
Hz and the rate rounded to MHz — in `Corei7SkylakeX::get_freq_leaf_15` /
`get_freq_leaf_16` (`cpu/cpudb/intel/core_i7_skylake.rs`).

### What the guest observes

On the default model, leaves 0x15 and 0x16 read all zero. The SDM gives leaf
0x15 EBX = 0 the meaning "TSC/crystal ratio not enumerated", so Linux
calibrates the TSC against the PIT and measures the rate the counter really
runs at. `skylake_x_cpuid_freq_default_reports_leaves_not_enumerated`
(`core_i7_skylake.rs`) and
`cpuid_freq_config_reaches_every_cpu_through_cpuid_instruction`
(`emulator/tests.rs`) pin the zero leaves.

Under Bochs's default the same guest reads a 3.5 GHz declaration while the
emulated TSC advances one tick per retired instruction, `ips` ticks per
emulated second. Linux 4.8 and later take the frequency from these leaves
instead of the PIT (`cpu_khz_from_cpuid`, Linux commit `aa297292d708`), and
from 5.3 derive 3,499,912 kHz. Everything the kernel scales by the TSC —
`sched_clock` and printk timestamps, `udelay` / `mdelay`, `loops_per_jiffy`,
TSC-deadline arithmetic — then runs slow by the declared rate over `ips`, while
the PIT, HPET, RTC and PM timer keep correct emulated time. The factor is 875×
at `ips = 4,000,000`, the upstream default when #791 was filed, and 70× at the
50,000,000 that both Bochs `config.cc` and this port (`Ips::BOCHS_DEFAULT`)
default to now.

### Why the divergence is the correct side

Measured by the #791 reproduction on stock Bochs master `70da922c` (Ubuntu
26.04 live-server, kernel 7.0.0-14-generic, `cpu: model=corei7_skylake_x,
count=1, ips=4000000`; the issue carries the full kernel log): the kernel logs
`tsc: Detected 3499.912 MHz TSC` and `lpj=3499912`, never logs
`Fast TSC calibration using PIT`, and keeps the TSC as its clocksource. The
same guest on the Bochs build that became PR #792, with the leaves reported as
not enumerated, logs `Fast TSC calibration using PIT` and
`Detected 3.999 MHz processor`: the true rate.

`hardware` declares a rate the emulated TSC never runs at. `none` declares
nothing and lets the guest measure, which is the SDM's own opt-out and, as
#791 records, what QEMU does. A guest-visible clock that disagrees with every
other clock in the machine by a factor of 70 is a worse fingerprint than an
unenumerated leaf.

### Price of closing it

Two behavioural edits, in two files.

- `#[default]` moves to `CpuidFreq::Hardware` in `rusty_box/src/cpu/cpuid.rs`.
  That changes `EmulatorConfig::default` and nothing else.
- The `rusty_box_gui` launcher does not read that default. It keeps its own,
  `DEFAULT_CPUID_FREQ` in `rusty_box_gui/src/config.rs` (`CpuidFreq::None`),
  and that constant moves to `CpuidFreq::Hardware`. Both of the file's arms
  follow it: the resolve arm sends an absent value to it, and the save arm
  leaves out only the value equal to it (`cpuid_freq_toml` spells the rest), so
  a saved `none` still reloads as `none`.

Plus the consequential edits, which change no behaviour. Three pieces of text
state today's default and would become false: the `cpuid_freq` doc string in
`rusty_box_gui/src/args.rs` (`Default: none`), the doc string on the file
configuration's `cpuid_freq` field in `rusty_box_gui/src/config.rs`
(`Default: "none"`), and the comment on that file's resolve arm. Two tests pin
today's default and would fail: `cpuid_freq_defaults_to_none_and_parses_all_modes`
(`config.rs`), which asserts `CpuidFreq::None` for an absent value, and the
`EmulatorConfig::default` half of
`cpuid_freq_config_reaches_every_cpu_through_cpuid_instruction`
(`emulator/tests.rs`). `skylake_x_cpuid_freq_default_reports_leaves_not_enumerated`
keeps passing. It reads the model's `INIT` placeholder (`CpuidFreq::None`,
which every `Emulator` construction path replaces), not the default, so its
name and comment would have to follow.

After that, every Linux 4.8+ guest on the default model runs its TSC-derived
time 70× slow at the default `ips`. A caller who wants Bochs's answer asks for
it: `cpuid_freq: CpuidFreq::Hardware`, or `--cpuid-freq hardware`.

**Status:** open and deliberate; the default only. Filed upstream as
bochs-emu/Bochs#791.

---

## D8 — KSHIFTLW and KSHIFTRW shift by 15

**Bochs, before upstream `2c1dca87d`:** `cpu/avx/avx512_mask16.cc
BX_CPU_C::KSHIFTLW_KGwKEwIbR` and `KSHIFTRW_KGwKEwIbR` shift only
`if (count < 15)`, so a count of 15 writes zero. The other widths bound at their own width: `count < 8` in
`avx512_mask8.cc`, `< 32` in `avx512_mask32.cc`, `< 64` in `avx512_mask64.cc`.

**rusty_box:** `cpu/avx512_mask.rs kshiftlw_kgw_kew_ib_r` and
`kshiftrw_kgw_kew_ib_r` write zero only for `count >= 16`.

### What the guest observes

A count of exactly 15. `KSHIFTLW k1, k2, 15` with bit 0 of `k2` set leaves
`k1 = 0x8000` here and `0` under Bochs; `KSHIFTRW k1, k2, 15` with bit 15 set
leaves `1` here and `0` under Bochs. Every other count gives the same result on
both. The instructions are AVX-512F, so any guest on the default Skylake-X model
that has enabled the opmask state can reach them.

### Why the divergence is the correct side

The SDM's operation for both instructions shifts whenever the count is at most
15 and zeroes only above that — the bound Bochs itself applies at the byte,
dword and qword widths. The word width's `< 15` is the lone exception, so
matching it would reproduce an off-by-one rather than a modelling choice.

### Price of closing it

One literal, and it buys a wrong answer at one count. No test pins the count-15
case in either direction.

**Status:** closed upstream. `2c1dca87d` changes both bounds to
`count < 16`, which is what this port does, and the reference
`upstream/bochs/reference.md` pins includes it. The entry retires when the
reference sync confirms the port matches that commit; until then it records
the difference from the previous reference. Written up in
`upstream/bochs/issues.md`.

---

## D9 — A quadword shift by exactly 64 in the XMM-register forms

**Bochs, before upstream `be01ec83e` and `8908f189d`:** `cpu/simd_int.h
xmm_psrlq` clears the register only when `shift_64 > 64`, and `xmm_psravq`
sign-fills an element only when `shift > 64`.
A count of exactly 64 falls through to a shift by the operand's full width —
`op->xmm64u(n) >>= shift` and `op1->xmm64s(n) >> shift` — which C++ leaves
undefined, so the answer is whatever the compiler that built Bochs made of it.
`xmm_psrlq` serves every XMM-register PSRLQ form: SSE2, VEX and EVEX, with
the count in a register or an immediate (`cpu/decoder/ia_opcodes.def`,
`cpu/decoder/ia_opcodes_evex.def`). `xmm_psravq` serves EVEX VPSRAVQ. Every
sibling helper — `xmm_psrlvq`, `xmm_psraq`, `xmm_psllq`, `xmm_psllvq` — bounds
at `> 63`.

**rusty_box:** `cpu/sse.rs psrlq_vdq_wdq` / `psrlq_udq_ib` (SSE2) and
`cpu/avx.rs vpsrlq_reg` / `vpsrlq_imm` (VEX) shift only below 64 and otherwise
write zero; `cpu/avx512.rs evex_vpsrlq_imm` / `evex_vpsrlq_reg` write zero, and
`evex_vpsravq` writes each element's sign, for a count of 64 or more.

### What the guest observes

At a count of exactly 64, a logical shift yields zero and VPSRAVQ yields each
element's sign bit replicated — the SDM's results for any count above 63.
Bochs yields an undefined result. Every other count agrees.

### Why the divergence is the correct side

There is no defined Bochs behaviour to match. Reproducing it would mean picking
one compiler's lowering of undefined code and calling it the machine.

### Price of closing it

None to pay. `rusty_box/tests/sse_qword_shift_count.rs` pins the SSE2 forms:
PSRLQ by register and by immediate zeroes both quadwords at a count of 64 and
still shifts at 63. The same file pins PSLLQ at both counts, which is plain
parity with `xmm_psllq`. No test pins the VEX or EVEX forms, or VPSRAVQ, at a
count of 64.

**Status:** closed upstream. `be01ec83e` bounds `xmm_psrlq` and `8908f189d`
bounds `xmm_psravq` at `> 63`, which is what this port does, and the reference
`upstream/bochs/reference.md` pins includes both. The entry retires when the
reference sync confirms the port matches them; until then it records the
difference from the previous reference. Written up in
`upstream/bochs/issues.md`.

---

## D10 — CMOS Status Register A accepts the divider-chain TEST values

**Bochs:** `iodev/cmos.cc bx_cmos_c::write`, `case REG_STAT_A`: a divider-chain
control of 3, 4 or 5 (the MC146818's TEST settings) raises
`BX_PANIC(("CRA: divider chain control 0x%02x", dcc))` before the register is
stored. A panic's built-in action is to ask the user on a GUI build and to quit
otherwise (`logio.cc logfunctions::default_onoff`), and the sample `.bochsrc`
sets `panic: action=ask`. A run that continues past the panic stores
`value & 0x7f` beneath the read-only UIP bit and calls `CRA_change`.

**rusty_box:** the `REG_STAT_A` arm of `BxCmosC::write` (`iodev/cmos.rs`)
stores the same bits and calls `cra_change` (Bochs `CRA_change`), with no
panic.

### What the guest observes

A guest that writes a TEST value keeps running, in the state Bochs reaches when
it continues past its own panic. `CRA_change` and `cra_change` both treat a
divider with bit 1 or bit 2 set as running, so the periodic interrupt keeps the
rate its low nibble selects. `bx_cmos_c::one_second_timer` and
`BxCmosC::one_second_timer` both stop the clock only for the divider-reset
values 6 and 7, so the update cycle keeps running too.

### Why the divergence is the correct side

The panic is a guest-triggerable halt of the host process, or a modal prompt on
a GUI build, reachable with two `OUT` instructions from any guest with port
access. No guest can depend on it. The only continuation Bochs defines is the
one this port takes, and the two are bit-identical from there on.

### Price of closing it

Reproducing it means giving the guest a register write that stops the
emulator. No test writes a TEST value.

**Status:** open and deliberate.

---

## D11 — A host byte reaches the UART's receiver at once, not one character time later

**Bochs:** `iodev/serial.cc bx_serial_c::rx_timer` polls the port's backend — a
terminal, socket, pipe, raw serial device or the serial mouse — from a
one-shot that re-arms every `databyte_usec`, the character time at the
programmed baud rate and word length. Without a FIFO it takes a byte only while
`rxdata_ready` is clear, polls again at four times the character time while it
is set, and polls an empty backend again after 100 ms. Each fire hands
`rx_fifo_enq` at most one byte.

**rusty_box:** `Emulator::pump_gui_input` (`emulator/run.rs`) is what stands in
for that one-shot. It offers `BxSerialC::receive_byte` (`iodev/serial.rs`) one
held byte at a time, gated by `rx_has_room`, and a refused byte stays in the
machine's host-input backlog to be offered again at the next pump. The backlog
holds one queue per built UART, filled by the front end's serial pane (COM1)
and by `Serial::send`; each queue is that port's backend. Two things differ:

- **The rate.** The pump runs per scheduler slice and per idle wait, not once
  per `databyte_usec`, so a receiver with room takes bytes back to back until
  it is full.
- **A full FIFO.** With the FIFO off, `rx_has_room` is `rx_timer`'s own gate:
  a byte waits while `rxdata_ready` is set. With the FIFO on, `rx_timer` reads
  its backend regardless, and `rx_fifo_enq` drops a byte that finds all 16
  entries full, setting the overrun bit and raising RXLSTAT. Here that byte is
  held until the guest reads one out.

In loopback mode a host byte is taken and discarded, as `rx_timer` discards it
while `modem_cntl.local_loopback` is set; that is Bochs's behaviour, not a
difference. Held bytes survive a reset of either kind, as bytes waiting in a
Bochs backend do; only a snapshot restore drops them.

### What the guest observes

Nothing is lost, and host input never sets the overrun bit. A line longer than
the receiver holds arrives in full and in order. Under Bochs a guest that reads
its UART does not lose host input either, because bytes arrive one character
time apart; a guest that leaves a full FIFO unread for a character time loses
the byte and sees OE in LSR, which here it never does. The overrun path in
`rx_fifo_enq` is untouched and still Bochs's for the guest's own loopback
writes.

What remains observable is timing: a guest that measures the gap between
characters, or that watches the FIFO fill between two reads, sees host input
arrive faster than the programmed baud rate would allow. Bochs delivers at most
one character per `databyte_usec`.

### What justifies it

The owner's ruling, recorded when the transmit side was paced to the baud rate:
commit `db43214` states that RX byte arrival "intentionally stays immediate".
No measurement stands behind the ruling. The structural difference it rests on
is real: this port has no backend for a timer to poll. Its only serial source is
the front end's queue, which host input fills — so the queue Bochs keeps in its
backend is kept in the machine instead, and the pump's own cadence is what
drains it.

The two differences are coupled. Bytes that arrive faster than the baud rate
fill a FIFO that paced arrival would not have filled, so dropping them at a
full FIFO, as `rx_fifo_enq` does, would lose input Bochs never loses from a
guest that is reading. Holding them is what keeps that guest's view the same.
The owner ruled silent host-input loss a defect to fix before the automation
guide (2026-09-17).

### Price of closing it

Only the clock is missing now that the queue and the gate exist: a receive
one-shot per port at `databyte_usec`, built the way the transmit one-shot
already is (`TimerOwner::SerialTx`, `pc_system.rs`), taking one byte from the
backlog per fire. With arrival paced, a full FIFO can then drop and set OE as
`rx_fifo_enq` does, because it would fill only when it fills under Bochs. It
needs no snapshot change, since the backlog belongs to the machine's host-input
path rather than to the device's saved state.

**Status:** open and deliberate — the rate and the full-FIFO hold. Proved by
`a_serial_line_longer_than_the_receive_fifo_reaches_the_guest_whole` and
`a_hardware_reset_keeps_serial_input_held_for_the_guest`
(`emulator/tests.rs`),
`a_full_receive_fifo_refuses_a_host_byte_rather_than_overrunning`, which also
reads LSR for OE, and `host_input_is_discarded_while_the_guest_loops_back`
(`iodev/serial.rs`).

---

## D12 — HPET routes 16–23 reach only the IOAPIC

**Bochs:** `iodev/hpet.cc bx_hpet_c::update_irq` raises and lowers a timer's
interrupt through `DEV_pic_raise_irq` / `DEV_pic_lower_irq` unless the timer is
FSB-routed. Except for timers 0 and 1 in legacy-replacement mode (routed to 0
and `RTC_ISA_IRQ`), the line is `timer_int_route`, the five-bit route field of
the timer's configuration register, so routes 16–23 are reachable in either
mode. The macros reach
`iodev/pic.cc bx_pic_c::raise_irq` / `bx_pic_c::lower_irq` with
`BX_IRQ_TYPE_ISA`. Both functions assume a legacy line: they pick
`(irq_no < 8) ? master_pic : slave_pic` and index `IRQ_in[irq_no & 7]`. So a
route of 16–23 lands on slave line `route & 7`, ISA IRQ 8–15. The forward to
IOAPIC pin `route` sits inside the same function, after the slave line's
bookkeeping.

The routes are advertised and writable. `hpet.cc` puts `HPET_ROUTING_CAP`
(`0xffffff`, all 24 IOAPIC inputs) in every timer's capability field, and
`HPET_TN_CFG_WRITE_MASK` (`0x7f4e`, `iodev/hpet.h`) keeps every bit of
`HPET_TN_INT_ROUTE_MASK` writable. This port's `iodev/hpet.rs` carries both
constants unchanged.

**rusty_box:** `Emulator::drain_hpet_pending` (`emulator/timers.rs`) sends a
route below 16 through `set_isa_level`. That is the legacy path, and like
Bochs's it also forwards to the IOAPIC. A route of 16–23 goes to
`IrqFabric::set_ioapic_pin` (`iodev/irq.rs`) and nowhere else. A route of 24
or above is logged and dropped. The capability field does not advertise those
routes, but the route field can hold them. Bochs folds them onto the slave PIC
in the same way, and its `iodev/ioapic.cc bx_ioapic_c::set_irq_level` ignores
a pin at or above `BX_IOAPIC_NUM_PINS` (24).

### What the guest observes

A timer routed to GSI 16–23 raises that IOAPIC pin and nothing else. An
APIC-mode OS may pick such a GSI from the routing-capability field. Under
Bochs the same timer also drives an unrelated ISA line on the slave 8259:

| HPET route | slave line (`route & 7`) | ISA IRQ |
|---|---|---|
| 16 | 0 | 8 (RTC) |
| 20 | 4 | 12 (PS/2 mouse) |
| 22 | 6 | 14 (primary IDE) |

`pic.cc` then produces four faults:

- **A phantom edge.** An edge-triggered fire is `lower_irq` then `raise_irq`,
  so the 8259 records an edge on IRQ 8, 12 or 14 that no device raised.
- **A device's own assertion cleared.** The ISA bit of that `IRQ_in` slot is
  shared with the device that owns the line. An HPET deassert
  (`update_irq(timer, 0)`: the guest clearing a level timer's status bit, a
  configuration write to an enabled timer whose status bit is clear, or
  `hpet_del_timer` when the HPET is disabled or reset) runs `lower_irq`. That
  clears the shared bit and, once `IRQ_in` is empty, the device's pending IRR
  request with it. To the 8259 the device's line then reads low until the
  device raises it again. The lower half of an edge does the same for an
  instant, but the raise half sets the bit and a request again at once, so
  the device's request merges with the HPET's rather than being lost.
- **A lost HPET interrupt.** `raise_irq` forwards to IOAPIC pin `route` only
  on the branch that finds the slave line's IRR bit clear. A level-triggered
  timer is raised with no lower first. So while that ISA line already has a
  request in the slave's IRR, the pin the guest programmed is never raised.
- **A host panic.** When the slave line already carries a non-ISA assertion,
  `raise_irq` hits `BX_PANIC("ISA IRQ %d lost")`. D10 describes what a panic
  does to the run.

### Why the divergence is the correct side

A route of 16 or above names an input that exists only on the IOAPIC. The 8259
pair has lines 0–15. The `& 7` fold is an out-of-range index into a
two-controller model, not a modelling choice. What it produces is the four
faults above, and no guest can depend on any of them. Matching Bochs would
give the guest a phantom IRQ, a cleared device line, a lost timer interrupt,
and a register write that stops the emulator. The owner ratified the port's
behaviour on 2026-07-25 as a closed decision, as the comment at the
`drain_hpet_pending` site records.

### Price of closing it

Folding routes 16–23 onto the legacy path the way Bochs does. That buys the
four faults and nothing else. No test pins a route of 16 or above in either
direction.

**Status:** deliberate. The owner ratified it on 2026-07-25 as a closed
decision. Written up for upstream as entry 1 of `upstream/bochs/issues.md`.

---

## D13 — A GeForce access past the end of VRAM or PCI config space reads 0 and drops its write

**Bochs:** `iodev/display/geforce.cc bx_geforce_c::vram_read8` through
`vram_read64` and `vram_write8` through `vram_write64` index
`s.memory[address + n]` with no bound, and `bx_geforce_c::svga_init_members`
allocates `s.memory` at exactly `s.memsize` bytes. A caller that bounds an
access by its first byte leaves the rest of it free to run past the end.
`bx_geforce_c::svga_read`'s RMA data read (CRTC `0x38` index 2) checks
`offset < s.memsize` and then calls `vram_read32(offset)`, so an offset in the
last three bytes of VRAM reads up to three bytes past the allocation.

`bx_geforce_c::register_read32`'s `0x1800`–`0x18FF` arm mirrors PCI config
space into BAR0. It assembles a dword from `pci_conf[offset + 0]` through
`pci_conf[offset + 3]`, and `pci_conf` is the 256-byte array of
`bx_pci_device_c` (`iodev/iodev.h`). So a dword at `0x18FD`–`0x18FF` reads up
to three bytes past the array. `bx_geforce_c::register_write32` hands the same
offset to `bx_geforce_c::pci_write_handler`, which stores
`pci_conf[address + i]` past it too. C++ leaves each of those accesses
undefined.

**rusty_box:** `rusty_box_devices/src/display/geforce.rs`
`BxGeForceC::vram_load` / `vram_store`, which every `vram_read*` /
`vram_write*` goes through, read a byte past the end of VRAM as 0 and drop a
write to one. `register_read32`'s `0x1800` arm reads a byte past `pci_conf` as
0, and `register_write32`'s drops it. Bytes inside VRAM are read and written as
in Bochs, and bytes inside config space read as in Bochs.

### What the guest observes

Only an access that runs past the end. An RMA dword read two bytes before the
end of VRAM returns the two bytes that exist in its low half and zero above
them. A BAR0 dword read at `0x18FE` returns config bytes `0xFE` and `0xFF` and
zero above them. Under Bochs the same reads return whatever the build placed
after the allocation or after `pci_conf` (on a typical build, heap memory or
the start of the next member, `pci_bar`), and the config-space write
overwrites it.

No guest reaches either path today, because no machine instantiates the card.
`rusty_box/src/iodev/mod.rs` re-exports `BxGeForceC` as a model ported ahead
of its wiring. The entry settles the ported-ahead model's rule before the card
is wired.

### Why the divergence is the correct side

There is no defined Bochs behaviour to match. Reproducing it would mean picking
one compiler's lowering of undefined code and calling it the card, as in D9.
Rust cannot index past the end without a panic, and a guest-triggerable host
abort is not an answer either (D10 makes the same argument). Reading 0 and
dropping the write leaves the in-range bytes of a straddling access exactly as
Bochs has them.

### Price of closing it

Nothing to buy.
`an_rma_read_straddling_the_end_of_vram_returns_the_bytes_that_exist` and
`a_dword_read_at_the_end_of_pci_config_space_completes` (`geforce.rs`) pin the
rule. They pin the read side only; no test writes past either end.

**Status:** open and deliberate; the ported-ahead GeForce model only.

---

## D14 — A keystroke the 8042's ring will not take is held, not dropped

**Bochs:** a front end calls `iodev/keyboard.cc bx_keyb_c::gen_scancode` once
per key event, straight from the windowing layer's event handler (`gui/win32.cc`
and `gui/sdl2.cc` map a host keycode to `BX_KEY_*` and call it). `gen_scancode`
enqueues each byte of the key through `kbd_enq`, which logs
`"internal keyboard buffer full, ignoring scancode"` and returns when
`num_elements >= BX_KBD_ELEMENTS` (16, `iodev/iodev.h`). The keystroke is gone;
nothing above is told, and nothing re-offers it.

**rusty_box:** `Emulator::pump_gui_input` (`emulator/run.rs`) offers the 8042
one held event at a time and stops at the first the ring refuses. What was not
taken stays in the machine's host-input backlog
(`gui/host_input.rs HostInputBacklog`) and is offered again at the next pump,
in order. The machine's own `HostInputSink`, which the browser shell types
through, holds its keyboard input in the same backlog.

A key reaches the ring whole or not at all: `gen_scancode` counts the bytes the
key renders in the guest's set before queueing any, and refuses the key when
they do not all fit, where Bochs queues the ones that fit and drops the rest.
`send_scancode` still queues one raw byte and refuses exactly when `kbd_enq`
would. `Keyboard::type_text` and `Keyboard::tap` start a character only while
fewer than eight bytes wait (`service_paste_buf`'s threshold, below), which
leaves room for all of it.

### What the guest observes

A guest that is draining its keyboard sees no difference: the ring has room, so
every event is taken on the pump that carries it, as in Bochs.

A guest that is NOT draining sees keystrokes it would have lost arrive later
instead. A frame of typing larger than 16 bytes — an inspection harness's
`type_text`, the Android key pad's line, a pasted command — reaches the guest
across several pumps rather than being truncated at the sixteenth byte. A guest
that holds the keyboard clock low or disables scanning for a stretch (BIOS POST
does both) receives the held keystrokes once it re-enables it; Bochs would have
dropped them. It never reads a torn key — an `E0` with no code after it — from
host input, which a full ring gives a Bochs guest.

Held keyboard input does not survive a hardware reset: `Emulator::reset` drops
it where `bx_devices_c::reset` stops a paste (`paste.stop`). A software reset
keeps it, as it keeps a Bochs paste, because `bx_pc_system_c::Reset` resets the
devices only for a hardware one. The 8042's ring itself survives both, as in
Bochs, whose `bx_keyb_c::reset` clears only the LED state. `restore_snapshot`
drops all held input, keyboard and serial, because the guest it was typed for
is gone.

### What justifies it

The dropped keystroke is invisible to the host. This port's automation surface
exists to be driven by a script, and a script that types `root\n` into a busy
guest and is told nothing cannot tell a delivered password from a truncated
one. Bochs's answer for a front end's key events — a log line on the emulator's
own stderr — is not available to a caller in another process, and the
API-level counts (`Keyboard::scancodes`, `Keyboard::type_text`) can only report
what a caller handed in directly, not what a front end queued.

Bochs itself holds host text this way when it pastes: `iodev/devices.cc
bx_devices_c::paste_bytes` keeps the text, and `service_paste_buf` feeds it to
`gen_scancode` one whole character at a time, only while
`kbd_get_elements()` is below its `fill_threshold` of 8, until the paste is done
or `bx_devices_c::reset` stops it. That is the precedent this entry extends to
every host key, and where the whole-character rule comes from.

The bound is a back-pressure point rather than a second place to drop: at
capacity (1024 events) the pump stops taking from the front end, whose own
queue then holds the rest in order.

### Price of closing it

Nothing to buy; closing it would mean re-introducing the loss. Pinned by
`keystrokes_past_the_keyboard_ring_wait_for_the_guest_to_drain_it` (forty bytes
offered through a `BxGui`, all forty read back out of the data port in order),
`keyboard_input_pushed_straight_into_the_machine_waits_for_the_guest`,
`a_key_the_pump_holds_reaches_the_guest_exactly_once`,
`a_hardware_reset_drops_keyboard_input_held_for_the_guest_before_it`,
`a_software_reset_keeps_keyboard_input_held_for_the_guest` and
`a_restore_drops_host_input_held_for_the_guest_it_replaced`
(`emulator/tests.rs`), and by
`a_key_that_does_not_fit_leaves_none_of_its_bytes_in_the_ring`,
`typed_text_waits_for_room_for_a_whole_character` and
`a_tap_that_cannot_finish_sends_nothing` (`iodev/keyboard.rs`).

**Status:** open and deliberate.

---

## D15 — System reads and writes walk the page tables without the TLB

**Bochs:** `cpu/access.cc system_read_dword` and its byte, word and qword
siblings are the CPL-0 reads exception delivery makes of the IDT, GDT, LDT and
TSS. Each looks up the DTLB first and, on a miss, calls `access_read_linear`,
which translates through `translate_linear`: the walk sets the accessed bit of
each paging entry it uses, fills the TLB, and reports its entry reads to
`phy_access`. The `system_write_*` family takes the same TLB-first route.

**rusty_box:** `translate_linear_system_read` (`cpu/paging.rs`) walks through
the read-only `page_walk_read_*_ro` helpers in every paging mode: no TLB lookup
or fill, no accessed-bit update, nothing reported. `translate_linear_system_write`
walks the tables on every access, with no TLB lookup; it sets accessed and dirty
bits as a walk does and reports each entry it touches.

### What the guest observes

A paging entry reached only through exception delivery's reads of the IDT,
GDT, LDT or TSS is never marked accessed here, where Bochs marks it the first
time delivery reads through it. An OS that ages pages by their accessed bits
sees those pages as unused. Entries reached by any other access are marked as
under Bochs.

A `phy_access` tracer sees no walk for a system read, where Bochs reports one
per TLB miss, and a full walk for every system write, where Bochs reports one
only on a miss.

### What justifies it

Nothing yet. The automation-API review of `phy_access` (2026-09-18) found the
reporting gap, and tracing it to `system_read_dword` (2026-09-19) found the
accessed-bit difference beneath it. Not ruled on.

### Price of closing it

Route system reads and writes through the DTLB and the executing walker at CPL
0, as Bochs does. That path runs on every exception a paged guest takes, so
closing it needs the boot gates as well as unit tests.

**Status:** open — awaiting the owner's ruling.

## D16 — The host can read the BIOS POST codes, which Bochs does not collect

**Bochs:** `iodev/dma.cc` claims ports 0x0080–0x008F. Four of them per
controller are the DMA page registers; the rest — 0x80, 0x84, 0x85, 0x86,
0x88, 0x8C, 0x8D, 0x8E — are "extra page registers", kept in `ext_page_reg[]`
and readable back, used by nothing. Firmware writes its progress code to 0x80
for exactly that reason. Bochs keeps no record of what went past.

**rusty_box:** `BxDevicesC::watch_post_code` (`iodev/mod.rs`) copies every
one-byte write to 0x80 or 0x84 into a bounded host-side ring, drained through
`Emulator::post_codes`. It sits at the top of `BxDevicesC::outp`, the one place
every guest port write passes (R5), and it does not consume the write: the DMA
device receives it and answers a later read from `ext_page_reg[]` exactly as
upstream.

### What the guest observes

Nothing. The port is claimed by the same device, the same handler runs, and the
value reads back. Draining the stream is a host act with no guest-visible side
effect, and a host that never drains loses the oldest codes rather than
stalling the guest.

### What justifies it

A POST code is how firmware says where a boot stopped, and reading them is the
first question asked of a machine that hangs before any console exists. The
facility costs one comparison per port write and cannot be observed from
inside the guest, so the parity argument does not apply to it (R7: declared
provenance for a facility Bochs lacks).

The stream is part of the snapshot, so a restored machine keeps codes the guest
wrote before it was saved.

## D18 — VM entry refuses a 64-bit guest whose RIP is not canonical

**Bochs:** `cpu/vmx.cc BX_CPU_C::VMenterLoadCheckGuestState` checks guest RIP
once: when the "IA-32e mode guest" entry control is clear or the guest's CS.L
is 0, bits 63:32 must be zero. A guest entering 64-bit code (IA-32e and
CS.L=1) gets no check, so any RIP enters. The guest's first fetch then takes
#GP(0) inside the guest (`cpu/cpu.cc BX_CPU_C::prefetch`, "RIP crossed
canonical boundary").

**rusty_box:** `vmenter_load_check_guest_state` (`cpu/vmx.rs`) makes Bochs's
check and, for 64-bit code, also requires RIP to be canonical to the
processor's linear-address width — 57 bits on a model with LA57, else 48
(`BxCpuC::is_cpuid_canonical`, Bochs's `IsCpuidCanonical`) — failing the entry
on guest state otherwise.

### What the guest observes

A VMM that loads a non-canonical RIP for a 64-bit guest gets a failed-entry VM
exit: reason 33 (VM-entry failure, invalid guest state) with bit 31 set, the
VMM resuming at its HOST_RIP. Under Bochs the entry succeeds and the guest
faults on its first instruction, which the VMM sees as a #GP exception exit or
not at all, depending on its exception bitmap. Every canonical RIP, and every
RIP outside 64-bit code, behaves the same on both.

### Why the divergence is the correct side

The SDM's VM-entry checks on guest RIP list two rules: bits 63:32 are zero
outside 64-bit code, and in 64-bit code (IA-32e mode guest with CS.L set) on a
processor with N < 64 linear-address bits, bits 63:N are all equal — RIP is
canonical. Bochs implements the first and omits the second, so a VMM sees a
different exit from the one hardware gives. N is the processor's supported width (CPUID 80000008H), not the current
paging mode's, which is why the check uses `is_cpuid_canonical` and not
`is_canonical`.

### Price of closing it

Deleting one branch. Tests pin both rules on a real VMLAUNCH:
`a_64_bit_guest_needs_a_canonical_rip` and
`a_compatibility_mode_guest_needs_a_rip_below_4_gib` (`cpu/vmx.rs`).

**Status:** open and deliberate (owner ruling, 2026-10-04: implement the
hardware behaviour, register it, and record the Bochs gap upstream). Written
up in `upstream/bochs/issues.md`, to be confirmed by further checks before
it is filed.

---

## D19 — VEX shift-by-immediate instructions refuse a memory operand

**Bochs:** `cpu/decoder/fetchdecode_opmap_avx.cc` `BxOpcodeGroup_VEX_0F71`,
`BxOpcodeGroup_VEX_0F72` and `BxOpcodeGroup_VEX_0F73` carry no `ATTR_MODC0`.
A VEX-encoded VPSRLW, VPSRAW, VPSLLW, VPSRLD, VPSRAD, VPSLLD, VPSRLQ, VPSRLDQ,
VPSLLQ or VPSLLDQ with a memory operand therefore decodes. Its handler then
loads 16 or 32 bytes (`LOADU_Wdq` / `LOAD_Vector`) and shifts them.

**rusty_box:** the VEX path decodes these bytes through the legacy table rows
(`rusty_box_decoder/src/decoder/opmap.rs` `BxOpcodeTable0F71`, `0F72` and
`0F73`), which are register-only (`MOD_REG`), as Bochs's own legacy
`BxOpcodeTable0F71/72/73` are (`ATTR_MODC0`). A memory form finds no row and
raises #UD.

### What the guest observes

Each of the ten instructions, VEX.128 or VEX.256, with a memory operand raises
#UD instead of executing. The register forms, and every EVEX form (memory
included), behave as in Bochs.

### Why the divergence is the correct side

The processor raises #UD. This was measured on 2026-10-09 with
`upstream/bochs/probes/bochs-vex-shift-imm-memory-probe.S`. The probe was run four ways: on an
Intel Core i5-12450H through the Windows Hypervisor Platform, on stock Bochs
`f87c5e226`, on Bochs with the patch, and on the port's interpreter. The last
was a temporary test that booted the same image and is now deleted.

```
hardware          R:+ S:#U 71:#U 72:#U 73/2:#U 73/3:#U YR:+ Y71:#U
Bochs f87c5e226   R:+ S:#U 71:+  72:+  73/2:+  73/3:+  YR:+ Y71:+
rusty_box         R:+ S:#U 71:#U 72:#U 73/2:#U 73/3:#U YR:+ Y71:#U
```

The processor was asked about five of the twenty forms. Those are VEX.128
VPSRLW, VPSRLD, VPSRLQ and VPSRLDQ, and VEX.256 VPSRLW, which cover every group
and both vector lengths. The other fifteen rest on two things: the SDM, which
lists every VEX form as register-only, and the fact that the same attribute
omission covers all twenty rows. The opcodes' own names (`*_UdqIb`) also say
register-only. Bochs with
`upstream/bochs/patches/bochs-vex-shift-imm-memory-fix.patch` prints the hardware
row. The upstream report is in `upstream/bochs/issues.md`.

### Price of closing it

There is nothing to pay: upstream is the side that should move. But a VEX
decode table generated from Bochs's `BxOpcodeTableVEX` would bring the bug in
with it, and the Bochs reference sync builds exactly that table: Task 4c Part 2,
design (ii), ruled 2026-10-09. That generator must state this override
explicitly, and keep it until upstream takes the patch. The test
`vex_shift_by_immediate_refuses_a_memory_operand`
(`rusty_box/tests/vex_avx_state_gate.rs`) runs all twenty forms in a guest and
fails if the restriction is lost.

**Status:** deliberate (owner ruling, 2026-10-09: record it and prepare the
upstream PR). The PR is prepared and NOT FILED; see
`upstream/bochs/submissions/vex-shift-imm-memory.md`.

---

## D20 — Debugger code breakpoints keep whole traces, and each boundary is checked once

**Bochs:** `cpu/cpu.cc`. While its internal debugger is active Bochs runs
`cpu_loop_debugger`, which raises `BX_ASYNC_EVENT_STOP_TRACE` before every
instruction, so it executes one instruction per trace and checks code
breakpoints after each (`dbg_instruction_epilog` → `dbg_check_code_bpoints`),
after a new fetch window (`prefetch` → `dbg_code_bp_after_fetch`) and after
event delivery. A boundary is not reported until one instruction has
executed since `cpu_loop_debugger` was entered (`dbg_loop_icount`).

**rusty_box:** `cpu/breakpoints.rs`. While a set is armed the normal loop
runs, with three changes: a trace is cut before every instruction at a
breakpoint's page offset (`serve_icache_miss`), no trace is merged or linked,
and the boundary is checked at each trace start and where the loop leaves the
processor. Setting breakpoints flushes the trace cache. A boundary once
reported is passed over by the next run exactly once, keyed by the
processor's instruction count and the boundary's linear address.

### What the guest observes

Nothing. Nothing is written to guest memory and no debug register changes;
which traces are built is not guest-visible (as for A2 single dispatch in
`cpu.rs`). Where the processor stops is Bochs's: before the first instruction
whose linear (CS base plus RIP) or physical address is a breakpoint's.

### Why the divergence is the correct side

- **Speed while armed.** One instruction per trace would make a guest run
  several times slower for as long as any breakpoint is set, which is how
  long a person debugging a boot leaves one. The cut by page offset costs a
  trace only where a breakpoint could be; it is by offset, not by address,
  because a trace is keyed by its physical page and runs under any linear
  mapping of it (`a_linear_breakpoint_is_met_through_another_mapping_of_its_page`).
- **No boundary skipped.** Bochs passes over the first boundary of every
  `cpu_loop_debugger` entry. A multiprocessor run enters it once per quantum,
  so a breakpoint that falls where a quantum ends is never reported, and an
  interrupt delivered at entry hides one at its handler. Here only the
  boundary already reported is passed over, once.
- **Unarmed cost.** One flag test per trace start, and none per instruction.

Bochs's virtual (CS:EIP) breakpoints are not built; its linear and physical
ones are, 16 of each as its shipped `config.h`.

### Price of closing it

Running one instruction per trace while armed is a smaller loop than this,
at the speed cost above. The tests in `emulator/breakpoint_tests.rs` hold the
stopping behaviour either way.

**Status:** deliberate (built 2026-10-17 on the owner's "Commit and keep
going", which chose sub-project 3; awaiting the owner's review).

---

## D21 — A VM exit writes back every field the VMCS cache holds

**Bochs:** `cpu/vmx.cc`. A VMCS is a region of guest-physical memory, laid
out by `vmcs.cc` `init_generic_mapping` with access rights rotated
(`VMCS_AR_ROTATE`). VMREAD and VMWRITE reach the current one through
`vmcsptr`; VM entry reads it field by field (`VMenterLoadCheckVmControls`,
`VMenterLoadCheckHostState`, `VMenterLoadCheckGuestState`); VM exit writes
the exit information and the guest state field by field (`VMexit`,
`VMexitSaveGuestState`), several under a gate — guest EFER only with the
STORE_EFER exit control, the instruction-information field only for the
exits that have one. VMFUNC's EPTP switch (`vmfunc.cc`) writes the EPTP
when it happens.

**rusty_box:** `cpu/vmx.rs`. The VMCS is the same region with the same
layout, and VMREAD, VMWRITE, VMfail, VMCLEAR and the launch state go to it
as Bochs's do. VM entry reads every field the processor's VMCS cache holds
(`vmcs_load_cache`); VM exit, after saving the guest state and before the
MSR-store list, writes every one of them back (`vmcs_store_cache`).

### What the guest observes

What Bochs's guest observes. A field Bochs leaves alone at an exit holds the
value the entry read from that same VMCS, so writing it back puts the same
bytes in memory. Three things differ, none of them defined behaviour a VMM
can rely on:

- Software that writes a VMCS region directly while that VMCS is active
  finds an exit overwriting the fields it changed. The SDM leaves such
  writes undefined: a processor may keep an active VMCS on the chip.
- An instrumentation observer sees a physical write for every held field at
  each exit, where Bochs reports one per `VMwrite`.
- A field Bochs writes while the guest runs lands in memory at the next exit
  instead. Of those, only VMFUNC's EPTP switch and the PML index exist, and
  this processor offers neither VMFUNC nor PML
  (`VMX_PROCBASED_CTLS2_ALLOWED_1`).

### Why the divergence is the correct side

The exit path updates the cache in many places, some of them per exit
reason. Writing back the whole cache cannot miss one of them, where a
hand-kept list of Bochs's gated writes would leave a stale field in memory
the first time an update was added without its write.
`every_field_the_cache_holds_survives_an_entry_and_an_exit` holds the load
and the store to the same set of fields.

### Price of closing it

A list of the fields Bochs's `VMexit` and `VMexitSaveGuestState` write, with
their gates, replacing the whole-cache write — and every exit-specific write
(`VMexit_Instruction`'s instruction information, an EPT violation's guest
addresses) moved onto it.

**Status:** deliberate (2026-10-17, while making the VMCS memory-resident
for sub-project 2b Part B).

---

## D22 — The debugger reads a paused VMM's guest through its VMCS

**Bochs:** `bx_debug/dbg_main.cc` and `cpu/paging.cc`
`dbg_xlate_linear2phy`. The debugger shows and walks the processor's own
registers. A processor paused in VMX root operation shows the VMM; its guest
is reachable only by resuming until the guest runs.

**rusty_box:** `emulator/debug.rs` `DebugCpu::vmx_guest`,
`dbg_xlate_vmx_guest_linear2phy`, `dbg_vmx_guest_page_mappings`. In VMX root
operation with a launched current VMCS, the guest's registers are read out of
that VMCS's guest-state area in memory, and its address spaces are walked
under its own CR0, CR4 and EFER, every paging-structure address and every
result through the VMCS's EPT (Bochs `dbg_translate_guest_physical_ept`). The
guest's EFER is derived as Bochs's `VMenterLoadCheckGuestState` loads it, and
its CPL is its SS's DPL, as that entry sets it.

### What the guest observes

Nothing: every read is a debugger read, through the TLB-free walk and
`dbg_fetch_mem`, and none changes the VMCS.

### Why the divergence is the correct side

It is a debugger capability Bochs does not have (R7, declared provenance):
with Hyper-V or VBS running, Windows is a VMX guest, and a pause that lands
in the hypervisor would otherwise show no Windows at all. The state read is
the architectural VMCS guest-state area, the same bytes the next VM entry
loads, so the view is the guest the processor would resume.

### Price of closing it

Removing the three calls; nothing else depends on them in the library.

**Status:** deliberate (2026-10-17, sub-project 2b Part B, approved by the
owner).

---

## D23 — A volatile disk's journal is a slot file, unnamed the moment it is made

**Bochs:** `iodev/hdimage/hdimage.cc` `volatile_image_t::open`,
`volatile_image_t::close`, `redolog_t`. The journal is a redolog: a 512-byte
`redolog_header_t` (`"Bochs Virtual HD Image"`, type `Redolog`, subtype
`Volatile`), a catalog of extents, a bitmap per extent, then the extents'
sectors. It is named `<journal or image path>.XXXXXX` by `mkstemp`; it is
unlinked as soon as it is created, except on Windows and Bochs's classic Mac
OS port (`BX_WITH_MACOS`), where it is unlinked at `close`. A snapshot copies
the redolog file beside the machine's state (`save_state`), and
`restore_state` checks the copy against the base image (`coherency_check`)
before swapping it in.

**rusty_box:** `iodev/hdimage.rs` `VolatileImage`. The journal is a file of
512-byte slots, one per sector written, in the order the sectors were first
written; the LBA-to-slot map is in memory (`slots`). It is named as Bochs names
it, an empty `journal` or `none` naming it after the image as Bochs's
constructor does, and its name is removed as soon as it is made on every
platform that allows it; where one refuses, the name goes at close, as on
Bochs's Windows. Each name is tried with create-new, where Bochs's own
`bx_mkstemp` (osdep.cc), used without a C-library `mkstemp`, opens with
`O_TRUNC` and so could empty a file that took the name first. A snapshot
carries the written sectors themselves in the HARDDRV section (media tag 5:
the image's identity and its modification time when it was opened, then each
LBA and its bytes). A restore writes them into a fresh journal, which takes
over only once every record is read and checked, and is refused when the
image's size or modification time is not what was saved: `coherency_check`'s
two checks, the time kept to the nanosecond rather than as a 2-second FAT
local time.

The shell refuses a `journal` on a flat disk, where Bochs's configuration
ignores it: a VM that names a journal expects its image to stay unchanged, and
running it flat would change it without a word.

### What the guest observes

Nothing. A read returns the sector's latest write, else the image's bytes; the
image is never written; nothing of the journal outlives the drive.

### Why the divergence is the correct side

The redolog format exists so a journal can outlive a run and be read back by
Bochs — `undoable` mode commits one, a snapshot copies one. A volatile journal
is read by nothing but the drive that made it, and the one thing a snapshot
needs from it is the set of written sectors, which the section carries itself.
A slot file holds exactly that set, with no header, catalog or bitmap to keep
coherent, and no second file beside a snapshot.

Unlinking at once on Windows: Bochs waits for `close` because its C runtime
opens the file without delete sharing, so `unlink` fails while it is open.
Rust's `File` opens with `FILE_SHARE_DELETE`, so `remove_file` on the open
journal succeeds; the name is gone at once, or on an older Windows when the
last handle closes, and in both cases a crash cannot leave a journal behind —
the one outcome Bochs's close-time unlink cannot promise.

### Price of closing it

Porting `redolog_t` (header, catalog, bitmap, extent allocation; about 500
lines of hdimage.cc) for a file no other program reads. Not paid.

**Status:** deliberate (2026-10-18, volatile hard disks, approved by the owner).

---

## D24 — A disk geometry larger than its image is attached, not refused

**Bochs:** `iodev/harddrv.cc` `bx_hard_drive_c::init` multiplies the
configured cylinders, heads, sectors per track and sector size, and stops with
`BX_PANIC("ata%d-%d: specified geometry doesn't fit on disk image")` when that
is more than the image holds. When it is less, it logs `extra data outside of
CHS address range`.

**rusty_box:** `iodev/harddrv.rs` `AtaDrive::attach_opened` logs both cases,
the first as a warning, and attaches the image either way. Every access is
still checked against the image's own sector count
(`calculate_logical_address`, for every sector of every transfer), so a sector
past the image is refused when it is addressed, as Bochs refuses any address
past the disk.

### What the guest observes

A BIOS and an IDENTIFY that report the configured geometry, whose last
cylinder is partly past the image. A CHS access there is aborted with ERR.

### Why the divergence is the correct side

The shell's geometry detection rounds the cylinder count up, so that the tail
of an image whose size is not a whole number of cylinders stays reachable by
CHS; VM files saved by the shell carry that geometry. Refusing it, as Bochs
does, would refuse VMs that boot today.

### If a guest trips on it

What it looks like: a disk error on a sector near the very end of the disk,
in the last, partial cylinder, and nowhere else. The likeliest guests are ones
that address the disk by cylinder, head and sector instead of by sector number
(DOS, old boot loaders, BIOS-based partitioning tools), and installers that
size a partition from the reported geometry, so the partition ends past the
image and the install fails late with write errors.

How to confirm it: the attach logs
`ATA: geometry C/H/S describes N bytes, more than '<image>' holds (M bytes)`,
and the failing access logs
`ATA: logical address out of bounds (x/y) - aborting command` with x at or past
y, the image's sector count.

What to do for that VM: under Hardware › Hard disk › Advanced, turn on
`Override CHS geometry` and set cylinders to the image's bytes divided by
heads × sectors per track × 512, rounded down. Do it before the guest
partitions the disk; a partition already made up to the old end still reaches
past the image.

What to do for good: the price below.

### Price of closing it

Detect the geometry by rounding down, as Bochs's own auto-geometry does
(`hd_size / (heads * spt * sect_size)`) in `rusty_box_gui` `config.rs`
`auto_detect_chs`, and refuse a larger one here. A VM whose saved geometry was
rounded up then needs its cylinder count lowered. Every CHS address inside the
remaining cylinders stays where it is, but the last, partial cylinder drops
out, and the BIOS's translated geometry for a large disk (the one INT 13h
reports, which a partition table records) can change with it.

**Status:** deliberate (2026-10-18, approved by the owner).

---

## D25 — The launcher's PC has its VGA on the PCI bus

**Bochs:** `iodev/display/vga.cc` `bx_vga_c::init_vga_extension` registers the
adapter as PCI device `1234:1111` only when `SIM->is_pci_device("pcivga")`,
which `gui/siminterface.cc` `bx_real_sim_c::is_pci_device` answers true only
for a `pci: slotN=pcivga` the configuration names. The shipped `.bochsrc`
enables the bus with no slots (`pci: enabled=1, chipset=i440fx`), so a default
Bochs PC has the ISA adapter alone.

**rusty_box:** the library keeps Bochs's default (`EmulatorConfig::pci_vga`,
off; `rusty_box/src/emulator/mod.rs`), and the CI boot gate runs it. The
`rusty_box_gui` launcher's default is on (`DEFAULT_PCI_VGA` in
`rusty_box_gui/src/config.rs`, `[display] pci_vga`). The device is Bochs's
own, the one `slot1=pcivga` gives; only which configuration the launcher
starts from differs.

### What the guest observes

A PCI display at 00:02.0, class `0300`, ID `1234:1111`, with the linear
framebuffer behind its BAR, besides the legacy ports and window every
configuration has. Linux's `bochs-drm` binds it, and X servers that look for
a display on the bus find one. While `bochs-drm` takes over, the text console
goes dark until the framebuffer console comes up.

### Why the divergence is the correct side

Measured with `examples/boot_probe` on SliTaz 5.0-RC4 (Linux 3.16.55, Xorg
1.12.4) at the launcher's other settings, 2026-11-14. Without the PCI
display, `lspci -n` lists only `8086:1237`, `8086:7000`, `8086:7010` and
`8086:7113`; Xorg's vesa driver reports `No devices detected`, the fbdev
fallback finds no `/dev/fb0`, `Fatal server error: no screens found`, and the
VGA console stays black under the login manager's retries. With it, `lspci`
lists `00:02.0 Class 0300: 1234:1111`, Xorg sets 1600x1200 and SliTaz reaches
its desktop. Tiny Core 15 and DLX Linux boot either way. A launcher whose
users pick a graphical distribution should start from the configuration
those distributions need, as QEMU's standard VGA and VirtualBox's adapter are
PCI devices too.

### Price of closing it

One constant, `DEFAULT_PCI_VGA = false`, and the launcher's docs that state
the default (`rusty_box_gui/README.md`, `docs/getting-started.md`). A saved
VM records `pci_vga` only when it differs from the default, so a VM saved
before the change, which never wrote the key, follows whichever default is
current.

**Status:** deliberate (2026-11-14, approved by the owner).

---

## Hypervisor-engine divergences (`H<n>`)

A machine running its guest on `rusty_box_whp_engine` executes on the host's
own processor, and there are things a hypervisor will not let a port control.
These are numbered `H<n>` rather than `D<n>` because they hold **only** for a
machine on that engine — the interpreter has none of them, and a machine on
the interpreter is the reference both are measured against.

With these entries in force, a machine on that engine boots Alpine Linux 3.24.1
to a root shell: `login:` in 27.1 s against 65.0 s on the interpreter, median of
three interleaved runs of `alpine_probe` on an i5-12450H (2026-09-12). DLX Linux
does not reach `login:` on it today.

The mixed-engine equality tests in `rusty_box_whp_engine` are how each entry
here stays honest: anything a guest can observe differently between the two
engines and is NOT listed here is a bug.

## H1 — A20 is recorded but never masks an address

**Bochs:** `memory/misc_mem.cc` applies the A20 mask to every physical access,
so a guest with the gate closed sees addresses at and above 1 MiB wrap.

**rusty_box on the hypervisor:** the guest-physical map installed in the
partition is derived by `memory/plan.rs`, which does not model A20. The gate is
still recorded — `pc_system`'s A20 state, both controller mirrors and the
port-92 and keyboard paths all work exactly as they do under the interpreter —
but the hardware serves the unmasked address.

### What the guest observes

A guest that closes the gate and reads at 1 MiB reads the byte at 1 MiB rather
than the one at 0. Real-mode software that relies on the wrap to address the
high memory area is the case that notices.

### Why it is not merely unfixed

No hypervisor exposes A20: there is no A20 in KVM's or WHP's interfaces, QEMU's
accelerators contain no `a20` handling at all, and VirtualBox's NEM backend
documents the same absence. The map is the only lever an engine has, and
expressing a wrap in a map means aliasing every page above 1 MiB to its
counterpart below — which the plan's window model cannot say and the platform
would charge a mapping for.

### Price of closing it

The guest-physical map would have to carry aliases, and every window above
1 MiB would need re-mapping on each gate change. A BIOS toggles A20 during
early boot, so the cost lands exactly where boot time is measured. Not paid
because the guests this engine targets enable A20 and leave it enabled.

**Status:** open and deliberate.

## H2 — The time-stamp counter is the host's

**Bochs:** `cpu/proc_ctrl.cc BX_CPU_C::get_TSC` derives the counter from the emulated
processor's own retired-instruction count, so guest time and the TSC advance
together and both are this port's.

**rusty_box on the hypervisor:** neither `RDTSC` nor `RDMSR` of
`IA32_TIME_STAMP_COUNTER` exits, so both answer from the host's counter. Every
other model-specific register IS taken — see `TRAPPED_MSRS` in the engine —
which is what makes this one entry rather than a category.

### What the guest observes

A TSC that runs at the host's rate and starts wherever the host's was, rather
than one that counts this machine's own instructions. A guest calibrating the
TSC against the PIT gets a host-derived frequency.

### Why the divergence is *this* shape rather than the other

Taking the TSC without taking `RDTSC` would be worse, and taking both would be
worse still. The shadow processor retires almost no instructions while the
guest runs on hardware, so a TSC derived from its instruction count barely
moves; a guest reading a frozen TSC either divides by zero calibrating or spins
forever waiting for it to advance. Two clocks that disagree — a trapped MSR
read answering from the frozen shadow while `RDTSC` answers from the host — is
the worst of the three. So both stay with the hardware, together.

### Price of closing it

A cross-engine TSC bridge: the engine would have to drive this port's counter
from elapsed host time at the machine's own rate, the way the device thread
already turns elapsed host time into ticks (`service_once`,
`rusty_box_whp_engine/src/device_thread.rs`), and then take `X64RdtscExit` plus the two TSC
bits in the MSR exit bitmap. `X64RdtscExit` also puts an exit on the hottest
instruction a calibrating guest executes, so it needs a measurement before it
is worth having. Both bits are one named constant away in
`rusty_box_whp::MsrExits`.

**Status:** open and deliberate. The lever exists and is named; what is missing
is the bridge and the measurement.

## H3 — `CPUID` withholds VMX and SVM

**Bochs:** `cpu/cpuid.cc bx_cpuid_t::get_std_cpuid_leaf_1_ecx` sets leaf 1
`ECX[5]` (`BX_CPUID_STD1_ECX_VMX`) when the model enables `BX_ISA_VMX`.
`bx_cpuid_t::get_ext_cpuid_leaf_1_ecx` sets leaf `0x80000001` `ECX[2]`
(`BX_CPUID_EXT1_ECX_SVM`) when the model enables `BX_ISA_SVM`.
`cpu/cpudb/intel/corei7_skylake-x.cc` enables VMX in a build with
`BX_SUPPORT_VMX >= 2`, and `cpu/cpudb/amd/ryzen.cc` enables SVM in a build
with `BX_SUPPORT_SVM`. This port's models give the same answers:
`LEAF1_ECX_BASE` (`cpu/cpudb/intel/core_i7_skylake.rs`) includes `VMX`, and
`LEAF8_0000_0001_ECX_BASE` (`cpu/cpudb/amd/amd_ryzen.rs`) includes `SVM`.

**rusty_box on the hypervisor:** `withhold_virtualisation_from`
(`rusty_box_whp_engine/src/engine.rs`) clears those two bits. Leaves 1 and
`0x80000001` are both in `TRAPPED_CPUID_LEAVES`, so a guest's `CPUID` of
either one exits. `Servicer::finish_the_errand`
(`rusty_box_whp_engine/src/vcpu_thread.rs`) runs the instruction on the shadow
through the interpreter's own handler. It then clears the bit in the shadow's
`RCX`, before `Exchange::export_imported` writes the registers back, so the
shadow and the partition hold the same answer. The interpreter answers from
the model unchanged.

### What the guest observes

On the default Skylake-X model, leaf 1 `ECX[5]` reads clear. On the Ryzen
model, leaf `0x80000001` `ECX[2]` reads clear. The guest is told it has no
hardware virtualisation. So the Bochs BIOS's `smp_probe` (`bios/rombios32.c`)
skips its `IA32_FEATURE_CONTROL` write, which it gates on
`cpuid_ext_features & CPUID_EXT_VMX`, and a guest hypervisor finds nothing to
enable.

The withholding has two limits:

- **Only the `CPUID` bits change.** The model still enables its
  virtualisation extension on the shadow (`IsaVmx` on Skylake-X, `IsaSvm` on
  Ryzen). `CpuCapabilities::narrow` (`rusty_box_gui/src/config.rs`), which the
  GUI applies for `--engine whp`, excludes neither.
- **Only `finish_the_errand` withholds.** A `CPUID` that never passes through
  it gets the unwithheld answer. The case that exists is a `CPUID` inside a
  system-management handler, which `take_the_signalled_smi`
  (`vcpu_thread.rs`) runs through `run_the_shadow_out_of_smm` (`engine.rs`).

Outside a system-management handler, no single guest sees both answers today,
because no engine transfer is built (H7). The difference otherwise shows only
between two machines, one on each engine.

### Why the divergence is the correct side

It follows H4's rule: advertise nothing the guest cannot execute. A guest told
it has VMX or SVM will use it, and this engine can honour neither:

- The seam cannot carry it. `VcpuArchState` has no place for the VMCS or VMCB
  caches (`cpu/arch_state.rs`, module documentation), so a guest running a
  hypervisor of its own could not be serviced across an exit.
- `rusty_box_whp_engine` asks the platform for no nested-virtualisation
  property on its partition.

The measurement recorded when the withholding was added
(`docs/maintainers/whp/guest-capabilities.md`, 2026-08-31): with `ECX[5]` advertised, the
Bochs BIOS believed it and wrote `IA32_FEATURE_CONTROL` to lock VMX on. The
platform refused the write, in firmware that had no interrupt descriptor table
yet, and the guest triple-faulted at `0xE1E80` in `rombios32` before the boot
loader ran.

### Price of closing it

Offering VMX or SVM on this engine takes both halves above: a partition
configured for nested virtualisation, and an architectural-state seam that
carries the VMCS and VMCB caches. Neither exists.

A narrower change would keep the bits withheld and make both engines agree,
in line with H4's rule that the processor is a machine setting, not an engine
one. `CpuCapabilities::narrow` would exclude `IsaVmx` and `IsaSvm`, and the
`CPUID` handler (`cpu/soft_int.rs`, `cpuid`) would clear `ECX[5]` / `ECX[2]`
when the extension is absent, as it already clears leaf 1 `ECX[3]` for
`IsaMonitorMwait`. Not done.

**Status:** open and deliberate; hypervisor engine only. No test exercises the
withholding yet.
`a_guest_on_hardware_is_told_the_same_processor_the_interpreter_tells_it`
(`rusty_box_whp_engine/src/lib.rs`) runs leaf 1 but compares only `EAX` and
`ECX[31]`.
`a_cpuid_exit_on_the_thread_answers_on_the_shadow_and_exports_the_answer`
runs leaf 0, which the function leaves alone. A gated test would pin it by
running leaf 1 on the thread and asserting that `ECX[5]` reaches the guest
clear.

## OPEN QUESTION — what may cut short a trapped instruction

Not a divergence yet, and recorded here so it is not silently settled by
whoever next reads the code.

An engine that traps an instruction hands it to the shadow processor, and the
interpreter's REP handlers (`cpu/string.rs`, e.g. `rep_movsb16`) stop between
items on `if self.async_event != 0`. That word holds two different kinds of
thing:

- **Deliverable events** — an interrupt with IF, an NMI, an SMI. x86 says a
  repeated instruction may be interrupted between items, so these must stop it.
- **Trace bookkeeping** — `BX_ASYNC_EVENT_STOP_TRACE` set by any taken branch,
  by self-modifying code, and by `tickn_fastrep` reaching a device deadline;
  `BX_ASYNC_EVENT_SCHEDULER_BOUNDARY` set by a device latching machine work.

For the interpreter, stopping for the second kind is free and right: it services
the bookkeeping in the next breath. For an engine servicing a trap it is
ruinous and pointless — the engine acts on a queued boundary only once the
trapped instruction is handed back, so all the stop achieves is to end the
instruction after ONE item, and the guest re-traps for the next one. A
`REP INSW` reading one disk sector then costs 256 exits and 512
whole-architectural-state exchanges instead of one.

**Decided provisionally** (2026-08-28): `PcIo::finish_the_instruction`
(`rusty_box/src/emulator/io.rs`) parks the bookkeeping bits for the duration of
a trapped instruction and puts them back after. It holds the external interrupt
for the same length (`park_deliverable_interrupt`, `cpu/arch_state.rs`: the
8259's line, the local APIC's and a VMX virtual interrupt), because the
interpreter's loop would otherwise deliver one at the head of the next item and
enter a handler halfway through a disk sector. What stops a trapped instruction
early is therefore an event that is not held — an NMI, an SMI, an INIT, a
shutdown — or `ITEM_CEILING` (65,536 items), plus one deliberate exception, a
device deadline coming due, which is asked directly of `pc_system` rather than
through the shared `STOP_TRACE` bit. That exception exists so divergence **D3**
keeps working on both engines: this port delivers a timer interrupt in the
middle of a long string burst rather than at the end of it, and an engine that
ran on would be the one diverging.

**What to revisit.**

- Whether the two kinds should share a bit at all. Splitting them — a
  `TraceControl` word separate from `async_event` — would remove the parking,
  remove the need to ask `pc_system` a second question that the `STOP_TRACE`
  bit was already answering, and make both engines say what they mean. It
  touches every `async_event` site in `cpu/`, which is why it was not done under
  a boot bring-up.
- Whether holding the external interrupt is itself a divergence. Bochs
  interrupts a repeated instruction between items; here a trapped one runs on
  until it ends, reaches `ITEM_CEILING` or meets a device deadline, and only
  then takes an interrupt that arrived meanwhile. It is not registered as one.

## H4 — A machine may be narrowed to the processor every engine can run

**Off by default on the interpreter.** `--cpu-capabilities preset` is the
default and answers `CPUID` byte for byte as Bochs does; on the interpreter the
divergence exists only when a caller asks for `host-shared`. On the hypervisor
`rusty_box_gui` always asks for it, whatever the flag says
(`cpu_params_for_engine`, `rusty_box_gui/src/runner.rs`): `XSETBV` is not
trapped on the partition, so a guest told the full preset enables register state
the host does not have.

### What the guest observes

Fewer feature bits than this port's `cpudb` model describes. On the host this
was measured against, a 12th Gen Core i5-12450H: no AVX-512 (the silicon has
none) and no `MONITOR`/`MWAIT` (the platform has no way to give a partition
either instruction — `WHV_PROCESSOR_FEATURES` has no such field).

### Why it is not merely a smaller machine

Because the alternative is not a larger machine, it is a dead one. A guest reads
`CPUID` once and commits: Linux selects `mwait_idle` at boot and never
reconsiders, and enables `XCR0` components the instant it sees the bits. Measured
consequences of advertising what could not be executed — an
`WHV_E_INVALID_VP_STATE` on the next register write for AVX-512, and
`Oops: invalid opcode` in `swapper/0` ending in "Attempted to kill the idle task"
for `MWAIT`. Neither failure names its cause.

Every hypervisor narrows `CPUID` for this reason; `CPUID` exits unconditionally
under VMX, so none of them has the option not to. KVM masks to host support;
VMware's EVC masks to a cluster baseline precisely so a guest survives the
hardware under it changing, which here is a switch between engines.

### Why it is meant to be a machine setting and not an engine one

A guest keeps what it enabled across a switch from the hypervisor to the
interpreter. If the two engines offered different processors, the switch would
change the hardware under a running guest — and the switch is the point: drive
the guest fast on hardware, then interpret it.

That switch is not built: a machine runs on one engine from power-on to power-off.
Until it is, `rusty_box_gui` picks the processor per engine — the VM's setting on
the interpreter, `host-shared` on the hypervisor — so the same VM file gets a
different processor on each. A switch mid-run has to make the two agree first.

### Price of closing it

Nothing to close on the interpreter, which is exact under the default. Closing it
on the hypervisor would need the platform to gain what it lacks — AVX-512 on
silicon that has none is not a software matter, and `MONITOR`/`MWAIT` has no
partition property at all.

Full reasoning, the three terms that bound what may be offered, the two `CPUID`
answer paths, and what other hypervisors do: `docs/maintainers/whp/guest-capabilities.md`.

## H5 — Device time is host time, and a tick is a unit rather than an instruction

**Fast mode and precise mode.** In this registry, *fast mode* is a machine on
`rusty_box_whp_engine`, and *precise mode* is the same machine on the
interpreter. H5 onward use the two terms.

**Bochs:** `pc_system.h bx_pc_system_c::tick1` is called once per retired
instruction and `pc_system.cc bx_pc_system_c::countdownEvent` advances
`ticksTotal` by the period it just crossed, so the machine's tick count IS its
instruction count. Every device deadline is stored as an absolute `ticksTotal`
value, and `pc_system.cc bx_pc_system_c::time_usec` divides that count by the
configured `ips` to answer in microseconds. An emulated second is however long
the host takes to retire `ips` instructions.

**rusty_box in fast mode:** `ticks_total` (`pc_system.rs`) is advanced by the
device thread from elapsed host time multiplied by `ips`. The guest's
instructions retire on the host's processor and contribute nothing. `ips` names
the size of a tick — how many ticks a host second is worth — and no longer names
a speed. Precise mode is unchanged: `tick1` there is still one tick per retired
instruction.

### What the guest observes

A machine whose second is the host's second. Every counter the guest can read —
the PIT, the ACPI PM timer, the HPET, the RTC — advances at its architectural
frequency against wall time, and `RDTSC`, which is already the host's counter
(H2), advances against those counters at the true ratio. Under the interpreter's
rule the same guest sees all of them advance at whatever rate instructions
happen to retire.

Deadlines are unaffected in the unit they are expressed in. A timer armed at
absolute tick N fires at tick N under either driver, so the per-timer snapshot
record — flags, period, absolute `time_to_fire`, owner, id — means the same thing
on both. The snapshot section also carries `ips` and its restore rejects a
mismatch, so an image restores only into a machine whose tick is the same size.

### Why the divergence is the correct side

Every guest-visible clock must be a fixed-ratio function of ONE monotonic time
base. On this engine two of them are settled before the device clock gets a
vote: the TSC is the host's (H2) and the LAPIC timer is the hypervisor's. Putting
the device clock on any other base is the two-clocks failure, enumerated in
`docs/maintainers/whp/whp-research-2026-09-03/05-guest-timekeeping.md` §4 — Linux's `check_timer`
panics with "IO-APIC + timer doesn't work!" when the PIT lags TSC-time;
`pit_hpet_ptimer_calibrate_cpu` reports "PIT calibration deviates" and keeps a
`tsc_khz` that is wrong by the PIT/TSC ratio, which then scales `udelay`,
`loops_per_jiffy` and every driver timeout; the clocksource watchdog demotes the
TSC on skew above 0.4 % per half second. Windows 7 calibrates the TSC against
the platform timers and, on an MP guest, bugchecks 0x101
(`CLOCK_WATCHDOG_TIMEOUT`) when a secondary processor misses its clock tick.

### Price of closing it

None, because closing it IS precise mode. A machine that wants Bochs's
instruction-count clock runs on the interpreter, where it is exact. Asking the
hypervisor for the same thing means counting the guest's retired instructions,
which is precisely what handing the guest to hardware gives up.

**Status:** open and deliberate; fast mode only. The driver is the device
thread, `rusty_box_whp_engine/src/device_thread.rs`, introduced by commit
`a80b61d`: it sleeps until the machine's next device deadline and catches the
wheel up to the host clock. The catch-up is pinned by
`service_once_catches_the_wheel_up_to_the_clock_and_names_the_next_deadline`
(same file), which drives an interpreter machine and so runs on any host.

## H6 — The 8042's serial delay is a one-shot

**Bochs:** `iodev/keyboard.cc bx_keyb_c::init` registers the controller's timer
continuous and already active, at the `serial_delay` the configuration names
(`config.cc`, 150 µs by default). `bx_keyb_c::timer_handler` calls
`bx_keyb_c::periodic(1)` on every fire; `periodic` collects and clears whichever
of `irq1_requested` / `irq12_requested` is latched, raises it, and then returns
having done nothing further when `timer_pending` is zero. A byte moved into the
output buffer during one fire has its interrupt raised on the next, one period
later.

**rusty_box in fast mode:** the same 150 µs delay (`KBD_SERIAL_DELAY_USEC`,
`iodev/keyboard.rs`) is armed as a one-shot from ONE choke point (R5): every time
the device-time service runs, it reads the controller's state —
`timer_pending != 0 || irq1_requested || irq12_requested`, the predicate
`BxKeyboardC::needs_serial_tick` — and arms the one-shot for one period when that
state holds and the timer is not already armed. Whatever latches host input pokes
the device thread when it does so, so the evaluation happens then rather than at
the thread's next unrelated deadline. Precise mode keeps Bochs's continuous
registration.

Arming at the sites that latch the work instead would be wrong, and structurally
so. `activate_timer` has six callers in `iodev/keyboard.rs`, and two of them —
`kbd_enq` and `mouse_enq`, Bochs's `kbd_enQ` and `mouse_enQ` — are reached when
the HOST queues a keystroke or a mouse packet, a path no guest port write passes
through. An implementation that
armed only where the guest touches port 0x60/0x64 would leave that byte latched
with nothing armed to carry it, and IRQ1 would not fire until some unrelated port
access happened to arm the one-shot; at an idle shell prompt that is a dead
keyboard. The single site sits downstream of all six, and of any latch site added
later.

### What the guest observes

IRQ1 and IRQ12 at the same delay after the byte that causes them, to within one
150 µs period — which is the tolerance the continuous timer already imposes,
since a latch can land anywhere inside a period. Nothing else differs: the
controller's registers, its status bits, the output-port mirrors and the order in
which bytes move are the `periodic` path in both forms.

Both directions of the arming hold, and both are worth stating because only one
of them is obvious. Work always gets a fire: the state the one-shot is armed from
is the state every latch path has already written when the service reads it, and
the service reads it on every run. A fire that is not scheduled is one that would
have found nothing to do: the predicate is the same state `periodic` acts on, and
`periodic` returns early when it is clear.

### Why the divergence is the correct side

On host time the continuous form is a real cost rather than a bookkeeping one,
and the reason is structural rather than statistical: while that timer is
registered, an idle 8042 puts a deadline on the wheel at least every 150 µs for
the life of the machine regardless of what else is armed, so the device thread
can never sleep past 150 µs whatever the guest is doing. The machine's floor on
wake rate is then set by a controller with nothing to say rather than by any
deadline a guest asked for. Under the interpreter the same deadline is an
instruction count the CPU walks past anyway, which is why upstream can afford to
write the timer this way; on a host clock it is a thread that has to be woken.

**The cost of one such wake is not measured here.** No figure in this tree
covers it — the ≈ 4 µs in
`docs/maintainers/whp/whp-research-2026-09-03/05-guest-timekeeping.md` is the cost of a halt exit
to the VMM and does not transfer to a device-thread wake — so this entry rests on
the structural claim above and on nothing numeric. A measured wake cost, or a
wake count observed over a boot, would settle it permanently; until one exists,
read the justification as being about which party sets the floor, not about how
expensive the floor is.

### Price of closing it

Those wakes. Restoring the continuous timer on host time costs a device-thread
wake every 150 µs for the life of the machine and buys nothing a guest can see.

**Status:** open and deliberate; fast mode only. **Implemented.** The reset
arming is conditional in `Emulator::rearm_device_timers_after_hardware_reset`
(`emulator/timers.rs`), the one-shot is armed from
`Emulator::service_device_time` through `arm_the_serial_delay_if_owed`, and the
question it asks is `BxKeyboardC::needs_serial_tick` (`iodev/keyboard.rs`).
That this one site also carries host input — the `kbd_enq` and `mouse_enq` paths
above, which no guest port write passes through — is pinned by
`a_keystroke_the_host_queues_arms_the_8042_although_the_guest_touched_no_port`
(`rusty_box_whp_engine/src/fast_machine.rs`), whose guest is `jmp $`: it touches
nothing, so no port write could have armed anything.

## H7 — The time-stamp counter's rate changes across an engine transfer

**Bochs:** `cpu/proc_ctrl.cc BX_CPU_C::get_TSC` returns
`bx_pc_system.time_ticks() + tsc_adjust` — the machine's own tick count, which is
one per retired instruction. There is a single rate and it never changes.

**rusty_box:** in fast mode the counter is the host's (H2).

No engine transfer exists. Neither `FastMachine::into_precise` nor
`FastMachine::from_precise` is built, so a running guest cannot move between the
engines, and this entry registers the rate change that such a transfer
produces. The seam carries the counter in neither direction today:

- The whole-state read (`rusty_box_whp_engine/src/state.rs`) stores
  `WHvX64RegisterTsc` in the architectural state's `msrs.tsc`, but
  `BxCpuC::import_arch_state` (`cpu/arch_state.rs`) does not consume that
  field, so the shadow's counter is not continued from the hardware's.
- The whole-state write never reaches the register. `Reg::Tsc` sits last in
  `MSR_REGS`, at `TSC_SLOT`, and the write skips that one index rather than
  truncating a list; `the_time_stamp_counter_is_never_written_to_the_processor`
  (`state.rs`) asserts it on the recorder rather than on a read-back.

A transfer has to carry the value both ways. Into precise mode, the
interpreter's counter continues from where the hardware's stood and then
advances at one tick per retired instruction. Back into fast mode, the
interpreter's value is written into the partition, so the hardware's counter
resumes from where the interpreter left it and returns to the host's rate.

### What the guest observes

A change of rate at the instant of a transfer, with no step and no reversal: the
counter is continuous and monotonic across the boundary, and the counts per
second before it differ from the counts per second after. Time per instruction
changes with it, for the same reason.

A guest that has calibrated the TSC against a platform timer holds a frequency
that was true of the engine it calibrated on. It learns the new rate at its next
calibration; in between, Linux's clocksource watchdog is the thing that notices,
and what it does about a TSC that no longer agrees with the HPET or the PM timer
is demote it.

### Why the divergence is the correct side

The rate is not a property of the counter but of which engine holds the guest,
and no counter can be both the host's cycle count and this machine's instruction
count at once. Fast mode takes the host's for the reasons H2 records, and the
discontinuity follows from that choice — from where fast mode's TSC comes from,
not from having a precise mode at all. The part that is not up for negotiation is
the value: continuity is taken, because a counter that stepped backwards across a
transfer would break every guest that treats the TSC as monotonic.

### Price of closing it

Buyable, and H2 has already priced it. The rate a guest can compare is the TSC
against its own timers, never against host seconds. That ratio is `cpu_hz : ips`
in fast mode — H2 keeps the TSC on host cycles while H5 puts device time on host
time × `ips` — and `1 : 1` in precise mode, where both are the instruction count.
The difference between those two ratios IS the observable this entry registers,
and H2's named cross-engine TSC bridge removes it: drive this port's counter from
elapsed host time at the machine's own rate and fast mode's ratio is `1 : 1` as
well, leaving a guest no rate change to see across a transfer — only the uniform
dilation of the whole machine that H5 already accepts for every other clock.

So the price is H2's, quoted there: an `X64RdtscExit` on the hottest instruction
a calibrating guest executes, the two TSC bits in the MSR exit bitmap
(`rusty_box_whp::MsrExits`), and a measurement before it is worth having. What
stays unbuyable is a fast-mode TSC that is both the host's cycle count and the
machine's instruction count; the bridge closes the discontinuity by giving the
first of those up.

**Status:** open and deliberate; both engines, since the divergence is the
boundary between them. The engine transfer (`FastMachine::into_precise` /
`from_precise`) is not built, and neither is the TSC hand-off in either
direction, so nothing asserts the continuity of the value today. The transfer
has to hold it against a live-transfer criterion: Alpine at `login:`,
fast → precise → fast, with `date` still advancing at wall rate and no
clocksource demotion in `dmesg`.

## H8 — A level-triggered IOAPIC entry is re-serviced on the guest's EOI

**Bochs:** `iodev/ioapic.cc bx_ioapic_c::receive_eoi` is a single `BX_DEBUG` and
does nothing else. The remote-IRR accessors in `iodev/ioapic.h`
(`set_remote_irr`, `clear_remote_irr`) have no callers, so the bit is never set
and never consulted. `bx_ioapic_c::service_ioapic` keeps a level entry's `irr`
bit through delivery — it clears the bit only when `entry->trigger_mode()` is 0 —
and `bx_ioapic_c::set_irq_level` clears it only when the line itself drops. A
level line still asserted after the handler's EOI is therefore re-serviced, but
not until some unrelated event runs the next `service_ioapic` scan.

**rusty_box in precise mode:** identical. `iodev/ioapic.rs receive_eoi` logs and
returns; `set_remote_irr` has no caller here either; `service` clears `irr` for a
pin only when its trigger mode is edge, and `set_pin_level` clears it for a level
pin only on deassert.

**rusty_box in fast mode:** the platform owns the LAPIC and reports the EOI of a
level-triggered vector as an `X64ApicEoi` exit carrying
`ApicEoi.InterruptVector`. `IrqFabric::resample_on_eoi(vector)` (`iodev/irq.rs`)
answers it by re-servicing every level entry whose vector matches and whose line
is still asserted, re-issuing the request at once.

**Provenance (R7):** QEMU `hw/intc/ioapic.c ioapic_eoi_broadcast`, which QEMU's
WHP accelerator calls from exactly this exit. Bochs has no counterpart symbol to
depart from, because nothing in Bochs is told that an EOI happened.

### What the guest observes

In fast mode: a level interrupt whose line is still asserted when the handler
writes EOI is re-delivered immediately, instead of waiting for a scan that some
other device's activity happens to trigger. That is what the hardware does — a
level entry re-asserts for as long as the line is held, which is how a shared PCI
line drives its handler around the loop until every device on it is quiet. Under
the Bochs rule the second delivery arrives late and at an unrelated moment, and a
driver that quiesces its own device inside the handler and expects the next
assertion promptly waits.

Nothing changes for an edge entry, which produces no EOI exit at all — and edge
is what the ISA lines are under normal programming. Nothing changes for a line
the handler did quiesce: the resample finds it low and issues nothing.

### Why the divergence is the correct side

The engine is the only place in this port that is told an EOI occurred, and it is
told for exactly the level vectors that need it. Declining to act on that means
the faster engine deliberately holding an interrupt the hardware would have
delivered — a divergence in the direction of being wrong, whose symptom is a hung
device rather than a message. Every hypervisor-backed VMM that owns an IOAPIC
behind a platform LAPIC resolves it the same way, which is why QEMU's function
exists to be borrowed.

### Price of closing it

Paid in the other direction: the exit arrives whether or not the resample runs,
so ignoring it restores the Bochs timing at no saving. The scan the resample runs
is the same `service` the fabric already runs on every other request.

**The cost of keeping it is a guard this port does not borrow.** QEMU's
`ioapic_eoi_broadcast` is not a bare re-service: it defers roughly 10 ms
(`timer_mod_anticipate`) once about ten thousand successive interrupts have
arrived on the same vector (`SUCCESSIVE_IRQ_MAX_COUNT`), recorded in
`docs/maintainers/whp/whp-research-2026-09-03/02-qemu-whpx.md`. This port borrows the function
without that back-off, and that omission is deliberate rather than overlooked, so
its consequence belongs here: a level line that the handler cannot quiesce
becomes an EOI → re-deliver loop with nothing damping it, where the Bochs rule
would have spaced the re-deliveries out by whatever unrelated event ran the next
scan. Whoever finds such a loop should add the back-off as part of the borrowed
behaviour under R7, not treat the resample itself as the defect.

**Status:** open and deliberate; fast mode only. Introduced by commit
`a614588`: `IrqFabric::resample_on_eoi` (`rusty_box/src/iodev/irq.rs`), called
from the vCPU thread's `ExitReason::ApicEoi` arm
(`rusty_box_whp_engine/src/vcpu_thread.rs`).
`an_eoi_re_services_a_level_entry_whose_line_is_still_asserted`
(`iodev/irq.rs`) pins the resample without a hypervisor. No test yet drives a
level-triggered EOI exit on hardware.

## H9 — The legacy 8259 line is placed as a pending event, not taken by an INTA at the processor

Fast mode only (`DeviceClock::HostTime`). The interpreter is unaffected and keeps
Bochs's behaviour exactly.

### What the guest observes

Bochs raises a flag and reads the vector only once the processor is ready to take
it: `pc_system.cc raise_INTR` carries no vector, and `cpu/event.cc` calls
`DEV_pic_iac()` at the moment of delivery. This engine acknowledges earlier. The
vCPU thread's `stage_the_legacy_interrupt` first asks whether the local APIC's
LVT0 admits the line at all (`lint0_admits_ext_int`, divergence D6), then tests
the guest's readiness from its last exit header — `IF` set, no interrupt shadow,
no delivery already in flight — and, if the guest can take one, performs the
acknowledge and places the resolved vector as a `WHvX64PendingEventExtInt`
before re-entering the partition.

So the vector leaves the 8259 a few instructions earlier than Bochs would take
it. A guest that masks that IRQ in the window between the acknowledge and the
delivery still receives it.

### Why the divergence is the correct side

There is no INTA cycle to join: the processor is inside the hypervisor, and the
platform offers no verb for the wire. `WHV_INTERRUPT_TYPE` has no ExtINT(7) and
no LocalInt0(8), so LINT0 cannot be asserted at all.

The obvious alternative is measured impossible rather than merely worse.
`WHvRequestInterrupt` refuses vector `0x08` with `0xC0350005`
(`ERROR_HV_INVALID_PARAMETER`), because a local APIC takes no vector below 16 —
this port's own `BX_LAPIC_FIRST_VECTOR`, and Bochs `cpu/apic.cc trigger_irq`,
reject the same. Remapped above the floor it is accepted and the vector vanishes,
because the partition's APIC is software-disabled at reset and a legacy guest
never enables it.

QEMU places the identical event for the identical reason
(`target/i386/whpx/whpx-all.c whpx_vcpu_pre_run`), so this is the platform's
intended path rather than this port's invention.

### Price of closing it

Not closable while the guest runs on the hypervisor: closing it means reading the
vector at delivery, and the delivery happens inside hardware this process does
not observe instruction by instruction. Single-stepping to recover the INTA
moment is measured 416× slower and would defeat the reason for using the
hypervisor at all.

The same acknowledge-early behaviour is already this port's answer for an I/O
APIC entry in ExtINT mode, which is the other way a PC wires this controller, so
closing it here alone would make the two paths disagree.

**Status:** open and deliberate; fast mode only. The placement is
`stage_the_legacy_interrupt` (`rusty_box_whp_engine/src/vcpu_thread.rs`). A
cancel fetches a processor out of its run only when `VcpuControl::in_run` says
it is inside one (commit `a5a5336`): the platform latches a cancel sent to a
processor outside a run and spends it on the next entry, which then retires
nothing. Two hardware tests in `rusty_box_whp_engine/src/lib.rs` prove the
delivery: `a_legacy_8259_vector_reaches_a_hardware_guest_as_a_placed_ext_int`
for a guest spinning with IF set, and `a_halted_guest_still_takes_its_legacy_tick`
(commit `8d334de`) for one parked in `HLT`. Both return without asserting on a
host where the hypervisor platform is unavailable.

---

## Host MMIO ownership across guest reconfiguration

**Bochs:** `iodev/display/vga.cc` `bx_vga_c::pci_write_handler`,
`cpu/msr.cc` `BX_MSR_APICBASE` and `cpu/apic.cc` `set_base`.
Those paths have no concept of an aperture owned by a downstream Rust model.

The software PC keeps a mounted host aperture until its owner detaches it.
If a VGA PCI memory BAR assignment intersects that aperture, the old decoder
stays active and PCI configuration reads the installed BAR again. Sizing
probes and disabling a BAR keep their existing behavior. A guest `WRMSR`
that would enable xAPIC on a mounted aperture raises `#GP(0)` with the old
MSR and decoder intact. Bus placement also keeps the LAPIC reset page and
the PIIX3 I/O APIC selector's entire reachable range available to the board.

These rules preserve device state and interrupt wiring across reconfiguration.
They only affect guest behavior when a host mapping would be displaced. Real
instruction tests exercise PCI configuration I/O, BAR sizing and readback,
and an x86 exception handler returning from a conflicting `WRMSR`.
[Guest regressions](../../rusty_box/tests/hardware_topology.rs)
