use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress};

use super::{CompressedExtent, CompressionKind, Layout, QcowError, wire};
use crate::disk::ByteCount;
use crate::storage::{FileLength, ReadStore};

#[derive(Debug, thiserror::Error)]
pub enum CompressionFault {
    #[error("could not allocate {required:?} bytes of codec scratch")]
    ScratchAllocation { required: ByteCount },
    #[error(transparent)]
    Zstandard(#[from] ZstdFault),
    #[error("decoded Zstandard checksum {computed:?} does not match stored checksum {stored:?}")]
    ZstandardChecksum {
        computed: FrameChecksum,
        stored: FrameChecksum,
    },
    #[error("no decoder workspace for {kind:?}")]
    DecoderMissing { kind: CompressionKind },
    #[error("decoder workspace too small: {required:?} is required, {supplied:?} supplied")]
    Scratch {
        required: ByteCount,
        supplied: ByteCount,
    },
    #[error("compressed {kind:?} cluster did not finish in its encoded extent")]
    Truncated { kind: CompressionKind },
    #[error("malformed {kind:?} stream")]
    Malformed { kind: CompressionKind },
    #[error("decoded {kind:?} cluster size differs: expected {expected:?}, found {actual:?}")]
    ExpandedSize {
        kind: CompressionKind,
        expected: ByteCount,
        actual: ByteCount,
    },
    #[error("decoded {kind:?} cluster exceeds {expected:?}")]
    ExpansionOverflow {
        kind: CompressionKind,
        expected: ByteCount,
    },
}

/// Reading from compressed clusters requires a decoder and explicit scratch.
pub trait CompressionDecoder {
    fn decode<S: ReadStore, A>(
        &mut self,
        store: &mut S,
        length: FileLength,
        kind: CompressionKind,
        cluster: CompressedExtent,
        out: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A>>;
}

pub struct NoCompression;

impl CompressionDecoder for NoCompression {
    fn decode<S: ReadStore, A>(
        &mut self,
        _store: &mut S,
        _length: FileLength,
        kind: CompressionKind,
        _cluster: CompressedExtent,
        _out: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A>> {
        Err(CompressionFault::DecoderMissing { kind }.into())
    }
}

/// Caller-owned state for the raw DEFLATE decoder.
pub struct DeflateState(DecompressorOxide);

impl DeflateState {
    pub fn new() -> Self {
        Self(DecompressorOxide::new())
    }
}

impl Default for DeflateState {
    fn default() -> Self {
        Self::new()
    }
}

/// A decoder using separate packed and unpacked windows carved from caller
/// scratch. Both windows can be reused for each read.
pub struct CompressionWorkspace<'a> {
    scratch: &'a mut [u8],
    deflate: &'a mut DeflateState,
}

impl<'a> CompressionWorkspace<'a> {
    pub const fn new(scratch: &'a mut [u8], deflate: &'a mut DeflateState) -> Self {
        Self { scratch, deflate }
    }

