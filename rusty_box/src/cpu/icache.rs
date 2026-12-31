#![allow(dead_code)]

use crate::config::BxPhyAddress;
use crate::cpu::cpu::BX_ASYNC_EVENT_STOP_TRACE;
use crate::cpu::decoder::{DecodeError, Instruction, Opcode, decode32, decode64};
use crate::cpu::exec_ctx::ExecCtx;
use crate::cpu::tlb::{page_offset, ppf_of};
use crate::cpu::{BxCpuC, Result};

/// Number of entries in the machine-wide SMC page-write-stamp table.
/// Bochs icache.h `bxPageWriteStampTable` allocates PHY_MEM_PAGES_IN_4G_SPACE
/// = 1M entries (4GB / 4KB); physical addresses beyond the table's coverage
/// alias into it ("can share writeStamps between multiple pages if >32 bit
/// phy address"). The no-alloc build uses a smaller power-of-two table:
/// heavier aliasing only makes SMC flushing MORE conservative (extra
/// false-positive flushes), never less correct.
#[cfg(feature = "alloc")]
pub(crate) const SMC_STAMP_ENTRIES: usize = 1024 * 1024;
#[cfg(not(feature = "alloc"))]
pub(crate) const SMC_STAMP_ENTRIES: usize = 8192;

/// Bochs icache.h `bxPageWriteStampTable::hash` — stamp-table index of a
/// physical address (page number, aliased into the table).
#[inline]
pub(crate) fn smc_page_index(p_addr: BxPhyAddress) -> usize {
    (((p_addr.get() as u32) >> 12) as usize) & (SMC_STAMP_ENTRIES - 1)
}

/// Bochs icache.h `markICache`/`decWriteStamp` mask computation: one bit per
/// 128-byte line of the 4KB page touched by `[p_addr, p_addr + len)`.
///
/// Callers split cross-page writes before reaching this helper.
#[inline]
pub(crate) fn smc_cache_line_mask(p_addr: BxPhyAddress, len: u32) -> u32 {
    if len == 0 {
        return 0;
    }

    let page_off = (p_addr.get() as u32) & 0x0FFF;
    let first_line = page_off >> 7;
    let last_byte = page_off.saturating_add(len - 1).min(0x0FFF);
    let last_line = last_byte >> 7;
    let line_count = last_line - first_line + 1;
    let range = if line_count == 32 {
        u32::MAX
    } else {
        (1u32 << line_count) - 1
    };
    range << first_line
}

/// One queued cross-CPU SMC invalidation — a write hit 128-byte lines with
/// cached traces, and every CPU's icache must flush them (Bochs icache.cc
/// `handleSMC` loops over BX_SMP_PROCESSORS synchronously; the queue defers
/// the sibling flushes to the round-robin slice boundary, which no other CPU
/// can execute before).
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct PendingSmc {
    pub(crate) p_addr: BxPhyAddress,
    pub(crate) mask: u32,
}

/// Capacity of the pending cross-CPU SMC queue. Overflow falls back to a
/// full icache flush on every CPU that has not caught up — conservative but
/// correct.
pub(crate) const SMC_PENDING_CAP: usize = 64;

const BX_ICACHE_INVALID_PHY_ADDRESS: BxPhyAddress = BxPhyAddress::new(u64::MAX);
// Bochs icache.h: BxICacheEntries = (64 * 1024). Must be a power of 2.
const BX_ICACHE_ENTRIES: usize = 64 * 1024;
// Bochs icache.h: BX_ICACHE_PAGE_SPLIT_ENTRIES = 8. Must be a power of 2.
const BX_ICACHE_PAGE_SPLIT_ENTRIES: usize = 8;
pub(super) const BX_ICACHE_MEM_POOL: usize = 576 * 1024;
const BX_MAX_TRACE_LENGTH: usize = 32;

#[derive(Debug, Clone)]
pub struct BxICacheEntry {
    /// Physical address of the trace's first instruction. Bochs `bxICacheEntry_c::pAddr`
    /// (icache.h): a raw physical address whose invalid state is the all-ones sentinel
    /// `BX_ICACHE_INVALID_PHY_ADDRESS`, NOT a separate tag. An entry is valid iff
    /// `p_addr == pAddr` for the looked-up address (Bochs `find_entry`).
    pub(super) p_addr: BxPhyAddress,
    pub(super) trace_mask: u32,
    pub(super) tlen: u32, // Bochs bxICacheEntry_c::tlen (Bit32u) — trace length in instructions
    /// Index of the trace's first instruction in `mpool`. This is Rust's stand-in for
    /// Bochs `bxInstruction_c *i` (a pointer): the trace runs `mpool[mpool_start_idx..][..tlen]`.
    /// Bochs stores the pointer; we store the index. (A redundant full `Instruction`
    /// copy used to be kept here for an ilen validity check — removed; validity now
    /// comes from the `p_addr` sentinel, exactly like Bochs `find_entry`.)
    pub(super) mpool_start_idx: usize,
}

// This entry is loaded on every icache lookup (a top hot-path cost), so its size
// drives the lookup cache-miss rate. It mirrors Bochs `bxICacheEntry_c`:
// pAddr + traceMask + tlen + the `i` pointer, which our `mpool_start_idx` stands in.
const _: () = assert!(core::mem::size_of::<BxICacheEntry>() == 24);

impl BxICacheEntry {
    /// An entry holding no trace. `p_addr` carries the invalid sentinel, which
    /// is what `find_entry` tests — exactly the state `BxICache::new` used to
    /// build per element at run time.
    pub(super) const INVALID: Self = Self {
        p_addr: BX_ICACHE_INVALID_PHY_ADDRESS,
        trace_mask: 0,
        tlen: 0,
        mpool_start_idx: 0,
    };
}

pub struct BxICache {
    pub(crate) entry: [BxICacheEntry; BX_ICACHE_ENTRIES],
    /// Large array (~15 MB) — struct should be heap-allocated (e.g. via Box).
    pub(crate) mpool: [Instruction; BX_ICACHE_MEM_POOL],
    /// The opcode the decoder produced for each `mpool` slot, kept apart from
    /// the one `assign_handler` leaves in the slot for dispatch. Bochs swaps
    /// only an instruction's handler (`execute1`), so `getIaOpcode()` — and
    /// every instrumentation callback — still names the instruction the guest
    /// wrote when it is about to raise #UD or #NM instead of running. Written
    /// once per decoded instruction at trace fill; the dispatch loop never
    /// reads it.
    pub(crate) decoded_opcodes: [Opcode; BX_ICACHE_MEM_POOL],
    pub(crate) mpindex: usize,
    next_page_split_index: usize,
    page_split_index: [PageSplitEntry; BX_ICACHE_PAGE_SPLIT_ENTRIES],
    /// Trace links, indexed by the mpool slot of the linking branch
    /// instruction — the Rust stand-in for Bochs `bxInstruction_c`'s
    /// `handlers.next`/`modRMForm.Id2` pair (instr.h setNextTrace): after a
    /// taken direct near branch, cpu_loop continues straight into the cached
    /// target trace without re-hashing the icache (Bochs cpu.cc linkTrace).
    /// Never serialized — a link is a pure cache over `entry`.
    pub(crate) trace_links: [TraceLink; BX_ICACHE_MEM_POOL],
    /// Bochs icache.h `traceLinkTimeStamp`: a link is valid only while its
    /// stored stamp equals this value; every `break_links`/`flush_all` bumps
    /// it, invalidating all outstanding links in O(1).
    pub(crate) trace_link_time_stamp: u32,
}

/// One stored trace link (16 bytes; see `BxICache::trace_links`).
///
/// `packed` holds the target trace's mpool start index in bits 0..20
/// (`BX_ICACHE_MEM_POOL` = 576K < 2^20) and its tlen in bits 20..27
/// (tlen ≤ `BX_MAX_TRACE_LENGTH` = 32). `expected_rip` is a
/// host-side-stronger guard than Bochs carries: Bochs trusts the stored
/// target unconditionally, which tolerates a virtual-aliasing edge (two
/// mappings of one physical code page); the RIP check can only *refuse* a
/// link — never change guest-visible behavior — so it is a safe tightening.
#[derive(Clone, Copy, Default)]
pub(crate) struct TraceLink {
    timestamp: u32,
    packed: u32,
    expected_rip: u64,
}

impl TraceLink {
    /// An unlinked slot, identical to `TraceLink::default()`. A zero timestamp
    /// can never match `trace_link_time_stamp`, which starts at 1.
    pub(crate) const EMPTY: Self = Self {
        timestamp: 0,
        packed: 0,
        expected_rip: 0,
    };

    #[inline]
    pub(crate) fn store(timestamp: u32, start: usize, tlen: usize, expected_rip: u64) -> Self {
        debug_assert!(start < (1 << 20) && tlen < (1 << 7));
        Self {
            timestamp,
            packed: (start as u32) | ((tlen as u32) << 20),
            expected_rip,
        }
    }

    /// The linked target as `(mpool_start, tlen)` when the link is still
    /// current for this timestamp and branch target.
    #[inline]
    pub(crate) fn target(self, timestamp: u32, rip: u64) -> Option<(usize, usize)> {
        if self.timestamp == timestamp && self.expected_rip == rip {
            Some((
                (self.packed & 0xF_FFFF) as usize,
                (self.packed >> 20) as usize,
            ))
        } else {
            None
        }
    }
}

