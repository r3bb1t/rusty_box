//! Packet phases and the final PIO response preserved by QEMU VMState.

use core::fmt;

pub(super) const INTERRUPT_REASON_MASK: u8 = 7;

#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum AtapiPhase {
    Packet = 1,
    DataIn = 2,
    Complete = 3,
}

impl AtapiPhase {
    pub(crate) const fn matches(self, reason: u8) -> bool {
        reason & INTERRUPT_REASON_MASK == self as u8
    }

    pub(super) const fn set(self, reason: u8) -> u8 {
        (reason & !INTERRUPT_REASON_MASK) | self as u8
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum AtapiReadCommand {
    Read10 = 0x28,
    Read12 = 0xA8,
    ReadCd = 0xBE,
}

impl AtapiReadCommand {
    pub(crate) const fn from_opcode(opcode: u8) -> Option<Self> {
        match opcode {
            0x28 => Some(Self::Read10),
            0xA8 => Some(Self::Read12),
            0xBE => Some(Self::ReadCd),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum AtapiBlockLayout {
    UserData = super::harddrv::CDROM_SECTOR_SIZE,
    Raw = 2352,
}

// 0xffff is interpreted as 0xfffe by QEMU's ATAPI byte-count limit.
const MAX_REPLY_BYTES: usize = 0xFFFE;

pub(crate) struct QemuAtapiReply {
    bytes: [u8; MAX_REPLY_BYTES],
    length: usize,
    cursor: usize,
}

impl QemuAtapiReply {
    pub(crate) fn new(length: usize) -> Option<Self> {
        (1..=MAX_REPLY_BYTES).contains(&length).then(|| Self {
            bytes: [0; MAX_REPLY_BYTES],
            length,
            cursor: 0,
        })
    }

    pub(crate) fn buffer(&mut self) -> &mut [u8] {
        &mut self.bytes[..self.length]
    }

    pub(crate) fn pending_bytes(&self) -> &[u8] {
        &self.bytes[self.cursor..self.length]
    }

    pub(super) fn read(&mut self, out: &mut [u8], element: usize) -> usize {
        let count = (self.length - self.cursor).min(out.len());
        let count = count - count % element;
        let end = self.cursor + count;
        out[..count].copy_from_slice(&self.bytes[self.cursor..end]);
        self.cursor = end;
        count
    }

    pub(super) fn complete(&self) -> bool {
        self.cursor == self.length
    }
}

impl fmt::Debug for QemuAtapiReply {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("QemuAtapiReply")
            .field("length", &self.length)
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}
