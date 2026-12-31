use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io;

use rusty_box_bximage::checkpoint::{ReadCheckpointState, StateLength, StateOffset};
use rusty_box_core::snap::qemu::configuration::{CheckpointPrefix, MachineProfile};
use rusty_box_core::snap::qemu::firmware::{FirmwareConfiguration, FirmwareStateVersion};
use rusty_box_core::snap::qemu::global_state::{GlobalState, RunState, Suspension};
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPage, RamPageOffset};
use rusty_box_core::snap::qemu::{
    CheckpointInventory, CheckpointLayout, CheckpointSink, CheckpointSource, DecodeFault,
    DecodeOptions, DeviceSection, EncodeOptions, MigrationRecord, SectionFooters, SectionReader,
    decode_checkpoint, encode_checkpoint,
};
use rusty_box_core::snap::{
    BoundedReader, ByteCount, SnapError, SnapRead, SnapWrite, StreamOffset, StreamResult,
};

struct CapturedRam {
    blocks: Vec<RamBlock>,
    pages: Vec<BTreeMap<u64, [u8; 4096]>>,
}

#[derive(Debug)]
enum CaptureFault {
    FirstDevice(DeviceSection),
    UnexpectedStreamEnd,
    UndeclaredRam,
}

impl CheckpointSink for CapturedRam {
    type Fault = CaptureFault;

    fn ram_block(&mut self, block: RamBlock) -> Result<(), Self::Fault> {
        self.blocks.push(block);
        self.pages.push(BTreeMap::new());
        Ok(())
    }

    fn ram_page(&mut self, page: RamPage<'_>) -> Result<(), Self::Fault> {
        let index = self
            .blocks
            .iter()
            .position(|block| block.name() == page.name())
            .ok_or(CaptureFault::UndeclaredRam)?;
        let offset = page.offset().bytes();
        if page.data().iter().all(|byte| *byte == 0) {
            self.pages[index].remove(&offset);
        } else {
            self.pages[index].insert(offset, page.data().try_into().unwrap());
        }
        Ok(())
    }

    fn complete_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        _: &mut SectionReader<R>,
    ) -> Result<(), SnapError<Self::Fault, R::Error>> {
        Err(SnapError::Rejected(CaptureFault::FirstDevice(*section)))
    }

    fn finish(&mut self, _: &CheckpointInventory<'_>) -> Result<(), Self::Fault> {
        Err(CaptureFault::UnexpectedStreamEnd)
    }
}

impl CheckpointSource for CapturedRam {
    type Fault = CaptureFault;

    fn read_ram_page(
        &mut self,
        block: &RamBlock,
        offset: RamPageOffset,
        page: &mut [u8; 4096],
    ) -> Result<(), Self::Fault> {
        let index = self
            .blocks
            .iter()
            .position(|entry| entry == block)
            .ok_or(CaptureFault::UndeclaredRam)?;
        if let Some(data) = self.pages[index].get(&offset.bytes()) {
            page.copy_from_slice(data);
        } else {
            page.fill(0);
        }
        Ok(())
    }

    fn write_device<W: SnapWrite>(
        &mut self,
        section: &DeviceSection,
        _: &mut W,
    ) -> Result<(), SnapError<Self::Fault, W::Error>> {
        Err(SnapError::Rejected(CaptureFault::FirstDevice(*section)))
    }
}

/// Rebuild the RAM, firmware and run-state records around the fixture's remaining
/// device bodies so QEMU can check the encoders against its actual machine.
pub fn reencode_checkpoint_records(profile: MachineProfile, saved: &[u8]) -> Vec<u8> {
    let prefix = CheckpointPrefix::read(&mut &*saved, profile).unwrap();
    let mut source = BoundedReader::new(
        ByteCount::new(saved.len() as u64),
        |at: StreamOffset, out: &mut [u8]| {
            let at = usize::try_from(at.bytes()).unwrap();
            out.copy_from_slice(&saved[at..at + out.len()]);
            Ok::<_, Infallible>(())
        },
    );
    let mut ram = CapturedRam {
        blocks: Vec::new(),
        pages: Vec::new(),
    };
    let mut scratch = [0; 4096];
    let mut device_headers = [None];
    let first = decode_checkpoint(
        &mut source,
        DecodeOptions::new(profile),
        &mut scratch,
        &mut device_headers,
        &mut ram,
    );
    let Err(SnapError::Rejected(DecodeFault::Destination(CaptureFault::FirstDevice(section)))) =
        first
    else {
        panic!("no QEMU device at RAM boundary: {first:?}");
    };
    // Marker, section ID, name length and bytes, instance ID and version.
    let header_len = 14 + section.name().as_bytes().len();
    let tail = usize::try_from(source.position().unwrap().bytes()).unwrap() - header_len;
    let blocks = ram.blocks.clone();
    let mut rebuilt = ExportBuffer(Vec::new());
    encode_checkpoint(
        &mut rebuilt,
        EncodeOptions {
            profile,
            ram_section: prefix.ram_section().id(),
            description: None,
        },
        CheckpointLayout {
            ram: &blocks,
            devices: &[],
        },
        &mut scratch,
        &mut ram,
    )
    .unwrap();
    assert_eq!(rebuilt.0.pop(), Some(0));
    let devices = &saved[tail..];
    let firmware = fixture_section_offset(devices, b"\x06fw_cfg\0\0\0\0\0\0\0\x02");
    let global = fixture_section_offset(devices, b"\x0bglobalstate\0\0\0\0\0\0\0\x01");
    assert!(firmware < global);
    let mut before_global = &devices[..global];
    reencode_firmware(&mut before_global, firmware, &mut rebuilt);
    rebuilt.0.extend_from_slice(before_global);
    reencode_global_state(&devices[global..], &mut rebuilt);
    rebuilt.0
}