#[derive(Clone, Debug)]
struct PageSplitEntry {
    /// Physical address of the second page of the trace.
    ppf: BxPhyAddress,
    /// Rust equivalent of Bochs's `bxICacheEntry_c *e`: an index into the
    /// primary direct-mapped entry array, never a detached entry copy.
    entry_idx: usize,
}

impl PageSplitEntry {
    /// An unused split slot. `ppf` carries the invalid sentinel, which is what
    /// the split lookup tests.
    const EMPTY: Self = Self {
        ppf: BX_ICACHE_INVALID_PHY_ADDRESS,
        entry_idx: 0,
    };
}

impl Default for PageSplitEntry {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Default for BxICache {
    fn default() -> Self {
        Self::new()
    }
}

impl BxICache {
    /// A flushed icache, constructible in a const context.
    ///
    /// `const` so the whole cache can live in `.bss` under no_alloc instead of
    /// being written field-by-field into a raw allocation. That rules out
    /// `core::array::from_fn`, which is not const — every array is built from a
    /// const element instead.
    pub const fn new() -> Self {
        Self {
            entry: [BxICacheEntry::INVALID; BX_ICACHE_ENTRIES],
            mpool: [Instruction::EMPTY; BX_ICACHE_MEM_POOL],
            decoded_opcodes: [Opcode::IaError; BX_ICACHE_MEM_POOL],
            mpindex: 0,
            next_page_split_index: 0,
            page_split_index: [PageSplitEntry::EMPTY; BX_ICACHE_PAGE_SPLIT_ENTRIES],
            trace_links: [TraceLink::EMPTY; BX_ICACHE_MEM_POOL],
            // Start at 1 so zero-initialized link slots can never match.
            trace_link_time_stamp: 1,
        }
    }

    /// Invalidate every outstanding trace link in O(1) — Bochs icache.h
    /// `breakLinks` does `traceLinkTimeStamp++`. On the (never in practice)
    /// u32 wrap the whole array is cleared so pre-wrap stamps cannot alias.
    fn bump_link_timestamp(&mut self) {
        self.trace_link_time_stamp = self.trace_link_time_stamp.wrapping_add(1);
        if self.trace_link_time_stamp == 0 {
            for link in self.trace_links.iter_mut() {
                *link = TraceLink::default();
            }
            self.trace_link_time_stamp = 1;
        }
    }

    pub fn alloc_trace(&mut self, entry_idx: usize) {
        let entry = &mut self.entry[entry_idx];
        if entry.p_addr != BX_ICACHE_INVALID_PHY_ADDRESS {
            flush_smc(entry);
        }
        // Bochs icache.h `alloc_trace` resets `e->tlen = 0` here. serve_icache_miss
        // publishes the entry's p_addr before the decode loop fills it, so an
        // early exit (a fatal decode error) would otherwise leave the entry
        // lookup-valid while still carrying the PREVIOUS trace's length.
        entry.tlen = 0;
    }

    pub fn commit_trace(&mut self, _tlen: usize) {
        // Update mpindex to point past the last instruction in the trace
        // In C++, this is handled by the pointer arithmetic on entry->i
        // Here, we track it explicitly with mpindex
    }

    pub fn commit_page_split_trace(&mut self, p_addr: BxPhyAddress, entry_idx: usize) {
        debug_assert!(entry_idx < BX_ICACHE_ENTRIES);

        // Bochs commitPageSplitTrace invalidates the entry referenced by the
        // evicted split-link before registering the new live link.
        let split_idx = self.next_page_split_index;
        if self.page_split_index[split_idx].ppf != BX_ICACHE_INVALID_PHY_ADDRESS {
            let old_entry_idx = self.page_split_index[split_idx].entry_idx;
            flush_smc(&mut self.entry[old_entry_idx]);
        }
        self.page_split_index[split_idx].ppf = p_addr;
        self.page_split_index[split_idx].entry_idx = entry_idx;
        self.next_page_split_index = (split_idx + 1) % BX_ICACHE_PAGE_SPLIT_ENTRIES;
    }

    pub fn get_entry(&self, p_addr: BxPhyAddress, fetch_mode_mask: u64) -> BxICacheEntry {
        let index = Self::hash(p_addr, fetch_mode_mask);
        self.entry[index as usize].clone()
    }

    #[inline]
    pub fn get_entry_mut(
        &mut self,
        p_addr: BxPhyAddress,
        fetch_mode_mask: u64,
    ) -> &mut BxICacheEntry {
        let index = Self::hash(p_addr, fetch_mode_mask);
        &mut self.entry[index as usize]
    }

    pub(super) fn hash(p_addr: BxPhyAddress, fetch_mode_mask: u64) -> u32 {
        // Bochs icache.h — (pAddr & (BxICacheEntries-1)) ^ fetchModeMask
        let hash = (p_addr.get() as u32) ^ (fetch_mode_mask as u32);
        hash & ((BX_ICACHE_ENTRIES - 1) as u32)
    }

    pub(super) fn find_entry(
        &self,
        p_addr: BxPhyAddress,
        fetch_mode_mask: u64,
    ) -> Option<BxICacheEntry> {
        let e = self.get_entry(p_addr, fetch_mode_mask);
        if e.p_addr != p_addr {
            return None;
        }
        Some(e)
    }

    /// The instruction in `mpool[index]` as the guest wrote it: the slot's
    /// operands with the opcode the decoder produced, where dispatch may see a
    /// state sentinel or `IaError` in its place. What instrumentation is
    /// shown — Bochs `BX_INSTR_*` callbacks get a `bxInstruction_c` whose
    /// `getIaOpcode()` `assignHandler` never changed.
    pub(crate) fn decoded_instruction(&self, index: usize) -> Instruction {
        let mut instr = self.mpool[index];
        instr.set_ia_opcode(self.decoded_opcodes[index]);
        instr
    }

    pub fn flush_page(&mut self, ppf: BxPhyAddress) {
        let index = Self::hash(ppf, 0) as usize;
        let entry = &mut self.entry[index];

        if entry.p_addr != BX_ICACHE_INVALID_PHY_ADDRESS && ppf_of(entry.p_addr) == ppf {
            flush_smc(entry);
        }

        // Flush page split entries through their live primary-cache links.
        for i in 0..BX_ICACHE_PAGE_SPLIT_ENTRIES {
            if self.page_split_index[i].ppf != BX_ICACHE_INVALID_PHY_ADDRESS
                && ppf_of(self.page_split_index[i].ppf) == ppf
            {
                let entry_idx = self.page_split_index[i].entry_idx;
                self.page_split_index[i].ppf = BX_ICACHE_INVALID_PHY_ADDRESS;
                flush_smc(&mut self.entry[entry_idx]);
            }
        }
    }

    /// Bochs icache.h — breakLinks()
    /// Called on every TLB flush (CR3 write, INVLPG, CR0/CR4 write).
    /// Invalidates page-split icache entries so page-boundary instructions
    /// don't serve stale bytes from old physical pages after remapping, and
    /// bumps the link timestamp so every outstanding trace link dies
    /// (Bochs icache.h breakLinks: `traceLinkTimeStamp++`).
    pub fn break_links(&mut self) {
        // Bochs: invalidatePageSplitICacheEntries()
        for i in 0..BX_ICACHE_PAGE_SPLIT_ENTRIES {
            if self.page_split_index[i].ppf != BX_ICACHE_INVALID_PHY_ADDRESS {
                let entry_idx = self.page_split_index[i].entry_idx;
                self.page_split_index[i].ppf = BX_ICACHE_INVALID_PHY_ADDRESS;
                flush_smc(&mut self.entry[entry_idx]);
            }
        }
        self.next_page_split_index = 0;
        self.bump_link_timestamp();
    }

    pub fn flush_all(&mut self) {
        for entry in &mut self.entry {
            flush_smc(entry);
        }
        for entry in &mut self.page_split_index {
            if entry.ppf != BX_ICACHE_INVALID_PHY_ADDRESS {
                entry.ppf = BX_ICACHE_INVALID_PHY_ADDRESS;
            }
        }

        // Reset mpool write pointer so new traces can be allocated from the start.
        // mpool slots recycle after this, so all outstanding links (keyed by
        // mpool slot) must die with the traces they belonged to.
        self.bump_link_timestamp();
        self.mpindex = 0;
        // NOTE: the machine-wide SMC write-stamp table (Bochs
        // pageWriteStampTable, owned by BxMemoryStubC) is deliberately NOT
        // cleared here — other CPUs' traces are still marked in it, and
        // over-marked stamps only cause conservative extra flushes.
    }

    pub fn invalidate_page(&mut self, ppf: BxPhyAddress) {
        let index = Self::hash(ppf, 0) as usize;
        let entry = &mut self.entry[index];

        if entry.p_addr != BX_ICACHE_INVALID_PHY_ADDRESS && ppf_of(entry.p_addr) == ppf {
            entry.p_addr = BX_ICACHE_INVALID_PHY_ADDRESS;
        }

        // Invalidate page split entries through their live primary-cache links.
        for i in 0..BX_ICACHE_PAGE_SPLIT_ENTRIES {
            if self.page_split_index[i].ppf != BX_ICACHE_INVALID_PHY_ADDRESS
                && ppf_of(self.page_split_index[i].ppf) == ppf
            {
                let entry_idx = self.page_split_index[i].entry_idx;
                self.page_split_index[i].ppf = BX_ICACHE_INVALID_PHY_ADDRESS;
                flush_smc(&mut self.entry[entry_idx]);
            }
        }
    }

