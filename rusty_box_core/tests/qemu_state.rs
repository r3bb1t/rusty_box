#![cfg(feature = "qemu-state")]

use std::convert::Infallible;

use rusty_box_core::snap::qemu::ram::{
    RamBlockName, RamCursor, RamFault, RamPageOffset, RamPageSize, RamRecord,
};
use rusty_box_core::snap::qemu::*;
use rusty_box_core::snap::{SnapError, SnapWrite, StreamError, StreamResult};

struct Buffer(Vec<u8>);

impl SnapWrite for Buffer {
    type Error = Infallible;

    fn write_bytes(&mut self, data: &[u8]) -> StreamResult<Self::Error> {
        self.0.extend_from_slice(data);
        Ok(())
    }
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
