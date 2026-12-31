#![cfg_attr(feature = "std", doc = include_str!("../README.md"))]
#![cfg_attr(
    not(feature = "std"),
    doc = "Freestanding read and write support for raw and QCOW2 disk images."
)]
#![no_std]
#![forbid(unsafe_code)]

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(feature = "std")]
#[macro_use]
extern crate std;

mod attachment;
pub mod checkpoint;
pub mod conversion;
pub mod disk;
#[cfg(feature = "std")]
pub mod files;
pub mod qcow2;
pub mod raw;
pub mod storage;

#[cfg(feature = "std")]
mod error;
#[cfg(feature = "std")]
mod hosted;
#[cfg(feature = "std")]
pub use error::BxImageError;
#[cfg(feature = "std")]
pub use hosted::*;
