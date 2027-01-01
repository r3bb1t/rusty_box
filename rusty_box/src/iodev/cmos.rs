//! CMOS RAM and Real Time Clock (RTC) Emulation
//!
//! Ported from Bochs `iodev/cmos.cc`.
//!
//! The CMOS/RTC provides:
//! - 64 or 128 bytes of battery-backed CMOS RAM
//! - Real-time clock with date/time (one-second timer)
//! - Periodic interrupt generation (programmable rate from REG_STAT_A)
//! - Update-In-Progress (UIP) 244μs one-shot timer
//! - Alarm functionality
//!
//! ## Timer Architecture (matching Bochs cmos.cc)
//!
//! Three timers drive the RTC:
//!
//! 1. **Periodic timer**: Fires at a programmable rate derived from `REG_STAT_A[3:0]`.
//!    When REG_STAT_B bit 6 (PIE) is set, each fire sets REG_STAT_C bits 7+6
//!    and raises IRQ8.
//!
//! 2. **One-second timer**: Fires every 1,000,000 μs. Increments internal `timeval`
//!    (Unix timestamp). If REG_STAT_B bit 7 (SET) is clear, sets UIP bit in
//!    REG_STAT_A and triggers the 244μs UIP timer.
//!
//! 3. **UIP timer**: 244μs one-shot. When it fires, clears UIP bit, calls
//!    `update_clock()` to copy `timeval` into CMOS date/time registers, and
//!    checks for alarm match (setting REG_STAT_C bits 7+5 and raising IRQ8
//!    if REG_STAT_B bit 5 is set).
//!
//! I/O Ports:
//! - 0x70: CMOS address register (write-only on most machines; reads return 0xFF)
//! - 0x71: CMOS data register

#[cfg(feature = "qemu-state")]
use rusty_box_devices::api::{DeviceCtx, IrqLine};

use super::IoPort;
use crate::pc_system::Repeat;
#[cfg(feature = "qemu-state")]
use crate::qemu_state::{QemuRtcRuntime, RTC_NANOS_PER_SECOND, RtcCaptureFault, RtcState};

#[cfg(feature = "qemu-state")]
mod rtc_bits {
    pub(super) const RTC_UIP: u8 = 0x80;
    pub(super) const RTC_SET: u8 = 0x80;
    pub(super) const RTC_IRQF: u8 = 0x80;
    pub(super) const RTC_PIE: u8 = 0x40;
    pub(super) const RTC_AIE: u8 = 0x20;
    pub(super) const RTC_UIE: u8 = 0x10;
    pub(super) const RTC_PF: u8 = 0x40;
    pub(super) const RTC_AF: u8 = 0x20;
    pub(super) const RTC_UF: u8 = 0x10;
    pub(super) const RTC_INTERRUPT_FLAGS: u8 = RTC_PF | RTC_AF | RTC_UF;
}
#[cfg(feature = "qemu-state")]
use rtc_bits::*;

#[cfg(feature = "std")]
use crate::snapshot::{
    SNAPSHOT_SECTION_VERSION, SnapError, SnapRead, SnapResult, SnapWrite, bounds,
    checked_snapshot_len_add, checked_snapshot_len_mul,
};

/// CMOS I/O port addresses
pub const CMOS_ADDR: IoPort = IoPort::new(0x0070);
pub const CMOS_DATA: IoPort = IoPort::new(0x0071);
/// The extended bank's address and data ports — Bochs cmos.cc, live only
/// with a 256-byte `cmosimage`.
pub const CMOS_EXT_ADDR: IoPort = IoPort::new(0x0072);
pub const CMOS_EXT_DATA: IoPort = IoPort::new(0x0073);

/// CMOS register definitions
pub const REG_SEC: u8 = 0x00;
pub const REG_SEC_ALARM: u8 = 0x01;
pub const REG_MIN: u8 = 0x02;
pub const REG_MIN_ALARM: u8 = 0x03;
pub const REG_HOUR: u8 = 0x04;
pub const REG_HOUR_ALARM: u8 = 0x05;
pub const REG_WEEK_DAY: u8 = 0x06;
pub const REG_MONTH_DAY: u8 = 0x07;
pub const REG_MONTH: u8 = 0x08;
pub const REG_YEAR: u8 = 0x09;
pub const REG_STAT_A: u8 = 0x0A;
pub const REG_STAT_B: u8 = 0x0B;
pub const REG_STAT_C: u8 = 0x0C;
pub const REG_STAT_D: u8 = 0x0D;
pub const REG_DIAGNOSTIC: u8 = 0x0E;
pub const REG_SHUTDOWN: u8 = 0x0F;
pub const REG_EQUIPMENT: u8 = 0x14;
pub const REG_CSUM_HIGH: u8 = 0x2E;
pub const REG_CSUM_LOW: u8 = 0x2F;
/// Century register (aka REG_IBM_CENTURY_BYTE, Bochs cmos.cc)
pub const REG_CENTURY: u8 = 0x32;
/// PS/2-style alternative century register — mirrors REG_CENTURY on writes
/// (Bochs cmos.cc REG_IBM_PS2_CENTURY_BYTE; needed by WinXP per Bochs comment)
pub const REG_IBM_PS2_CENTURY_BYTE: u8 = 0x37;

/// CMOS RAM size (256 bytes: standard 128 + extended 128 via ports 0x72/0x73)
pub const CMOS_SIZE: usize = 256;

/// Convert BCD to binary
fn bcd_to_bin(value: u8, is_binary: bool) -> u8 {
    if is_binary {
        value
    } else {
        ((value >> 4) * 10) + (value & 0x0F)
    }
}

/// Convert binary to BCD
fn bin_to_bcd(value: u8, is_binary: bool) -> u8 {
    if is_binary {
        value
    } else {
        ((value / 10) << 4) | (value % 10)
    }
}

// =============================================================================
// Portable UTC time conversion (Bochs iodev/utctime.h)
//
// Based on `utctime_ext`/`timeutc` with integer arithmetic and no
// per-year/per-day iteration, so it is O(1) regardless of how far `timeval`
// or the broken-down fields are from a sane range. A guest-written date can
// therefore neither stall the host in `update_clock`/`update_timeval` nor
// reach a panic through an out-of-range month or a zero day of month.
// =============================================================================

/// Days elapsed between the start of a month and the start of the year,
/// indexed `[is_leap][month]` (Bochs utctime.h `utctime_ext`/`timeutc`
/// `monthlydays`).
const MONTHLYDAYS: [[i64; 13]; 2] = [
    [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365],
    [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335, 366],
];

/// Broken-down UTC time, mirror of Bochs `struct utctm` (utctime.h).
/// `mon` is 0-based (0 = January); `year` is years since 1900. Bochs uses
/// `Bit16s` for these fields; we use `i64` throughout (per design) since the
/// values here are only ever a handful of register-byte-sized inputs, and
/// the overflow check in `utctime_ext` explicitly reproduces the effect of
/// the narrower Bochs type instead of relying on it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct BrokenTime {
    sec: i64,
    min: i64,
    hour: i64,
    mday: i64,
    mon: i64,
    year: i64,
    wday: i64,
    yday: i64,
}

/// Bochs utctime.h `utctime_ext`: epoch seconds (since 1970-01-01) ->
/// normalized broken-down time. Returns `false` if the resulting year does
/// not fit in the range Bochs's `Bit16s tm_year` could represent (Bochs
/// signals this by returning `NULL`; we reproduce the equivalent bound
/// explicitly since `BrokenTime::year` is `i64`, not a narrow type that
/// would actually truncate).
fn utctime_ext(epoch: i64, t: &mut BrokenTime) -> bool {
    let mut etmp: i64 = epoch;
    let mut eyear: i64 = 2001;

    // Get time of day, then days number based at 2001-01-01 (nearest
    // non-leap start of a 400yr cycle).
    let mut tsec = etmp % 86400;
    etmp /= 86400;
    etmp -= 11323;
    if tsec < 0 {
        etmp -= 1;
        tsec += 86400;
    }

    let sec = tsec % 60;
    tsec /= 60;
    let min = tsec % 60;
    tsec /= 60;
    let hour = tsec;

    let mut wday = (etmp - 6) % 7;
    if wday < 0 {
        wday += 7;
    }

    if etmp < 0 {
        eyear += 400 * (etmp / 146097 - 1);
        etmp %= 146097;
        etmp += 146097;
    }
    eyear += 400 * (etmp / 146097);
    etmp %= 146097;
    // The fourth century has one extra day. Keep it in December of
    // the leap year instead of advancing to a fifth century.
    let centuries = (etmp / 36524).min(3);
    eyear += 100 * centuries;
    etmp -= centuries * 36524;
    eyear += 4 * (etmp / 1461);
    etmp %= 1461;
    while (eyear % 4 != 0) && (etmp >= 365) {
        eyear += 1;
        etmp -= 365;
    }

    // Find out if the year is leap (Bochs does this with Bit8u bitwise
    // tricks on isleap; reproduced with the same boolean result).
    let mut isleap: u8 = 0;
    isleap |= if eyear % 400 == 0 { 2 } else { 0 };
    isleap |= if eyear % 4 == 0 { 1 } else { 0 };
    isleap &= if eyear % 100 == 0 { !1u8 } else { !0u8 };
    let isleap = usize::from(isleap != 0);

    eyear -= 1900;
    // Bochs: `bdt.tm_year = (Bit16s)eyear; if (eyear != bdt.tm_year) return
    // NULL;` — a cast-truncation to Bit16s that fails whenever `eyear` does
    // not fit in that range. Reproduce the same bound directly.
    if !(i64::from(i16::MIN)..=i64::from(i16::MAX)).contains(&eyear) {
        return false;
    }

    let yday = etmp;
    let mut mon: i64 = 0;
    while etmp >= MONTHLYDAYS[isleap][(mon + 1) as usize] {
        mon += 1;
    }
    etmp -= MONTHLYDAYS[isleap][mon as usize];
    let mday = etmp + 1;

    t.sec = sec;
    t.min = min;
    t.hour = hour;
    t.wday = wday;
    t.yday = yday;
    t.mday = mday;
    t.mon = mon;
    t.year = eyear;
    true
}

/// Bochs utctime.h `timeutc`: broken-down (possibly out-of-range) time ->
/// epoch seconds. Normalizes `t` in place via `utctime_ext`. Returns `-1` on
/// failure (resulting year out of the representable range), mirroring
/// `timegm()`/`mktime()` semantics. This is what lets `update_timeval`
/// accept malformed register contents (e.g. month=19, day=0) safely: the
/// out-of-range fields fall out of the integer math below without ever
/// indexing an array by them.
fn timeutc(t: &mut BrokenTime) -> i64 {
    let mut isleap: u8 = 3;

    let mut etmp = t.year;
    let mut tmon = t.mon;

    etmp += tmon / 12;
    tmon %= 12;
    if tmon < 0 {
        etmp -= 1;
        tmon += 12;
    }

    etmp -= 101; // years passed since 2001
    let mut epoch: i64 = 0;
    if etmp < 0 {
        epoch += 146097 * (etmp / 400 - 1);
        etmp %= 400;
        etmp += 400;
    }

    epoch += (etmp / 400) * 146097;
    etmp %= 400;
    isleap &= if etmp == 399 { !0u8 } else { !2u8 };
    epoch += (etmp / 100) * 36524;
    etmp %= 100;
    isleap &= if etmp == 99 { !1u8 } else { !0u8 };
    epoch += (etmp / 4) * 1461;
    etmp %= 4;
    isleap &= if etmp == 3 { !0u8 } else { !1u8 };
    let isleap = usize::from(isleap != 0);
    epoch += etmp * 365;

    // Number of entire days between the current date and 2001-01-01.
    epoch += MONTHLYDAYS[isleap][tmon as usize];
    epoch += t.mday - 1;
    epoch *= 24;
    epoch += t.hour;
    epoch *= 60;
    epoch += t.min;
    epoch *= 60;
    epoch += t.sec;
    epoch += 978_307_200; // seconds between 2001-01-01 and 1970-01-01

    if utctime_ext(epoch, t) { epoch } else { -1 }
}

/// Requested state transition for a fixed CMOS timer owner.
///
/// The device records these transitions while servicing I/O; the machine
/// applies them after the device borrow ends.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CmosTimerAction {
    #[default]
    Unchanged,
    Restart(u64),
    Deactivate,
}

/// Timer-owner changes caused by a CMOS operation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CmosTimerSync {
    pub periodic: CmosTimerAction,
    pub one_second: CmosTimerAction,
    pub uip: CmosTimerAction,
}

impl CmosTimerSync {
    pub const ONE_SECOND_DELAY_USEC: u64 = 1_000_000;
    /// Bochs's update-in-progress interval.
    pub const UIP_DELAY_USEC: u64 = 244;
}

/// Register-derived RTC state applied only after every snapshot section has
/// been restored.  The timer handles are raw saved handles; the PC-system
/// codec validates their owners and preserves their absolute deadlines.
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CmosSnapshotRestoreState {
    pub(crate) periodic_timer_handle: Option<usize>,
    pub(crate) one_second_timer_handle: Option<usize>,
    pub(crate) uip_timer_handle: Option<usize>,
    pub(crate) periodic_period_usec: Option<u64>,
    pub(crate) irq8_level: bool,
}

/// CMOS/RTC Controller (matching Bochs cmos.cc structure)
#[derive(Debug)]
pub struct BxCmosC {
    pub(crate) trace: crate::vec_diag::Counts<3>,
    /// CMOS RAM contents
    pub(crate) ram: [u8; CMOS_SIZE],
    /// Current address register (set by port 0x70 write)
    pub(crate) address: u8,
    /// NMI mask (bit 7 of address port)
    pub(crate) nmi_mask: bool,

    // --- Timer state (Bochs cmos.cc timer architecture) ---
    /// Internal Unix timestamp (seconds since epoch). Incremented by one_second_timer.
    /// Signed (Bochs cmos.cc uses `Bit64s`) — the CMOS clamp range extends
    /// below 1970 (year 0 minimum), and normalization math in
    /// `utctime_ext`/`timeutc` requires signed arithmetic throughout.
    timeval: i64,
    /// Periodic interrupt interval in microseconds (from CRA_change).
    /// `u32::MAX` means disabled.
    periodic_interval_usec: u32,
    /// Fixed-owner handles, registered by the machine and retained for
    /// snapshots/owner validation.
    pub(crate) periodic_timer_handle: Option<usize>,
    pub(crate) one_second_timer_handle: Option<usize>,
    pub(crate) uip_timer_handle: Option<usize>,
    /// Whether timeval was changed while in SET mode (REG_STAT_B bit 7).
    /// When SET mode is exited, update_timeval() is called.
    timeval_change: bool,

