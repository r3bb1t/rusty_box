use super::{ByteCount, SnapRead, StreamError, StreamOffset, StreamResult};

/// Turn a read-at callback over saved state into a bounded sequential stream.
/// The callback must fill its buffer on success. Its original error is kept
/// along with the stream offset, and a failed read leaves the cursor in place.
pub struct BoundedReader<F> {
    read_at: F,
    length: ByteCount,
    offset: StreamOffset,
}

impl<E, F: FnMut(StreamOffset, &mut [u8]) -> Result<(), E>> BoundedReader<F> {
    pub fn new(length: ByteCount, read_at: F) -> Self {
        Self {
            read_at,
            length,
            offset: StreamOffset::new(0),
        }
    }
}

impl<E, F: FnMut(StreamOffset, &mut [u8]) -> Result<(), E>> SnapRead for BoundedReader<F> {
    type Error = E;

    fn position(&self) -> Option<StreamOffset> {
        Some(self.offset)
    }

    fn read_bytes(&mut self, out: &mut [u8]) -> StreamResult<Self::Error> {
        let requested = ByteCount::new(out.len() as u64);
        let available = ByteCount::new(self.length.bytes() - self.offset.bytes());
        if requested > available {
            return Err(StreamError::Truncated {
                at: Some(self.offset),
                requested,
                available,
            });
        }
        if !out.is_empty() {
            (self.read_at)(self.offset, out).map_err(|source| StreamError::Read {
                at: Some(self.offset),
                source,
            })?;
            self.offset = StreamOffset::new(self.offset.bytes() + requested.bytes());
        }
        Ok(())
    }
}
