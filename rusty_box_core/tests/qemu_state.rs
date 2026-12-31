#![cfg(feature = "qemu-state")]

use std::convert::Infallible;

use rusty_box_core::snap::qemu::firmware::{
    FirmwareAcpiRegions, FirmwareConfiguration, FirmwareCursor, FirmwareDmaAddress,
    FirmwareSelector, FirmwareStateFault, FirmwareStateVersion,
};
use rusty_box_core::snap::qemu::global_state::{
    GlobalState, GlobalStateFault, RunState, Suspension,
};
use rusty_box_core::snap::qemu::ram::{
    RamBlock, RamBlockName, RamCursor, RamFault, RamPage, RamPageOffset, RamPageSize, RamRecord,
};
use rusty_box_core::snap::qemu::*;
use rusty_box_core::snap::{
    BoundedReader, ByteCount, SnapError, SnapRead, SnapWrite, StreamError, StreamOffset,
    StreamResult,
};

struct Buffer(Vec<u8>);

impl SnapWrite for Buffer {
    type Error = Infallible;

    fn write_bytes(&mut self, data: &[u8]) -> StreamResult<Self::Error> {
        self.0.extend_from_slice(data);
        Ok(())
    }
}

#[test]
fn global_run_state_preserves_suspension_and_rejects_bad_names() {
    let id = MigrationSectionId::from_wire(2);
    let section = DeviceSection::new(
        id,
        b"globalstate",
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(1),
    )
    .unwrap();
    let state = GlobalState {
        run_state: RunState::Suspended,
        suspension: Suspension::Awake,
    };
    assert!(state.restore_suspended());
    let mut body = Buffer(Vec::new());
    state.write(&mut body).unwrap();
    SectionFooters::Present.write(&mut body, id).unwrap();
    let mut source = body.0.as_slice();
    assert_eq!(GlobalState::read(&section, &mut source).unwrap(), state);
    SectionFooters::Present.read(&mut source, id).unwrap();
    body.0[3] = 4;
    assert!(matches!(
        GlobalState::read(&section, &mut body.0.as_slice()),
        Err(SnapError::Rejected(GlobalStateFault::NameLength { declared })) if declared.bytes() == 4
    ));
}

#[test]
fn firmware_state_binds_cursor_and_optional_regions_to_the_version() {
    let id = MigrationSectionId::from_wire(3);
    let v2 = DeviceSection::new(
        id,
        b"fw_cfg",
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(2),
    )
    .unwrap();
    let state = FirmwareConfiguration {
        version: FirmwareStateVersion::V2,
        selector: FirmwareSelector::from_wire(0x23),
        cursor: FirmwareCursor::from_wire(0x10800),
        dma: Some(FirmwareDmaAddress::from_wire(0x100000000)),
        acpi: Some(FirmwareAcpiRegions {
            tables: ByteCount::new(0x20000),
            linker: ByteCount::new(0x1000),
            rsdp: ByteCount::new(36),
        }),
    };
    let mut body = Buffer(Vec::new());
    state.write(&mut body).unwrap();
    SectionFooters::Present.write(&mut body, id).unwrap();
    let mut source = SectionReader::new(body.0.as_slice());
    assert_eq!(
        FirmwareConfiguration::read(&v2, &mut source).unwrap(),
        state
    );
    SectionFooters::Present.read(&mut source, id).unwrap();

    let legacy = FirmwareConfiguration {
        version: FirmwareStateVersion::V1,
        ..state
    };
    let mut target = Buffer(Vec::new());
    assert!(matches!(
        legacy.write(&mut target),
        Err(SnapError::Rejected(FirmwareStateFault::LegacyCursor { found })) if found == state.cursor
    ));
    assert!(target.0.is_empty());
}

#[test]
fn reads_and_writes_v3_section_framing() {
    let stream = b"QEVM\0\0\0\x03\x04\0\0\0\x06\x03ram\0\0\0\x02\0\0\0\x04\x7e\0\0\0\x06\0";
    let mut input = &stream[..];
    assert_eq!(
        MigrationVersion::read(&mut input).unwrap(),
        MigrationVersion::V3
    );
    let MigrationRecord::Full(section) = MigrationRecord::read(&mut input).unwrap() else {
        panic!("missing section");
    };
    assert_eq!(section.name().as_bytes(), b"ram");
    assert_eq!(section.id().wire(), 6);
    assert_eq!(section.instance().wire(), 2);
    assert_eq!(section.version().wire(), 4);
    SectionFooters::Present
        .read(&mut input, section.id())
        .unwrap();
    assert_eq!(
        MigrationRecord::read(&mut input).unwrap(),
        MigrationRecord::End
    );

    let mut target = Buffer(Vec::new());
    MigrationVersion::V3.write(&mut target).unwrap();
    MigrationRecord::Full(section).write(&mut target).unwrap();
    SectionFooters::Present
        .write(&mut target, section.id())
        .unwrap();
    MigrationRecord::End.write(&mut target).unwrap();
    assert_eq!(target.0, stream);
}

