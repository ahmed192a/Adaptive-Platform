//! Big-endian wire primitives and payload (de)serialization.
//!
//! Layout follows the SOME/IP serialization rules for the supported types: fixed-size integers in
//! network byte order, strings and arrays prefixed by a 32-bit byte length.

use crate::ComError;

/// Upper bound for any length-prefixed item (1 MiB). Prevents a forged length from causing a
/// huge allocation.
pub const MAX_ITEM_LEN: usize = 1 << 20;

/// A bounds-checked cursor over received bytes. Every read fails with
/// [`ComError::Truncated`] instead of reading past the end.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    /// Starts reading at the beginning of `data`.
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        Self { rest: data }
    }

    /// Bytes not yet consumed.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.rest.len()
    }

    /// Whether everything has been consumed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    /// Consumes `n` bytes.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], ComError> {
        let (head, tail) = self.rest.split_at_checked(n).ok_or(ComError::Truncated)?;
        self.rest = tail;
        Ok(head)
    }

    /// Consumes exactly `N` bytes as an array.
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], ComError> {
        self.take(N)?.try_into().map_err(|_| ComError::Truncated)
    }

    /// Reads one byte.
    pub fn u8(&mut self) -> Result<u8, ComError> {
        self.array::<1>().map(|[b]| b)
    }

    /// Reads a big-endian `u16`.
    pub fn u16(&mut self) -> Result<u16, ComError> {
        self.array().map(u16::from_be_bytes)
    }

    /// Reads a big-endian 24-bit unsigned integer.
    pub fn u24(&mut self) -> Result<u32, ComError> {
        let [a, b, c] = self.array::<3>()?;
        Ok(u32::from_be_bytes([0, a, b, c]))
    }

    /// Reads a big-endian `u32`.
    pub fn u32(&mut self) -> Result<u32, ComError> {
        self.array().map(u32::from_be_bytes)
    }

    /// Reads a big-endian `u64`.
    pub fn u64(&mut self) -> Result<u64, ComError> {
        self.array().map(u64::from_be_bytes)
    }

    /// Reads a 32-bit length prefix and checks it against [`MAX_ITEM_LEN`] and the bytes left.
    pub fn length(&mut self) -> Result<usize, ComError> {
        let n = usize::try_from(self.u32()?).map_err(|_| ComError::InvalidLength)?;
        if n > MAX_ITEM_LEN || n > self.remaining() {
            return Err(ComError::InvalidLength);
        }
        Ok(n)
    }

    /// Reads a length-prefixed byte string, borrowing from the input.
    pub fn bytes(&mut self) -> Result<&'a [u8], ComError> {
        let n = self.length()?;
        self.take(n)
    }

    /// Reads a length-prefixed UTF-8 string, borrowing from the input.
    pub fn str(&mut self) -> Result<&'a str, ComError> {
        std::str::from_utf8(self.bytes()?).map_err(|_| ComError::InvalidUtf8)
    }

    /// Fails with [`ComError::TrailingBytes`] unless everything was consumed.
    pub fn finish(self) -> Result<(), ComError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(ComError::TrailingBytes)
        }
    }
}

/// Appends big-endian values to a byte vector.
#[derive(Debug, Default, Clone)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// An empty writer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The bytes written so far.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the writer, returning the bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Appends raw bytes.
    pub fn raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Appends one byte.
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    /// Appends a big-endian `u16`.
    pub fn u16(&mut self, v: u16) {
        self.raw(&v.to_be_bytes());
    }

    /// Appends the low 24 bits of `v` big-endian; the top byte is ignored.
    pub fn u24(&mut self, v: u32) {
        let [_, a, b, c] = v.to_be_bytes();
        self.raw(&[a, b, c]);
    }

    /// Appends a big-endian `u32`.
    pub fn u32(&mut self, v: u32) {
        self.raw(&v.to_be_bytes());
    }

    /// Appends a big-endian `u64`.
    pub fn u64(&mut self, v: u64) {
        self.raw(&v.to_be_bytes());
    }

    /// Appends a length-prefixed byte string. Fails if it is longer than [`MAX_ITEM_LEN`].
    pub fn bytes(&mut self, bytes: &[u8]) -> Result<(), ComError> {
        if bytes.len() > MAX_ITEM_LEN {
            return Err(ComError::InvalidLength);
        }
        self.u32(u32::try_from(bytes.len()).map_err(|_| ComError::InvalidLength)?);
        self.raw(bytes);
        Ok(())
    }
}

