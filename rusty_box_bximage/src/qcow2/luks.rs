//! Read-only LUKS1 payload access using an authorized passphrase.
//! This profile implements AES-XTS with plain64 sector IVs and
//! PBKDF2-SHA256 keyslots, with RustCrypto providing the primitives.
//! Format references are the cryptsetup LUKS1 specification and QEMU
//! 11.2.0 crypto/block-luks.c and docs/interop/qcow2.rst.

use aes::cipher::KeyInit;
use pbkdf2::pbkdf2_hmac;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use xts_mode::Xts128;
use zeroize::Zeroizing;

use super::{DataFile, Encryption, FileSpan, Header, QcowError, wire};
use crate::disk::ByteCount;
use crate::storage::{FileLength, FileOffset, ReadStore};

const MAGIC: [u8; 6] = *b"LUKS\xba\xbe";
const HEADER_SIZE: usize = 592;
const SLOT_BASE: usize = 208;
const SLOT_SIZE: usize = 48;
const SLOT_ENABLED: u32 = 0x00AC_71F3;
const SLOT_DISABLED: u32 = 0x0000_DEAD;
const SECTOR_SIZE: usize = 512;

pub struct Passphrase<'a>(&'a [u8]);

impl<'a> Passphrase<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }
}

/// Maximum iterations accepted in one password or volume-key derivation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KdfLimit(core::num::NonZeroU32);

impl KdfLimit {
    pub const DEFAULT: Self = Self(core::num::NonZeroU32::new(8_000_000).unwrap());

    pub const fn new(limit: core::num::NonZeroU32) -> Self {
        Self(limit)
    }

