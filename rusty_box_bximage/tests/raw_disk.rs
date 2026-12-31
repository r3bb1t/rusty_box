use rusty_box_bximage::disk::{
    AddressFault, ByteCount, GuestCapacity, GuestOffset, GuestRange, Lba, ReadDisk, WriteDisk,
};
use rusty_box_bximage::raw::{RawDisk, RawError};
use rusty_box_bximage::storage::{SliceStore, SliceStoreMut};

#[test]
fn raw_read_and_write_use_guest_capacity() {
    let mut image = [0; 1024];
    let mut disk = RawDisk::open(SliceStoreMut::new(&mut image)).unwrap();
    assert_eq!(disk.capacity().bytes(), 1024);
    let at = GuestOffset::from_lba(Lba::new(1)).unwrap();
    disk.write(at, &[0x42; 512]).unwrap();
    let mut read = [0; 512];
    disk.read(at, &mut read).unwrap();
    assert_eq!(read, [0x42; 512]);
    assert!(matches!(
        disk.write(GuestOffset::from_bytes(1024), &[1]),
        Err(RawError::Address(AddressFault::BeyondCapacity { .. }))
    ));
    assert_eq!(image[512..], [0x42; 512]);
}

#[test]
fn bounds_distinguish_alignment_and_overflow() {
    assert!(matches!(
        RawDisk::open(SliceStore::new(&[0; 511])),
        Err(RawError::Address(AddressFault::UnalignedCapacity { .. }))
    ));
    assert!(matches!(
        GuestOffset::from_lba(Lba::new(u64::MAX)),
        Err(AddressFault::LbaOverflow { .. })
    ));
    let capacity = GuestCapacity::from_bytes(512).unwrap();
    assert!(matches!(
        GuestRange::checked(
            GuestOffset::from_bytes(u64::MAX),
            ByteCount::from_bytes(1),
            capacity,
        ),
        Err(AddressFault::EndOverflow { .. })
    ));
}

#[test]
fn borrowed_attachment_uses_its_backend_and_enforces_read_only() {
    use rusty_box_bximage::disk::{Attachment, AttachmentError, AttachmentOperation};

    struct Disk(RawDisk<SliceStoreMut<'static>>);
    impl ReadDisk for Disk {
        type Error = AttachmentError;

        fn capacity(&self) -> GuestCapacity {
            self.0.capacity()
        }

        fn read(&mut self, at: GuestOffset, out: &mut [u8]) -> Result<(), Self::Error> {
            self.0.read(at, out).map_err(AttachmentError::RawMemory)
        }
    }

    let image = Box::leak(Box::new([0x42; 512]));
    let disk = Box::leak(Box::new(Disk(
        RawDisk::open(SliceStoreMut::new(image)).unwrap(),
    )));
    let mut attachment = Attachment::borrow_read_only(disk);
    let mut out = [0; 512];
    attachment.read(GuestOffset::ZERO, &mut out).unwrap();
    assert_eq!(out, [0x42; 512]);
    assert!(matches!(
        attachment.write(GuestOffset::ZERO, &[0; 512]),
        Err(AttachmentError::ReadOnly {
            operation: AttachmentOperation::Write
        })
    ));
}

#[test]
fn buffer_store_keeps_logical_length_separate_from_capacity() {
    use rusty_box_bximage::storage::{BufferStore, FileLength, FileOffset, ReadStore, WriteStore};

    let mut buffer = [0xFF; 1024];
    let mut store = BufferStore::empty(&mut buffer);
    store.resize(FileLength::from_bytes(512)).unwrap();
    let mut read = [0xFF; 512];
    store.read_exact_at(FileOffset::ZERO, &mut read).unwrap();
    assert_eq!(read, [0; 512]);
    store.write_all_at(FileOffset::ZERO, &[0x54; 512]).unwrap();
    store.resize(FileLength::from_bytes(128)).unwrap();
    store.resize(FileLength::from_bytes(512)).unwrap();
    store.read_exact_at(FileOffset::ZERO, &mut read).unwrap();
    assert_eq!(read[..128], [0x54; 128]);
    assert_eq!(read[128..], [0; 384]);
    assert!(store.resize(FileLength::from_bytes(1025)).is_err());
    assert_eq!(store.length().unwrap().bytes(), 512);
}