/// Types that can be written to a payload.
pub trait Serialize {
    /// Appends `self` to `w`.
    fn serialize(&self, w: &mut Writer) -> Result<(), ComError>;
}

/// Types that can be read from a payload.
pub trait Deserialize: Sized {
    /// Reads one value from `r`.
    fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError>;
}

/// Serializes `value` into a fresh buffer.
pub fn to_bytes<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, ComError> {
    let mut w = Writer::new();
    value.serialize(&mut w)?;
    Ok(w.into_bytes())
}

/// Deserializes one `T` that must span all of `data`.
pub fn from_bytes<T: Deserialize>(data: &[u8]) -> Result<T, ComError> {
    let mut r = Reader::new(data);
    let v = T::deserialize(&mut r)?;
    r.finish()?;
    Ok(v)
}

macro_rules! impl_int {
    ($($t:ty => $read:ident, $write:ident);* $(;)?) => {$(
        impl Serialize for $t {
            fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
                w.$write(*self);
                Ok(())
            }
        }
        impl Deserialize for $t {
            fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError> {
                r.$read()
            }
        }
    )*};
}

impl_int! {
    u8 => u8, u8;
    u16 => u16, u16;
    u32 => u32, u32;
    u64 => u64, u64;
}

macro_rules! impl_signed {
    ($($t:ty => $u:ty),* $(,)?) => {$(
        impl Serialize for $t {
            fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
                <$u>::from_be_bytes(self.to_be_bytes()).serialize(w)
            }
        }
        impl Deserialize for $t {
            fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError> {
                <$u>::deserialize(r).map(|v| <$t>::from_be_bytes(v.to_be_bytes()))
            }
        }
    )*};
}

impl_signed! { i8 => u8, i16 => u16, i32 => u32, i64 => u64 }

macro_rules! impl_tuple {
    ($($name:ident),*) => {
        impl<$($name: Serialize),*> Serialize for ($($name,)*) {
            #[allow(non_snake_case, unused_variables)]
            fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
                let ($($name,)*) = self;
                $($name.serialize(w)?;)*
                Ok(())
            }
        }
        impl<$($name: Deserialize),*> Deserialize for ($($name,)*) {
            #[allow(unused_variables)]
            fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError> {
                Ok(($($name::deserialize(r)?,)*))
            }
        }
    };
}

impl_tuple!();
impl_tuple!(A);
impl_tuple!(A, B);
impl_tuple!(A, B, C);
impl_tuple!(A, B, C, D);
impl_tuple!(A, B, C, D, E);
impl_tuple!(A, B, C, D, E, F);

impl Serialize for bool {
    fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
        w.u8(u8::from(*self));
        Ok(())
    }
}

impl Deserialize for bool {
    fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError> {
        match r.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ComError::InvalidField("bool")),
        }
    }
}

impl Serialize for f32 {
    fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
        w.u32(self.to_bits());
        Ok(())
    }
}

impl Deserialize for f32 {
    fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError> {
        r.u32().map(f32::from_bits)
    }
}

impl Serialize for f64 {
    fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
        w.u64(self.to_bits());
        Ok(())
    }
}

impl Deserialize for f64 {
    fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError> {
        r.u64().map(f64::from_bits)
    }
}

impl Serialize for str {
    fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
        w.bytes(self.as_bytes())
    }
}

impl Serialize for String {
    fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
        self.as_str().serialize(w)
    }
}

impl Deserialize for String {
    fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError> {
        r.str().map(str::to_owned)
    }
}

/// Arrays of elements are prefixed by their element count and bounded by [`MAX_ITEM_LEN`].
impl<T: Serialize> Serialize for Vec<T> {
    fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
        if self.len() > MAX_ITEM_LEN {
            return Err(ComError::InvalidLength);
        }
        w.u32(u32::try_from(self.len()).map_err(|_| ComError::InvalidLength)?);
        self.iter().try_for_each(|item| item.serialize(w))
    }
}