    // --- IRQ state ---
    /// IRQ8 enabled (controls whether PIC is signaled) — Bochs cmos.h
    /// enable_irq; the HPET clears it in legacy-replacement mode.
    pub(crate) irq_enabled: bool,
    /// IRQ8 raise pending — set by periodic/alarm timer, consumed by tick_devices
    pub(crate) irq8_pending: bool,
    /// IRQ8 lower pending — set by REG_STAT_C read, consumed by tick_devices
    pub(crate) irq8_lower_pending: bool,
    /// Extended CMOS address register (port 0x0072 write).
    /// Bit 7 is forced on so addresses 0x80-0xFF are accessible.
    /// Matches Bochs cmos.cc `cmos_ext_mem_addr`.
    cmos_ext_mem_addr: u8,
    /// A captured input. Reinitialization never samples a clock.
    time0: crate::RtcEpoch,
    #[cfg(feature = "qemu-state")]
    qemu_rtc: Option<QemuRtcRuntime>,
}

/// Capture the traditional PC local calendar once before construction.
/// Save the resulting epoch to replay without reading the timezone again.
#[cfg(feature = "std")]
pub fn host_local_epoch() -> Result<crate::RtcEpoch, crate::RtcEpochError> {
    let now = crate::RtcEpoch::from_host()?.unix_seconds();
    let local = now
        .checked_add(local_utc_offset_seconds(now))
        .ok_or(crate::RtcEpochError)?;
    Ok(crate::RtcEpoch::from_unix_seconds(local))
}

/// Host UTC offset in seconds (local − UTC) for the current moment, so a
/// `time0: local` seed displays host wall-clock time in the (UTC-encoded) RTC
/// registers — matching Bochs `timeutc(localtime(time(NULL)))`. Any platform
/// error falls back to 0 (UTC), so this can never break RTC init or a boot.
#[cfg(all(feature = "std", windows))]
fn local_utc_offset_seconds(_: i64) -> i64 {
    #[repr(C)]
    struct WinSystemTime {
        _fields: [u16; 8],
    }
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        _standard_name: [u16; 32],
        _standard_date: WinSystemTime,
        standard_bias: i32,
        _daylight_name: [u16; 32],
        _daylight_date: WinSystemTime,
        daylight_bias: i32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTimeZoneInformation(info: *mut TimeZoneInformation) -> u32;
    }
    const TIME_ZONE_ID_INVALID: u32 = 0xFFFF_FFFF;
    const TIME_ZONE_ID_DAYLIGHT: u32 = 2;
    // SAFETY: GetTimeZoneInformation fills the caller-provided struct; kernel32
    // is always linked on Windows.
    let mut tzi: TimeZoneInformation = unsafe { core::mem::zeroed() };
    let rc = unsafe { GetTimeZoneInformation(&mut tzi) };
    if rc == TIME_ZONE_ID_INVALID {
        return 0;
    }
    // Windows: UTC = local + (Bias + seasonal bias), in minutes.
    // local − UTC = −(Bias + seasonal) minutes.
    let seasonal = if rc == TIME_ZONE_ID_DAYLIGHT {
        tzi.daylight_bias
    } else {
        tzi.standard_bias
    };
    -(i64::from(tzi.bias) + i64::from(seasonal)) * 60
}

#[cfg(all(feature = "std", unix))]
fn local_utc_offset_seconds(seconds: i64) -> i64 {
    let now = seconds as libc::time_t;
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    // SAFETY: localtime_r fills `tm` from a valid time_t; the returned pointer
    // is only checked for null (failure).
    let res = unsafe { libc::localtime_r(&now, &mut tm) };
    if res.is_null() {
        return 0;
    }
    // glibc / BSD / macOS: tm_gmtoff is (local − UTC) in seconds.
    tm.tm_gmtoff as i64
}

#[cfg(all(feature = "std", not(any(windows, unix))))]
fn local_utc_offset_seconds(_: i64) -> i64 {
    0
}

impl Default for BxCmosC {
    fn default() -> Self {
        Self::new()
    }
}

impl BxCmosC {
    pub(crate) const ONE_SECOND_TIMER_LOCAL: u16 = 1;
    /// The three scheduler timers the RTC owns — Bochs cmos.cc registers a
    /// periodic timer, a one-second clock tick, and the UIP pre-update pulse.
    pub(crate) const PERIODIC_TIMER_LOCAL: u16 = 0;
    pub(crate) const UIP_TIMER_LOCAL: u16 = 2;

    /// Create a new CMOS/RTC controller
    pub fn new() -> Self {
        let mut cmos = Self {
            trace: Default::default(),
            ram: [0; CMOS_SIZE],
            address: 0,
            nmi_mask: false,
            timeval: 0,
            periodic_interval_usec: u32::MAX,
            periodic_timer_handle: None,
            one_second_timer_handle: None,
            uip_timer_handle: None,
            timeval_change: false,
            irq_enabled: true,
            irq8_pending: false,
            irq8_lower_pending: false,
            cmos_ext_mem_addr: 0x80,
            time0: crate::RtcEpoch::default(),
            #[cfg(feature = "qemu-state")]
            qemu_rtc: None,
        };
        cmos.init_defaults();
        cmos
    }

    /// Set the RTC power-up time source and re-seed the clock registers. Bochs
    /// applies `clock: time0` once at init; the emulator applies it from
    /// EmulatorConfig before the machine runs.
    pub(crate) fn set_time0(&mut self, mode: crate::RtcEpoch) {
        self.time0 = mode;
        self.timeval = mode.unix_seconds();
        self.update_clock();
    }

    /// Initialize default CMOS values
    fn init_defaults(&mut self) {
        // Status Register A: 32.768kHz timebase, default periodic rate
        // 0x26 = divider=010 (32.768kHz), rate=0110 (1024 Hz = ~976μs)
        self.ram[REG_STAT_A as usize] = 0x26;

        // Status Register B: 24-hour mode, binary mode, DST disabled
        // Bit 1 = 24-hour mode, bit 2 = binary (not BCD)
        self.ram[REG_STAT_B as usize] = 0x02;

        // Status Register C: Clear all interrupt flags
        self.ram[REG_STAT_C as usize] = 0x00;

        // Status Register D: RTC valid, battery good
        self.ram[REG_STAT_D as usize] = 0x80;

        // Equipment byte — built up the same way Bochs does it:
        //   cmos.cc init():   |= 0x02 (FPU present)
        //   keyboard.cc init(): |= 0x04 (mouse port on system board)
        //   vgacore.cc init_standard_vga(): &= 0xcf | 0x00 (EGA/VGA display)
        //   No floppy controller: bits 0,6-7 stay 0
        // Final: 0x06 = FPU + mouse port, no floppy, EGA/VGA
        self.ram[REG_EQUIPMENT as usize] = 0x06;

        // Retain the supplied seed across initialization.
        self.timeval = self.time0.unix_seconds();
        self.update_clock();
        // Century and weekday are computed by update_clock() from timeval

        // Base memory: 640KB
        self.ram[0x15] = 0x80;
        self.ram[0x16] = 0x02;

        // Extended memory above 1MB: 31MB (32MB total - 1MB)
        self.ram[0x17] = 0x00;
        self.ram[0x18] = 0x7C; // 31*1024 = 31744 = 0x7C00
        self.ram[0x30] = 0x00;
        self.ram[0x31] = 0x7C;

        // Calculate initial periodic interval
        self.cra_change();

        // Update CMOS checksum
        self.update_checksum();
    }

    /// Initialize the CMOS/RTC.
    pub fn init(&mut self) {
        tracing::debug!("CMOS: Initializing CMOS/RTC");
        #[cfg(feature = "qemu-state")]
        {
            self.qemu_rtc = None;
        }
        self.init_defaults();
    }

    /// Gate the RTC off IRQ8 — Bochs cmos.h enable_irq, driven by the HPET's
    /// legacy-replacement mode (hpet.cc).
    pub(crate) fn enable_irq(&mut self, enabled: bool) {
        self.irq_enabled = enabled;
    }

    /// RTC IRQF remains live when HPET gates the shared IRQ8 wire.
    pub(crate) fn irq_source_asserted(&self) -> bool {
        self.ram[REG_STAT_C as usize] & 0x80 != 0
    }

    /// Return the initial owner state after timer handles have been registered.
    pub(crate) fn timer_sync(&self) -> CmosTimerSync {
        CmosTimerSync {
            periodic: self.periodic_timer_action(),
            one_second: CmosTimerAction::Restart(CmosTimerSync::ONE_SECOND_DELAY_USEC),
            uip: CmosTimerAction::Deactivate,
        }
    }

    /// Reset the CMOS/RTC and report the owner transitions to apply.
    pub fn reset(&mut self) -> CmosTimerSync {
        #[cfg(feature = "qemu-state")]
        if let Some(clock) = &mut self.qemu_rtc {
            // QEMU's reset recalculates the update timer in its current clock
            // domain. The callback has the current wheel reading.
            clock.update = None;
            if self.ram[REG_SHUTDOWN as usize] != 0xFE {
                self.ram[REG_SHUTDOWN as usize] = 0;
            }
            self.ram[REG_STAT_B as usize] &= !(RTC_PIE | RTC_AIE | 0x08);
            self.ram[REG_STAT_C as usize] &= !(RTC_IRQF | RTC_INTERRUPT_FLAGS);
            self.irq_enabled = true;
            self.irq8_pending = false;
            self.irq8_lower_pending = false;
            return CmosTimerSync {
                periodic: CmosTimerAction::Unchanged,
                one_second: CmosTimerAction::Deactivate,
                uip: CmosTimerAction::Restart(0),
            };
        }
        self.address = 0;
        // Bochs cmos.cc reset(): s.irq_enabled = 1. A hardware reset
        // re-enables the RTC IRQ even if HPET legacy mode had cleared the gate.
        self.irq_enabled = true;
        self.nmi_mask = false;
        self.irq8_pending = false;
        self.irq8_lower_pending = false;

        // Bochs cmos.cc reset: RESET affects the following registers:
        //  CRA: no effects
        //  CRB: bits 4,5,6 forced to 0 (UIE/AIE/PIE)
        //  CRC: bits 4,5,6,7 forced to 0
        //  CRD: no effects
        self.ram[REG_STAT_B as usize] &= 0x8F;
        self.ram[REG_STAT_C as usize] = 0x00;

        CmosTimerSync {
            periodic: self.cra_change(),
            one_second: CmosTimerAction::Restart(CmosTimerSync::ONE_SECOND_DELAY_USEC),
            // Bochs leaves an already armed UIP timer alone on reset.
            uip: CmosTimerAction::Unchanged,
        }
    }

    // =========================================================================
    // Timer handlers (matching Bochs cmos.cc)
    // =========================================================================

    /// Recalculate periodic ownership from REG_STAT_A (Bochs `CRA_change`).
    fn cra_change(&mut self) -> CmosTimerAction {
        let nibble = self.ram[REG_STAT_A as usize] & 0x0F;
        let dcc = (self.ram[REG_STAT_A as usize] >> 4) & 0x07;

        if nibble == 0 || (dcc & 0x06) == 0 {
            self.periodic_interval_usec = u32::MAX;
        } else {
            // Values 0001b and 0010b are the same as 1000b and 1001b.
            let effective_nibble = if nibble <= 2 { nibble + 7 } else { nibble };
            self.periodic_interval_usec =
                (1_000_000.0f64 / (32768.0f64 / ((1u32 << (effective_nibble - 1)) as f64))) as u32;
        }

        self.periodic_timer_action()
    }

    /// Relative delay for the periodic fixed owner, if PIE and the divider
    /// chain currently permit periodic interrupts.
    pub(crate) fn periodic_deadline_usec(&self) -> Option<u64> {
        if self.ram[REG_STAT_B as usize] & 0x40 != 0 && self.periodic_interval_usec != u32::MAX {
            Some(self.periodic_interval_usec as u64)
        } else {
            None
        }
    }

    fn periodic_timer_action(&self) -> CmosTimerAction {
        self.periodic_deadline_usec()
            .map(CmosTimerAction::Restart)
            .unwrap_or(CmosTimerAction::Deactivate)
    }

    /// Periodic fixed-owner callback (Bochs `periodic_timer`).
    pub(crate) fn periodic_timer(&mut self) {
        if self.ram[REG_STAT_B as usize] & 0x40 != 0 {
            self.ram[REG_STAT_C as usize] |= 0xC0; // IRQF + PF (bits 7,6)
            if self.irq_enabled {
                self.irq8_pending = true;
            }
        }
    }

    /// One-second fixed-owner callback.
    ///
    /// Returns whether the machine must arm the UIP owner for exactly
    /// `CmosTimerSync::UIP_DELAY_USEC`.
    pub(crate) fn one_second_timer(&mut self) -> bool {
        // Divider chain reset — RTC stopped.
        if (self.ram[REG_STAT_A as usize] & 0x60) == 0x60 {
            return false;
        }

        // A restored signed timestamp can be at either numeric limit.
        // Keep the guest-visible copy unchanged until the UIP callback.
        self.timeval = self.calendar_seconds(i128::from(self.timeval) + 1);

        // Don't update the CMOS user copy of time/date in SET mode.
        if self.ram[REG_STAT_B as usize] & 0x80 != 0 {
            return false;
        }

        self.ram[REG_STAT_A as usize] |= 0x80;
        true
    }

    /// UIP fixed-owner callback (Bochs `uip_timer`).
    pub(crate) fn uip_timer(&mut self) {
        // Clear UIP bit
        self.ram[REG_STAT_A as usize] &= !0x80;

        // Update CMOS registers from timeval
        self.update_clock();

        // Bochs cmos.cc uip_timer: the Update-Ended flag (UF, bit 4 of
        // Status C) is only set together with IRQF when Update-Ended
        // Interrupt Enable (UIE, bit 4 of Status B) is set — NOT
        // unconditionally on every update cycle.
        if self.ram[REG_STAT_B as usize] & 0x10 != 0 {
            self.ram[REG_STAT_C as usize] |= 0x90; // IRQF + UF
            if self.irq_enabled {
                self.irq8_pending = true;
            }
        }

        // Check alarm match
        self.check_alarm();
    }