#[test]
fn subsection_lookahead_leaves_siblings_and_footer_in_the_stream() {
    let bytes = b"\x05\x09cpu/outer\0\0\0\x01\x05\x0ecpu/outer/deep\0\0\0\x02\x7e\0\0\0\x01";
    let mut source = SectionReader::new(&bytes[..]);
    let outer = source.read_subsection(b"cpu").unwrap().unwrap();
    assert_eq!(outer.name().as_bytes(), b"cpu/outer");
    assert_eq!(outer.version().wire(), 1);
    assert!(source.read_subsection(b"cpu/sibling").unwrap().is_none());
    let subsection = source.read_subsection(b"cpu/outer").unwrap().unwrap();
    assert_eq!(subsection.name().as_bytes(), b"cpu/outer/deep");
    assert_eq!(subsection.version().wire(), 2);
    assert!(source.read_subsection(b"cpu").unwrap().is_none());
    SectionFooters::Present
        .read(&mut source, MigrationSectionId::from_wire(1))
        .unwrap();
}

#[test]
fn a_nested_body_may_begin_with_the_subsection_marker() {
    for selected_drive in [0, 1] {
        let body = [0x05, selected_drive];
        let mut source = SectionReader::new(&body[..]);
        assert!(source.read_subsection(b"ide_bus").unwrap().is_none());
        let mut restored = [0; 2];
        source.read_bytes(&mut restored).unwrap();
        assert_eq!(restored, body);
    }

    let bytes = b"\x05\x09ide_bus/\0\0\0\0\x01";
    let mut source = SectionReader::new(&bytes[..]);
    assert_eq!(
        source.read_subsection(b"ide_bus"),
        Err(SnapError::Rejected(FramingFault::SubsectionNameContainsNul))
    );
}

#[test]
fn subsection_reader_reports_consumption_with_and_without_an_absolute_cursor() {
    let bytes = b"prefix\x05\0";
    let mut relative = SectionReader::new(&bytes[6..]);
    assert_eq!(relative.position(), Some(StreamOffset::new(0)));
    assert!(relative.read_subsection(b"ide_bus").unwrap().is_none());
    assert_eq!(relative.position(), Some(StreamOffset::new(0)));
    assert_eq!(relative.read_u8().unwrap(), 0x05);
    assert_eq!(relative.position(), Some(StreamOffset::new(1)));

    let mut source = BoundedReader::new(
        ByteCount::new(bytes.len() as u64),
        |at: StreamOffset, out: &mut [u8]| {
            let start = at.bytes() as usize;
            out.copy_from_slice(&bytes[start..start + out.len()]);
            Ok::<(), Infallible>(())
        },
    );
    source.read_bytes(&mut [0; 6]).unwrap();
    let mut absolute = SectionReader::new(source);
    assert_eq!(absolute.position(), Some(StreamOffset::new(6)));
    assert!(absolute.read_subsection(b"ide_bus").unwrap().is_none());
    assert_eq!(absolute.position(), Some(StreamOffset::new(6)));
    assert_eq!(absolute.read_u8().unwrap(), 0x05);
    assert_eq!(absolute.position(), Some(StreamOffset::new(7)));
}

#[test]
fn writes_an_explicit_device_and_subsection_header() {
    let id = MigrationSectionId::from_wire(55);
    let section = DeviceSection::new(
        id,
        b"cpu",
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(22),
    )
    .unwrap();
    let subsection =
        DeviceSubsection::new(b"cpu/vfp", MigrationSectionVersion::from_wire(3)).unwrap();
    let mut bytes = Buffer(Vec::new());
    MigrationRecord::Full(section).write(&mut bytes).unwrap();
    subsection.write(&mut bytes).unwrap();
    let mut input = SectionReader::new(bytes.0.as_slice());
    assert_eq!(
        MigrationRecord::read(&mut input).unwrap(),
        MigrationRecord::Full(section)
    );
    assert_eq!(input.read_subsection(b"cpu").unwrap(), Some(subsection));
}

