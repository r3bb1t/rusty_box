use super::super::{CompressionDecoder, CompressionKind};
use super::{
    COMPRESSED, COPIED, OFFSET_MASK, Replacement, WritableImage, WriteError, WriteMappingFault,
    write_at, zero_at,
};
use crate::disk::{ByteCount, GuestOffset, GuestRange, ReadDisk, WriteDisk};
use crate::storage::{FileLength, FileOffset, WriteStore};

const SECTOR_SIZE: u64 = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressedWrite {
    Compressed { encoded: ByteCount },
    Uncompressed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EncodeFault {
    #[error("compressed writes require one complete aligned guest cluster")]
    UnalignedCluster {
        offset: GuestOffset,
        length: ByteCount,
        cluster: ByteCount,
    },
    #[error("compression scratch needs {required:?}, found {supplied:?}")]
    Scratch {
        required: ByteCount,
        supplied: ByteCount,
    },
    #[error("encoder does not support {kind:?}")]
    UnsupportedKind { kind: CompressionKind },
    #[error("encoder rejected the buffer configuration")]
    EncoderParameters,
    #[error("encoder failed to write its output")]
    EncoderOutput,
    #[error("Zstandard encoder failed with {status:?}")]
    Zstandard { status: ZstandardEncodeStatus },
    #[error("encoder returned an invalid length of {encoded:?} for {input:?}")]
    EncodedLength {
        encoded: ByteCount,
        input: ByteCount,
    },
    #[error("physical offset {offset:?} exceeds the compressed descriptor range")]
    PhysicalOffset { offset: FileOffset },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZstandardEncodeStatus(usize);

impl ZstandardEncodeStatus {
    pub const fn encoded(self) -> usize {
        self.0
    }
}

/// Raw cluster encoder. An implementation may use bounded, caller-owned state
/// without allocation. On insufficient compression, return `Uncompressed`.
pub trait CompressionEncoder {
    fn encode(
        &mut self,
        kind: CompressionKind,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<CompressedWrite, EncodeFault>;
}

#[cfg(feature = "alloc")]
pub struct DeflateEncoder(miniz_oxide::deflate::core::CompressorOxide);

#[cfg(feature = "alloc")]
impl DeflateEncoder {
    pub fn new() -> Self {
        use miniz_oxide::deflate::core::{
            CompressionStrategy, CompressorOxide, create_comp_flags_from_zip_params,
        };

        // miniz's RLE strategy generates only distance-1 match references.
        // QEMU's raw DEFLATE decoder uses a 4 KiB window.
        let flags = create_comp_flags_from_zip_params(6, -12, CompressionStrategy::RLE.into());
        Self(CompressorOxide::new(flags))
    }
}

#[cfg(feature = "alloc")]
impl Default for DeflateEncoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "alloc")]
impl CompressionEncoder for DeflateEncoder {
    fn encode(
        &mut self,
        kind: CompressionKind,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<CompressedWrite, EncodeFault> {
        use miniz_oxide::deflate::core::{TDEFLFlush, TDEFLStatus, compress};

        if kind != CompressionKind::Deflate {
            return Err(EncodeFault::UnsupportedKind { kind });
        }
        self.0.reset();
        let (status, used, written) = compress(&mut self.0, input, output, TDEFLFlush::Finish);
        match status {
            TDEFLStatus::BadParam => Err(EncodeFault::EncoderParameters),
            TDEFLStatus::PutBufFailed => Err(EncodeFault::EncoderOutput),
            TDEFLStatus::Okay => Ok(CompressedWrite::Uncompressed),
            TDEFLStatus::Done if used != input.len() => Err(EncodeFault::EncodedLength {
                encoded: ByteCount::from_bytes(written as u64),
                input: ByteCount::of(input),
            }),
            TDEFLStatus::Done if written < input.len() => Ok(CompressedWrite::Compressed {
                encoded: ByteCount::from_bytes(written as u64),
            }),
            TDEFLStatus::Done => Ok(CompressedWrite::Uncompressed),
        }
    }
}

/// Hosted encoder backed by the upstream Zstandard library.
#[cfg(all(feature = "zstd-encoder", not(target_arch = "wasm32")))]
#[derive(Default)]
pub struct ZstandardEncoder;

#[cfg(all(feature = "zstd-encoder", not(target_arch = "wasm32")))]
impl ZstandardEncoder {
    pub const fn new() -> Self {
        Self
    }

    pub fn required(input: &[u8]) -> ByteCount {
        ByteCount::from_bytes(zstd_safe::compress_bound(input.len()) as u64)
    }
}

#[cfg(all(feature = "zstd-encoder", not(target_arch = "wasm32")))]
impl CompressionEncoder for ZstandardEncoder {
    fn encode(
        &mut self,
        kind: CompressionKind,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<CompressedWrite, EncodeFault> {
        if kind != CompressionKind::Zstandard {
            return Err(EncodeFault::UnsupportedKind { kind });
        }
        let required = Self::required(input);
        let supplied = ByteCount::of(output);
        if supplied < required {
            return Err(EncodeFault::Scratch { required, supplied });
        }
        let written =
            zstd_safe::compress(output, input, 1).map_err(|status| EncodeFault::Zstandard {
                status: ZstandardEncodeStatus(status),
            })?;
        if written < input.len() {
            Ok(CompressedWrite::Compressed {
                encoded: ByteCount::from_bytes(written as u64),
            })
        } else {
            Ok(CompressedWrite::Uncompressed)
        }
    }
}

impl<S: WriteStore, C: CompressionDecoder, A: super::WritableAuxiliary<S::Error>>
    WritableImage<S, C, A>
{
    /// Write one complete cluster in the image's configured compression format.
    /// If the encoder cannot reduce its size, publish an ordinary data cluster.
    pub fn write_compressed<E: CompressionEncoder>(
        &mut self,
        at: GuestOffset,
        input: &[u8],
        scratch: &mut [u8],
        encoder: &mut E,
    ) -> Result<CompressedWrite, WriteError<S::Error>> {
        self.require_ready()?;
        if self.geometry.data_file != super::DataFile::Embedded {
            return Err(super::WritableProfileFault::ExternalCompression.into());
        }
        let cluster = self.geometry.cluster;
        let length = ByteCount::of(input);
        let range = GuestRange::checked(at, length, self.capacity())?;
        if at.bytes() % cluster != 0 || length.bytes() != cluster {
            return Err(EncodeFault::UnalignedCluster {
                offset: at,
                length,
                cluster: ByteCount::from_bytes(cluster),
            }
            .into());
        }

        let supplied = ByteCount::of(scratch);
        if supplied < length {
            return Err(EncodeFault::Scratch {
                required: length,
                supplied,
            }
            .into());
        }
        let kind = self.image.header().compression();
        let outcome = encoder.encode(kind, input, scratch)?;
        match outcome {
            CompressedWrite::Uncompressed => self.write(at, input)?,
            CompressedWrite::Compressed { encoded } => {
                if encoded.bytes() == 0 || encoded.bytes() >= length.bytes() {
                    return Err(EncodeFault::EncodedLength {
                        encoded,
                        input: length,
                    }
                    .into());
                }
                self.begin_mutation()?;
                let offset = self.claim()?;
                let shift = compressed_shift(cluster);
                if offset.bytes() >= (1 << shift) || offset.bytes() > OFFSET_MASK {
                    return Err(EncodeFault::PhysicalOffset { offset }.into());
                }
                let filled = encoded.bytes().next_multiple_of(SECTOR_SIZE);
                write_at(
                    &mut self.image.store,
                    offset.bytes(),
                    &scratch[..encoded.bytes() as usize],
                )?;
                zero_at(
                    &mut self.image.store,
                    offset.bytes() + encoded.bytes(),
                    filled - encoded.bytes(),
                )?;
                let sectors_minus_one = filled / SECTOR_SIZE - 1;
                let descriptor = COMPRESSED | offset.bytes() | (sectors_minus_one << shift);
                self.publish_mapping(at, Replacement::Compressed(descriptor))?;
                self.track_guest_range(range)?;
                self.finish_mutation()?;
            }
        }
        Ok(outcome)
    }
}

fn compressed_shift(cluster: u64) -> u32 {
    62 - (cluster.trailing_zeros() - 8)
}

#[derive(Clone, Copy)]
pub(super) enum PayloadClusters {
    Absent,
    Standard(FileOffset),
    Compressed(CompressedSpan),
}

impl PayloadClusters {
    pub(super) fn decode(
        word: u64,
        entry: FileOffset,
        cluster: u64,
    ) -> Result<Self, WriteMappingFault> {
        if word & COMPRESSED != 0 {
            let shift = compressed_shift(cluster);
            let start = word & ((1 << shift) - 1);
            if word & COPIED != 0 || start == 0 || start >= (1 << 56) {
                return Err(WriteMappingFault::Entry { entry });
            }
            let sectors = ((word & (COMPRESSED - 1)) >> shift) + 1;
            return Ok(Self::Compressed(CompressedSpan {
                start: FileOffset::from_bytes(start),
                length: ByteCount::from_bytes(sectors * SECTOR_SIZE - start % SECTOR_SIZE),
            }));
        }
        match word & OFFSET_MASK {
            0 => Ok(Self::Absent),
            offset => Ok(Self::Standard(FileOffset::from_bytes(offset))),
        }
    }

    pub(super) fn clusters(self, cluster: u64) -> PayloadClusterIter {
        let (start, end) = match self {
            Self::Absent => (0, 0),
            Self::Standard(offset) => (offset.bytes(), offset.bytes() + cluster),
            Self::Compressed(span) => {
                let start = span.start.bytes() / cluster * cluster;
                (
                    start,
                    (span.start.bytes() + span.length.bytes()).next_multiple_of(cluster),
                )
            }
        };
        PayloadClusterIter {
            next: start,
            end,
            size: cluster,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct CompressedSpan {
    start: FileOffset,
    length: ByteCount,
}

impl CompressedSpan {
    pub(super) fn checked(self, file: FileLength) -> Result<(), WriteMappingFault> {
        if self.start.bytes() + self.length.bytes() > file.bytes() {
            return Err(WriteMappingFault::RangeOutsideStore { offset: self.start });
        }
        Ok(())
    }
}

pub(super) struct PayloadClusterIter {
    next: u64,
    end: u64,
    size: u64,
}

impl Iterator for PayloadClusterIter {
    type Item = FileOffset;

    fn next(&mut self) -> Option<FileOffset> {
        if self.next >= self.end {
            return None;
        }
        let offset = FileOffset::from_bytes(self.next);
        self.next += self.size;
        Some(offset)
    }
}