    /// Check if current time matches alarm registers (Bochs cmos.cc)
    fn check_alarm(&mut self) {
        let _is_binary = (self.ram[REG_STAT_B as usize] & 0x04) != 0;

        // Alarm registers: "don't care" values (0xC0-0xFF in BCD, or >= 0xC0 in binary)
        let sec_match = self.ram[REG_SEC_ALARM as usize] >= 0xC0
            || self.ram[REG_SEC_ALARM as usize] == self.ram[REG_SEC as usize];
        let min_match = self.ram[REG_MIN_ALARM as usize] >= 0xC0
            || self.ram[REG_MIN_ALARM as usize] == self.ram[REG_MIN as usize];
        let hour_match = self.ram[REG_HOUR_ALARM as usize] >= 0xC0
            || self.ram[REG_HOUR_ALARM as usize] == self.ram[REG_HOUR as usize];

        if sec_match && min_match && hour_match {
            // Bochs cmos.cc uip_timer: the Alarm Flag (AF, bit 5 of Status
            // C) is only set together with IRQF when Alarm Interrupt
            // Enable (AIE, bit 5 of Status B) is set.
            if self.ram[REG_STAT_B as usize] & 0x20 != 0 {
                self.ram[REG_STAT_C as usize] |= 0xA0; // IRQF + AF
                if self.irq_enabled {
                    self.irq8_pending = true;
                }
            }
        }
    }

    fn calendar_epoch_range(is_binary: bool) -> (i128, i128) {
        // Bochs cmos.cc update_clock: clamp timeval into the representable
        // range before decoding it, wrapping like a simple overflow — years
        // 0000..=9999 in BCD mode, 0000..=25599 in binary mode. Wide
        // arithmetic wraps even extreme signed seconds in constant time.
        const MINTVALSET: i128 = -62_167_219_200; // year 0000-01-01
        const MAXTVALSET_BCD: i128 = 253_402_300_799; // year 9999-12-31 23:59:59
        const MAXTVALSET_BIN: i128 = 745_690_751_999; // year 25599-12-31 23:59:59
        let last = if is_binary {
            MAXTVALSET_BIN
        } else {
            MAXTVALSET_BCD
        };
        (MINTVALSET, last)
    }

    #[cfg(feature = "qemu-state")]
    pub(crate) fn calendar_epoch_fits(seconds: i64, binary: bool) -> bool {
        let (first, last) = Self::calendar_epoch_range(binary);
        (first..=last).contains(&i128::from(seconds))
    }

    fn calendar_seconds(&self, seconds: i128) -> i64 {
        let is_binary = (self.ram[REG_STAT_B as usize] & 0x04) != 0;
        let (first, last) = Self::calendar_epoch_range(is_binary);
        if (first..=last).contains(&seconds) {
            return seconds as i64;
        }
        let width = last - first + 1;
        (first + (seconds - first).rem_euclid(width)) as i64
    }

    /// Update CMOS date/time registers from internal timeval
    /// (Bochs cmos.cc update_clock)
    fn update_clock(&mut self) {
        let is_binary = (self.ram[REG_STAT_B as usize] & 0x04) != 0;
        let is_24hour = (self.ram[REG_STAT_B as usize] & 0x02) != 0;
        self.timeval = self.calendar_seconds(i128::from(self.timeval));

        // Bochs cmos.cc update_clock: `time_calendar = utctime(&s.timeval);`
        let mut bt = BrokenTime::default();
        // timeval is clamped into a range whose years fit comfortably
        // within utctime_ext's overflow bound, so this cannot fail.
        let decoded = utctime_ext(self.timeval, &mut bt);
        debug_assert!(
            decoded,
            "cmos update_clock: clamped timeval failed to decode"
        );
        if !decoded {
            return;
        }

        // update seconds / minutes
        self.ram[REG_SEC as usize] = bin_to_bcd(bt.sec as u8, is_binary);
        self.ram[REG_MIN as usize] = bin_to_bcd(bt.min as u8, is_binary);

        // update hours
        if is_24hour {
            self.ram[REG_HOUR as usize] = bin_to_bcd(bt.hour as u8, is_binary);
        } else {
            let mut hour = bt.hour;
            let pm = if hour > 11 { 0x80u8 } else { 0x00u8 };
            if hour > 11 {
                hour -= 12;
            }
            if hour == 0 {
                hour = 12;
            }
            self.ram[REG_HOUR as usize] = bin_to_bcd(hour as u8, is_binary) | pm;
        }

        // update day of the week (0..6 -> 1..7)
        self.ram[REG_WEEK_DAY as usize] = bin_to_bcd((bt.wday + 1) as u8, is_binary);

        // update day of the month
        self.ram[REG_MONTH_DAY as usize] = bin_to_bcd(bt.mday as u8, is_binary);

        // update month (0..11 -> 1..12)
        self.ram[REG_MONTH as usize] = bin_to_bcd((bt.mon + 1) as u8, is_binary);

        // Split the calendar year, since years relative to 1900 can be negative.
        let year = bt.year + 1900;
        self.ram[REG_YEAR as usize] = bin_to_bcd((year % 100) as u8, is_binary);
        self.ram[REG_CENTURY as usize] = bin_to_bcd((year / 100) as u8, is_binary);

        // Bochs cmos.cc update_clock: some BIOSes also use reg 0x37 for the
        // century byte (critical for WinXP per Bochs comment) — mirror it.
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_timing() {
            return;
        }
        self.ram[REG_IBM_PS2_CENTURY_BYTE as usize] = self.ram[REG_CENTURY as usize];
    }

    /// Convert CMOS date/time registers back to timeval
    /// Called when exiting SET mode, or immediately on a non-SET-mode write
    /// (Bochs cmos.cc update_timeval)
    fn update_timeval(&mut self) {
        let is_binary = (self.ram[REG_STAT_B as usize] & 0x04) != 0;
        let is_24hour = (self.ram[REG_STAT_B as usize] & 0x02) != 0;

        let mut bt = BrokenTime::default();

        // update seconds / minutes
        bt.sec = bcd_to_bin(self.ram[REG_SEC as usize], is_binary) as i64;
        bt.min = bcd_to_bin(self.ram[REG_MIN as usize], is_binary) as i64;

        // update hours
        if is_24hour {
            bt.hour = bcd_to_bin(self.ram[REG_HOUR as usize], is_binary) as i64;
        } else {
            let pm_flag = self.ram[REG_HOUR as usize] & 0x80;
            let mut val_bin = bcd_to_bin(self.ram[REG_HOUR as usize] & 0x7F, is_binary) as i64;
            if val_bin < 12 && pm_flag > 0 {
                val_bin += 12;
            } else if val_bin == 12 && pm_flag == 0 {
                val_bin = 0;
            }
            bt.hour = val_bin;
        }

        // update day of the month
        bt.mday = bcd_to_bin(self.ram[REG_MONTH_DAY as usize], is_binary) as i64;

        // update month (register is 1..12 -> BrokenTime is 0..11; may be
        // out of range for a malformed guest write, e.g. 0 or >=14 — that
        // is fine, timeutc()/utctime_ext() normalize it without indexing
        // anything by the raw value)
        bt.mon = bcd_to_bin(self.ram[REG_MONTH as usize], is_binary) as i64 - 1;

        // update year
        let mut val_yr = bcd_to_bin(self.ram[REG_CENTURY as usize], is_binary) as i64;
        val_yr = (val_yr - 19) * 100;
        val_yr += bcd_to_bin(self.ram[REG_YEAR as usize], is_binary) as i64;
        bt.year = val_yr;

        // Bochs cmos.cc update_timeval: `s.timeval = timeutc(&time_calendar);`
        self.timeval = timeutc(&mut bt);
    }

    // =========================================================================
    // I/O port handlers
    // =========================================================================

    /// Set the current time (convenience for configuration)
    pub fn set_time(&mut self, sec: u8, min: u8, hour: u8, day: u8, month: u8, year: u8) {
        let is_binary = (self.ram[REG_STAT_B as usize] & 0x04) != 0;

        self.ram[REG_SEC as usize] = bin_to_bcd(sec, is_binary);
        self.ram[REG_MIN as usize] = bin_to_bcd(min, is_binary);
        self.ram[REG_HOUR as usize] = bin_to_bcd(hour, is_binary);
        self.ram[REG_MONTH_DAY as usize] = bin_to_bcd(day, is_binary);
        self.ram[REG_MONTH as usize] = bin_to_bcd(month, is_binary);
        self.ram[REG_YEAR as usize] = bin_to_bcd(year, is_binary);

        // Sync timeval from registers
        self.update_timeval();
    }

    /// Update the CMOS checksum
    fn update_checksum(&mut self) {
        let mut sum: u16 = 0;
        for i in 0x10..0x2E {
            sum = sum.wrapping_add(self.ram[i] as u16);
        }
        self.ram[REG_CSUM_HIGH as usize] = (sum >> 8) as u8;
        self.ram[REG_CSUM_LOW as usize] = (sum & 0xFF) as u8;
    }

    /// Read from CMOS I/O port (Bochs cmos.cc)
    pub fn read(&mut self, port: IoPort, _io_len: u8) -> u32 {
        match port {
            CMOS_ADDR | CMOS_EXT_ADDR => {
                // Port 0x70/0x72 is write-only on most machines (Bochs cmos.cc)
                0xFF
            }
            CMOS_EXT_DATA => {
                // Bochs cmos.cc — extended CMOS data port
                self.ram[self.cmos_ext_mem_addr as usize] as u32
            }
            CMOS_DATA => {
                let addr = (self.address & 0x7F) as usize;
                let value = match addr as u8 {
                    REG_STAT_A => {
                        self.trace.count(0);
                        if self.ram[addr] & 0x80 != 0 {
                            self.trace.count(1);
                        }
                        // UIP bit is dynamically maintained by timers
                        self.ram[addr]
                    }
                    0x00 => {
                        self.trace.count(2);
                        self.ram[addr]
                    }
                    REG_STAT_C => {
                        // Reading Status C clears all interrupt flags and lowers IRQ8
                        // (Bochs cmos.cc)
                        let val = self.ram[addr];
                        self.ram[addr] = 0x00;
                        if self.irq_enabled {
                            self.irq8_lower_pending = true;
                        }
                        val
                    }
                    REG_SHUTDOWN => {
                        let val = self.ram[addr];
                        tracing::debug!(
                            "CMOS: Read shutdown status [{:#04x}] = {:#04x}",
                            addr,
                            val
                        );
                        val
                    }
                    _ => {
                        if addr < CMOS_SIZE {
                            self.ram[addr]
                        } else {
                            0xFF
                        }
                    }
                };
                value as u32
            }
            _ => {
                tracing::warn!("CMOS: Unknown read port {:#06x}", port);
                0xFF
            }
        }
    }

    /// Write to CMOS I/O port and return resulting fixed-owner transitions.
    pub fn write(&mut self, port: IoPort, value: u32, _io_len: u8) -> CmosTimerSync {
        let value = value as u8;
        let mut sync = CmosTimerSync::default();
        match port {
            CMOS_ADDR => {
                // Bochs cmos.cc — standard CMOS address port
                self.nmi_mask = (value & 0x80) != 0;
                self.address = value & 0x7F;
            }
            CMOS_EXT_ADDR => {
                // Bochs cmos.cc — extended CMOS address port
                self.cmos_ext_mem_addr = value | 0x80;
            }
            CMOS_EXT_DATA => {
                // Bochs cmos.cc — extended CMOS data port
                self.ram[self.cmos_ext_mem_addr as usize] = value;
            }
            CMOS_DATA => {
                let addr = (self.address & 0x7F) as usize;

                match addr as u8 {
                    REG_STAT_A => {
                        // Bits 0-6 are writable, bit 7 (UIP) is read-only
                        self.ram[addr] = (self.ram[addr] & 0x80) | (value & 0x7F);

                        // Bochs calls CRA_change unconditionally on every
                        // Status-A write, restarting the periodic owner.
                        sync.periodic = self.cra_change();
                    }
                    REG_STAT_B => {
                        let old_val = self.ram[addr];

                        // Bochs cmos.cc: bit 3 always forced to 0
                        // (square wave output not supported)
                        let new_val = value & !0x08;

                        // Bochs cmos.cc: setting bit 7 clears bit 4
                        // (entering SET mode clears update-ended interrupt)
                        let new_val = if new_val & 0x80 != 0 {
                            new_val & !0x10
                        } else {
                            new_val
                        };

                        self.ram[addr] = new_val;

                        // Bochs cmos.cc: If 12/24-hour or binary/BCD mode changed,
                        // update clock registers
                        if (old_val ^ new_val) & 0x06 != 0 {
                            self.update_clock();
                        }

                        // Bochs cmos.cc write REG_STAT_B: on a PIE transition,
                        // 0->1 arms the periodic owner iff the STAT_A rate nibble
                        // is non-zero — checking ONLY the nibble, not the divider
                        // chain. So a running rate with the oscillator disabled
                        // (dcc in {0,1}) still arms the timer with the stored
                        // interval (u32::MAX usec ~= 71.6 min), reproducing Bochs's
                        // phantom-periodic quirk; 1->0 deactivates. For a live
                        // divider the interval is a real value and this is
                        // byte-identical to periodic_timer_action().
                        if (old_val ^ new_val) & 0x40 != 0 {
                            sync.periodic = if new_val & 0x40 != 0 {
                                if self.ram[REG_STAT_A as usize] & 0x0F != 0 {
                                    CmosTimerAction::Restart(self.periodic_interval_usec as u64)
                                } else {
                                    // nibble == 0: Bochs makes no activate_timer
                                    // call; the periodic owner is already inactive
                                    // (PIE was 0), so leave it unchanged.
                                    CmosTimerAction::Unchanged
                                }
                            } else {
                                CmosTimerAction::Deactivate
                            };
                        }

                        // Bochs cmos.cc: Exiting SET mode (bit 7: 1→0)
                        if (old_val & 0x80) != 0 && (new_val & 0x80) == 0 && self.timeval_change {
                            self.update_timeval();
                            self.timeval_change = false;
                        }
                    }
                    REG_STAT_C | REG_STAT_D => {
                        // Read-only registers — writes ignored
                    }
                    // Time registers: in SET mode, defer the timeval sync
                    // (mark timeval_change) until SET mode is exited;
                    // otherwise apply it immediately (Bochs cmos.cc write:
                    // `if (reg[STAT_B] & 0x80) timeval_change=1; else
                    // update_timeval();`).
                    REG_SEC
                    | REG_MIN
                    | REG_HOUR
                    | REG_WEEK_DAY
                    | REG_MONTH_DAY
                    | REG_MONTH
                    | REG_YEAR
                    | REG_CENTURY
                    | REG_IBM_PS2_CENTURY_BYTE => {
                        if addr < CMOS_SIZE {
                            self.ram[addr] = value;

                            // Bochs cmos.cc write: PS/2 BIOSes also use
                            // 0x37 for the century byte; mirror writes to
                            // 0x37 into the canonical 0x32 register.
                            if addr as u8 == REG_IBM_PS2_CENTURY_BYTE {
                                self.ram[REG_CENTURY as usize] = value;
                            }

                            if self.ram[REG_STAT_B as usize] & 0x80 != 0 {
                                self.timeval_change = true;
                            } else {
                                self.update_timeval();
                            }
                        }
                    }
                    _ => {
                        if addr < CMOS_SIZE {
                            self.ram[addr] = value;
                            // Bochs cmos.cc write: the checksum is never
                            // recomputed from an I/O write — only by
                            // explicit calls like set_memory_size() /
                            // configure_disk_geometry() at setup time.
                        }
                    }
                }
            }
            _ => {
                tracing::warn!(
                    "CMOS: Unknown write port {:#06x} value={:#04x}",
                    port,
                    value
                );
            }
        }
        sync
    }