    pub fn invalidate_all(&mut self) {
        for entry in &mut self.entry {
            entry.p_addr = BX_ICACHE_INVALID_PHY_ADDRESS;
        }
        for entry in &mut self.page_split_index {
            if entry.ppf != BX_ICACHE_INVALID_PHY_ADDRESS {
                entry.ppf = BX_ICACHE_INVALID_PHY_ADDRESS;
            }
        }
    }

    /// Bochs icache.h `bxICache_c::handleSMC` — the per-CPU flush body of the
    /// all-processors loop in icache.cc `handleSMC`.
    ///
    /// Every trace STARTING in the written page hashes into the contiguous
    /// 4096-entry window at `hash(LPF(pAddr), 0)`: the entry hash is
    /// `(pAddr ^ fetchModeMask) & (entries - 1)` and FetchModeMask only uses
    /// bits 0-7, so the XOR never moves an entry out of its page-aligned
    /// 0x1000 window. Bochs scans 128 entries per 128-byte line and stops
    /// after the highest written line (`line_mask > mask`) — NOT the whole
    /// entry table; this bound is what keeps SMC-heavy phases (boot-time
    /// code patching, code near data) fast.
    ///
    /// Page identity is compared by the SHARED stamp-table index (Bochs:
    /// "pageWriteStampTable wrap — multiple physical addresses could be
    /// mapped into a single entry and all of them have to be invalidated
    /// here now").
    pub(crate) fn handle_smc_scan(&mut self, p_addr: BxPhyAddress, mask: u32) {
        let target_page_index = smc_page_index(p_addr);

        // Bochs handleSMC: breakLinks() first — invalidates all page-split
        // traces (a page-split trace may spill into the written page). This
        // also covers Bochs's separate `mask & 0x1` page-split pass, which
        // re-checks entries breakLinks already invalidated.
        self.break_links();

        // Bochs: bxICacheEntry_c *e = get_entry(LPFOf(pAddr), 0);
        // LPF has its low 12 bits clear, so `start` is a multiple of 0x1000
        // and `start + 4096 <= BX_ICACHE_ENTRIES` — the window never wraps.
        let start = Self::hash(ppf_of(p_addr), 0) as usize;
        let mut idx = start;
        // "go over 32 'cache lines' of 128 byte each"
        for n in 0..32u32 {
            let line_mask = 1u32 << n;
            if line_mask > mask {
                break;
            }
            for _ in 0..128 {
                let entry = &mut self.entry[idx];
                if entry.p_addr != BX_ICACHE_INVALID_PHY_ADDRESS
                    && smc_page_index(entry.p_addr) == target_page_index
                    && (entry.trace_mask & mask) != 0
                {
                    flush_smc(entry);
                }
                idx += 1;
            }
        }
    }
}

fn flush_smc(e: &mut BxICacheEntry) {
    // Bochs icache.cc flushSMC invalidates the entry (pAddr = INVALID) and, under
    // BX_SUPPORT_HANDLERS_CHAINING_SPEEDUPS, also writes an end-of-trace marker into
    // the trace's first mpool slot via genDummyICacheEntry(e->i). We invalidate via
    // the sentinel but deliberately do NOT mirror the mpool write — for a hard Rust
    // aliasing-safety reason (safety trumps Bochs literalness), not because trace
    // linking happens to be unimplemented:
    //
    //   flush_smc runs DURING instruction execution — a self-modifying store goes
    //   access.rs write → smc_write_check → handle_smc_scan → flush_smc. Meanwhile
    //   cpu_loop_n_impl holds a raw `*const Instruction` into mpool across
    //   execute_instruction under the SAFETY invariant "mpool is not written during
    //   execution". Taking `&mut mpool` here to write the marker would invalidate that
    //   raw pointer (Stacked Borrows) → UB, observably so in instrumented builds which
    //   deref it in fire_after_execution. (This is exactly why the pre-shrink code
    //   wrote the dummy into a dead `entry.i` COPY, never into mpool.)
    //
    // The mpool marker is also unnecessary for correctness here: the pAddr sentinel
    // fully invalidates the entry, and every trace is re-entered only through
    // get_icache_entry, which rejects the sentinel and re-decodes. The marker only
    // guards linked traces that jump into an invalidated trace's mpool region without
    // a lookup — a path this design never creates.
    if e.p_addr != BX_ICACHE_INVALID_PHY_ADDRESS {
        e.p_addr = BX_ICACHE_INVALID_PHY_ADDRESS;
    }
}

/// Convert decoder-reported architectural errors into the instruction Bochs
/// places in the trace.  Buffer exhaustion and host conversion failures stay
/// errors so callers can fetch across a page boundary or surface the failure.
fn normalize_decode_result(
    instr: &mut Instruction,
    result: core::result::Result<(), DecodeError>,
) -> core::result::Result<(), DecodeError> {
    match result {
        Err(DecodeError::Decoder(_)) | Err(DecodeError::InvalidSegmentRegister { .. }) => {
            instr.set_ia_opcode(Opcode::IaError);
            instr.set_ilen(1);
            Ok(())
        }
        result => result,
    }
}

#[cfg(test)]
#[test]
fn illegal_segment_moves_become_invalid_instructions() {
    for bytes in [[0x8C, 0xF0], [0x8E, 0xF8], [0x8E, 0xC8]] {
        let mut instruction = Instruction::EMPTY;
        let result =
            rusty_box_decoder::decode32::fetch_decode32_inplace(&bytes, true, &mut instruction);
        assert!(matches!(
            result,
            Err(DecodeError::InvalidSegmentRegister { .. })
        ));
        normalize_decode_result(&mut instruction, result).unwrap();
        assert_eq!(instruction.get_ia_opcode(), Opcode::IaError);
    }
}

#[inline]
fn is_incomplete_decode_error(error: &DecodeError) -> bool {
    matches!(
        error,
        DecodeError::BufferUnderflow
            | DecodeError::PrefixBufferUnderflow
            | DecodeError::OpcodeBufferUnderflow
            | DecodeError::ModRmBufferUnderflow
            | DecodeError::SibBufferUnderflow
            | DecodeError::DisplacementBufferUnderflow
            | DecodeError::ImmediateBufferUnderflow
    )
}

/// Why there is no end-of-trace marker in a trace.
///
/// Bochs `genDummyICacheEntry` writes one — an `ilen` of zero and
/// `execute1 = BxEndTrace` — and `serveICacheMiss` appends it to the trace and
/// counts it in `tlen`. Both are inside `#if
/// BX_SUPPORT_HANDLERS_CHAINING_SPEEDUPS`, and that is `0` in the shipped
/// configuration (`config.h.in`).
///
/// The marker exists only for the chaining build, where handlers tail-call one
/// another instead of returning, so nothing tests `++i == last` and something
/// has to stop the chain. This port's loop is the other shape: it holds a
/// `trace_end` and tests it, exactly as Bochs does with chaining off. A marker
/// here was a dispatch, a branch and an mpool slot per trace, all to reach a
/// handler whose only job was to announce an end the loop already knew.
///
/// [`flush_smc`] declines to write one for a separate and harder reason.
/// Check if an opcode ends trace construction — the exact `BX_TRACE_END`
/// flag set from Bochs `ia_opcodes.def`.
///
/// Conditional jumps are deliberately NOT in this set: Bochs gives every Jcc
/// form flag `0`, so a trace continues across a not-taken conditional
/// ("trace can continue over non-taken branch", Bochs ctrl_xfer64.cc JZ_Jq).
/// A *taken* Jcc stops the trace at run time instead — `branch_near16/32/64`
/// raise `BX_ASYNC_EVENT_STOP_TRACE`.
///
/// URDMSR/UWRMSR carry `BX_TRACE_END` upstream but are not implemented by
/// the rusty_box decoder yet, so they have no variants to list here.
/// Opcodes whose taken-branch path links traces — the exact owners of
/// `BX_LINK_TRACE` in Bochs ctrl_xfer16/32/64.cc: direct near JMP/CALL,
/// every Jcc form, and JCXZ/JECXZ/JRCXZ. Indirect and far transfers, RET,
/// and LOOP* use `BX_NEXT_TRACE` upstream and never link.
pub(crate) fn is_linkable_opcode(opcode: Opcode) -> bool {
    matches!(
        opcode,
        // Direct near jumps and calls
        Opcode::JmpJw | Opcode::JmpJbw | Opcode::JmpJd | Opcode::JmpJbd |
        Opcode::JmpJq | Opcode::JmpJbq |
        Opcode::CallJw | Opcode::CallJd | Opcode::CallJq |
        // Conditional jumps — every form
        Opcode::JoJw | Opcode::JnoJw | Opcode::JbJw | Opcode::JnbJw |
        Opcode::JzJw | Opcode::JnzJw | Opcode::JbeJw | Opcode::JnbeJw |
        Opcode::JsJw | Opcode::JnsJw | Opcode::JpJw | Opcode::JnpJw |
        Opcode::JlJw | Opcode::JnlJw | Opcode::JleJw | Opcode::JnleJw |
        Opcode::JoJbw | Opcode::JnoJbw | Opcode::JbJbw | Opcode::JnbJbw |
        Opcode::JzJbw | Opcode::JnzJbw | Opcode::JbeJbw | Opcode::JnbeJbw |
        Opcode::JsJbw | Opcode::JnsJbw | Opcode::JpJbw | Opcode::JnpJbw |
        Opcode::JlJbw | Opcode::JnlJbw | Opcode::JleJbw | Opcode::JnleJbw |
        Opcode::JoJd | Opcode::JnoJd | Opcode::JbJd | Opcode::JnbJd |
        Opcode::JzJd | Opcode::JnzJd | Opcode::JbeJd | Opcode::JnbeJd |
        Opcode::JsJd | Opcode::JnsJd | Opcode::JpJd | Opcode::JnpJd |
        Opcode::JlJd | Opcode::JnlJd | Opcode::JleJd | Opcode::JnleJd |
        Opcode::JoJbd | Opcode::JnoJbd | Opcode::JbJbd | Opcode::JnbJbd |
        Opcode::JzJbd | Opcode::JnzJbd | Opcode::JbeJbd | Opcode::JnbeJbd |
        Opcode::JsJbd | Opcode::JnsJbd | Opcode::JpJbd | Opcode::JnpJbd |
        Opcode::JlJbd | Opcode::JnlJbd | Opcode::JleJbd | Opcode::JnleJbd |
        Opcode::JoJq | Opcode::JnoJq | Opcode::JbJq | Opcode::JnbJq |
        Opcode::JzJq | Opcode::JnzJq | Opcode::JbeJq | Opcode::JnbeJq |
        Opcode::JsJq | Opcode::JnsJq | Opcode::JpJq | Opcode::JnpJq |
        Opcode::JlJq | Opcode::JnlJq | Opcode::JleJq | Opcode::JnleJq |
        Opcode::JoJbq | Opcode::JnoJbq | Opcode::JbJbq | Opcode::JnbJbq |
        Opcode::JzJbq | Opcode::JnzJbq | Opcode::JbeJbq | Opcode::JnbeJbq |
        Opcode::JsJbq | Opcode::JnsJbq | Opcode::JpJbq | Opcode::JnpJbq |
        Opcode::JlJbq | Opcode::JnlJbq | Opcode::JleJbq | Opcode::JnleJbq |
        // Counter-zero jumps
        Opcode::JcxzJbw | Opcode::JecxzJbd | Opcode::JrcxzJbq
    )
}

fn is_trace_end_opcode(opcode: Opcode) -> bool {
    matches!(
        opcode,
        // Jumps (near, direct + indirect)
        Opcode::JmpEd | Opcode::JmpEw | Opcode::JmpEq |
        Opcode::JmpJw | Opcode::JmpJbw | Opcode::JmpJd | Opcode::JmpJbd |
        Opcode::JmpJq | Opcode::JmpJbq |
        // Jumps (far)
        Opcode::JmpfAp | Opcode::JmpfOp16Ep | Opcode::JmpfOp32Ep |
        Opcode::JmpfOp64Ep |
        // Calls (near, direct + indirect)
        Opcode::CallEd | Opcode::CallEw | Opcode::CallEq |
        Opcode::CallJd | Opcode::CallJw | Opcode::CallJq |
        // Calls (far)
        Opcode::CallfOp16Ap | Opcode::CallfOp32Ap |
        Opcode::CallfOp16Ep | Opcode::CallfOp32Ep | Opcode::CallfOp64Ep |
        // Returns (near)
        Opcode::RetOp16 | Opcode::RetOp16Iw | Opcode::RetOp32 | Opcode::RetOp32Iw |
        Opcode::RetOp64 | Opcode::RetOp64Iw |
        // Returns (far)
        Opcode::RetfOp16 | Opcode::RetfOp16Iw | Opcode::RetfOp32 | Opcode::RetfOp32Iw |
        Opcode::RetfOp64 | Opcode::RetfOp64Iw |
        // Loops
        Opcode::LoopJbw | Opcode::LoopeJbw | Opcode::LoopneJbw |
        Opcode::LoopJbd | Opcode::LoopeJbd | Opcode::LoopneJbd |
        Opcode::LoopJbq | Opcode::LoopeJbq | Opcode::LoopneJbq |
        // JCXZ/JECXZ/JRCXZ
        Opcode::JcxzJbw | Opcode::JecxzJbd | Opcode::JrcxzJbq |
        // Software interrupts
        Opcode::IntIb | Opcode::INT1 | Opcode::INT3 | Opcode::Into |
        // Interrupt returns
        Opcode::IretOp16 | Opcode::IretOp32 | Opcode::IretOp64 |
        // Halt
        Opcode::Hlt |
        // System calls
        Opcode::Syscall | Opcode::Sysret |
        Opcode::SyscallLegacy | Opcode::SysretLegacy |
        Opcode::Sysenter | Opcode::Sysexit |
        Opcode::Erets | Opcode::Eretu |
        // Port I/O (scalar + REP string forms)
        Opcode::InAlDx | Opcode::InAlib | Opcode::InAxDx | Opcode::InAxib |
        Opcode::InEaxDx | Opcode::InEaxib |
        Opcode::OutDxAl | Opcode::OutDxAx | Opcode::OutDxEax |
        Opcode::OutIbAl | Opcode::OutIbAx | Opcode::OutIbEax |
        Opcode::RepInsbYbDx | Opcode::RepInswYwDx | Opcode::RepInsdYdDx |
        Opcode::RepOutsbDxxb | Opcode::RepOutswDxxw | Opcode::RepOutsdDxxd |
        // Control/debug register writes and mode-affecting system ops
        Opcode::MovCr0rd | Opcode::MovCr0rq |
        Opcode::MovCr3rd | Opcode::MovCr3rq |
        Opcode::MovCr4rd | Opcode::MovCr4rq |
        Opcode::MovDdRd | Opcode::MovDqRq |
        Opcode::LmswEw | Opcode::Clts |
        Opcode::PopfFw | Opcode::PopfFd | Opcode::PopfFq |
        // TLB / cache invalidation
        Opcode::Invlpg | Opcode::Invlpga | Opcode::Invpcid |
        Opcode::Invept | Opcode::Invvpid |
        Opcode::Invd | Opcode::Wbinvd |
        // MSR / TSC / feature-control accesses
        Opcode::Rdmsr | Opcode::Wrmsr | Opcode::Wrmsrns |
        Opcode::Rdmsrlist | Opcode::Wrmsrlist |
        Opcode::RdmsrEqId | Opcode::WrmsrnsIdEq |
        Opcode::UrdmsrEqId | Opcode::UwrmsrIdEq |
        Opcode::UrdmsrEqGq | Opcode::UwrmsrGqEq |
        Opcode::Rdtsc | Opcode::Rdtscp |
        Opcode::Xsetbv | Opcode::Wrpkru |
        // Waits and power states
        Opcode::Mwait | Opcode::Mwaitx |
        Opcode::TpauseEd | Opcode::UmwaitEd |
        // SMM / virtualization / security transitions
        Opcode::Rsm | Opcode::Getsec |
        Opcode::Vmcall | Opcode::Vmfunc | Opcode::Vmlaunch | Opcode::Vmresume |
        Opcode::Vmmcall | Opcode::Vmrun | Opcode::Skinit |
        // User interrupts
        Opcode::Stui | Opcode::Uiret | Opcode::SenduipiEq |
        // Undefined / error placeholders
        Opcode::Ud0 | Opcode::Ud1 | Opcode::Ud2 | Opcode::IaError |
        // CPU state the guest has not enabled: Bochs fetchdecode32.cc
        // assignHandler returns "end of trace" when it substitutes BxNoFPU,
        // BxNoMMX, BxNoSSE, BxNoAVX or BxNoEVEX.
        Opcode::NoFpuState | Opcode::NoMmxState | Opcode::NoSseState |
        Opcode::NoAvxState | Opcode::NoEvexState
    )
}

impl<T: crate::cpu::instrumentation::Instrumentation> BxCpuC<T> {
    fn bx_end_trace(&mut self) {
        self.async_event |= BX_ASYNC_EVENT_STOP_TRACE;
    }

