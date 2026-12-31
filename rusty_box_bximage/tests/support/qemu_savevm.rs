use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io;

use rusty_box_bximage::checkpoint::{ReadCheckpointState, StateLength, StateOffset};
use rusty_box_core::snap::qemu::configuration::{CheckpointPrefix, MachineProfile};
use rusty_box_core::snap::qemu::ram::{RamBlock, RamPage, RamPageOffset};
use rusty_box_core::snap::qemu::{
    CheckpointInventory, CheckpointLayout, CheckpointSink, CheckpointSource, DecodeFault,
    DecodeOptions, DeviceSection, EncodeOptions, SectionReader, decode_checkpoint,
    encode_checkpoint,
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

/// Rebuild the RAM records with the production writer. Keep the fixture's
/// device tail so QEMU can check the encoded RAM against its actual machine.
pub fn reencode_ram(profile: MachineProfile, saved: &[u8]) -> Vec<u8> {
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
    rebuilt.0.extend_from_slice(&saved[tail..]);
    rebuilt.0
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
