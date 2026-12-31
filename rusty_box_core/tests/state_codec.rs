use core::cell::Cell;

use rusty_box_core::snap::{
    BoundedReader, ByteCount, SnapError, SnapRead, SnapWrite, StateCodec, StreamError, StreamOffset,
};

#[derive(Debug, PartialEq, Eq)]
enum FixtureFault {
    UnsupportedValue,
}

struct Machine {
    counter: u32,
}

struct PreparedMachine(Machine);

struct FixtureCodec;

impl StateCodec<Machine> for FixtureCodec {
    type Fault = FixtureFault;
    type Prepared = PreparedMachine;
    type Profile = ();

    fn prepare<R: SnapRead>(
        &self,
        reader: &mut R,
        _profile: &(),
        mut machine: Machine,
    ) -> Result<Self::Prepared, SnapError<Self::Fault, R::Error>> {
        machine.counter = reader.read_u32()?;
        if machine.counter == u32::MAX {
            return Err(SnapError::Rejected(FixtureFault::UnsupportedValue));
        }
        Ok(PreparedMachine(machine))
    }

    fn save<W: SnapWrite>(
        &self,
        machine: &mut Machine,
        _profile: &(),
        writer: &mut W,
    ) -> Result<(), SnapError<Self::Fault, W::Error>> {
        writer.write_u32(machine.counter)?;
        Ok(())
    }
}

#[test]
fn a_codec_without_disk_or_qemu_can_prepare_a_machine() {
    let source = 47_u32.to_le_bytes();
    let prepared = FixtureCodec
        .prepare(&mut source.as_slice(), &(), Machine { counter: 0 })
        .unwrap();
    assert_eq!(prepared.0.counter, 47);

    assert!(matches!(
        FixtureCodec.prepare(
            &mut u32::MAX.to_le_bytes().as_slice(),
            &(),
            Machine { counter: 0 },
        ),
        Err(SnapError::Rejected(FixtureFault::UnsupportedValue))
    ));
}

#[test]
fn bounded_reads_keep_position_on_short_stream_and_backend_failure() {
    #[derive(Debug, PartialEq, Eq)]
    enum FixtureReadFault {
        Interrupted,
    }

    let calls = Cell::new(0);
    let mut source = BoundedReader::new(ByteCount::new(2), |at: StreamOffset, out: &mut [u8]| {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            return Err(FixtureReadFault::Interrupted);
        }
        out[0] = b"rb"[at.bytes() as usize];
        Ok(())
    });
    assert_eq!(source.read_u8(), Ok(b'r'));
    assert_eq!(
        source.read_bytes(&mut [0; 2]),
        Err(StreamError::Truncated {
            at: Some(StreamOffset::new(1)),
            requested: ByteCount::new(2),
            available: ByteCount::new(1),
        })
    );
    assert_eq!(calls.get(), 1);
    assert_eq!(
        source.read_u8(),
        Err(StreamError::Read {
            at: Some(StreamOffset::new(1)),
            source: FixtureReadFault::Interrupted,
        })
    );
    assert_eq!(source.read_u8(), Ok(b'b'));
    assert_eq!(source.position(), Some(StreamOffset::new(2)));
    assert!(source.read_bytes(&mut []).is_ok());
    assert_eq!(calls.get(), 3);
}