    /// Bochs fetchdecode32.cc `assignHandler`, for the instruction a trace
    /// fill has just decoded into `mpool[index]`. Both fill paths call it —
    /// the in-page decode in `serve_icache_miss` and the page-straddling one
    /// after `boundary_fetch`, as Bochs icache.cc `serveICacheMiss` and
    /// `boundaryFetch` both call `assignHandler` — so it is the one place an
    /// instruction is gated (R5).
    ///
    /// Two gates, in Bochs's order:
    /// - the ISA gate: an opcode whose CPUID feature this model lacks runs as
    ///   `IaError`, the opcode Bochs `init_FetchDecodeTables` points at
    ///   `BxError` ([`Self::isa_resolve_opcode`]);
    /// - the state gate: an opcode whose CPU state the guest has not enabled
    ///   runs as the matching `No*State` sentinel, Bochs's `BxNoFPU` /
    ///   `BxNoMMX` / `BxNoSSE` / `BxNoAVX` / `BxNoEVEX`
    ///   ([`Self::state_resolve_opcode`]).
    ///
    /// The decoded opcode is kept in `decoded_opcodes`, since Bochs replaces
    /// only the handler and its instrumentation still sees the instruction.
    /// Once per trace fill, so the dispatch loop pays nothing; sound to cache
    /// because the icache is keyed on `fetch_mode_mask`, so enabling a state
    /// yields different entries. The decoded length is untouched: Bochs's
    /// decode succeeds too, and only the handler changes.
    pub(super) fn assign_handler(&mut self, index: usize) {
        let decoded = self.i_cache.mpool[index].get_ia_opcode();
        self.i_cache.decoded_opcodes[index] = decoded;
        let resolved = self.state_resolve_opcode(self.isa_resolve_opcode(decoded));
        if resolved != decoded {
            self.i_cache.mpool[index].set_ia_opcode(resolved);
        }
    }
}

/// Trace construction runs on the execution context: filling a trace decodes
/// guest bytes and stamps the machine-wide SMC write table, so it needs the CPU
/// and memory live at once (Bochs `BX_CPU_C::serveICacheMiss`, icache.cc, which
/// reaches the same state through `BX_MEM(0)`).
impl<T: crate::cpu::instrumentation::Instrumentation> ExecCtx<'_, T> {
    pub(super) fn serve_icache_miss(
        &mut self,
        eip_biased: u32,
        p_addr: BxPhyAddress,
    ) -> Result<BxICacheEntry> {
        // Get entry index first to avoid borrow conflicts
        let entry_idx = BxICache::hash(p_addr, self.fetch_mode_mask.bits().into()) as usize;

        // Matching C++ icache.cc - use eip_biased directly
        // Safety check: ensure eip_biased is within bounds (defensive programming)
        if eip_biased >= self.eip_page_window_size {
            tracing::error!(
                "serve_icache_miss: eip_biased ({}) >= eip_page_window_size ({}), pAddr={:#x}",
                eip_biased,
                self.eip_page_window_size,
                p_addr
            );
            return Err(crate::cpu::CpuError::CpuNotInitialized);
        }

        let remaining_in_page = self.eip_page_window_size - eip_biased;
        let fetch_ptr_slice =
            self.fetch_window_bytes()
                .ok_or(crate::cpu::CpuError::VetoedDirectRead {
                    p_addr: p_addr.get(),
                })?;
        if eip_biased as usize >= fetch_ptr_slice.len() {
            tracing::error!(
                "serve_icache_miss: eip_biased ({}) >= fetch_ptr_slice.len ({}), pAddr={:#x}",
                eip_biased,
                fetch_ptr_slice.len(),
                p_addr
            );
            return Err(crate::cpu::CpuError::CpuNotInitialized);
        }
        let fetch_ptr = &fetch_ptr_slice[eip_biased as usize..];
        let page_offset = page_offset(p_addr.get() as u32);

        let mut trace_mask = 0u32;

        // SAFETY: segment cache populated during segment load; union read matches descriptor type
        let is_32_bit_mode = self.sregs[crate::cpu::decoder::BxSegregs::Cs as usize]
            .cache
            .u
            .segment_d_b();
        // Bochs icache.cc getICacheEntry: "Don't allow traces longer than
        // cpu_loop can execute" — with multiple processors the trace is
        // capped by the configured SMP quantum (BXPN_SMP_QUANTUM, default 16,
        // range 1-32), otherwise by BX_MAX_TRACE_LENGTH.
        let quantum = if self.cpu_topology.cpu_count() > 1 {
            (self.smp_trace_quantum.max(1)) as usize
        } else {
            BX_MAX_TRACE_LENGTH
        };

        // Matching Bochs: when mpool is nearly full, flush all icache entries and
        // reset mpindex to 0. Without this, once mpindex reaches BX_ICACHE_MEM_POOL,
        // all new traces get tlen=0 and point to stale decoded instructions, causing
        // the CPU to execute wrong opcodes (e.g., RET decoded as POP).
        if self.i_cache.mpindex + BX_MAX_TRACE_LENGTH >= BX_ICACHE_MEM_POOL {
            tracing::trace!(
                "mpool nearly full (mpindex={}), flushing icache and resetting",
                self.i_cache.mpindex
            );
            self.i_cache.flush_all();
        }

        let mut current_mpindex = self.i_cache.mpindex;

        // Initialize entry
        self.i_cache.alloc_trace(entry_idx);
        let trace_start_idx = current_mpindex; // Store where this trace starts in mpool
        {
            let entry = &mut self.i_cache.entry[entry_idx];
            entry.p_addr = p_addr;
            entry.trace_mask = 0;
            entry.mpool_start_idx = trace_start_idx;
        }

        let mut current_p_addr = p_addr;
        let mut current_page_offset = page_offset;
        let mut current_fetch_ptr = fetch_ptr;
        // Preserve original remaining_in_page for boundary_fetch
        let _original_remaining_in_page = remaining_in_page;
        let mut remaining = remaining_in_page;
        let mut tlen = 0usize;

        for n in 0..quantum {
            // An armed code breakpoint begins a trace of its own, so the CPU
            // loop's trace-start check meets it (`cpu/breakpoints.rs`).
            if n > 0
                && self.code_breakpoints.armed()
                && self.code_breakpoints.cuts_trace_at(current_page_offset)
            {
                break;
            }
            // Check bounds before accessing mpool
            if current_mpindex >= BX_ICACHE_MEM_POOL {
                // Only log once per trace to reduce spam - mpool full is handled gracefully
                if current_mpindex == BX_ICACHE_MEM_POOL {
                    tracing::trace!(
                        "mpool full, stopping trace (this is normal if cache is heavily used)"
                    );
                }
                break;
            }

            let long64 = self.long64_mode();
            let decode_result = if long64 {
                match decode64::fetch_decode64(current_fetch_ptr) {
                    Ok(instr) => {
                        self.i_cache.mpool[current_mpindex] = instr;
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            } else {
                // Bochs fetchDecode32(fetchPtr, &mpool[mpindex], remain) — inplace, no copy
                decode32::fetch_decode32_inplace(
                    current_fetch_ptr,
                    is_32_bit_mode,
                    &mut self.i_cache.mpool[current_mpindex],
                )
            };
            let decode_result =
                normalize_decode_result(&mut self.i_cache.mpool[current_mpindex], decode_result);

            match decode_result {
                Ok(()) => {
                    // Bochs serveICacheMiss: assignHandler, right after decode.
                    self.assign_handler(current_mpindex);

                    // Instruction is already in mpool[current_mpindex] — get its length
                    let i_len = { self.i_cache.mpool[current_mpindex].ilen() as u32 };

                    // A2 single dispatch: no handler pointer is cached per
                    // instruction — the cpu loop dispatches via execute_instruction.
                    // Check if this instruction ends the trace (matching Bochs assignHandler
                    // BxTraceEnd check). Control-flow instructions (branches, jumps, calls,
                    // returns, loops, interrupts) must end the trace so that the next
                    // get_icache_entry call looks up the branch TARGET address, not the
                    // next sequential address.
                    let stop_trace_indication =
                        is_trace_end_opcode(self.i_cache.mpool[current_mpindex].get_ia_opcode());

                    // BX_INSTR_OPCODE (matching C++ icache.cc)
                    if self.instrumentation.active.has_exec() {
                        let rip =
                            self.prev_rip + (current_page_offset as u64 - (page_offset as u64));
                        let bytes = &current_fetch_ptr[..i_len as usize];
                        let size = self.code_size();
                        // The instruction as decoded, not as `assign_handler`
                        // left it for dispatch: Bochs's BX_INSTR_OPCODE sees an
                        // instruction whose opcode was never replaced.
                        let decoded = self.i_cache.decoded_instruction(current_mpindex);
                        let ev = super::instrumentation::OpcodeEvent {
                            rip,
                            instr: &decoded,
                            bytes,
                            size,
                        };
                        self.instrumentation.fire_opcode(&ev);
                    }

                    // Update trace mask
                    // Clamp shift amounts to 31 to prevent overflow (u32 has 32 bits, so max shift is 31)
                    let shift1 = (current_page_offset >> 7).min(31);
                    let shift2 = ((current_page_offset + i_len - 1) >> 7).min(31);
                    trace_mask |= 1 << shift1;
                    trace_mask |= 1 << shift2;

                    tlen += 1;
                    current_mpindex += 1;

                    // Check bounds again after increment
                    if current_mpindex >= BX_ICACHE_MEM_POOL {
                        // tracing::warn!("mpool full after increment, stopping trace");
                        break;
                    }

                    // Continue to next instruction
                    remaining = remaining.saturating_sub(i_len);

                    // Check if we should stop tracing (matching C++ line 188)
                    // Stop if: stop trace indication OR remaining in page is 0
                    if stop_trace_indication || remaining == 0 {
                        break;
                    }

                    current_p_addr += i_len as u64;
                    current_page_offset = (current_page_offset + i_len) & 0xFFF;
                    current_fetch_ptr = &current_fetch_ptr[i_len as usize..];

                    // Try to find a trace starting from current pAddr and
                    // merge. Not while code breakpoints are armed: the merged
                    // trace could carry a breakpoint's instruction past the
                    // trace start the CPU loop checks.
                    if remaining >= 15u32 && !self.code_breakpoints.armed() {
                        // avoid merging with page split trace
                        if let Some(merged) = self.merge_traces_internal(
                            entry_idx,
                            current_mpindex,
                            current_p_addr,
                            tlen,
                        ) {
                            // merge_traces_internal set entry.tlen = tlen + merged and folded in
                            // the source trace's mask. Add the decoded portion's mask, stamp the
                            // page-write table with the full mask, advance mpindex PAST the spliced
                            // instructions (else the next trace overwrites them), and commit.
                            // (Bochs serveICacheMiss, icache.cc.)
                            let full_mask = {
                                let entry = &mut self.i_cache.entry[entry_idx];
                                entry.trace_mask |= trace_mask;
                                entry.trace_mask
                            };
                            self.memory.smc_mark_icache_mask(current_p_addr, full_mask);
                            self.i_cache.mpindex = current_mpindex + merged;
                            let merged_tlen = self.i_cache.entry[entry_idx].tlen as usize;
                            self.i_cache.commit_trace(merged_tlen);
                            let entry = self.i_cache.entry[entry_idx].clone();
                            return Ok(entry);
                        }
                    }
                }
                Err(decode_err) => {
                    // Fetching instruction on segment/page boundary (matching C++ line 138)
                    // If this is not the first instruction (n > 0), drop the boundary instruction and stop tracing
                    if n > 0 {
                        // The trace is already valid, it has several instructions inside,
                        // in this case just drop the boundary instruction and stop tracing (matching C++ line 140-144)
                        break;
                    }

                    // Calculate remaining bytes for THIS instruction position
                    // For n=0, this equals original_remaining_in_page
                    // For later instructions (if we ever get here), it would be decremented
                    let current_remaining = remaining as usize;
                    tracing::trace!(
                        "DECODE-ERR n=0: remaining={} RIP={:#x} p_addr={:#x} err={:?}",
                        current_remaining,
                        self.rip(),
                        current_p_addr,
                        decode_err
                    );

                    // If there are >= 15 bytes remaining, the instruction SHOULD have fit
                    // in the page. Decode failure with >= 15 bytes means it's NOT a boundary
                    // issue - it's an invalid/unsupported instruction.
                    if current_remaining >= 15 {
                        tracing::error!(
                            "Decode failed with {} bytes remaining (not a boundary issue)",
                            current_remaining,
                        );
                        tracing::error!(
                            "DECODE-FAIL: remaining={} RIP={:#x} CS.base={:#x} EIP={:#x} icount={}",
                            current_remaining,
                            self.rip(),
                            self.sregs[crate::cpu::decoder::BxSegregs::Cs as usize]
                                .cache
                                .u
                                .segment_base(),
                            self.eip(),
                            self.icount,
                        );
                        tracing::error!("DECODE-FAIL: decode_err={:?}", decode_err);
                        tracing::error!(
                            "DECODE-FAIL: first 32 bytes @ fetch_ptr: {:02x?}",
                            &current_fetch_ptr[..core::cmp::min(32, current_fetch_ptr.len())]
                        );

                        // Bochs icache.cc `boundaryFetch`:
                        //   if (remainingInPage >= 15) {
                        //     BX_ERROR(("boundaryFetch #GP(0): too many instruction prefixes"));
                        //     exception(BX_GP_EXCEPTION, 0);
                        //   }
                        // Architectural decode failures are already rewritten to
                        // IaError by normalize_decode_result, so what reaches here
                        // with a full 15 bytes available is an instruction longer
                        // than the 15-byte limit. That is a GUEST fault, not a host
                        // error: returning CpuError::Decoder tore down the whole CPU
                        // loop, letting unprivileged guest code stop the emulator.
                        self.exception(crate::cpu::cpu::Exception::Gp, 0)?;
                        return Err(crate::cpu::CpuError::CpuLoopRestart);
                    }

                    // First instruction is boundary fetch, leave the trace cache entry
                    // invalid for now because boundaryFetch() can fault (matching C++ line 146-149)
                    {
                        let entry = &mut self.i_cache.entry[entry_idx];
                        entry.p_addr = BX_ICACHE_INVALID_PHY_ADDRESS; // Mark as invalid temporarily (~entry->pAddr in C++)
                        entry.tlen = 1;
                        entry.mpool_start_idx = current_mpindex; // Store where this trace starts
                    }

                    // Debug logging before boundary_fetch
                    tracing::trace!(
                        "boundary_fetch: n={}, current_remaining={}, p_addr={:#x}",
                        n,
                        current_remaining,
                        current_p_addr
                    );

                    // Call boundary_fetch (matching C++ line 150)
                    // Pass the current remaining bytes to page boundary
                    let boundary_instr =
                        self.boundary_fetch(current_fetch_ptr, current_remaining)?;

                    // Store instruction in mpool (check bounds first)
                    if current_mpindex >= BX_ICACHE_MEM_POOL {
                        tracing::trace!("mpool full before boundary_instr, stopping trace");
                        break;
                    }
                    self.i_cache.mpool[current_mpindex] = boundary_instr;
                    // Bochs boundaryFetch: assignHandler, for the page-
                    // straddling instruction exactly as for any other.
                    self.assign_handler(current_mpindex);
                    current_mpindex += 1;

                    // Add the instruction to trace cache (matching C++ line 152-154)
                    {
                        let entry = &mut self.i_cache.entry[entry_idx];
                        entry.p_addr = p_addr; // Restore pAddr (~entry->pAddr in C++)
                        entry.trace_mask = 0x80000000; /* last line in page */
                        // tlen is already set to 1 above; mpool_start_idx was already set above.
                    }

                    let fetch_page = self.p_addr_fetch_page;
                    self.memory.smc_mark_icache_mask(p_addr, 0x80000000);
                    self.memory.smc_mark_icache_mask(fetch_page, 0x1);

                    self.i_cache.mpindex = current_mpindex;
                    let entry = self.i_cache.entry[entry_idx].clone();
                    self.i_cache.commit_page_split_trace(fetch_page, entry_idx);
                    return Ok(entry);
                }
            }
        }

        // Update entry with final trace mask (matching C++ line 206-208)
        {
            let entry = &mut self.i_cache.entry[entry_idx];
            entry.trace_mask |= trace_mask;
        }
        self.memory.smc_mark_icache_mask(current_p_addr, trace_mask);

        // Update entry tlen (matching C++ line 217). Bochs entry->i points at the
        // first mpool instruction; our mpool_start_idx (set earlier) plays that role.
        {
            let entry = &mut self.i_cache.entry[entry_idx];
            entry.tlen = tlen as u32;
        }
        self.i_cache.mpindex = current_mpindex;
        self.i_cache.commit_trace(tlen);

        Ok(self.i_cache.entry[entry_idx].clone())
    }

    fn boundary_fetch(
        &mut self,
        fetch_ptr: &[u8],
        remaining_in_page: usize,
    ) -> Result<Instruction> {
        let mut fetch_buffer = [0u8; 32];

        tracing::trace!(
            "boundary_fetch: remaining_in_page={} RIP={:#x} icount={}",
            remaining_in_page,
            self.rip(),
            self.icount
        );

        // Based on BX_CPU_C::boundaryFetch in icache.cc
        // If remainingInPage >= 15, instruction should fit in current page
        // This condition indicates too many instruction prefixes -> #GP(0)
        if remaining_in_page >= 15 {
            tracing::error!(
                "boundaryFetch #GP(0): too many instruction prefixes\n\
                 remainingInPage={}, RIP={:#x}, CS.base={:#x}, EIP={:#x}\n\
                 This indicates the instruction has too many prefixes (>15 bytes)\n\
                 or boundary_fetch was called with an incorrect remaining_in_page value.",
                remaining_in_page,
                self.rip(),
                self.sregs[crate::cpu::decoder::BxSegregs::Cs as usize]
                    .cache
                    .u
                    .segment_base(),
                self.eip()
            );
            self.exception(crate::cpu::cpu::Exception::Gp, 0)?;
        }

        // Read all leftover bytes in current page up to boundary
        fetch_buffer[..remaining_in_page].copy_from_slice(&fetch_ptr[..remaining_in_page]);

        // The 2nd chunk of the instruction is on the next page.
        // Set RIP to the 0th byte of the 2nd page, and force a prefetch
        // (matching C++ line 274-275)
        let split_rip = self.rip();
        self.set_rip(split_rip + remaining_in_page as u64);
        self.prefetch()?;

        let fetch_buffer_limit = (self.eip_page_window_size as usize).min(15);

        // We can fetch straight from the 0th byte, which is eipFetchPtr
        let Some(next_page_fetch_ptr) = self.fetch_window_bytes() else {
            // The translation succeeded but no physical mapping supplied
            // instruction bytes. Return with RIP at the original instruction
            // so the host can add backing and retry. Guest exception delivery
            // above still owns RIP on a failed architectural translation.
            let missing = self.p_addr_fetch_page;
            self.set_rip(split_rip);
            self.invalidate_prefetch_q();
            return Err(crate::cpu::CpuError::VetoedDirectRead {
                p_addr: missing.get(),
            });
        };

        // Read leftover bytes in next page (matching C++ line 287-289)
        fetch_buffer[remaining_in_page..remaining_in_page + fetch_buffer_limit]
            .copy_from_slice(&next_page_fetch_ptr[..fetch_buffer_limit]);

        let total_bytes = remaining_in_page + fetch_buffer_limit;

        // Get is_32_bit_mode from CS segment descriptor d_b flag
        // SAFETY: segment cache populated during segment load; union read matches descriptor type
        let is_32_bit_mode = self.sregs[crate::cpu::decoder::BxSegregs::Cs as usize]
            .cache
            .u
            .segment_d_b();

        let mut instr = Instruction::default();
        let decode_result = match if self.long64_mode() {
            decode64::fetch_decode64(&fetch_buffer[..total_bytes])
        } else {
            decode32::fetch_decode32(&fetch_buffer[..total_bytes], is_32_bit_mode)
        } {
            Ok(decoded) => {
                instr = decoded;
                Ok(())
            }
            Err(error) => Err(error),
        };
        normalize_decode_result(&mut instr, decode_result).map_err(|error| {
            if is_incomplete_decode_error(&error) {
                tracing::trace!(
                    "boundary_fetch incomplete decode: total_bytes={} remaining_in_page={} RIP={:#x} err={:?}",
                    total_bytes,
                    remaining_in_page,
                    self.rip(),
                    error
                );
                return match self.exception(crate::cpu::cpu::Exception::Gp, 0) {
                    Err(cpu_error) => cpu_error,
                    Ok(()) => unreachable!("guest exception delivery must restart the CPU loop"),
                };
            }

            tracing::error!(
                "boundary_fetch decode failure: total_bytes={} remaining_in_page={} fetch_buffer_limit={} eip_page_window_size={} RIP={:#x} err={:?} bytes={:02x?}",
                total_bytes, remaining_in_page, fetch_buffer_limit, self.eip_page_window_size,
                self.rip(), error, &fetch_buffer[..total_bytes.min(16)]
            );
            crate::cpu::CpuError::Decoder(error)
        })?;

        // Bochs calls assignHandler here; the caller does, once the
        // instruction is in its mpool slot (`assign_handler`).

        // Restore EIP since we fudged it to start at the 2nd page boundary.
        // (matching C++ line 306: RIP = BX_CPU_THIS_PTR prev_rip)
        let prev_rip = self.prev_rip;
        self.set_rip(prev_rip);

        // BX_INSTR_OPCODE (matching C++ icache.cc)
        if self.instrumentation.active.has_exec() {
            let rip = self.prev_rip;
            let bytes = &fetch_buffer[..instr.ilen() as usize];
            let size = self.code_size();
            let ev = super::instrumentation::OpcodeEvent {
                rip,
                instr: &instr,
                bytes,
                size,
            };
            self.instrumentation.fire_opcode(&ev);
        }

        Ok(instr)
    }
}

impl<T: crate::cpu::instrumentation::Instrumentation> BxCpuC<T> {
    fn merge_traces_internal(
        &mut self,
        current_entry_idx: usize,
        current_mpindex: usize,
        p_addr: BxPhyAddress,
        current_tlen: usize,
    ) -> Option<usize> {
        // Bochs find_entry(pAddr): invalid entries carry the all-ones sentinel, so a real
        // p_addr never matches one — a single compare covers both "exists" and "pAddr matches".
        let cache_entry_idx = BxICache::hash(p_addr, self.fetch_mode_mask.bits().into()) as usize;
        let e = &self.i_cache.entry[cache_entry_idx];
        if e.p_addr != p_addr {
            return None;
        }

        // Bochs: max_length = e->tlen. With BX_SUPPORT_HANDLERS_CHAINING_SPEEDUPS, only merge if
        // the whole cached trace still fits the max-trace budget (else leave it un-merged).
        let max_length = e.tlen as usize;
        if max_length + current_tlen > BX_MAX_TRACE_LENGTH {
            return None;
        }
        let source_start_idx = e.mpool_start_idx; // Bochs e->i (pointer into mpool)
        let source_trace_mask = e.trace_mask;

        // memcpy(i, e->i, max_length): splice the cached trace's instructions onto the one being
        // built. In-bounds by the budget check above plus serve_icache_miss's mpindex reservation;
        // the source (a trace committed earlier, lower in mpool) and the target (the trace under
        // construction) occupy distinct regions and never overlap.
        debug_assert!(current_mpindex + max_length <= BX_ICACHE_MEM_POOL);
        debug_assert!(source_start_idx + max_length <= BX_ICACHE_MEM_POOL);
        for k in 0..max_length {
            self.i_cache.mpool[current_mpindex + k] = self.i_cache.mpool[source_start_idx + k];
            self.i_cache.decoded_opcodes[current_mpindex + k] =
                self.i_cache.decoded_opcodes[source_start_idx + k];
        }

        // Bochs mergeTraces: entry->tlen += max_length; entry->traceMask |= e->traceMask. Our
        // running length is the local current_tlen (the entry's tlen field is not bumped per
        // instruction), so set the total here.
        let entry = &mut self.i_cache.entry[current_entry_idx];
        entry.tlen = (current_tlen + max_length) as u32;
        debug_assert!(entry.tlen as usize <= BX_MAX_TRACE_LENGTH); // Bochs BX_ASSERT (icache.cc)
        entry.trace_mask |= source_trace_mask;
        Some(max_length)
    }
}

#[cfg(all(test, feature = "std"))]
mod smc_mask_tests {

    /// Emulator construction needs a bigger stack than the default 2 MiB test
    /// thread: `Emulator` is ~4 MiB and the debug build materialises a few
    /// copies while boxing it. 64 MiB is ample; the previous 256 MiB made
    /// enough concurrent reservations to intermittently exhaust the process
    /// and fail unrelated tests with STATUS_STACK_OVERFLOW.
    const TEST_STACK_SIZE: usize = 64 * 1024 * 1024;
    use super::{
        BX_ICACHE_INVALID_PHY_ADDRESS, BxICache, BxICacheEntry, BxPhyAddress, Opcode,
        smc_cache_line_mask,
    };
    use crate::cpu::{CpuSetupMode, X86Reg};
    use crate::emulator::{Emulator, EmulatorConfig};

    #[test]
    fn smc_mask_covers_every_touched_cache_line() {
        let at = BxPhyAddress::new;
        assert_eq!(smc_cache_line_mask(at(0x0180), 0), 0);
        assert_eq!(smc_cache_line_mask(at(0x0180), 1), 1 << 3);
        assert_eq!(smc_cache_line_mask(at(0x0180), 0x0180), 0b111 << 3);
        assert_eq!(smc_cache_line_mask(at(0x0000), 0x1000), u32::MAX);
        assert_eq!(smc_cache_line_mask(at(0x0F80), 0x0080), 1 << 31);
    }

    // Debug-only: asserts on `#[cfg(debug_assertions)]` diagnostic counters
    // (or a `debug_assert!`), which do not exist in a release build.
    #[cfg(debug_assertions)]
    #[test]
    fn boundary_reserved_vvvv_executes_ia_error_not_decoder_failure() {
        use crate::cpu::cpu::Exception;
        use crate::error::Error;

        const CODE: u64 = 0x20_0FFE;
        const IDT: u64 = 0x28_0000;
        const HANDLER: u64 = 0x29_0000;
        const STACK_TOP: u64 = 0x30_0000;

        std::thread::Builder::new()
            .stack_size(TEST_STACK_SIZE)
            .spawn(|| {
                for opcode in [0x19, 0x39] {
                    let mut emu = Emulator::new_with_mode(
                        EmulatorConfig::default(),
                        CpuSetupMode::FlatLong64,
                    )
                    .unwrap();

                    emu.reg_write(X86Reg::IdtrBase, IDT);
                    emu.reg_write(X86Reg::IdtrLimit, 256 * 16 - 1);
                    emu.reg_write(X86Reg::Rsp, STACK_TOP);

                    let mut gate = [0u8; 16];
                    gate[0..2].copy_from_slice(&(HANDLER as u16).to_le_bytes());
                    gate[2..4].copy_from_slice(&0x0008u16.to_le_bytes());
                    gate[5] = 0x8E;
                    gate[6..8].copy_from_slice(&((HANDLER >> 16) as u16).to_le_bytes());
                    gate[8..12].copy_from_slice(&((HANDLER >> 32) as u32).to_le_bytes());
                    emu.mem_write(
                        BxPhyAddress::new(IDT + u64::from(Exception::Ud as u8) * 16),
                        &gate,
                    )
                    .unwrap();
                    emu.mem_write(BxPhyAddress::new(HANDLER), &[0xF4]).unwrap();

                    let bytes = [0xC4, 0xE3, 0x75, opcode, 0xD8, 0x01];
                    emu.mem_write(BxPhyAddress::new(CODE), &bytes).unwrap();
                    let result =
                        emu.emu_start(CODE, Some(CODE + bytes.len() as u64), None, Some(1));
                    assert!(
                        !matches!(result, Err(Error::Cpu(crate::cpu::CpuError::Decoder(_)))),
                        "reserved-vvvv {opcode:#x} must become guest #UD, not CpuError::Decoder"
                    );
                    result.unwrap();

                    assert_eq!(emu.cpu().get_exception_diag()[Exception::Ud as usize], 1);
                    // The delivered #UD is the one instruction the run was
                    // allowed: Bochs cpu.cc `cpu_loop` counts it (`icount++`
                    // in the setjmp handler), so execution stops on the
                    // handler's first byte.
                    assert_eq!(emu.cpu().rip(), HANDLER);
                    assert_eq!(emu.reg_read(X86Reg::Rsp), STACK_TOP - 40);
                    let mut pushed_rip = [0u8; 8];
                    emu.mem_read(BxPhyAddress::new(STACK_TOP - 40), &mut pushed_rip)
                        .unwrap();
                    assert_eq!(u64::from_le_bytes(pushed_rip), CODE);
                    let cpu = emu.cpu();

                    let entry = cpu
                        .i_cache
                        .entry
                        .iter()
                        .find(|entry| entry.p_addr == BxPhyAddress::new(CODE))
                        .expect("normal page-split cache miss must commit the decoded trace");
                    let instr = &cpu.i_cache.mpool[entry.mpool_start_idx];
                    assert_eq!(instr.get_ia_opcode(), Opcode::IaError);
                    assert_eq!(instr.ilen(), 1);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn trace_construction_continues_across_a_conditional_jump() {
        // Bochs ia_opcodes.def gives every Jcc form flag 0 (no BX_TRACE_END):
        // a decoded trace runs across the conditional and ends only at a real
        // trace ender (here RET). A taken Jcc breaks the trace at run time via
        // BX_ASYNC_EVENT_STOP_TRACE instead (ctrl_xfer64.cc JZ_Jq).
        const CODE: u64 = 0x20_1000;

        std::thread::Builder::new()
            .stack_size(TEST_STACK_SIZE)
            .spawn(|| {
                let mut emu =
                    Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)
                        .unwrap();

                // nop; jz +0 (not taken: reset RFLAGS has ZF=0); nop; nop; ret
                let bytes = [0x90, 0x74, 0x00, 0x90, 0x90, 0xC3];
                emu.mem_write(BxPhyAddress::new(CODE), &bytes).unwrap();
                // Execute up to the RET (4 instructions) — enough to decode
                // and commit the trace without needing a guest stack.
                emu.emu_start(CODE, None, None, Some(4)).unwrap();

                let cpu = emu.cpu();
                let entry = cpu
                    .i_cache
                    .entry
                    .iter()
                    .find(|entry| entry.p_addr == BxPhyAddress::new(CODE))
                    .expect("the executed code must have a committed trace");
                let opcodes: Vec<_> = (0..entry.tlen as usize)
                    .map(|k| cpu.i_cache.mpool[entry.mpool_start_idx + k].get_ia_opcode())
                    .collect();
                assert_eq!(
                    opcodes,
                    [
                        Opcode::Nop,
                        Opcode::JzJbq,
                        Opcode::Nop,
                        Opcode::Nop,
                        Opcode::RetOp64,
                    ],
                    "a trace spans the not-taken JZ, ends at RET, and holds \
                     nothing the guest did not write"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn smc_store_invalidates_a_stored_trace_link() {
        // Bochs icache.h handleSMC → breakLinks: a guest store into cached
        // code bumps traceLinkTimeStamp, so a CALL site that already linked
        // to the old target trace must refuse its stale link and re-decode
        // the patched bytes. Without the bump, iteration 2 would execute the
        // pre-patch trace and RDX would stay 1.
        const CODE: u64 = 0x20_2000;
        const SUB: u64 = CODE + 0x20;
        const STACK: u64 = 0x30_0000;

        std::thread::Builder::new()
            .stack_size(TEST_STACK_SIZE)
            .spawn(|| {
                let mut emu =
                    Emulator::new_with_mode(EmulatorConfig::default(), CpuSetupMode::FlatLong64)
                        .unwrap();
                emu.reg_write(X86Reg::Rsp, STACK);

                let mut main = Vec::new();
                main.extend_from_slice(&[0x48, 0xC7, 0xC1, 0x02, 0x00, 0x00, 0x00]); // mov rcx,2
                // call SUB (rel32 from next insn at CODE+0x0C)
                main.push(0xE8);
                main.extend_from_slice(&((SUB - (CODE + 0x0C)) as u32).to_le_bytes());
                // mov byte [rip+disp], 2 — patches SUB's immediate at SUB+3
                main.extend_from_slice(&[0xC6, 0x05]);
                main.extend_from_slice(&((SUB + 3 - (CODE + 0x13)) as u32).to_le_bytes());
                main.push(0x02);
                main.extend_from_slice(&[0x48, 0xFF, 0xC9]); // dec rcx
                main.extend_from_slice(&[0x75, 0xEF]); // jnz back to the call
                emu.mem_write(BxPhyAddress::new(CODE), &main).unwrap();
                // SUB: mov rdx, 1; ret
                emu.mem_write(
                    BxPhyAddress::new(SUB),
                    &[0x48, 0xC7, 0xC2, 0x01, 0x00, 0x00, 0x00, 0xC3],
                )
                .unwrap();

                // iter1: mov rcx, call, mov rdx, ret, patch, dec, jnz (7)
                // iter2: call, mov rdx(patched), ret, patch, dec, jnz (6)
                emu.emu_start(CODE, None, None, Some(13)).unwrap();

                assert_eq!(
                    emu.reg_read(X86Reg::Rdx),
                    2,
                    "second CALL must re-decode the patched subroutine, \
                     not follow the stale trace link"
                );
                assert_eq!(emu.reg_read(X86Reg::Rcx), 0);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn page_split_primary_entry_is_invalidated_by_break_links() {
        std::thread::Builder::new()
            .stack_size(128 * 1024 * 1024)
            .spawn(|| {
                let mut cache = BxICache::new();
                let trace_start_paddr = BxPhyAddress::new(0x1FFE);
                let fetch_mode_mask = 0;
                let primary_entry_idx = BxICache::hash(trace_start_paddr, fetch_mode_mask) as usize;
                cache.entry[primary_entry_idx] = BxICacheEntry {
                    p_addr: trace_start_paddr,
                    trace_mask: 1 << 31,
                    tlen: 1,
                    mpool_start_idx: 0,
                };
                assert!(
                    cache
                        .find_entry(trace_start_paddr, fetch_mode_mask)
                        .is_some(),
                    "the split trace must initially hit its primary cache entry"
                );
                cache.commit_page_split_trace(BxPhyAddress::new(0x2000), primary_entry_idx);

                // A TLB remap of the second page calls break_links(); the trace
                // that starts on the first page must no longer be a cache hit.
                cache.break_links();

                assert_eq!(cache.page_split_index[0].ppf, BX_ICACHE_INVALID_PHY_ADDRESS);
                assert!(
                    cache
                        .find_entry(trace_start_paddr, fetch_mode_mask)
                        .is_none(),
                    "the stale split trace must not survive the TLB link break"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[cfg(all(test, feature = "std"))]
mod const_initialiser_tests {
    use super::*;

    /// The icache's arrays are now built from const elements rather than
    /// `core::array::from_fn`, which is not const. Each element must be the
    /// same value the closure produced — a flushed cache whose entries do not
    /// carry the invalid sentinel would serve stale traces on the first lookup.
    #[test]
    fn const_elements_match_the_flushed_state_they_replace() {
        // `BxICache::new()` returns the whole cache by value, and a debug
        // build materialises it on the stack — more than a default test
        // thread holds.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                assert_eq!(BxICacheEntry::INVALID.p_addr, BX_ICACHE_INVALID_PHY_ADDRESS);
                assert_eq!(BxICacheEntry::INVALID.trace_mask, 0);
                assert_eq!(BxICacheEntry::INVALID.tlen, 0);
                assert_eq!(BxICacheEntry::INVALID.mpool_start_idx, 0);

                assert_eq!(PageSplitEntry::EMPTY.ppf, PageSplitEntry::default().ppf);
                assert_eq!(
                    PageSplitEntry::EMPTY.entry_idx,
                    PageSplitEntry::default().entry_idx
                );

                // A zero timestamp can never match `trace_link_time_stamp`,
                // which starts at 1 — that is what makes an unlinked slot
                // unusable.
                assert_eq!(TraceLink::EMPTY.timestamp, 0);
                let cache = BxICache::new();
                assert_eq!(cache.trace_link_time_stamp, 1);
                assert!(
                    cache.trace_links[0]
                        .target(cache.trace_link_time_stamp, 0)
                        .is_none(),
                    "a fresh link slot must not resolve"
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[cfg(all(test, feature = "std"))]
mod power_on_state_tests {
    use super::*;

    /// A freshly constructed CPU must arrive with a FLUSHED icache, not merely
    /// a zeroed one. Zero is a meaningful value for both validity guards:
    /// `find_entry` matches an entry whose `p_addr` equals the fetch address,
    /// so a zeroed entry claims physical address 0; and `TraceLink::target`
    /// matches a link whose timestamp equals `trace_link_time_stamp`, so a
    /// zeroed stamp validates every never-written link. The allocation is
    /// zeroed, so this only holds because construction flushes.
    #[test]
    fn a_constructed_cpu_starts_with_a_flushed_icache() {
        let cpu = crate::cpu::builder::BxCpuBuilder::new().build().unwrap();

        assert_eq!(
            cpu.i_cache.entry[0].p_addr, BX_ICACHE_INVALID_PHY_ADDRESS,
            "a zeroed entry would be served for a fetch at physical address 0"
        );
        assert!(
            cpu.i_cache.find_entry(BxPhyAddress::new(0), 0).is_none(),
            "physical address 0 must not hit an unfilled icache"
        );
        assert_ne!(
            cpu.i_cache.trace_link_time_stamp, 0,
            "a zero stamp is the value every zeroed TraceLink carries"
        );
        assert!(
            cpu.i_cache.trace_links[0]
                .target(cpu.i_cache.trace_link_time_stamp, 0)
                .is_none(),
            "an unwritten trace link must not resolve"
        );
    }
}
