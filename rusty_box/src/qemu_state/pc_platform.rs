//! QEMU 11.2 VMState records for the stock PC's VMware mouse, ACPI builder,
//! and saved run state.

use rusty_box_core::snap::qemu::global_state::GlobalState;
use rusty_box_core::snap::qemu::{DeviceSection, SectionReader};
use rusty_box_core::snap::{SnapError, SnapRead, SnapWrite, StreamResult};

use super::wire::Wire;
use super::{PcStateFault, PcStateResult};

const MOUSE_QUEUE_WORDS: usize = 1024;
const GLOBAL_STATE_BYTES: usize = 4 + 32 + 2 + 66;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VmMouseFault {
    QueueSize { found: i32 },
    QueueCount { found: u16 },
}

/// QEMU 11.2 `vmmouse` v0 (`hw/i386/vmmouse.c`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VmMouseState {
    /// Full array, including entries outside the active queue.
    pub queue: [u32; MOUSE_QUEUE_WORDS],
    queued_words: u16,
    pub status: u16,
    /// QEMU selects absolute coordinates for any nonzero value.
    pub absolute: u8,
}

impl VmMouseState {
    pub fn new(
        queue: [u32; MOUSE_QUEUE_WORDS],
        queued_words: u16,
        status: u16,
        absolute: u8,
    ) -> Result<Self, VmMouseFault> {
        if usize::from(queued_words) > queue.len() {
            return Err(VmMouseFault::QueueCount {
                found: queued_words,
            });
        }
        Ok(Self {
            queue,
            queued_words,
            status,
            absolute,
        })
    }

    pub const fn queued_words(&self) -> u16 {
        self.queued_words
    }

    pub fn pending(&self) -> &[u32] {
        &self.queue[..usize::from(self.queued_words)]
    }

    pub(super) fn read<R: SnapRead>(
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let queue_size = i32::read(source)?;
        if queue_size != MOUSE_QUEUE_WORDS as i32 {
            return Err(SnapError::Rejected(PcStateFault::VmMouse(
                VmMouseFault::QueueSize { found: queue_size },
            )));
        }
        Self::new(
            Wire::read(source)?,
            u16::read(source)?,
            u16::read(source)?,
            u8::read(source)?,
        )
        .map_err(|fault| SnapError::Rejected(PcStateFault::VmMouse(fault)))
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        (MOUSE_QUEUE_WORDS as i32).write(target)?;
        self.queue.write(target)?;
        self.queued_words.write(target)?;
        self.status.write(target)?;
        self.absolute.write(target)
    }
}

wire_state! {
    /// QEMU 11.2 `acpi_build` v1 (`hw/i386/acpi-build.c`).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct AcpiBuildState {
        /// A nonzero value keeps QEMU from rebuilding the ACPI tables on access.
        pub patched: u8,
    }
}

impl AcpiBuildState {
    pub const fn tables_patched(self) -> bool {
        self.patched != 0
    }

    pub fn write_body<W: SnapWrite>(self, target: &mut W) -> StreamResult<W::Error> {
        self.write(target)
    }
}

/// QEMU 11.2 `globalstate` v1 with the original name padding and reserved bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GlobalStateRecord {
    state: GlobalState,
    wire: [u8; GLOBAL_STATE_BYTES],
}

impl GlobalStateRecord {
    #[cfg(feature = "alloc")]
    pub(super) fn paused(mut self) -> Self {
        use rusty_box_core::snap::qemu::global_state::RunState;

        const NAME: &[u8] = b"paused\0";
        self.state.run_state = RunState::Paused;
        self.wire[..4].copy_from_slice(&(NAME.len() as u32).to_be_bytes());
        self.wire[4..36].fill(0);
        self.wire[4..4 + NAME.len()].copy_from_slice(NAME);
        self
    }

    pub(super) fn read<R: SnapRead>(
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> PcStateResult<Self, R::Error> {
        let mut wire = [0; GLOBAL_STATE_BYTES];
        source.read_bytes(&mut wire)?;
        let state = GlobalState::read(section, &mut wire.as_slice())
            .map_err(|error| error.map_fault(PcStateFault::GlobalState).with_transport())?;
        Ok(Self { state, wire })
    }

    pub const fn state(&self) -> GlobalState {
        self.state
    }

    pub fn write_body<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        target.write_bytes(&self.wire)
    }
}

#[cfg(test)]
mod tests {
    use core::convert::Infallible;

    use rusty_box_core::snap::qemu::global_state::{GlobalStateFault, RunState, Suspension};
    use rusty_box_core::snap::qemu::{
        MigrationInstanceId, MigrationSectionId, MigrationSectionVersion,
    };

    use super::*;
    use crate::qemu_state::PcCheckpointSections;