    #[inline]
    const fn timer_key(local: u16) -> rusty_box_devices::api::TimerKey {
        rusty_box_devices::api::TimerKey {
            device: rusty_box_devices::api::DeviceKind::Cmos,
            local,
        }
    }

    /// Apply a timer plan produced by a register write.
    ///
    /// The periodic and one-second timers are continuous (Bochs cmos.cc
    /// activate_timer with continuous = 1); the UIP pulse is a one-shot.
    fn apply_timer_sync(ctx: &mut rusty_box_devices::api::DeviceCtx<'_>, sync: CmosTimerSync) {
        for (local, action, repeat) in [
            (Self::PERIODIC_TIMER_LOCAL, sync.periodic, Repeat::Periodic),
            (
                Self::ONE_SECOND_TIMER_LOCAL,
                sync.one_second,
                Repeat::Periodic,
            ),
            (Self::UIP_TIMER_LOCAL, sync.uip, Repeat::Once),
        ] {
            let key = Self::timer_key(local);
            match (action, repeat) {
                (CmosTimerAction::Unchanged, _) => {}
                (CmosTimerAction::Restart(delay), Repeat::Periodic) => {
                    ctx.timers.arm_periodic_usec(key, delay)
                }
                (CmosTimerAction::Restart(delay), Repeat::Once) => {
                    ctx.timers.arm_oneshot_usec(key, delay)
                }
                (CmosTimerAction::Deactivate, _) => ctx.timers.cancel(key),
            }
        }
    }

    /// Deliver the IRQ8 transition a read or timer fire produced. Bochs
    /// cmos.cc lowers on a status-register read and raises when an enabled
    /// interrupt condition latches.
    fn drain_irq8(&mut self, ctx: &mut rusty_box_devices::api::DeviceCtx<'_>) {
        if self.check_irq8_lower() {
            ctx.irq.lower(rusty_box_devices::api::IrqLine(8));
        }
        if self.check_irq8() {
            ctx.irq.raise(rusty_box_devices::api::IrqLine(8));
        }
    }

    pub fn check_irq8(&mut self) -> bool {
        let pending = self.irq8_pending;
        self.irq8_pending = false;
        pending
    }

    /// Check and clear IRQ8 lower pending flag (set on REG_STAT_C read)
    #[inline]
    pub fn check_irq8_lower(&mut self) -> bool {
        let pending = self.irq8_lower_pending;
        self.irq8_lower_pending = false;
        pending
    }

    // =========================================================================
    // Configuration helpers
    // =========================================================================

    /// Configure memory size in CMOS from total RAM bytes.
    /// Matches Bochs devices.cc exactly.
    ///
    /// Sets CMOS registers:
    /// - 0x15-0x16: Base memory (640 KB)
    /// - 0x17-0x18, 0x30-0x31: Extended memory 1MB-65MB (KB, capped at 0xFC00)
    /// - 0x34-0x35: Extended memory above 16MB (64KB blocks, capped at 0xBF00)
    /// - 0x5b-0x5d: Memory above 4GB in 64KB units (QEMU-compatible extension)
    pub fn set_memory_size_from_bytes(&mut self, total_bytes: u64) {
        const BASE_MEMORY_IN_K: u16 = 640;

        // Base memory: always 640 KB
        self.ram[0x15] = (BASE_MEMORY_IN_K & 0xFF) as u8;
        self.ram[0x16] = ((BASE_MEMORY_IN_K >> 8) & 0xFF) as u8;

        // Extended memory above 1MB (in KB), capped at 0xFC00 (63 MB)
        // Bochs devices.cc
        let memory_in_k = total_bytes / 1024;
        let extended_memory_in_k = if memory_in_k > 1024 {
            (memory_in_k - 1024).min(0xFC00)
        } else {
            0
        };
        self.ram[0x17] = (extended_memory_in_k & 0xFF) as u8;
        self.ram[0x18] = ((extended_memory_in_k >> 8) & 0xFF) as u8;
        self.ram[0x30] = (extended_memory_in_k & 0xFF) as u8;
        self.ram[0x31] = ((extended_memory_in_k >> 8) & 0xFF) as u8;

        // Extended memory above 16MB (in 64KB blocks), capped at 0xBF00
        // Bochs devices.cc
        let extended_memory_in_64k = if memory_in_k > 16384 {
            ((memory_in_k - 16384) / 64).min(0xBF00)
        } else {
            0
        };
        self.ram[0x34] = (extended_memory_in_64k & 0xFF) as u8;
        self.ram[0x35] = ((extended_memory_in_64k >> 8) & 0xFF) as u8;

        // Memory above 4GB via QEMU-compatible CMOS extension (registers 0x5b-0x5d).
        // For configurations with a 3GB-4GB PCI MMIO hole, RAM above 3GB is remapped
        // above 4GB, so the threshold is 3GB (0xC000_0000), not 4GB.
        let memory_above_4gb = if total_bytes > 0xC000_0000 {
            total_bytes - 0xC000_0000
        } else {
            0
        };
        let memory_above_4gb_in_64k = memory_above_4gb >> 16;
        self.ram[0x5B] = (memory_above_4gb_in_64k & 0xFF) as u8;
        self.ram[0x5C] = ((memory_above_4gb_in_64k >> 8) & 0xFF) as u8;
        self.ram[0x5D] = ((memory_above_4gb_in_64k >> 16) & 0xFF) as u8;

        self.update_checksum();
    }

    /// Configure full hard drive geometry in CMOS (matching Bochs harddrv.cc)
    ///
    /// Sets drive type byte (0x12) plus extended geometry registers:
    /// - Drive 0: registers 0x19, 0x1B-0x23
    /// - Drive 1: registers 0x1A, 0x24-0x2C
    pub fn configure_disk_geometry(&mut self, drive: u8, cylinders: u16, heads: u8, spt: u8) {
        if drive == 0 {
            // Flag drive type as 0xF (extended), upper nibble of 0x12
            self.ram[0x12] = (self.ram[0x12] & 0x0F) | 0xF0;
            // User-definable type
            self.ram[0x19] = 47;
            // Cylinders (low, high)
            self.ram[0x1B] = (cylinders & 0xFF) as u8;
            self.ram[0x1C] = (cylinders >> 8) as u8;
            // Heads
            self.ram[0x1D] = heads;
            // Write precompensation cylinder (0xFFFF = -1 = none)
            self.ram[0x1E] = 0xFF;
            self.ram[0x1F] = 0xFF;
            // Control byte: bit 7,6 always set; bit 3 = heads > 8
            self.ram[0x20] = 0xC0 | if heads > 8 { 0x08 } else { 0 };
            // Landing zone = cylinders
            self.ram[0x21] = self.ram[0x1B];
            self.ram[0x22] = self.ram[0x1C];
            // Sectors per track
            self.ram[0x23] = spt;
        } else if drive == 1 {
            // Flag drive type as 0xF (extended), lower nibble of 0x12
            self.ram[0x12] = (self.ram[0x12] & 0xF0) | 0x0F;
            self.ram[0x1A] = 47;
            self.ram[0x24] = (cylinders & 0xFF) as u8;
            self.ram[0x25] = (cylinders >> 8) as u8;
            self.ram[0x26] = heads;
            self.ram[0x27] = 0xFF;
            self.ram[0x28] = 0xFF;
            self.ram[0x29] = 0xC0 | if heads > 8 { 0x08 } else { 0 };
            self.ram[0x2A] = self.ram[0x24];
            self.ram[0x2B] = self.ram[0x25];
            self.ram[0x2C] = spt;
        }
        self.update_checksum();
    }

    /// Configure floppy drive types in CMOS (matching Bochs floppy.cc / cmos.cc init)
    ///
    /// drive_type: 0=none, 1=360K, 2=1.2M, 3=720K, 4=1.44M, 5=2.88M
    /// Sets CMOS 0x10 (floppy types) and updates equipment byte (0x14).
    ///
    /// Ported ahead of its device: Bochs floppy.cc is the only caller of this
    /// CMOS write and the floppy controller is not ported yet, so nothing in
    /// this tree reaches it.
    #[allow(dead_code)]
    pub fn set_floppy_config(&mut self, drive_a_type: u8, drive_b_type: u8) {
        // CMOS 0x10: high nibble = drive A type, low nibble = drive B type
        self.ram[0x10] = (drive_a_type << 4) | (drive_b_type & 0x0F);

        // CMOS 0x14 equipment byte floppy bits:
        //   bit 0: floppy controller present
        //   bits 7-6: number of floppy drives - 1 (0=1 drive, 1=2 drives)
        let num_drives = match (drive_a_type > 0, drive_b_type > 0) {
            (false, _) => 0u8,
            (true, false) => 1,
            (true, true) => 2,
        };
        if num_drives == 0 {
            // No drives: clear floppy present bit and drive count
            self.ram[REG_EQUIPMENT as usize] &= 0x3E; // clear bits 0, 7-6
        } else {
            // Floppy installed (bit 0) + (num_drives-1) in bits 7-6
            let drive_bits = ((num_drives - 1) & 0x03) << 6;
            self.ram[REG_EQUIPMENT as usize] =
                (self.ram[REG_EQUIPMENT as usize] & 0x3E) | drive_bits | 0x01;
        }

        self.update_checksum();
    }

    /// Configure boot sequence in CMOS
    ///
    /// Sets both the legacy (0x2D) and ELTORITO (0x3D, 0x38) boot sequence registers.
    /// Boot device codes for ELTORITO: 0=none, 1=floppy, 2=hard disk, 3=cdrom
    pub fn set_boot_sequence(&mut self, first: u8, second: u8, third: u8) {
        // Legacy register 0x2D bit 5: 0=boot C: then A:, 1=boot A: then C:
        if first == 1 {
            // First boot is floppy → set bit 5
            self.ram[0x2D] |= 0x20;
        } else {
            // First boot is hard disk or other → clear bit 5
            self.ram[0x2D] &= !0x20;
        }

        // ELTORITO boot sequence registers (used by BIOS-bochs-latest)
        // 0x3D: low nibble = 1st boot device, high nibble = 2nd boot device
        self.ram[0x3D] = first | (second << 4);
        // 0x38: high nibble = 3rd boot device, low nibble = signature check flag
        self.ram[0x38] = (self.ram[0x38] & 0x0F) | (third << 4);

        self.update_checksum();
    }
}

#[cfg(feature = "std")]
impl crate::snapshot::SnapshotSection for BxCmosC {
    type Fault = crate::snapshot::PcSnapshotFault;
    type Restored = ();

    const TAG: rusty_box_core::snap::SectionTag =
        rusty_box_core::snap::SectionTag::new(crate::snapshot::SEC_CMOS);