    pub const fn required(layout: Layout) -> ByteCount {
        ByteCount::from_bytes(3 * layout.cluster_size().bytes())
    }
}

impl CompressionDecoder for CompressionWorkspace<'_> {
    fn decode<S: ReadStore, A>(
        &mut self,
        store: &mut S,
        length: FileLength,
        kind: CompressionKind,
        cluster: CompressedExtent,
        out: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A>> {
        let span = cluster.span();
        let packed = span.length().bytes() as usize;
        let expanded = cluster.expanded().bytes() as usize;
        let expected = ByteCount::from_bytes(expanded as u64);
        let supplied = ByteCount::of(self.scratch);
        let buffer =
            self.scratch
                .get_mut(..packed + expanded)
                .ok_or(CompressionFault::Scratch {
                    required: ByteCount::from_bytes((packed + expanded) as u64),
                    supplied,
                })?;
        let (input, unpacked) = buffer.split_at_mut(packed);
        wire::read(store, length, span.offset(), input)?;

        match kind {
            CompressionKind::Deflate => {
                decode_deflate(&mut self.deflate.0, input, unpacked, expected)?
            }
            CompressionKind::Zstandard => decode_zstd(input, unpacked, expected)?,
        }

        let start = cluster.within().bytes() as usize;
        let data = unpacked
            .get(start..start + out.len())
            .ok_or(CompressionFault::ExpansionOverflow { kind, expected })?;
        out.copy_from_slice(data);
        Ok(())
    }
}

fn decode_deflate(
    state: &mut DecompressorOxide,
    input: &[u8],
    out: &mut [u8],
    expected: ByteCount,
) -> Result<(), CompressionFault> {
    let kind = CompressionKind::Deflate;
    state.init();
    let (status, _, written) = decompress(
        state,
        input,
        out,
        0,
        TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    if status == TINFLStatus::Done {
        let actual = ByteCount::from_bytes(written as u64);
        if actual != expected {
            return Err(CompressionFault::ExpandedSize {
                kind,
                expected,
                actual,
            });
        }
        Ok(())
    } else if status == TINFLStatus::HasMoreOutput {
        Err(CompressionFault::ExpansionOverflow { kind, expected })
    } else if matches!(
        status,
        TINFLStatus::NeedsMoreInput | TINFLStatus::FailedCannotMakeProgress
    ) {
        Err(CompressionFault::Truncated { kind })
    } else {
        Err(CompressionFault::Malformed { kind })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameChecksum(u32);

#[derive(Debug)]
pub struct ZstdFault {
    #[cfg(feature = "alloc")]
    cause: ruzstd::decoding::errors::FrameDecoderError,
    #[cfg(not(feature = "alloc"))]
    absent: core::convert::Infallible,
}

impl ZstdFault {
    #[cfg(feature = "alloc")]
    pub const fn cause(&self) -> &ruzstd::decoding::errors::FrameDecoderError {
        &self.cause
    }
}

impl core::fmt::Display for ZstdFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        #[cfg(feature = "alloc")]
        {
            write!(f, "Zstandard cluster decode failed: {}", self.cause)
        }
        #[cfg(not(feature = "alloc"))]
        {
            let _ = f;
            match self.absent {}
        }
    }
}

impl core::error::Error for ZstdFault {}

#[cfg(feature = "alloc")]
pub struct OwnedCompression {
    scratch: alloc::vec::Vec<u8>,
    deflate: DeflateState,
}

#[cfg(feature = "alloc")]
impl OwnedCompression {
    pub fn new() -> Self {
        Self {
            scratch: alloc::vec::Vec::new(),
            deflate: DeflateState::new(),
        }
    }
}

#[cfg(feature = "alloc")]
impl Default for OwnedCompression {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "alloc")]
impl CompressionDecoder for OwnedCompression {
    fn decode<S: ReadStore, A>(
        &mut self,
        store: &mut S,
        length: FileLength,
        kind: CompressionKind,
        cluster: CompressedExtent,
        out: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A>> {
        let needed = (cluster.span().length().bytes() + cluster.expanded().bytes()) as usize;
        if self.scratch.len() < needed {
            self.scratch
                .try_reserve_exact(needed - self.scratch.len())
                .map_err(|_| CompressionFault::ScratchAllocation {
                    required: ByteCount::from_bytes(needed as u64),
                })?;
            self.scratch.resize(needed, 0);
        }
        CompressionWorkspace::new(&mut self.scratch, &mut self.deflate)
            .decode(store, length, kind, cluster, out)
    }
}

#[cfg(not(feature = "alloc"))]
fn decode_zstd(
    _input: &[u8],
    _out: &mut [u8],
    _expected: ByteCount,
) -> Result<(), CompressionFault> {
    Err(CompressionFault::DecoderMissing {
        kind: CompressionKind::Zstandard,
    })
}

#[cfg(feature = "alloc")]
fn decode_zstd(
    mut input: &[u8],
    out: &mut [u8],
    expected: ByteCount,
) -> Result<(), CompressionFault> {
    use ruzstd::decoding::errors::FrameDecoderError;
    use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
    use ruzstd::io::Read;

    let kind = CompressionKind::Zstandard;
    let failure = |cause| ZstdFault { cause };
    let mut decoder = FrameDecoder::new();
    // The QCOW2 format bounds expanded clusters at 2 MiB.
    decoder.set_max_window_size(2 * 1024 * 1024);
    decoder.init(&mut input).map_err(failure)?;

    let declared = decoder.content_size();
    if declared != 0 && declared != expected.bytes() {
        return Err(CompressionFault::ExpandedSize {
            kind,
            expected,
            actual: ByteCount::from_bytes(declared),
        });
    }

    let mut output = out;
    while !decoder.is_finished() {
        decoder
            .decode_blocks(&mut input, BlockDecodingStrategy::UptoBlocks(1))
            .map_err(failure)?;
        if decoder.can_collect() > output.len() {
            return Err(CompressionFault::ExpansionOverflow { kind, expected });
        }
        let written = decoder
            .read(output)
            .map_err(FrameDecoderError::FailedToDrainDecodebuffer)
            .map_err(failure)?;
        output = &mut output[written..];
    }
    if !output.is_empty() {
        return Err(CompressionFault::ExpandedSize {
            kind,
            expected,
            actual: ByteCount::from_bytes(expected.bytes() - output.len() as u64),
        });
    }
    if let Some(stored) = decoder.get_checksum_from_data() {
        if let Some(computed) = decoder
            .get_calculated_checksum()
            .filter(|&value| value != stored)
        {
            return Err(CompressionFault::ZstandardChecksum {
                stored: FrameChecksum(stored),
                computed: FrameChecksum(computed),
            });
        }
    }
    Ok(())
}