#[test]
fn rejects_bad_framing_with_structured_errors() {
    assert!(matches!(
        MigrationVersion::read(&mut &b"QEVM\0\0\0\x02"[..]),
        Err(SnapError::Rejected(FramingFault::UnsupportedVersion { found }))
            if found.wire() == 2
    ));
    assert!(matches!(
        MigrationRecord::read(&mut &b"\x7e"[..]),
        Err(SnapError::Rejected(FramingFault::UnexpectedMarker { found }))
            if found.byte() == 0x7e
    ));
    assert!(matches!(
        MigrationRecord::read(&mut &b"\x04\0\0\0\x06\x03ra"[..]),
        Err(SnapError::Stream(StreamError::Truncated { .. }))
    ));
}

#[test]
fn captures_ram_records_with_block_identity() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0x2004_u64.to_be_bytes());
    bytes.extend_from_slice(b"\x03ram");
    bytes.extend_from_slice(&0x2000_u64.to_be_bytes());
    bytes.extend_from_slice(&0x8_u64.to_be_bytes());
    bytes.extend_from_slice(b"\x03ram");
    bytes.extend_from_slice(&[0x91; 4096]);
    bytes.extend_from_slice(&0x10_u64.to_be_bytes());
    bytes.extend_from_slice(&0x1022_u64.to_be_bytes());
    bytes.push(0);
    bytes.extend_from_slice(&0x10_u64.to_be_bytes());

    let mut input = &bytes[..];
    let mut cursor = RamCursor::new(RamPageSize::Kib4);
    let mut page = [0; 4096];
    let name = RamBlockName::new(b"ram").unwrap();
    let RamRecord::Block(block) = cursor.next(&mut input, &mut page).unwrap() else {
        panic!("RAM block definition");
    };
    assert_eq!(block.name(), &name);
    assert_eq!(block.length().bytes(), 8192);
    let RamRecord::Page(record) = cursor.next(&mut input, &mut page).unwrap() else {
        panic!("RAM page");
    };
    assert_eq!(record.name(), &name);
    assert_eq!(record.offset(), RamPageOffset::from_bytes(0));
    assert_eq!(record.data(), &[0x91; 4096]);
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Ok(RamRecord::End)
    ));
    let RamRecord::Page(record) = cursor.next(&mut input, &mut page).unwrap() else {
        panic!("zero RAM page");
    };
    assert_eq!(record.name(), &name);
    assert_eq!(record.offset(), RamPageOffset::from_bytes(4096));
    assert_eq!(record.data(), &[0; 4096]);
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Ok(RamRecord::End)
    ));
}

#[test]
fn ram_inventory_rejects_duplicate_names_and_excess_entries() {
    let mut bytes = 0x2004_u64.to_be_bytes().to_vec();
    for _ in 0..2 {
        bytes.extend_from_slice(b"\x03ram");
        bytes.extend_from_slice(&0x1000_u64.to_be_bytes());
    }
    let mut input = bytes.as_slice();
    let mut cursor = RamCursor::new(RamPageSize::Kib4);
    let mut page = [0; 4096];
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Ok(RamRecord::Block(_))
    ));
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Err(SnapError::Rejected(RamFault::DuplicateBlock { name })) if name.as_bytes() == b"ram"
    ));

    let mut bytes = (33 * 4096_u64 | 4).to_be_bytes().to_vec();
    for n in 1..=33 {
        bytes.extend_from_slice(&[1, n]);
        bytes.extend_from_slice(&4096_u64.to_be_bytes());
    }
    let mut input = bytes.as_slice();
    let mut cursor = RamCursor::new(RamPageSize::Kib4);
    for _ in 0..32 {
        assert!(matches!(
            cursor.next(&mut input, &mut page),
            Ok(RamRecord::Block(_))
        ));
    }
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Err(SnapError::Rejected(RamFault::InventoryFull { limit })) if limit.items() == 32
    ));
}