    /// Exact length of the versioned CMOS v3 section payload.
    fn snapshot_len(&self) -> SnapResult<rusty_box_core::snap::SectionLength> {
        let len = (|| -> SnapResult<u64> {
            let ram_len = u64::try_from(CMOS_SIZE).map_err(|_| {
                SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
                    crate::snapshot::CmosSnapshotFault::RAMLengthDoesNotFitU64,
                ))
            })?;
            if ram_len > bounds::MAX_SNAPSHOT_SECTION_LEN {
                return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
                    crate::snapshot::CmosSnapshotFault::RAMExceedsBound,
                )));
            }
            let len = checked_snapshot_len_add(4, ram_len)?;
            let len = checked_snapshot_len_add(len, 1)?; // standard address
            let len = checked_snapshot_len_add(len, 1)?; // NMI mask
            let len = checked_snapshot_len_add(len, 8)?; // timeval
            let len = checked_snapshot_len_add(len, 4)?; // periodic interval
            let len = checked_snapshot_len_add(len, 3)?; // handle presence bits
            let len = checked_snapshot_len_add(len, 1)?; // timeval change
            let len = checked_snapshot_len_add(len, 3)?; // IRQ state
            let len = checked_snapshot_len_add(len, 1)?; // extended address
            let handle_count = [
                self.periodic_timer_handle,
                self.one_second_timer_handle,
                self.uip_timer_handle,
            ]
            .iter()
            .filter(|handle| handle.is_some())
            .count();
            let handle_len = checked_snapshot_len_mul(
                u64::try_from(handle_count).map_err(|_| {
                    SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
                        crate::snapshot::CmosSnapshotFault::TimerCountDoesNotFitU64,
                    ))
                })?,
                8,
            )?;
            Ok(checked_snapshot_len_add(len, handle_len)?)
        })()?;
        Ok(rusty_box_core::snap::SectionLength::new(len))
    }

    /// Stream every mutable RTC register and timer-owner reference.  Live
    /// port registrations and host resources are intentionally not encoded.
    fn save<W: SnapWrite>(&self, writer: &mut W) -> SnapResult<(), W::Error> {
        #[cfg(feature = "qemu-state")]
        if self.uses_qemu_timing() {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
                crate::snapshot::CmosSnapshotFault::QemuClockAnchorUnsupported,
            )));
        }
        validate_cmos_snapshot(
            &self.ram,
            self.address,
            self.cmos_ext_mem_addr,
            self.timeval_change,
            self.periodic_interval_usec,
        )
        .map_err(crate::snapshot::SnapError::with_transport)?;
        writer.write_u32(SNAPSHOT_SECTION_VERSION)?;
        writer.write_bytes(&self.ram)?;
        writer.write_u8(self.address)?;
        writer.write_bool(self.nmi_mask)?;
        writer.write_i64(self.timeval)?;
        writer.write_u32(self.periodic_interval_usec)?;
        write_cmos_snapshot_handle(writer, self.periodic_timer_handle)?;
        write_cmos_snapshot_handle(writer, self.one_second_timer_handle)?;
        write_cmos_snapshot_handle(writer, self.uip_timer_handle)?;
        writer.write_bool(self.timeval_change)?;
        writer.write_bool(self.irq_enabled)?;
        writer.write_bool(self.irq8_pending)?;
        writer.write_bool(self.irq8_lower_pending)?;
        Ok(writer.write_u8(self.cmos_ext_mem_addr)?)
    }

    /// Restore mutable RTC state without registering timers or raising/lowering
    /// IRQ8.  The machine validates the raw timer handles against its restored
    /// owner table and applies the final level only after full restoration.
    fn restore<R: SnapRead>(&mut self, reader: &mut R) -> SnapResult<(), R::Error> {
        if reader.read_u32()? != SNAPSHOT_SECTION_VERSION {
            return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
                crate::snapshot::CmosSnapshotFault::UnsupportedCMOSSectionVersion,
            )));
        }

        let mut ram = [0u8; CMOS_SIZE];
        reader.read_bytes(&mut ram)?;
        let address = reader.read_u8()?;
        let nmi_mask = reader.read_bool()?;
        let timeval = reader.read_i64()?;
        let periodic_interval_usec = reader.read_u32()?;
        let periodic_timer_handle = read_cmos_snapshot_handle(reader)?;
        let one_second_timer_handle = read_cmos_snapshot_handle(reader)?;
        let uip_timer_handle = read_cmos_snapshot_handle(reader)?;
        let timeval_change = reader.read_bool()?;
        let irq_enabled = reader.read_bool()?;
        let irq8_pending = reader.read_bool()?;
        let irq8_lower_pending = reader.read_bool()?;
        let cmos_ext_mem_addr = reader.read_u8()?;

        validate_cmos_snapshot(
            &ram,
            address,
            cmos_ext_mem_addr,
            timeval_change,
            periodic_interval_usec,
        )
        .map_err(crate::snapshot::SnapError::with_transport)?;

        self.ram = ram;
        self.address = address;
        self.nmi_mask = nmi_mask;
        self.timeval = timeval;
        self.periodic_interval_usec = periodic_interval_usec;
        self.periodic_timer_handle = periodic_timer_handle;
        self.one_second_timer_handle = one_second_timer_handle;
        self.uip_timer_handle = uip_timer_handle;
        self.timeval_change = timeval_change;
        self.irq_enabled = irq_enabled;
        self.irq8_pending = irq8_pending;
        self.irq8_lower_pending = irq8_lower_pending;
        self.cmos_ext_mem_addr = cmos_ext_mem_addr;
        #[cfg(feature = "qemu-state")]
        {
            self.qemu_rtc = None;
        }
        Ok(())
    }
}

#[cfg(feature = "std")]
impl BxCmosC {
    /// Rebuild values derived from the restored CMOS register image without
    /// changing PC-system deadlines or generating an IRQ edge.
    pub(crate) fn post_restore_snapshot_v3(&mut self) -> CmosSnapshotRestoreState {
        // Wanted for its side effect: `cra_change` recomputes the periodic
        // interval from the restored register image. The timer action it
        // proposes is superseded here — the caller re-arms from the deadlines
        // in the state below, which is what keeps a restore from moving a
        // PC-system deadline or generating an IRQ edge.
        match self.cra_change() {
            CmosTimerAction::Unchanged
            | CmosTimerAction::Restart(_)
            | CmosTimerAction::Deactivate => {}
        }
        CmosSnapshotRestoreState {
            periodic_timer_handle: self.periodic_timer_handle,
            one_second_timer_handle: self.one_second_timer_handle,
            uip_timer_handle: self.uip_timer_handle,
            periodic_period_usec: self.periodic_deadline_usec(),
            irq8_level: self
                .ram
                .get(usize::from(REG_STAT_C))
                .is_some_and(|status_c| self.irq_enabled && status_c & 0x80 != 0),
        }
    }
}

#[cfg(feature = "std")]
fn write_cmos_snapshot_handle<W: SnapWrite>(
    writer: &mut W,
    handle: Option<usize>,
) -> SnapResult<(), W::Error> {
    writer.write_bool(handle.is_some())?;
    if let Some(handle) = handle {
        writer.write_u64(u64::try_from(handle).map_err(|_| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
                crate::snapshot::CmosSnapshotFault::TimerHandleDoesNotFitU64,
            ))
        })?)?;
    }
    Ok(())
}

#[cfg(feature = "std")]
fn read_cmos_snapshot_handle<R: SnapRead>(reader: &mut R) -> SnapResult<Option<usize>, R::Error> {
    if !reader.read_bool()? {
        return Ok(None);
    }
    usize::try_from(reader.read_u64()?).map(Some).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::TimerHandleDoesNotFitUsize,
        ))
    })
}

#[cfg(feature = "std")]
fn validate_cmos_snapshot(
    ram: &[u8; CMOS_SIZE],
    address: u8,
    cmos_ext_mem_addr: u8,
    timeval_change: bool,
    periodic_interval_usec: u32,
) -> SnapResult<()> {
    if address > 0x7F {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::AddressOutRange,
        )));
    }
    if cmos_ext_mem_addr & 0x80 == 0 {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::ExtendedAddressOutRange,
        )));
    }

    let stat_a = cmos_snapshot_register(ram, REG_STAT_A)?;
    let stat_b = cmos_snapshot_register(ram, REG_STAT_B)?;
    let stat_c = cmos_snapshot_register(ram, REG_STAT_C)?;
    if stat_b & 0x08 != 0 || stat_b & 0x90 == 0x90 {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::StatusBModeBitsAreInvalid,
        )));
    }
    if stat_c & 0x0F != 0 || (stat_c & 0x80 != 0 && stat_c & 0x70 == 0) {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::StatusCFlagsAreInvalid,
        )));
    }
    if cmos_snapshot_register(ram, REG_STAT_D)? != 0x80 {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::StatusDModeInvalid,
        )));
    }
    if timeval_change && stat_b & 0x80 == 0 {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::TimevalChangeStateInvalid,
        )));
    }
    if periodic_interval_usec != cmos_periodic_interval_usec(stat_a)? {
        return Err(SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::PeriodicIntervalDoesNotMatchStatus,
        )));
    }
    Ok(())
}
#[cfg(feature = "std")]
fn cmos_snapshot_register(ram: &[u8; CMOS_SIZE], address: u8) -> SnapResult<u8> {
    ram.get(usize::from(address)).copied().ok_or_else(|| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::RegisterAddressOutRange,
        ))
    })
}

#[cfg(feature = "std")]
fn cmos_periodic_interval_usec(stat_a: u8) -> SnapResult<u32> {
    let nibble = stat_a & 0x0F;
    let dcc = (stat_a >> 4) & 0x07;
    if nibble == 0 || (dcc & 0x06) == 0 {
        return Ok(u32::MAX);
    }
    let effective_nibble = if nibble <= 2 { nibble + 7 } else { nibble };
    let numerator = 1_000_000u64
        .checked_shl(u32::from(effective_nibble - 1))
        .ok_or_else(|| {
            SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
                crate::snapshot::CmosSnapshotFault::PeriodicIntervalOverflows,
            ))
        })?;
    u32::try_from(numerator / 32_768).map_err(|_| {
        SnapError::Rejected(crate::snapshot::PcSnapshotFault::Cmos(
            crate::snapshot::CmosSnapshotFault::PeriodicIntervalOutRange,
        ))
    })
}

// ─── Device-API conversion ───────────────────────────────────────────────────

#[cfg(feature = "qemu-state")]
impl BxCmosC {
    const RTC_HZ: u128 = 32_768;
    const UIP_NS: u64 = 8 * RTC_NANOS_PER_SECOND / Self::RTC_HZ as u64;

    pub(crate) fn capture_qemu_rtc(
        &mut self,
        system: &crate::pc_system::BxPcSystemC,
    ) -> Result<RtcState, RtcCaptureFault> {
        let rtc = self.qemu_rtc.ok_or(RtcCaptureFault::ClockOrigin)?;
        if self.irq8_pending || self.irq8_lower_pending {
            return Err(RtcCaptureFault::PendingInterrupt);
        }
        let clock = system.clock_at(system.time_ticks());
        for (timer, handle, deadline) in [
            (
                crate::qemu_state::RtcTimer::Periodic,
                self.periodic_timer_handle,
                rtc.periodic,
            ),
            (
                crate::qemu_state::RtcTimer::Update,
                self.uip_timer_handle,
                rtc.update,
            ),
        ] {
            let handle = handle
                .filter(|&handle| handle != 0 && handle < system.num_timers())
                .ok_or(RtcCaptureFault::TimerDeadline(timer))?;
            let expected = deadline
                .map(|deadline| {
                    rtc.deadline_tick(deadline, clock.now())
                        .map(|ticks| ticks - clock.now().ticks())
                        .ok_or(RtcCaptureFault::TimerDeadline(timer))
                })
                .transpose()?;
            if system.is_timer_active(handle) != deadline.is_some()
                || system.timer_countdown(handle) != expected.unwrap_or(0)
            {
                return Err(RtcCaptureFault::TimerDeadline(timer));
            }
        }
        let now = rtc.now_ns(clock);
        let (seconds, _) = rtc.calendar_at(now);
        let binary = self.ram[REG_STAT_B as usize] & 4 != 0;
        if !Self::calendar_epoch_fits(seconds, binary) {
            return Err(RtcCaptureFault::CalendarRange);
        }
        // Like QEMU's RTC pre-save hook, bring the visible calendar current
        // without changing interrupt status or rescheduling its timers.
        self.qemu_refresh_calendar(rtc, now);
        rtc.capture(
            now,
            core::array::from_fn(|index| self.ram[index]),
            self.address,
            self.qemu_period_cycles(),
        )
    }

    pub(crate) const fn uses_qemu_timing(&self) -> bool {
        self.qemu_rtc.is_some()
    }

    pub(crate) fn install_qemu_rtc(&mut self, saved: &RtcState, clock: QemuRtcRuntime) {
        self.ram[..128].copy_from_slice(saved.registers());
        self.address = saved.selected_register();
        self.timeval = clock.epoch_seconds();
        self.timeval_change = false;
        self.irq8_pending = false;
        self.irq8_lower_pending = false;
        self.qemu_rtc = Some(clock);
    }

    fn qemu_rtc_running(&self) -> bool {
        self.ram[REG_STAT_B as usize] & RTC_SET == 0 && self.ram[REG_STAT_A as usize] & 0x70 <= 0x20
    }

    fn qemu_refresh_calendar(&mut self, clock: QemuRtcRuntime, now_ns: u64) {
        if self.ram[REG_STAT_B as usize] & RTC_SET == 0 {
            self.timeval = clock.calendar_at(now_ns).0;
            self.update_clock();
        }
    }

    fn qemu_period_cycles(&self) -> u32 {
        match self.ram[REG_STAT_A as usize] & 0x0F {
            0 => 0,
            code @ 1..=2 => 1 << (code + 6),
            code => 1 << (code - 1),
        }
    }

    fn arm_qemu_rtc_timer(
        local: u16,
        deadline: Option<u64>,
        clock: QemuRtcRuntime,
        ctx: &mut DeviceCtx<'_>,
    ) {
        let key = Self::timer_key(local);
        let now = ctx.clock.now();
        match deadline.and_then(|ns| clock.deadline_tick(ns, now)) {
            Some(tick) => ctx.timers.arm_oneshot_ticks(key, tick - now.ticks()),
            None => ctx.timers.cancel(key),
        }
    }

    fn qemu_schedule_periodic(
        &mut self,
        clock: &mut QemuRtcRuntime,
        when_ns: u64,
        old_period: u32,
        ctx: &mut DeviceCtx<'_>,
    ) {
        let period = u128::from(self.qemu_period_cycles());
        let nanoseconds = u128::from(RTC_NANOS_PER_SECOND);
        let pie = self.ram[REG_STAT_B as usize] & RTC_PIE != 0;
        let pf = self.ram[REG_STAT_C as usize] & RTC_PF != 0;
        if period == 0 || (!pie && pf) {
            clock.periodic = None;
        } else {
            let oscillator_cycles = |ns| u128::from(ns) * Self::RTC_HZ / nanoseconds;
            let current = oscillator_cycles(when_ns);
            let carried = if old_period != 0 {
                (current + u128::from(old_period))
                    .saturating_sub(oscillator_cycles(clock.next_periodic_time))
                    .min(period)
            } else {
                0
            };
            let next = (current + period - carried) * nanoseconds / Self::RTC_HZ + 1;
            clock.periodic = u64::try_from(next).ok();
            if let Some(next) = clock.periodic {
                clock.next_periodic_time = next;
            }
        }
        Self::arm_qemu_rtc_timer(Self::PERIODIC_TIMER_LOCAL, clock.periodic, *clock, ctx);
    }