    pub const fn iterations(self) -> u32 {
        self.0.get()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyslotIndex(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LuksField {
    Cipher,
    CipherMode,
    Hash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Derivation {
    VolumeDigest,
    Keyslot(KeyslotIndex),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LuksFault {
    #[error("the QCOW2 image uses {method:?} encryption")]
    WrongMethod { method: Encryption },
    #[error("external data files with {mode:?} cannot be opened with this LUKS reader")]
    ExternalData { mode: DataFile },
    #[error("the encrypted image does not have a LUKS header region")]
    MissingHeader,
    #[error("the encrypted image has a truncated LUKS header region")]
    TruncatedHeader { span: FileSpan },
    #[error("LUKS header magic is invalid")]
    BadMagic { found: [u8; 6] },
    #[error("LUKS version {found} is unsupported")]
    Version { found: u16 },
    #[error("LUKS {field:?} encoding is unsupported: {found:?}")]
    Algorithm { field: LuksField, found: [u8; 32] },
    #[error("LUKS key length {length:?} is unsupported")]
    KeyLength { length: ByteCount },
    #[error("LUKS keyslot {slot:?} has reserved status {found:#x}")]
    SlotStatus { slot: KeyslotIndex, found: u32 },
    #[error("LUKS keyslot {slot:?} has a malformed key-material range")]
    KeyMaterial {
        slot: KeyslotIndex,
        offset: FileOffset,
        length: ByteCount,
    },
    #[error(
        "LUKS {derivation:?} PBKDF2 iteration count {found} exceeds the authorized limit or is zero"
    )]
    IterationCount {
        derivation: Derivation,
        found: u32,
        limit: KdfLimit,
    },
    #[error("a LUKS payload cannot contain a compressed cluster")]
    CompressedPayload,
    #[error("no LUKS keyslot accepted the supplied passphrase")]
    IncorrectPassphrase,
}

#[derive(Clone, Copy)]
enum KeySize {
    Aes128,
    Aes256,
}

impl KeySize {
    fn decode(bytes: u32) -> Result<Self, LuksFault> {
        match bytes {
            32 => Ok(Self::Aes128),
            64 => Ok(Self::Aes256),
            _ => Err(LuksFault::KeyLength {
                length: ByteCount::from_bytes(u64::from(bytes)),
            }),
        }
    }

    const fn bytes(self) -> usize {
        match self {
            Self::Aes128 => 32,
            Self::Aes256 => 64,
        }
    }
}

pub(super) enum PayloadKey {
    Aes128(Xts128<aes::Aes128>),
    Aes256(Xts128<aes::Aes256>),
}

impl PayloadKey {
    fn new(size: KeySize, key: &[u8]) -> Result<Self, LuksFault> {
        let invalid = |_| LuksFault::KeyLength {
            length: ByteCount::of(key),
        };
        let (first, second) = key.split_at(size.bytes() / 2);
        Ok(match size {
            KeySize::Aes128 => Self::Aes128(Xts128::new(
                aes::Aes128::new_from_slice(first).map_err(invalid)?,
                aes::Aes128::new_from_slice(second).map_err(invalid)?,
            )),
            KeySize::Aes256 => Self::Aes256(Xts128::new(
                aes::Aes256::new_from_slice(first).map_err(invalid)?,
                aes::Aes256::new_from_slice(second).map_err(invalid)?,
            )),
        })
    }

    fn decrypt(&self, sector: u64, ciphertext: &mut [u8; SECTOR_SIZE]) {
        let tweak = u128::from(sector).to_le_bytes();
        match self {
            Self::Aes128(cipher) => cipher.decrypt_sector(ciphertext, tweak),
            Self::Aes256(cipher) => cipher.decrypt_sector(ciphertext, tweak),
        }
    }

    pub(super) fn read<S: ReadStore, A>(
        &self,
        store: &mut S,
        length: FileLength,
        at: FileOffset,
        mut bytes: &mut [u8],
    ) -> Result<(), QcowError<S::Error, A>> {
        let mut start = at.bytes();
        let mut sector = Zeroizing::new([0; SECTOR_SIZE]);
        while !bytes.is_empty() {
            let at = start / SECTOR_SIZE as u64;
            let within = (start % SECTOR_SIZE as u64) as usize;
            wire::read(
                store,
                length,
                FileOffset::from_bytes(at * SECTOR_SIZE as u64),
                &mut sector[..],
            )?;
            self.decrypt(at, &mut sector);
            let take = bytes.len().min(SECTOR_SIZE - within);
            let (out, rest) = bytes.split_at_mut(take);
            out.copy_from_slice(&sector[within..within + take]);
            start += take as u64;
            bytes = rest;
        }
        Ok(())
    }
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn field(field: LuksField, bytes: &[u8], expected: &[u8]) -> Result<(), LuksFault> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if &bytes[..end] == expected {
        return Ok(());
    }

    let mut found = [0; 32];
    found.copy_from_slice(bytes);
    Err(LuksFault::Algorithm { field, found })
}

fn check_iterations(rounds: u32, kind: Derivation, limit: KdfLimit) -> Result<(), LuksFault> {
    if rounds == 0 || rounds > limit.iterations() {
        return Err(LuksFault::IterationCount {
            derivation: kind,
            found: rounds,
            limit,
        });
    }
    Ok(())
}

pub(super) fn unlock<S: ReadStore, A>(
    store: &mut S,
    length: FileLength,
    header: Header,
    passphrase: Passphrase<'_>,
    limit: KdfLimit,
) -> Result<PayloadKey, QcowError<S::Error, A>> {
    if header.encryption() != Encryption::Luks {
        return Err(LuksFault::WrongMethod {
            method: header.encryption(),
        }
        .into());
    }
    if header.data_file() != DataFile::Embedded {
        return Err(LuksFault::ExternalData {
            mode: header.data_file(),
        }
        .into());
    }

    let span = header.crypto_header().ok_or(LuksFault::MissingHeader)?;
    if span.length().bytes() < HEADER_SIZE as u64 {
        return Err(LuksFault::TruncatedHeader { span }.into());
    }
    let mut raw = [0; HEADER_SIZE];
    wire::read(store, length, span.offset(), &mut raw)?;
    if raw[..6] != MAGIC {
        let mut found = [0; 6];
        found.copy_from_slice(&raw[..6]);
        return Err(LuksFault::BadMagic { found }.into());
    }
    let version = u16::from_be_bytes([raw[6], raw[7]]);
    if version != 1 {
        return Err(LuksFault::Version { found: version }.into());
    }
    field(LuksField::Cipher, &raw[8..40], b"aes")?;
    field(LuksField::CipherMode, &raw[40..72], b"xts-plain64")?;
    field(LuksField::Hash, &raw[72..104], b"sha256")?;
    let size = KeySize::decode(read_u32(&raw, 108))?;
    let digest_rounds = read_u32(&raw, 164);
    check_iterations(digest_rounds, Derivation::VolumeDigest, limit)?;

    for (index, slot) in raw[SLOT_BASE..].chunks_exact(SLOT_SIZE).enumerate() {
        let index = KeyslotIndex(index as u8);
        match read_u32(slot, 0) {
            SLOT_DISABLED => continue,
            SLOT_ENABLED => {}
            found => return Err(LuksFault::SlotStatus { slot: index, found }.into()),
        }

        let rounds = read_u32(slot, 4);
        check_iterations(rounds, Derivation::Keyslot(index), limit)?;
        let offset = u64::from(read_u32(slot, 40)) * SECTOR_SIZE as u64;
        let stripes = u64::from(read_u32(slot, 44));
        let key_bytes = stripes * size.bytes() as u64;
        let padded = key_bytes.next_multiple_of(SECTOR_SIZE as u64);
        let payload = u64::from(read_u32(&raw, 104)) * SECTOR_SIZE as u64;
        if stripes == 0
            || stripes > 65_536
            || offset < HEADER_SIZE as u64
            || offset + padded > span.length().bytes().min(payload)
        {
            return Err(LuksFault::KeyMaterial {
                slot: index,
                offset: FileOffset::from_bytes(offset),
                length: ByteCount::from_bytes(key_bytes),
            }
            .into());
        }

        let mut candidate = Zeroizing::new([0; 64]);
        let key = &mut candidate[..size.bytes()];
        pbkdf2_hmac::<Sha256>(passphrase.0, &slot[8..40], rounds, key);
        let cipher = PayloadKey::new(size, key)?;
        key.fill(0);
        let mut ciphertext = Zeroizing::new([0; SECTOR_SIZE]);
        let mut remaining = stripes;
        for sector in 0..padded / SECTOR_SIZE as u64 {
            let at = span.offset().bytes() + offset + sector * SECTOR_SIZE as u64;
            wire::read(
                store,
                length,
                FileOffset::from_bytes(at),
                &mut ciphertext[..],
            )?;
            cipher.decrypt(sector, &mut ciphertext);
            for stripe in ciphertext.chunks_exact(size.bytes()) {
                for (byte, share) in key.iter_mut().zip(stripe) {
                    *byte ^= share;
                }
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
                diffuse(key);
            }
        }

        let mut calculated = Zeroizing::new([0; 20]);
        pbkdf2_hmac::<Sha256>(key, &raw[132..164], digest_rounds, &mut calculated[..]);
        if bool::from(calculated[..].ct_eq(&raw[112..132])) {
            return Ok(PayloadKey::new(size, key)?);
        }
    }
    Err(LuksFault::IncorrectPassphrase.into())
}

fn diffuse(key: &mut [u8]) {
    // LUKS1's anti-forensic splitter hashes each digest-sized region with
    // its big-endian index before the next stripe is combined.
    for (index, block) in key.chunks_exact_mut(32).enumerate() {
        let mut hash = Sha256::new();
        hash.update((index as u32).to_be_bytes());
        hash.update(&*block);
        block.copy_from_slice(&hash.finalize());
    }
}