#[test]
fn ram_page_requires_a_declared_block_and_valid_low_bits() {
    let mut bytes = 0x1004_u64.to_be_bytes().to_vec();
    bytes.extend_from_slice(b"\x03ram");
    bytes.extend_from_slice(&4096_u64.to_be_bytes());
    let inventory_end = bytes.len();
    bytes.extend_from_slice(&2_u64.to_be_bytes());
    bytes.extend_from_slice(b"\x05other\0");
    let mut input = bytes.as_slice();
    let mut cursor = RamCursor::new(RamPageSize::Kib4);
    let mut page = [0; 4096];
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Ok(RamRecord::Block(_))
    ));
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Err(SnapError::Rejected(RamFault::UnknownBlock { name })) if name.as_bytes() == b"other"
    ));

    bytes.truncate(inventory_end);
    bytes.extend_from_slice(&0x1008_u64.to_be_bytes());
    bytes.extend_from_slice(b"\x03ram");
    let mut input = bytes.as_slice();
    let mut cursor = RamCursor::new(RamPageSize::Kib4);
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Ok(RamRecord::Block(_))
    ));
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Err(SnapError::Rejected(RamFault::PageOutsideBlock { offset, .. })) if offset.bytes() == 4096
    ));
    // Address bits below the target page size are reserved for record flags.
    bytes[inventory_end + 7] = 9;
    let mut input = bytes.as_slice();
    let mut cursor = RamCursor::new(RamPageSize::Kib4);
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Ok(RamRecord::Block(_))
    ));
    assert!(matches!(
        cursor.next(&mut input, &mut page),
        Err(SnapError::Rejected(RamFault::UnsupportedRecord { flags, .. })) if flags.wire() == 9
    ));
}

#[test]
fn checkpoint_inspection_rejects_a_continued_page_outside_its_block() {
    use rusty_box_core::snap::qemu::configuration::{
        CheckpointFault, CheckpointPrefix, MachineProfile,
    };

    let mut bytes = b"QEVM\0\0\0\x03\x07\0\0\0\x0epc-i440fx-11.2".to_vec();
    bytes.extend_from_slice(b"\x01\0\0\0\x01\x03ram\0\0\0\0\0\0\0\x04");
    bytes.extend_from_slice(&0x1004_u64.to_be_bytes());
    bytes.extend_from_slice(b"\x06pc.ram");
    bytes.extend_from_slice(&4096_u64.to_be_bytes());
    bytes.extend_from_slice(&0x10_u64.to_be_bytes());
    bytes.extend_from_slice(b"\x7e\0\0\0\x01\x03\0\0\0\x01");
    bytes.extend_from_slice(&2_u64.to_be_bytes());
    bytes.extend_from_slice(b"\x06pc.ram\0");
    bytes.extend_from_slice(&0x1022_u64.to_be_bytes());

    let mut input = bytes.as_slice();
    let prefix = CheckpointPrefix::read(&mut input, MachineProfile::PcI440FxV11_2).unwrap();
    assert!(matches!(
        prefix.inspect(&mut input, &mut [0; 4096]),
        Err(SnapError::Rejected(CheckpointFault::Ram(RamFault::PageOutsideBlock { block, offset })))
            if block.name().as_bytes() == b"pc.ram" && offset.bytes() == 4096
    ));
}

#[test]
fn checkpoint_requires_exact_profile_and_stops_before_unknown_device_state() {
    use rusty_box_core::snap::qemu::configuration::{
        CheckpointFault, CheckpointPrefix, MachineProfile,
    };

    let mut bytes = b"QEVM\0\0\0\x03\x07\0\0\0\x0epc-i440fx-11.2".to_vec();
    bytes.extend_from_slice(b"\x04\0\0\0\x02\x03new\0\0\0\0\0\0\0\x01opaque");
    let mut wrong_profile = bytes.as_slice();
    assert!(matches!(
        CheckpointPrefix::read(&mut wrong_profile, MachineProfile::ArmVirtV11_2),
        Err(SnapError::Rejected(CheckpointFault::MachineMismatch { .. }))
    ));
    let mut reader = bytes.as_slice();
    assert!(matches!(
        CheckpointPrefix::read(&mut reader, MachineProfile::PcI440FxV11_2),
        Err(SnapError::Rejected(CheckpointFault::UnsupportedCompleteSection { section }))
            if section.name().as_bytes() == b"new"
    ));
    assert_eq!(reader, b"opaque");
    assert!(matches!(
        CheckpointPrefix::read(&mut &b"QEVM\0\0\0\x03\0"[..], MachineProfile::PcI440FxV11_2),
        Err(SnapError::Rejected(CheckpointFault::MissingConfiguration { found }))
            if found.byte() == 0
    ));
}