    /// Delay in seconds according to QEMU's alarm matching, which uses the
    /// current sampling mode and allows each alarm field to be a wildcard.
    fn qemu_next_alarm(&self) -> u64 {
        let mode = self.ram[REG_STAT_B as usize];
        let binary = mode & 0x04 != 0;
        let current_hour = self.ram[REG_HOUR as usize];
        let decode = |value| {
            if value & 0xC0 == 0xC0 {
                -1
            } else {
                i32::from(bcd_to_bin(value, binary))
            }
        };
        let hours = |hour| {
            if mode & 0x02 != 0 {
                hour
            } else {
                hour % 12 + if current_hour & 0x80 != 0 { 12 } else { 0 }
            }
        };

        let now_second = decode(self.ram[REG_SEC as usize]);
        let now_minute = decode(self.ram[REG_MIN as usize]);
        let now_hour = hours(i32::from(decode(current_hour) as u8));
        let mut second = decode(self.ram[REG_SEC_ALARM as usize]);
        let mut minute = decode(self.ram[REG_MIN_ALARM as usize]);
        let mut hour = decode(self.ram[REG_HOUR_ALARM as usize]);
        if hour != -1 {
            hour = hours(hour);
        }

        if hour == -1 {
            hour = now_hour;
            if minute == -1 {
                minute = now_minute;
                if second == -1 {
                    second = now_second + 1;
                } else if now_second > second {
                    minute += 1;
                }
            } else if minute == now_minute {
                if second == -1 {
                    second = now_second + 1;
                } else if now_second > second {
                    hour += 1;
                }
                if second == 60 {
                    second = 0;
                    hour += 1;
                }
            } else if now_minute > minute {
                hour += 1;
            }
        } else if hour == now_hour {
            if minute == -1 {
                minute = now_minute;
                if second == -1 {
                    second = now_second + 1;
                } else if now_second > second {
                    minute += 1;
                }
                if second == 60 {
                    second = 0;
                    minute += 1;
                }
                minute %= 60;
            } else if minute == now_minute {
                if second == -1 {
                    second = now_second + 1;
                }
                second %= 60;
            }
        }

        minute = minute.max(0);
        second = second.max(0);
        if second == 60 {
            second = 0;
            minute += 1;
        }
        if minute == 60 {
            minute = 0;
            hour += 1;
        }
        let difference =
            ((hour % 24 - now_hour) * 60 + minute - now_minute) * 60 + second - now_second;
        // Guest-written values outside the RTC's calendar can exceed a full
        // negative day. Keep such an alarm within the next day's schedule.
        let delay = if difference <= 0 {
            difference + 86_400
        } else {
            difference
        };
        delay.max(1) as u64
    }

    fn qemu_schedule_update(
        &mut self,
        clock: &mut QemuRtcRuntime,
        now_ns: u64,
        ctx: &mut DeviceCtx<'_>,
    ) {
        let stat_a = self.ram[REG_STAT_A as usize];
        let stat_b = self.ram[REG_STAT_B as usize];
        let stat_c = self.ram[REG_STAT_C as usize];
        if stat_a & 0x60 == 0x60 {
            clock.update = None;
        } else {
            self.qemu_refresh_calendar(*clock, now_ns);
            let subsecond = clock.calendar_at(now_ns).1;
            let next_second = now_ns.saturating_add(RTC_NANOS_PER_SECOND - subsecond);
            let alarm =
                next_second.saturating_add((self.qemu_next_alarm() - 1) * RTC_NANOS_PER_SECOND);
            clock.alarm = Some(alarm);
            clock.update = if stat_a & RTC_UIP != 0 || stat_c & RTC_UF == 0 {
                Some(next_second)
            } else if stat_b & RTC_SET != 0 || stat_c & RTC_AF != 0 {
                None
            } else {
                Some(alarm)
            };
        }
        Self::arm_qemu_rtc_timer(Self::UIP_TIMER_LOCAL, clock.update, *clock, ctx);
    }

    fn qemu_read(
        &mut self,
        port: IoPort,
        clock: &mut QemuRtcRuntime,
        ctx: &mut DeviceCtx<'_>,
    ) -> u32 {
        if port != CMOS_DATA {
            return 0xFF;
        }
        if self.address == REG_IBM_PS2_CENTURY_BYTE {
            self.address = REG_CENTURY;
        }
        let now = clock.now_ns(ctx.clock);
        let addr = usize::from(self.address);
        let value = match self.address {
            REG_STAT_A if self.qemu_rtc_running() => {
                if clock
                    .update
                    .is_some_and(|due| now >= due.saturating_sub(Self::UIP_NS))
                {
                    self.ram[addr] |= RTC_UIP;
                }
                let phase = clock.calendar_at(now).1;
                let uip = if phase >= RTC_NANOS_PER_SECOND - Self::UIP_NS {
                    RTC_UIP
                } else {
                    0
                };
                self.ram[addr] | uip
            }
            REG_STAT_C => {
                let value = self.ram[addr];
                self.ram[addr] = 0;
                if self.irq_enabled {
                    ctx.irq.lower(IrqLine(8));
                }
                if value & (RTC_UF | RTC_AF) != 0 {
                    self.qemu_schedule_update(clock, now, ctx);
                }
                if value & RTC_PF != 0 && self.ram[REG_STAT_B as usize] & RTC_PIE == 0 {
                    self.qemu_schedule_periodic(clock, now, 0, ctx);
                }
                value
            }
            REG_SEC | REG_MIN | REG_HOUR | REG_WEEK_DAY | REG_MONTH_DAY | REG_MONTH | REG_YEAR
            | REG_CENTURY => {
                if self.qemu_rtc_running() {
                    self.qemu_refresh_calendar(*clock, now);
                }
                self.ram[addr]
            }
            _ => self.ram[addr],
        };
        u32::from(value)
    }

    fn qemu_write(
        &mut self,
        port: IoPort,
        mut value: u8,
        clock: &mut QemuRtcRuntime,
        ctx: &mut DeviceCtx<'_>,
    ) {
        if port == CMOS_ADDR {
            self.address = value & 0x7F;
            return;
        }
        if port != CMOS_DATA {
            return;
        }
        if self.address == REG_IBM_PS2_CENTURY_BYTE {
            self.address = REG_CENTURY;
        }
        let now = clock.now_ns(ctx.clock);
        let addr = usize::from(self.address);
        match self.address {
            REG_SEC_ALARM | REG_MIN_ALARM | REG_HOUR_ALARM => {
                self.ram[addr] = value;
                self.qemu_schedule_update(clock, now, ctx);
            }
            REG_SEC | REG_MIN | REG_HOUR | REG_WEEK_DAY | REG_MONTH_DAY | REG_MONTH | REG_YEAR
            | REG_CENTURY => {
                self.ram[addr] = value;
                if self.qemu_rtc_running() {
                    self.update_timeval();
                    clock.set_calendar(now, self.timeval, clock.calendar_at(now).1);
                    self.qemu_schedule_update(clock, now, ctx);
                }
            }
            REG_STAT_A => {
                let old = self.ram[addr];
                let old_period = self.qemu_period_cycles();
                if value & 0x60 == 0x60 {
                    if self.qemu_rtc_running() {
                        self.qemu_refresh_calendar(*clock, now);
                    }
                    self.ram[addr] &= !RTC_UIP;
                } else if old & 0x60 == 0x60 && value & 0x70 <= 0x20 {
                    if self.ram[REG_STAT_B as usize] & RTC_SET == 0 {
                        self.update_timeval();
                        clock.set_calendar(now, self.timeval, RTC_NANOS_PER_SECOND / 2);
                    }
                    self.ram[addr] &= !RTC_UIP;
                }
                self.ram[addr] = (value & !RTC_UIP) | (self.ram[addr] & RTC_UIP);
                if (old ^ value) & 0x0F != 0 {
                    self.qemu_schedule_periodic(clock, now, old_period, ctx);
                }
                self.qemu_schedule_update(clock, now, ctx);
            }
            REG_STAT_B => {
                let old = self.ram[addr];
                if value & RTC_SET != 0 {
                    if self.qemu_rtc_running() {
                        self.qemu_refresh_calendar(*clock, now);
                    }
                    self.ram[REG_STAT_A as usize] &= !RTC_UIP;
                    value &= !RTC_UIE;
                } else if old & RTC_SET != 0 && self.ram[REG_STAT_A as usize] & 0x70 <= 0x20 {
                    self.update_timeval();
                    clock.set_calendar(now, self.timeval, clock.calendar_at(now).1);
                }
                let status = &mut self.ram[REG_STAT_C as usize];
                let irq = (*status & value & RTC_INTERRUPT_FLAGS) != 0;
                *status = (*status & !RTC_IRQF) | if irq { RTC_IRQF } else { 0 };
                if self.irq_enabled {
                    ctx.irq.set_level(IrqLine(8), irq);
                }
                self.ram[addr] = value;
                if (old ^ value) & RTC_PIE != 0 {
                    self.qemu_schedule_periodic(clock, now, self.qemu_period_cycles(), ctx);
                }
                self.qemu_schedule_update(clock, now, ctx);
            }
            REG_STAT_C | REG_STAT_D => {}
            _ => self.ram[addr] = value,
        }
    }

    fn qemu_timer_fired(
        &mut self,
        local: u16,
        clock: &mut QemuRtcRuntime,
        ctx: &mut DeviceCtx<'_>,
    ) {
        let now = clock.now_ns(ctx.clock);
        match local {
            Self::PERIODIC_TIMER_LOCAL => {
                if clock.periodic.is_some_and(|due| now >= due) {
                    self.ram[REG_STAT_C as usize] |= RTC_PF;
                    self.qemu_schedule_periodic(clock, clock.next_periodic_time, 0, ctx);
                    if self.ram[REG_STAT_B as usize] & RTC_PIE != 0 {
                        self.ram[REG_STAT_C as usize] |= RTC_IRQF;
                        if self.irq_enabled {
                            ctx.irq.raise(IrqLine(8));
                        }
                    }
                } else {
                    Self::arm_qemu_rtc_timer(local, clock.periodic, *clock, ctx);
                }
            }
            Self::UIP_TIMER_LOCAL => {
                if clock.update.is_some_and(|due| now < due) {
                    Self::arm_qemu_rtc_timer(local, clock.update, *clock, ctx);
                    return;
                }
                if clock.update.is_some() && self.ram[REG_STAT_A as usize] & 0x60 != 0x60 {
                    self.qemu_refresh_calendar(*clock, now);
                    self.ram[REG_STAT_A as usize] &= !RTC_UIP;
                    let mut flags = RTC_UF;
                    if clock.alarm.is_some_and(|alarm| now >= alarm) {
                        flags |= RTC_AF;
                    }
                    let status = &mut self.ram[REG_STAT_C as usize];
                    let new = flags & !*status;
                    *status |= flags;
                    if new & self.ram[REG_STAT_B as usize] != 0 {
                        self.ram[REG_STAT_C as usize] |= RTC_IRQF;
                        if self.irq_enabled {
                            ctx.irq.raise(IrqLine(8));
                        }
                    }
                }
                self.qemu_schedule_update(clock, now, ctx);
            }
            _ => {}
        }
    }
}

impl rusty_box_devices::api::PioDevice for BxCmosC {
    fn pio_read(
        &mut self,
        port: IoPort,
        len: rusty_box_devices::api::IoLen,
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) -> u32 {
        #[cfg(feature = "qemu-state")]
        if let Some(mut clock) = self.qemu_rtc {
            let value = self.qemu_read(port, &mut clock, ctx);
            self.qemu_rtc = Some(clock);
            return value;
        }
        let value = self.read(port, len.bytes());
        self.drain_irq8(ctx);
        value
    }

    fn pio_write(
        &mut self,
        port: IoPort,
        value: u32,
        len: rusty_box_devices::api::IoLen,
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) {
        #[cfg(feature = "qemu-state")]
        if let Some(mut clock) = self.qemu_rtc {
            self.qemu_write(port, value as u8, &mut clock, ctx);
            self.qemu_rtc = Some(clock);
            return;
        }
        let sync = self.write(port, value, len.bytes());
        Self::apply_timer_sync(ctx, sync);
        self.drain_irq8(ctx);
    }
}

impl rusty_box_devices::api::TimedDevice for BxCmosC {
    fn timer_fired(
        &mut self,
        local: u16,
        fires: u32,
        ctx: &mut rusty_box_devices::api::DeviceCtx<'_>,
    ) {
        #[cfg(feature = "qemu-state")]
        if let Some(mut clock) = self.qemu_rtc {
            self.qemu_timer_fired(local, &mut clock, ctx);
            self.qemu_rtc = Some(clock);
            return;
        }
        match local {
            Self::PERIODIC_TIMER_LOCAL => {
                for _ in 0..fires {
                    self.periodic_timer();
                }
            }
            Self::ONE_SECOND_TIMER_LOCAL => {
                for _ in 0..fires {
                    // A rollover starts the UIP pulse that precedes the next
                    // update cycle (Bochs cmos.cc one_second_timer).
                    if self.one_second_timer() {
                        ctx.timers.arm_oneshot_usec(
                            Self::timer_key(Self::UIP_TIMER_LOCAL),
                            CmosTimerSync::UIP_DELAY_USEC,
                        );
                    }
                }
            }
            Self::UIP_TIMER_LOCAL => {
                for _ in 0..fires {
                    self.uip_timer();
                }
            }
            other => {
                tracing::error!("CMOS timer fired for unknown local id {other}");
            }
        }
        self.drain_irq8(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "std")]
    use crate::snapshot::{SnapshotReader, SnapshotSection};

    #[test]
    fn test_cmos_creation() {
        let cmos = BxCmosC::new();
        // Status D should indicate battery OK
        assert_eq!(cmos.ram[REG_STAT_D as usize] & 0x80, 0x80);
        assert_eq!(
            cmos.timer_sync().one_second,
            CmosTimerAction::Restart(CmosTimerSync::ONE_SECOND_DELAY_USEC)
        );
    }

    #[test]
    fn test_cmos_address() {
        let mut cmos = BxCmosC::new();

        // Write address with NMI mask
        cmos.write(CMOS_ADDR, 0x8A, 1); // Address 0x0A with NMI mask
        assert!(cmos.nmi_mask);
        assert_eq!(cmos.address, 0x0A);

        // Read Status A
        let value = cmos.read(CMOS_DATA, 1);
        assert_eq!(value, cmos.ram[REG_STAT_A as usize] as u32);
    }