    struct BodyWriter<'a>(&'a mut [u8]);

    impl SnapWrite for BodyWriter<'_> {
        type Error = Infallible;

        fn write_bytes(&mut self, bytes: &[u8]) -> StreamResult<Self::Error> {
            let (prefix, rest) = core::mem::take(&mut self.0).split_at_mut(bytes.len());
            prefix.copy_from_slice(bytes);
            self.0 = rest;
            Ok(())
        }
    }

    fn section(name: &[u8], version: u32) -> DeviceSection {
        DeviceSection::new(
            MigrationSectionId::from_wire(1),
            name,
            MigrationInstanceId::from_wire(0),
            MigrationSectionVersion::from_wire(version),
        )
        .unwrap()
    }

    #[test]
    fn vmmouse_preserves_the_full_queue_and_checks_its_bounds() {
        const BODY_BYTES: usize = 4 + MOUSE_QUEUE_WORDS * 4 + 2 + 2 + 1;
        let mut body = [0; BODY_BYTES];
        body[..4].copy_from_slice(&1024i32.to_be_bytes());
        body[4..8].copy_from_slice(&0x3442_554Au32.to_be_bytes());
        body[BODY_BYTES - 9..BODY_BYTES - 5].copy_from_slice(&0xABCD_1234u32.to_be_bytes());
        body[BODY_BYTES - 5..].copy_from_slice(&[0, 1, 0xFF, 0xFF, 1]);

        let mut sections = PcCheckpointSections::default();
        let section = section(b"vmmouse", 0);
        sections
            .read_section(&section, &mut SectionReader::new(body.as_slice()))
            .unwrap();
        let mouse = sections.vmmouse.unwrap();
        assert_eq!(mouse.queued_words(), 1);
        assert_eq!(mouse.pending(), &[0x3442_554A]);
        assert_eq!(mouse.queue[MOUSE_QUEUE_WORDS - 1], 0xABCD_1234);
        assert_eq!(mouse.status, 0xFFFF);
        assert_eq!(mouse.absolute, 1);
        let mut output = [0; BODY_BYTES];
        mouse.write_body(&mut BodyWriter(&mut output)).unwrap();
        assert_eq!(output, body);

        body[..4].copy_from_slice(&(-1i32).to_be_bytes());
        assert_eq!(
            VmMouseState::read(&mut SectionReader::new(body.as_slice())),
            Err(SnapError::Rejected(PcStateFault::VmMouse(
                VmMouseFault::QueueSize { found: -1 },
            )))
        );
        body[..4].copy_from_slice(&1024i32.to_be_bytes());
        body[BODY_BYTES - 5..BODY_BYTES - 3].copy_from_slice(&1025u16.to_be_bytes());
        assert_eq!(
            VmMouseState::read(&mut SectionReader::new(body.as_slice())),
            Err(SnapError::Rejected(PcStateFault::VmMouse(
                VmMouseFault::QueueCount { found: 1025 },
            )))
        );
    }

    #[test]
    fn acpi_build_preserves_the_patched_byte_and_checks_section_version() {
        let mut sections = PcCheckpointSections::default();
        let wrong_version = section(b"acpi_build", 0);
        assert_eq!(
            sections.read_section(&wrong_version, &mut SectionReader::new(&[1][..])),
            Err(SnapError::Rejected(PcStateFault::SectionVersion {
                section: wrong_version,
                expected: MigrationSectionVersion::from_wire(1),
            }))
        );

        let section = section(b"acpi_build", 1);
        let mut source = SectionReader::new(&[0xC0, 0x9D][..]);
        sections.read_section(&section, &mut source).unwrap();
        let acpi = sections.acpi_build.unwrap();
        assert!(acpi.tables_patched());
        let mut output = [0];
        acpi.write_body(&mut BodyWriter(&mut output)).unwrap();
        assert_eq!(output, [0xC0]);
        assert_eq!(source.read_u8().unwrap(), 0x9D);
    }

    #[test]
    fn global_state_uses_core_validation_and_preserves_wire_padding() {
        let section = section(b"globalstate", 1);
        let state = GlobalState {
            run_state: RunState::Paused,
            suspension: Suspension::Awake,
        };
        let mut body = [0; GLOBAL_STATE_BYTES];
        state.write(&mut BodyWriter(&mut body)).unwrap();
        body[35] = 0xA5;
        body[103] = 0x5A;

        let mut sections = PcCheckpointSections::default();
        sections
            .read_section(&section, &mut SectionReader::new(body.as_slice()))
            .unwrap();
        let record = sections.global_state.unwrap();
        assert_eq!(record.state(), state);
        let mut output = [0; GLOBAL_STATE_BYTES];
        record.write_body(&mut BodyWriter(&mut output)).unwrap();
        assert_eq!(output, body);

        body[3] = 6;
        assert!(matches!(
            GlobalStateRecord::read(&section, &mut SectionReader::new(body.as_slice())),
            Err(SnapError::Rejected(PcStateFault::GlobalState(
                GlobalStateFault::NameLength { declared },
            ))) if declared.bytes() == 6
        ));
    }
}