#[test]
fn arm_requires_the_target_page_subsection_for_four_kib_ram_records() {
    use rusty_box_core::snap::qemu::configuration::{
        CheckpointFault, CheckpointPrefix, MachineProfile,
    };

    let machine = MachineProfile::ArmVirtV11_2;
    let mut wire = b"QEVM\0\0\0\x03\x07\0\0\0\x09virt-11.2".to_vec();
    let ram = b"\x01\0\0\0\x01\x03ram\0\0\0\0\0\0\0\x04";
    let mut missing = wire.clone();
    missing.extend_from_slice(ram);
    assert!(matches!(
        CheckpointPrefix::read(&mut missing.as_slice(), machine),
        Err(SnapError::Rejected(CheckpointFault::PageSizeMismatch { expected, found }))
            if expected.bits() == 12 && found.bits() == 10
    ));

    wire.extend_from_slice(b"\x05\x1econfiguration/target-page-bits\0\0\0\x01\0\0\0\x0c");
    wire.extend_from_slice(ram);
    let parsed = CheckpointPrefix::read(&mut wire.as_slice(), machine).unwrap();
    assert_eq!(parsed.page_bits().bits(), 12);
}

#[derive(Default)]
struct StagedCheckpoint {
    primary_pages: Vec<u8>,
    device_values: Vec<u16>,
    finished: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum StagingFault {
    UnknownDevice,
    MissingDevice,
}

impl CheckpointSink for StagedCheckpoint {
    type Fault = StagingFault;

    fn ram_block(&mut self, _: RamBlock) -> Result<(), Self::Fault> {
        Ok(())
    }

    fn ram_page(&mut self, page: RamPage<'_>) -> Result<(), Self::Fault> {
        assert_eq!(page.name().as_bytes(), b"pc.ram");
        self.primary_pages.extend_from_slice(page.data());
        Ok(())
    }

    fn complete_section<R: SnapRead>(
        &mut self,
        section: &DeviceSection,
        source: &mut SectionReader<R>,
    ) -> Result<(), SnapError<Self::Fault, R::Error>> {
        if section.name().as_bytes() != b"test-device" {
            return Err(SnapError::Rejected(StagingFault::UnknownDevice));
        }
        self.device_values.push(source.read_be_u16()?);
        Ok(())
    }

    fn finish(&mut self, _: &CheckpointInventory<'_>) -> Result<(), Self::Fault> {
        if self.device_values.is_empty() {
            return Err(StagingFault::MissingDevice);
        }
        self.finished = true;
        Ok(())
    }
}

fn staged_fixture() -> Buffer {
    let mut buffer = Buffer(b"QEVM\0\0\0\x03\x07\0\0\0\x0epc-i440fx-11.2".to_vec());
    let id = MigrationSectionId::from_wire(1);
    let section = DeviceSection::new(
        id,
        b"ram",
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(4),
    )
    .unwrap();
    MigrationRecord::Start(section).write(&mut buffer).unwrap();
    buffer.0.extend_from_slice(&0x1004_u64.to_be_bytes());
    buffer.0.extend_from_slice(b"\x06pc.ram");
    buffer.0.extend_from_slice(&4096_u64.to_be_bytes());
    buffer.0.extend_from_slice(&0x10_u64.to_be_bytes());
    SectionFooters::Present.write(&mut buffer, id).unwrap();
    MigrationRecord::Finish(id).write(&mut buffer).unwrap();
    buffer.0.extend_from_slice(&8_u64.to_be_bytes());
    buffer.0.extend_from_slice(b"\x06pc.ram");
    buffer.0.extend_from_slice(&[0x68; 4096]);
    buffer.0.extend_from_slice(&0x10_u64.to_be_bytes());
    SectionFooters::Present.write(&mut buffer, id).unwrap();
    buffer
}

fn write_test_device(buffer: &mut Buffer, id: u32, name: &[u8]) {
    let id = MigrationSectionId::from_wire(id);
    let section = DeviceSection::new(
        id,
        name,
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(1),
    )
    .unwrap();
    MigrationRecord::Full(section).write(buffer).unwrap();
    buffer.0.extend_from_slice(&0x1932_u16.to_be_bytes());
    SectionFooters::Present.write(buffer, id).unwrap();
}

struct FixtureCheckpoint;

impl CheckpointSource for FixtureCheckpoint {
    type Fault = Infallible;