    #[test]
    fn test_cmos_memory_config() {
        let mut cmos = BxCmosC::new();

        cmos.set_memory_size_from_bytes(32 * 1024 * 1024);

        assert_eq!(cmos.ram[0x15], 0x80); // 640 KB base, low byte
        assert_eq!(cmos.ram[0x16], 0x02); // 640 KB base, high byte
        // 32 MiB less the first megabyte, in KiB, is 0x7C00.
        assert_eq!(cmos.ram[0x17], 0x00);
        assert_eq!(cmos.ram[0x18], 0x7C);
    }

    #[test]
    fn test_port_70_read_returns_ff() {
        let mut cmos = BxCmosC::new();
        assert_eq!(cmos.read(CMOS_ADDR, 1), 0xFF);
    }

    #[test]
    fn test_stat_c_read_clears_and_lowers_irq() {
        let mut cmos = BxCmosC::new();
        cmos.ram[REG_STAT_C as usize] = 0xC0; // IRQF + PF set

        // Select Status C register
        cmos.write(CMOS_ADDR, REG_STAT_C as u32, 1);
        let val = cmos.read(CMOS_DATA, 1);

        assert_eq!(val, 0xC0); // Should return old value
        assert_eq!(cmos.ram[REG_STAT_C as usize], 0x00); // Should be cleared
        assert!(cmos.irq8_lower_pending); // Should request IRQ8 lower
    }

    #[test]
    fn cmos_periodic_owner_fires_exact_rate_and_restarts_on_cra_write() {
        let mut cmos = BxCmosC::new();
        cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        let sync = cmos.write(CMOS_DATA, 0x42, 1); // 24-hour + PIE
        let interval = cmos.periodic_interval_usec as u64;

        assert_eq!(
            sync.periodic,
            CmosTimerAction::Restart(interval),
            "enabling PIE arms its fixed owner at the programmed rate"
        );
        assert_eq!(cmos.periodic_deadline_usec(), Some(interval));

        cmos.periodic_timer();
        assert!(cmos.check_irq8());

        cmos.write(CMOS_ADDR, REG_STAT_A as u32, 1);
        let sync = cmos.write(CMOS_DATA, cmos.ram[REG_STAT_A as usize] as u32, 1);
        assert_eq!(
            sync.periodic,
            CmosTimerAction::Restart(interval),
            "every CRA write restarts the periodic owner"
        );
    }

    #[test]
    fn cmos_one_second_arms_uip_for_exact_244_usec() {
        let mut cmos = BxCmosC::new();
        let initial_timeval = cmos.timeval;

        assert!(cmos.one_second_timer());
        assert!(cmos.one_second_timer());
        assert_eq!(cmos.timeval, initial_timeval + 2);
        assert_eq!(CmosTimerSync::UIP_DELAY_USEC, 244);
        assert_ne!(cmos.ram[REG_STAT_A as usize] & 0x80, 0);

        cmos.uip_timer();
        assert_eq!(cmos.ram[REG_STAT_A as usize] & 0x80, 0);
    }

    // =========================================================================
    // Low-level utctime.h port sanity checks
    // =========================================================================

    #[test]
    fn utctime_ext_epoch_zero_is_1970_01_01_thursday() {
        let mut bt = BrokenTime::default();
        assert!(utctime_ext(0, &mut bt));
        assert_eq!(bt.year, 70); // 1970 - 1900
        assert_eq!(bt.mon, 0); // January (0-based)
        assert_eq!(bt.mday, 1);
        assert_eq!(bt.hour, 0);
        assert_eq!(bt.min, 0);
        assert_eq!(bt.sec, 0);
        assert_eq!(bt.wday, 4); // Thursday (0=Sunday) — the real epoch weekday
    }

    #[test]
    fn timeutc_is_inverse_of_utctime_ext() {
        // A handful of representative epochs, including negative (pre-1970)
        // and one that lands past a 400-year cycle boundary.
        for &epoch in &[0i64, 1_735_732_800, -1, -62_167_219_200, 253_402_300_799] {
            let mut bt = BrokenTime::default();
            assert!(utctime_ext(epoch, &mut bt), "utctime_ext({epoch}) failed");
            assert_eq!(timeutc(&mut bt), epoch, "round-trip failed for {epoch}");
        }
    }

    // =========================================================================
    // Bounded, panic-free date conversion (Bochs utctime.h utctime_ext /
    // timeutc)
    // =========================================================================

    /// Isolates the month path: only `REG_MONTH` is malformed; day of month
    /// is left at whatever valid value `init_defaults`/`update_clock`
    /// already put there. BCD 0x14 decodes to decimal 14 (`bt.mon` = 13);
    /// `timeutc` folds it into 0..=11 with `tmon / 12` and `tmon %= 12`
    /// before indexing `MONTHLYDAYS` (Bochs utctime.h timeutc), so the date
    /// normalizes into February of the following year.
    #[test]
    fn cmos_malformed_month_does_not_panic() {
        let mut cmos = BxCmosC::new();

        // Enter SET mode (Bochs cmos.cc: CRB bit7 = 1 freezes the user
        // copy of time so registers can be written without a mid-write
        // update racing in). Default mode bits: BCD, 12-hour.
        cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        cmos.write(CMOS_DATA, 0x80, 1);

        // Out-of-range month: BCD 0x14 decodes to decimal 14.
        cmos.write(CMOS_ADDR, REG_MONTH as u32, 1);
        cmos.write(CMOS_DATA, 0x14, 1);

        // Exit SET mode -> update_timeval() runs on the malformed register.
        cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        cmos.write(CMOS_DATA, 0x00, 1);

        // Refresh registers from the now-normalized timeval and check the
        // result landed in-range (reaching this point at all proves no
        // panic occurred).
        cmos.update_clock();
        let month = bcd_to_bin(cmos.ram[REG_MONTH as usize], false);
        let mday = bcd_to_bin(cmos.ram[REG_MONTH_DAY as usize], false);
        assert!((1..=12).contains(&month), "month {month} out of range");
        assert!((1..=31).contains(&mday), "mday {mday} out of range");
    }

    /// Isolates the day-of-month path: only `REG_MONTH_DAY` is malformed
    /// (0), month is left at whatever valid value was already there.
    /// `timeutc` adds `mday - 1` in i64, so day 0 normalizes to the last day
    /// of the previous month (Bochs utctime.h timeutc).
    #[test]
    fn cmos_malformed_mday_does_not_panic() {
        let mut cmos = BxCmosC::new();

        // Enter SET mode.
        cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        cmos.write(CMOS_DATA, 0x80, 1);

        // Day-of-month 0 — out of the valid 1..=31 range.
        cmos.write(CMOS_ADDR, REG_MONTH_DAY as u32, 1);
        cmos.write(CMOS_DATA, 0x00, 1);

        // Exit SET mode -> update_timeval() runs on the malformed register.
        cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        cmos.write(CMOS_DATA, 0x00, 1);

        // Refresh registers from the now-normalized timeval and check the
        // result landed in-range (reaching this point at all proves no
        // panic occurred).
        cmos.update_clock();
        let month = bcd_to_bin(cmos.ram[REG_MONTH as usize], false);
        let mday = bcd_to_bin(cmos.ram[REG_MONTH_DAY as usize], false);
        assert!((1..=12).contains(&month), "month {month} out of range");
        assert!((1..=31).contains(&mday), "mday {mday} out of range");
    }

    #[test]
    fn cmos_update_clock_clamps_extreme_timeval() {
        let mut cmos = BxCmosC::new();
        // BCD mode is the default (STAT_B bit2 = 0) -> the smaller of the
        // two Bochs clamp ranges applies (year 0000..=9999).
        const MINTVALSET: i64 = -62_167_219_200;
        const MAXTVALSET_BCD: i64 = 253_402_300_799;

        for seconds in [i64::MIN, i64::MAX, MINTVALSET - 1, MAXTVALSET_BCD + 1] {
            cmos.set_time0(crate::RtcEpoch::from_unix_seconds(seconds));
            assert!((MINTVALSET..=MAXTVALSET_BCD).contains(&cmos.timeval));
            let wrapped = cmos.timeval;
            cmos.update_timeval();
            assert_eq!(cmos.timeval, wrapped);
        }
    }

    #[test]
    fn rtc_crosses_the_last_second_of_a_four_century_cycle() {
        let mut cmos = BxCmosC::new();
        cmos.set_time0(crate::RtcEpoch::from_unix_seconds(978_307_199));
        assert_eq!(cmos.ram[REG_MONTH as usize], 0x12);
        assert_eq!(cmos.ram[REG_MONTH_DAY as usize], 0x31);
        assert_eq!(cmos.ram[REG_YEAR as usize], 0x00);
        assert!(cmos.one_second_timer());
        cmos.uip_timer();
        assert_eq!(cmos.ram[REG_YEAR as usize], 0x01);
        assert_eq!(cmos.ram[REG_MONTH_DAY as usize], 0x01);

        cmos.timeval = i64::MAX;
        assert!(cmos.one_second_timer());
        cmos.uip_timer();
        assert!((-62_167_219_200..=253_402_300_799).contains(&cmos.timeval));
    }

    #[test]
    fn signed_epoch_preserves_the_full_cmos_year() {
        let mut cmos = BxCmosC::new();
        for (seconds, century, year) in [
            (-2_208_988_801, 0x18, 0x99),
            (-1, 0x19, 0x69),
            (4_294_967_296, 0x21, 0x06),
        ] {
            cmos.set_time0(crate::RtcEpoch::from_unix_seconds(seconds));
            assert_eq!(cmos.ram[REG_CENTURY as usize], century);
            assert_eq!(cmos.ram[REG_YEAR as usize], year);
        }
    }

    // =========================================================================
    // Century register 0x37 mirror + non-SET write branch (Bochs cmos.cc
    // write, update_clock)
    // =========================================================================

    #[test]
    fn cmos_century_0x37_mirrors_0x32() {
        let mut cmos = BxCmosC::new();

        // A non-SET-mode write to 0x37 must mirror into 0x32 immediately
        // (Bochs cmos.cc write: `if (addr == REG_IBM_PS2_CENTURY_BYTE)
        // reg[REG_IBM_CENTURY_BYTE] = value;`).
        cmos.write(CMOS_ADDR, REG_IBM_PS2_CENTURY_BYTE as u32, 1);
        cmos.write(CMOS_DATA, 0x20, 1); // BCD 20 (21st century)
        assert_eq!(cmos.ram[REG_CENTURY as usize], 0x20);
        assert_eq!(cmos.ram[REG_IBM_PS2_CENTURY_BYTE as usize], 0x20);

        // update_clock() must also keep both registers mirrored (Bochs
        // cmos.cc update_clock: `reg[REG_IBM_PS2_CENTURY_BYTE] =
        // reg[REG_IBM_CENTURY_BYTE];`).
        cmos.ram[REG_IBM_PS2_CENTURY_BYTE as usize] = 0x00; // desync it
        cmos.update_clock();
        assert_eq!(
            cmos.ram[REG_IBM_PS2_CENTURY_BYTE as usize],
            cmos.ram[REG_CENTURY as usize]
        );
    }

    #[test]
    fn cmos_time_write_outside_set_mode_applies() {
        let mut cmos = BxCmosC::new();
        // SET mode is off by default (STAT_B bit 7 = 0).
        assert_eq!(cmos.ram[REG_STAT_B as usize] & 0x80, 0);

        let before = cmos.timeval;

        // Pick a seconds value guaranteed to differ from the wall-clock
        // second `new()` seeded, so the timeval comparison below cannot
        // spuriously match (the fixed 0x30 flaked whenever the host second
        // happened to be 30).
        let mut current = BrokenTime::default();
        assert!(utctime_ext(before, &mut current));
        let target_sec = (current.sec + 15) % 60;
        let target_bcd = ((target_sec / 10) << 4) | (target_sec % 10);

        // BCD mode (default).
        cmos.write(CMOS_ADDR, REG_SEC as u32, 1);
        cmos.write(CMOS_DATA, target_bcd as u32, 1);

        // Bochs cmos.cc write: outside SET mode a time-register write runs
        // update_timeval() at once.
        assert_ne!(cmos.timeval, before, "update_timeval() did not run");
        let mut bt = BrokenTime::default();
        assert!(utctime_ext(cmos.timeval, &mut bt));
        assert_eq!(bt.sec, target_sec);
    }

    // =========================================================================
    // BCD + binary, 12h + 24h round trip (Bochs cmos.cc update_timeval,
    // update_clock)
    // =========================================================================