impl<T: Deserialize> Deserialize for Vec<T> {
    fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError> {
        let count = usize::try_from(r.u32()?).map_err(|_| ComError::InvalidLength)?;
        // Every element takes at least one byte on the wire, so a count above the remaining
        // bytes is forged; rejecting it also bounds the pre-allocation.
        if count > MAX_ITEM_LEN || count > r.remaining() {
            return Err(ComError::InvalidLength);
        }
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(T::deserialize(r)?);
        }
        Ok(out)
    }
}

/// Optional values are encoded as a presence byte followed by the value.
impl<T: Serialize> Serialize for Option<T> {
    fn serialize(&self, w: &mut Writer) -> Result<(), ComError> {
        match self {
            None => {
                w.u8(0);
                Ok(())
            }
            Some(v) => {
                w.u8(1);
                v.serialize(w)
            }
        }
    }
}

impl<T: Deserialize> Deserialize for Option<T> {
    fn deserialize(r: &mut Reader<'_>) -> Result<Self, ComError> {
        match r.u8()? {
            0 => Ok(None),
            1 => T::deserialize(r).map(Some),
            _ => Err(ComError::InvalidField("optional presence")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_are_big_endian() {
        assert_eq!(to_bytes(&0x0102_0304u32).unwrap(), [1, 2, 3, 4]);
        assert_eq!(to_bytes(&0x0102u16).unwrap(), [1, 2]);
        let mut w = Writer::new();
        w.u24(0x00AA_BBCC);
        assert_eq!(w.as_slice(), [0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn roundtrip_composites() {
        let v: Vec<Option<String>> = vec![Some("hé".into()), None, Some(String::new())];
        let bytes = to_bytes(&v).unwrap();
        assert_eq!(from_bytes::<Vec<Option<String>>>(&bytes).unwrap(), v);
        assert_eq!(
            from_bytes::<f64>(&to_bytes(&-2.5f64).unwrap())
                .unwrap()
                .to_bits(),
            (-2.5f64).to_bits()
        );
        assert!(from_bytes::<bool>(&[1]).unwrap());
    }

    #[test]
    fn truncation_is_an_error_at_every_length() {
        let bytes = to_bytes(&vec!["abc".to_owned(), "defg".to_owned()]).unwrap();
        for n in 0..bytes.len() {
            assert!(from_bytes::<Vec<String>>(&bytes[..n]).is_err(), "len {n}");
        }
    }

    #[test]
    fn forged_lengths_are_rejected_without_allocating() {
        // Claims 4 GiB of string, provides nothing.
        assert_eq!(
            from_bytes::<String>(&[0xFF, 0xFF, 0xFF, 0xFF]),
            Err(ComError::InvalidLength)
        );
        // Claims 1e6 elements with 3 bytes left.
        let mut data = 1_000_000u32.to_be_bytes().to_vec();
        data.extend_from_slice(&[0, 0, 0]);
        assert_eq!(from_bytes::<Vec<u8>>(&data), Err(ComError::InvalidLength));
    }

    #[test]
    fn tuples_and_signed_integers_roundtrip() {
        let v = (-5i32, "x".to_owned(), (true, -1i8), vec![i64::MIN]);
        let bytes = to_bytes(&v).unwrap();
        assert_eq!(
            from_bytes::<(i32, String, (bool, i8), Vec<i64>)>(&bytes).unwrap(),
            v
        );
        assert_eq!(to_bytes(&()).unwrap(), Vec::<u8>::new());
        assert_eq!(to_bytes(&(-1i16,)).unwrap(), [0xFF, 0xFF]);
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert_eq!(
            from_bytes::<bool>(&[2]),
            Err(ComError::InvalidField("bool"))
        );
        assert_eq!(
            from_bytes::<String>(&[0, 0, 0, 2, 0xC3, 0x28]),
            Err(ComError::InvalidUtf8)
        );
        assert_eq!(from_bytes::<u8>(&[1, 2]), Err(ComError::TrailingBytes));
        assert_eq!(
            from_bytes::<Option<u8>>(&[7, 0]),
            Err(ComError::InvalidField("optional presence"))
        );
    }
}