    fn read_ram_page(
        &mut self,
        _: &RamBlock,
        offset: RamPageOffset,
        page: &mut [u8; 4096],
    ) -> Result<(), Self::Fault> {
        page.fill(if offset.bytes() == 0 { 0x68 } else { 0 });
        Ok(())
    }

    fn write_device<W: SnapWrite>(
        &mut self,
        _: &DeviceSection,
        target: &mut W,
    ) -> Result<(), SnapError<Self::Fault, W::Error>> {
        Ok(target.write_bytes(&0x1932_u16.to_be_bytes())?)
    }
}

#[test]
fn encodes_ram_inventory_and_versioned_devices_with_bounded_scratch() {
    use rusty_box_core::snap::qemu::configuration::MachineProfile;

    let name = RamBlockName::new(b"pc.ram").unwrap();
    let blocks = [RamBlock::new(name, ByteCount::new(4096))];
    let device = DeviceSection::new(
        MigrationSectionId::from_wire(2),
        b"test-device",
        MigrationInstanceId::from_wire(0),
        MigrationSectionVersion::from_wire(1),
    )
    .unwrap();
    let options = EncodeOptions {
        profile: MachineProfile::PcI440FxV11_2,
        ram_section: MigrationSectionId::from_wire(1),
        description: Some(b"{}"),
    };
    let mut buffer = Buffer(Vec::new());
    let mut scratch = [0; 4096];
    encode_checkpoint(
        &mut buffer,
        options,
        CheckpointLayout {
            ram: &blocks,
            devices: &[device],
        },
        &mut scratch,
        &mut FixtureCheckpoint,
    )
    .unwrap();

    let mut expected = staged_fixture();
    write_test_device(&mut expected, 2, b"test-device");
    MigrationRecord::End.write(&mut expected).unwrap();
    MigrationRecord::Description(DescriptionLength::from_wire(2))
        .write(&mut expected)
        .unwrap();
    expected.write_bytes(b"{}").unwrap();
    assert_eq!(buffer.0, expected.0);

    let blocks = [RamBlock::new(name, ByteCount::new(8192))];
    buffer.0.clear();
    encode_checkpoint(
        &mut buffer,
        options,
        CheckpointLayout {
            ram: &blocks,
            devices: &[device],
        },
        &mut scratch,
        &mut FixtureCheckpoint,
    )
    .unwrap();
    assert!(buffer.0.len() < 4300);
    let mut sink = StagedCheckpoint::default();
    decode_checkpoint(
        buffer.0.as_slice(),
        DecodeOptions::new(options.profile)
            .with_description_limit(ByteCount::new(2))
            .with_required_end(),
        &mut scratch,
        &mut [None],
        &mut sink,
    )
    .unwrap();
    assert_eq!(&sink.primary_pages[..4096], &[0x68; 4096]);
    assert_eq!(&sink.primary_pages[4096..], &[0; 4096]);

    buffer.0.clear();
    assert!(matches!(
        encode_checkpoint(
            &mut buffer,
            options,
            CheckpointLayout {
                ram: &blocks,
                devices: &[device, device]
            },
            &mut scratch,
            &mut FixtureCheckpoint,
        ),
        Err(SnapError::Rejected(EncodeFault::DuplicateSectionId { .. }))
    ));
    assert!(buffer.0.is_empty());
}

#[test]
fn decoder_stages_ram_and_versioned_devices_through_eof() {
    use rusty_box_core::snap::qemu::configuration::MachineProfile;

    let mut buffer = staged_fixture();
    write_test_device(&mut buffer, 2, b"test-device");
    MigrationRecord::End.write(&mut buffer).unwrap();
    MigrationRecord::Description(DescriptionLength::from_wire(2))
        .write(&mut buffer)
        .unwrap();
    buffer.0.extend_from_slice(b"{}");
    let mut scratch = [0; 4096];
    let mut inventory = [None; 2];
    let mut sink = StagedCheckpoint::default();
    let decoded = decode_checkpoint(
        buffer.0.as_slice(),
        DecodeOptions::new(MachineProfile::PcI440FxV11_2)
            .with_description_limit(ByteCount::new(1024))
            .with_required_end(),
        &mut scratch,
        &mut inventory,
        &mut sink,
    )
    .unwrap();
    assert_eq!(decoded.primary_ram().length().bytes(), 4096);
    assert_eq!(
        decoded.sections()[0].unwrap().name().as_bytes(),
        b"test-device"
    );
    assert_eq!(sink.primary_pages, [0x68; 4096]);
    assert_eq!(sink.device_values, [0x1932]);
    assert!(sink.finished);

    buffer.0.push(0x55);
    let mut sink = StagedCheckpoint::default();
    assert!(matches!(
        decode_checkpoint(
            buffer.0.as_slice(),
            DecodeOptions::new(MachineProfile::PcI440FxV11_2)
                .with_description_limit(ByteCount::new(1024))
                .with_required_end(),
            &mut scratch,
            &mut inventory,
            &mut sink,
        ),
        Err(SnapError::Rejected(DecodeFault::TrailingBytes { .. }))
    ));
    assert!(!sink.finished);
}

#[test]
fn optional_description_accepts_eof_and_still_checks_the_trailer() {
    use rusty_box_core::snap::qemu::configuration::MachineProfile;

    let mut buffer = staged_fixture();
    write_test_device(&mut buffer, 2, b"test-device");
    MigrationRecord::End.write(&mut buffer).unwrap();
    let eof = buffer.0.len();
    let options = DecodeOptions::new(MachineProfile::PcI440FxV11_2)
        .with_optional_description_limit(ByteCount::new(2))
        .with_required_end();
    let decode = |bytes: &[u8], sink: &mut StagedCheckpoint| {
        decode_checkpoint(bytes, options, &mut [0; 4096], &mut [None], sink).map(|_| ())
    };

    let mut sink = StagedCheckpoint::default();
    decode(&buffer.0, &mut sink).unwrap();
    assert!(sink.finished);

    MigrationRecord::Description(DescriptionLength::from_wire(2))
        .write(&mut buffer)
        .unwrap();
    buffer.0.extend_from_slice(b"{}");
    let mut sink = StagedCheckpoint::default();
    decode(&buffer.0, &mut sink).unwrap();
    assert!(sink.finished);

    for length in [eof + 1, buffer.0.len() - 1] {
        let mut sink = StagedCheckpoint::default();
        assert!(matches!(
            decode(&buffer.0[..length], &mut sink),
            Err(SnapError::Stream(_))
        ));
        assert!(!sink.finished);
    }

    buffer.0.push(0x55);
    let mut sink = StagedCheckpoint::default();
    assert!(matches!(
        decode(&buffer.0, &mut sink),
        Err(SnapError::Rejected(DecodeFault::TrailingBytes { .. }))
    ));
    assert!(!sink.finished);

    buffer.0.truncate(eof);
    MigrationRecord::Description(DescriptionLength::from_wire(3))
        .write(&mut buffer)
        .unwrap();
    assert!(matches!(
        decode(&buffer.0, &mut sink),
        Err(SnapError::Rejected(DecodeFault::DescriptionTooLong { declared, limit }))
            if declared.bytes() == 3 && limit.bytes() == 2
    ));
    assert!(!sink.finished);
}

#[test]
fn incomplete_checkpoints_never_finish_the_staged_machine() {
    use rusty_box_core::snap::qemu::configuration::MachineProfile;

    let mut scratch = [0; 4096];
    let mut inventory = [None; 2];
    let mut sink = StagedCheckpoint::default();
    let options = DecodeOptions::new(MachineProfile::PcI440FxV11_2);
    let mut buffer = staged_fixture();
    write_test_device(&mut buffer, 2, b"test-device");
    write_test_device(&mut buffer, 2, b"different-device");
    assert!(matches!(
        decode_checkpoint(buffer.0.as_slice(), options, &mut scratch, &mut inventory, &mut sink),
        Err(SnapError::Rejected(DecodeFault::DuplicateSectionId { section })) if section.wire() == 2
    ));
    assert_eq!(sink.device_values, [0x1932]);
    assert!(!sink.finished);

    let mut buffer = staged_fixture();
    write_test_device(&mut buffer, 2, b"unknown");
    assert!(matches!(
        decode_checkpoint(
            buffer.0.as_slice(),
            options,
            &mut scratch,
            &mut inventory,
            &mut sink
        ),
        Err(SnapError::Rejected(DecodeFault::Destination(
            StagingFault::UnknownDevice
        )))
    ));
    assert!(!sink.finished);
}