    #[test]
    fn cmos_date_roundtrip() {
        for &(is_binary, is_24hour) in &[(false, false), (false, true), (true, false), (true, true)]
        {
            let mut cmos = BxCmosC::new();
            let stat_b = (if is_24hour { 0x02 } else { 0 }) | (if is_binary { 0x04 } else { 0 });

            // Program mode bits first (no SET mode yet).
            cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
            cmos.write(CMOS_DATA, stat_b as u32, 1);

            // Enter SET mode.
            cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
            cmos.write(CMOS_DATA, (stat_b | 0x80) as u32, 1);

            let (sec, min, hour24, mday, month, year2, century) =
                (45u8, 30u8, 15u8, 4u8, 7u8, 25u8, 20u8);
            let enc = |v: u8| bin_to_bcd(v, is_binary);

            cmos.write(CMOS_ADDR, REG_SEC as u32, 1);
            cmos.write(CMOS_DATA, enc(sec) as u32, 1);
            cmos.write(CMOS_ADDR, REG_MIN as u32, 1);
            cmos.write(CMOS_DATA, enc(min) as u32, 1);

            let hour_reg = if is_24hour {
                enc(hour24)
            } else {
                enc(hour24 - 12) | 0x80 // 15:00 -> 3 PM
            };
            cmos.write(CMOS_ADDR, REG_HOUR as u32, 1);
            cmos.write(CMOS_DATA, hour_reg as u32, 1);

            cmos.write(CMOS_ADDR, REG_MONTH_DAY as u32, 1);
            cmos.write(CMOS_DATA, enc(mday) as u32, 1);
            cmos.write(CMOS_ADDR, REG_MONTH as u32, 1);
            cmos.write(CMOS_DATA, enc(month) as u32, 1);
            cmos.write(CMOS_ADDR, REG_YEAR as u32, 1);
            cmos.write(CMOS_DATA, enc(year2) as u32, 1);
            cmos.write(CMOS_ADDR, REG_CENTURY as u32, 1);
            cmos.write(CMOS_DATA, enc(century) as u32, 1);

            // Exit SET mode -> update_timeval() applies the registers.
            cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
            cmos.write(CMOS_DATA, stat_b as u32, 1);

            // Round trip: registers -> timeval -> registers.
            cmos.update_clock();

            assert_eq!(
                bcd_to_bin(cmos.ram[REG_SEC as usize], is_binary),
                sec,
                "sec (binary={is_binary} 24h={is_24hour})"
            );
            assert_eq!(
                bcd_to_bin(cmos.ram[REG_MIN as usize], is_binary),
                min,
                "min (binary={is_binary} 24h={is_24hour})"
            );
            assert_eq!(
                bcd_to_bin(cmos.ram[REG_MONTH_DAY as usize], is_binary),
                mday,
                "mday (binary={is_binary} 24h={is_24hour})"
            );
            assert_eq!(
                bcd_to_bin(cmos.ram[REG_MONTH as usize], is_binary),
                month,
                "month (binary={is_binary} 24h={is_24hour})"
            );
            assert_eq!(
                bcd_to_bin(cmos.ram[REG_YEAR as usize], is_binary),
                year2,
                "year2 (binary={is_binary} 24h={is_24hour})"
            );
            assert_eq!(
                bcd_to_bin(cmos.ram[REG_CENTURY as usize], is_binary),
                century,
                "century (binary={is_binary} 24h={is_24hour})"
            );

            if is_24hour {
                assert_eq!(
                    bcd_to_bin(cmos.ram[REG_HOUR as usize], is_binary),
                    hour24,
                    "hour24 (binary={is_binary})"
                );
            } else {
                let raw = cmos.ram[REG_HOUR as usize];
                assert_ne!(raw & 0x80, 0, "expected PM flag (binary={is_binary})");
                assert_eq!(
                    bcd_to_bin(raw & 0x7F, is_binary),
                    hour24 - 12,
                    "hour12 (binary={is_binary})"
                );
            }
        }
    }

    // =========================================================================
    // reset() masks CRB + restarts periodic; STAT_A rewrite restarts timer
    // (Bochs cmos.cc reset, write REG_STAT_A -> CRA_change)
    // =========================================================================

    #[test]
    fn cmos_reset_masks_stat_b_and_clears_stat_c() {
        let mut cmos = BxCmosC::new();
        // Set UIE(0x10)/AIE(0x20)/PIE(0x40) plus a bit outside that mask,
        // and dirty Status C.
        cmos.ram[REG_STAT_B as usize] = 0xFF & !0x08; // all bits except sq-wave
        cmos.ram[REG_STAT_C as usize] = 0xF0;

        cmos.reset();

        // Bochs cmos.cc reset: `reg[REG_STAT_B] &= 0x8f;` clears bits 4-6.
        assert_eq!(cmos.ram[REG_STAT_B as usize] & 0x70, 0);
        // Bits 7,3,2,1,0 must be preserved.
        assert_eq!(cmos.ram[REG_STAT_B as usize] & 0x8F, 0xFF & !0x08 & 0x8F);
        assert_eq!(cmos.ram[REG_STAT_C as usize], 0x00);
    }

    #[test]
    fn cmos_reset_restarts_one_second_owner() {
        let mut cmos = BxCmosC::new();

        let sync = cmos.reset();

        assert_eq!(
            sync.one_second,
            CmosTimerAction::Restart(CmosTimerSync::ONE_SECOND_DELAY_USEC)
        );
    }

    #[test]
    fn cmos_stat_a_write_restarts_periodic_owner() {
        let mut cmos = BxCmosC::new();
        cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        cmos.write(CMOS_DATA, 0x42, 1); // 24-hour + PIE
        let interval = cmos.periodic_interval_usec as u64;

        cmos.write(CMOS_ADDR, REG_STAT_A as u32, 1);
        let stat_a = cmos.ram[REG_STAT_A as usize];
        let sync = cmos.write(CMOS_DATA, stat_a as u32, 1);

        assert_eq!(sync.periodic, CmosTimerAction::Restart(interval));
    }

    // Bochs cmos.cc write REG_STAT_B: a PIE 0->1 transition arms the periodic
    // owner based on the STAT_A rate nibble ALONE (not the divider chain), so a
    // non-zero rate with the oscillator disabled arms a u32::MAX-usec (~71.6 min)
    // phantom timer rather than staying idle. Reproduced for strict parity.
    #[test]
    fn cmos_pie_arms_phantom_timer_with_oscillator_disabled() {
        let mut cmos = BxCmosC::new();

        // STAT_A: rate nibble = 6 (non-zero), divider control = 0 (oscillator
        // disabled) => periodic_interval_usec = u32::MAX.
        cmos.write(CMOS_ADDR, REG_STAT_A as u32, 1);
        cmos.write(CMOS_DATA, 0x06, 1);
        assert_eq!(cmos.periodic_interval_usec, u32::MAX);

        // Enable PIE (STAT_B bit 6) with 24-hour mode. Bochs checks only the
        // nibble, so it arms the timer with the stored MAX interval.
        cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        let sync = cmos.write(CMOS_DATA, 0x42, 1);
        assert_eq!(sync.periodic, CmosTimerAction::Restart(u32::MAX as u64));
    }

    // A PIE 0->1 transition with the STAT_A rate nibble == 0 must NOT arm the
    // periodic owner: Bochs makes no activate_timer call (the owner is already
    // inactive because PIE was 0).
    #[test]
    fn cmos_pie_with_zero_rate_nibble_does_not_arm() {
        let mut cmos = BxCmosC::new();
        // STAT_A: divider control = 2 (valid), nibble = 0 => interval = u32::MAX.
        cmos.write(CMOS_ADDR, REG_STAT_A as u32, 1);
        cmos.write(CMOS_DATA, 0x20, 1);
        assert_eq!(cmos.periodic_interval_usec, u32::MAX);

        cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        let sync = cmos.write(CMOS_DATA, 0x42, 1);
        assert_eq!(sync.periodic, CmosTimerAction::Unchanged);
    }

    #[test]
    fn default_cmos_advances_on_virtual_ticks_and_keeps_time_across_reset() {
        let mut cmos = BxCmosC::new();
        assert_eq!(cmos.ram[REG_YEAR as usize], 0x26);
        assert_eq!(cmos.ram[REG_SEC as usize], 0);
        assert!(cmos.one_second_timer());
        cmos.uip_timer();
        cmos.reset();
        cmos.write(CMOS_ADDR, REG_SEC.into(), 1);
        assert_eq!(cmos.read(CMOS_DATA, 1), 1);
    }

    #[test]
    fn captured_epoch_is_reused_on_init() {
        let mut cmos = BxCmosC::new();
        let seed = crate::RtcEpoch::from_unix_seconds(1_000_000_000);
        cmos.set_time0(seed);
        cmos.one_second_timer();
        cmos.init();
        assert_eq!(cmos.timeval, 1_000_000_000);
    }

    #[cfg(feature = "std")]
    #[test]
    fn local_sample_is_a_value_not_a_clock() {
        let mut cmos = BxCmosC::new();
        let seed = host_local_epoch().unwrap();
        cmos.set_time0(seed);
        assert_eq!(cmos.timeval, seed.unix_seconds());
    }

    // =========================================================================
    // UF gated on UIE, no checksum recompute on I/O writes, one timeval
    // second per one-second callback (Bochs cmos.cc uip_timer, write,
    // one_second_timer)
    // =========================================================================

    #[test]
    fn cmos_update_ended_flag_gated_on_uie() {
        let mut cmos = BxCmosC::new();
        // UIE (Status B bit 4) left clear.
        assert_eq!(cmos.ram[REG_STAT_B as usize] & 0x10, 0);

        assert!(cmos.one_second_timer());
        cmos.uip_timer();

        // UF (Status C bit 4) must NOT be set when UIE is disabled.
        assert_eq!(cmos.ram[REG_STAT_C as usize] & 0x10, 0);
    }

    #[test]
    fn cmos_update_ended_flag_set_when_uie_enabled() {
        let mut cmos = BxCmosC::new();
        cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        cmos.write(CMOS_DATA, 0x12, 1); // 24-hour + UIE

        assert!(cmos.one_second_timer());
        cmos.uip_timer();

        assert_ne!(cmos.ram[REG_STAT_C as usize] & 0x10, 0);
    }

    #[test]
    fn cmos_write_does_not_auto_recompute_checksum() {
        let mut cmos = BxCmosC::new();
        let good_high = cmos.ram[REG_CSUM_HIGH as usize];
        let good_low = cmos.ram[REG_CSUM_LOW as usize];

        // Write into the checksummed region (0x10..0x2E) via the I/O port.
        cmos.write(CMOS_ADDR, 0x15, 1);
        cmos.write(CMOS_DATA, 0xAB, 1);

        // Bochs cmos.cc never recomputes the checksum from an I/O write.
        assert_eq!(cmos.ram[REG_CSUM_HIGH as usize], good_high);
        assert_eq!(cmos.ram[REG_CSUM_LOW as usize], good_low);
    }

    #[test]
    fn cmos_owner_callbacks_process_each_elapsed_second() {
        let mut cmos = BxCmosC::new();
        let before = cmos.timeval;

        for _ in 0..5 {
            assert!(cmos.one_second_timer());
            cmos.uip_timer();
        }

        assert_eq!(cmos.timeval, before + 5);
    }
    #[cfg(feature = "std")]
    #[test]
    fn snapshot_cmos_restore_rebuilds_timers_and_continues_time() {
        use crate::pc_system::{Activation, BxPcSystemC, TimerOwner};

        let mut source_pc = BxPcSystemC::new();
        source_pc.initialize(1_000_000);
        source_pc.tickn(11);

        let mut source_cmos = BxCmosC::new();
        let periodic_handle = source_pc
            .register_timer(
                TimerOwner::CmosPeriodic,
                976,
                Repeat::Periodic,
                Activation::Inactive,
                "CMOS periodic",
            )
            .unwrap();
        let one_second_handle = source_pc
            .register_timer(
                TimerOwner::CmosOneSecond,
                CmosTimerSync::ONE_SECOND_DELAY_USEC,
                Repeat::Periodic,
                Activation::Inactive,
                "CMOS one-second",
            )
            .unwrap();
        let uip_handle = source_pc
            .register_timer(
                TimerOwner::CmosUip,
                CmosTimerSync::UIP_DELAY_USEC,
                Repeat::Once,
                Activation::Inactive,
                "CMOS UIP",
            )
            .unwrap();
        source_cmos.periodic_timer_handle = Some(periodic_handle);
        source_cmos.one_second_timer_handle = Some(one_second_handle);
        source_cmos.uip_timer_handle = Some(uip_handle);
        source_cmos.write(CMOS_ADDR, REG_STAT_B as u32, 1);
        source_cmos.write(CMOS_DATA, 0x42, 1); // 24-hour + PIE

        let periodic_deadline = source_pc.time_ticks() + 37;
        source_pc
            .activate_timer_at_ticks(periodic_handle, periodic_deadline, Repeat::Periodic)
            .unwrap();
        source_pc
            .activate_timer_at_ticks(one_second_handle, periodic_deadline + 100, Repeat::Periodic)
            .unwrap();

        let periodic_period_usec = source_cmos.periodic_deadline_usec();
        let mut pc_payload = Vec::new();
        source_pc.save(&mut pc_payload).unwrap();
        let mut cmos_payload = Vec::new();
        source_cmos.save(&mut cmos_payload).unwrap();

        let mut restored_pc = BxPcSystemC::new();
        restored_pc.initialize(1_000_000);
        let mut pc_reader =
            SnapshotReader::new(pc_payload.as_slice(), pc_payload.len() as u64).unwrap();
        restored_pc.restore(&mut pc_reader).unwrap();

        let mut restored_cmos = BxCmosC::new();
        let mut cmos_reader =
            SnapshotReader::new(cmos_payload.as_slice(), cmos_payload.len() as u64).unwrap();
        restored_cmos.restore(&mut cmos_reader).unwrap();
        let restored_state = restored_cmos.post_restore_snapshot_v3();

        assert_eq!(restored_pc.time_ticks(), source_pc.time_ticks());
        assert_eq!(
            restored_pc.next_timer_deadline_at(),
            Some(periodic_deadline),
            "the PC-system phase must remain at the saved periodic deadline"
        );
        assert_eq!(restored_pc.timer_countdown(periodic_handle), 37);
        assert_eq!(restored_state.periodic_period_usec, periodic_period_usec);
        assert_eq!(restored_state.periodic_timer_handle, Some(periodic_handle));
        assert_eq!(
            restored_state.one_second_timer_handle,
            Some(one_second_handle)
        );
        assert_eq!(restored_state.uip_timer_handle, Some(uip_handle));
        assert!(!restored_state.irq8_level);
        assert!(
            !restored_cmos.check_irq8(),
            "restore must not manufacture an IRQ edge"
        );

        restored_pc
            .validate_timer_handle_owner(periodic_handle, TimerOwner::CmosPeriodic)
            .unwrap();
        restored_pc
            .validate_timer_handle_owner(one_second_handle, TimerOwner::CmosOneSecond)
            .unwrap();
        restored_pc
            .validate_timer_handle_owner(uip_handle, TimerOwner::CmosUip)
            .unwrap();

        restored_pc.tickn(36);
        assert!(!restored_pc.has_fired_timers());
        restored_pc.tickn(1);
        let (owners, counts, count) = restored_pc.take_fired_timers();
        assert_eq!(count, 1);
        assert_eq!(owners[0], TimerOwner::CmosPeriodic);
        assert_eq!(counts[0], 1);

        restored_cmos.periodic_timer();
        assert_eq!(restored_cmos.ram[REG_STAT_C as usize] & 0xC0, 0xC0);
        assert!(restored_cmos.check_irq8());
        assert!(!restored_cmos.check_irq8());
        assert_eq!(
            restored_pc.timer_countdown(periodic_handle),
            periodic_period_usec.unwrap()
        );
    }
}