fn fixture_section_offset(devices: &[u8], signature: &[u8]) -> usize {
    // This fixture retains QEMU's other device bodies. Locate the one section
    // produced by the serializer under test and validate both of its boundaries.
    let mut matching =
        devices
            .windows(signature.len())
            .enumerate()
            .filter_map(|(index, window)| {
                let header = index.checked_sub(5)?;
                (window == signature && devices[header] == 4).then_some(header)
            });
    let at = matching.next().expect("expected section in QEMU fixture");
    assert!(matching.next().is_none());
    at
}

fn reencode_firmware(devices: &mut &[u8], at: usize, rebuilt: &mut ExportBuffer) {
    let mut source = SectionReader::new(&devices[at..]);
    let MigrationRecord::Full(section) = MigrationRecord::read(&mut source).unwrap() else {
        panic!("expected a complete fw_cfg section");
    };
    let state = FirmwareConfiguration::read(&section, &mut source).unwrap();
    assert_eq!(state.version, FirmwareStateVersion::V2);
    assert!(state.dma.is_some());
    rebuilt.0.extend_from_slice(&devices[..at]);
    let encoded = rebuilt.0.len();
    MigrationRecord::Full(section).write(rebuilt).unwrap();
    state.write(rebuilt).unwrap();
    SectionFooters::Present
        .write(rebuilt, section.id())
        .unwrap();
    let end = at + rebuilt.0.len() - encoded;
    SectionFooters::Present
        .read(&mut source, section.id())
        .unwrap();
    assert_eq!(&rebuilt.0[encoded..], &devices[at..end]);
    *devices = &devices[end..];
}

fn reencode_global_state(devices: &[u8], rebuilt: &mut ExportBuffer) {
    let mut source = devices;
    let MigrationRecord::Full(section) = MigrationRecord::read(&mut source).unwrap() else {
        panic!("expected a complete globalstate section");
    };
    let state = GlobalState::read(&section, &mut source).unwrap();
    assert!(matches!(
        state.run_state,
        RunState::Paused | RunState::Prelaunch
    ));
    assert_eq!(state.suspension, Suspension::Awake);
    SectionFooters::Present
        .read(&mut source, section.id())
        .unwrap();

    let encoded = rebuilt.0.len();
    MigrationRecord::Full(section).write(rebuilt).unwrap();
    state.write(rebuilt).unwrap();
    SectionFooters::Present
        .write(rebuilt, section.id())
        .unwrap();
    assert_eq!(
        &rebuilt.0[encoded..],
        &devices[..devices.len() - source.len()]
    );
    rebuilt.0.extend_from_slice(source);
}

struct ExportBuffer(Vec<u8>);

impl SnapWrite for ExportBuffer {
    type Error = Infallible;

    fn write_bytes(&mut self, data: &[u8]) -> StreamResult<Self::Error> {
        self.0.extend_from_slice(data);
        Ok(())
    }
}

pub struct SavedStream<'a>(pub &'a [u8]);

impl ReadCheckpointState for SavedStream<'_> {
    type Error = io::Error;

    fn state_length(&self) -> StateLength {
        StateLength::from_bytes(self.0.len() as u64)
    }

    fn read_checkpoint_state(&mut self, at: StateOffset, out: &mut [u8]) -> io::Result<()> {
        use io::Read;
        let start = usize::try_from(at.bytes()).map_err(io::Error::other)?;
        let mut reader = self.0.get(start..).ok_or(io::ErrorKind::UnexpectedEof)?;
        reader.read_exact(out)
    }
}
