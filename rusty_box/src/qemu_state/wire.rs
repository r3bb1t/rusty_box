use rusty_box_core::snap::qemu::SectionReader;
use rusty_box_core::snap::{SnapRead, SnapWrite, StreamResult};

pub(super) trait Wire: Sized {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self>;
    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error>;
}

macro_rules! wire_scalar {
    ($type:ty, $read:ident) => {
        impl Wire for $type {
            fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
                Ok(source.$read()? as Self)
            }

            fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
                target.write_bytes(&self.to_be_bytes())
            }
        }
    };
}

wire_scalar!(u8, read_u8);
wire_scalar!(u16, read_be_u16);
wire_scalar!(u32, read_be_u32);
wire_scalar!(i32, read_be_u32);
wire_scalar!(u64, read_be_u64);
wire_scalar!(i64, read_be_u64);

impl<T: Wire + Default, const N: usize> Wire for [T; N] {
    fn read<R: SnapRead>(source: &mut SectionReader<R>) -> StreamResult<R::Error, Self> {
        let mut values = core::array::from_fn(|_| T::default());
        for value in &mut values {
            *value = T::read(source)?;
        }
        Ok(values)
    }

    fn write<W: SnapWrite>(&self, target: &mut W) -> StreamResult<W::Error> {
        for value in self {
            value.write(target)?;
        }
        Ok(())
    }
}

// Keep the declaration and wire order together for these fixed VMState layouts.
macro_rules! wire_state {
    ($(#[$state_meta:meta])* $visibility:vis struct $name:ident {
        $($(#[$field_meta:meta])* $field_visibility:vis $field:ident: $type:ty),* $(,)?
    }) => {
        $(#[$state_meta])*
        $visibility struct $name {
            $($(#[$field_meta])* $field_visibility $field: $type,)*
        }

        impl super::wire::Wire for $name {
            fn read<R: SnapRead>(source: &mut SectionReader<R>) -> rusty_box_core::snap::StreamResult<R::Error, Self> {
                Ok(Self { $($field: <$type as super::wire::Wire>::read(source)?,)* })
            }

            fn write<W: SnapWrite>(&self, target: &mut W) -> rusty_box_core::snap::StreamResult<W::Error> {
                $(self.$field.write(target)?;)*
                Ok(())
            }
        }
    };
}
