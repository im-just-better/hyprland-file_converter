//! The bits of a stream.

/// Bits written from the lowest one up, as LZW streams have them.
pub struct Bits {
    pub bytes: Vec<u8>,
    pending: u64,
    count: u32,
}

impl Bits {
    pub fn new(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
            pending: 0,
            count: 0,
        }
    }

    #[inline(always)]
    pub fn put(&mut self, code: u32, width: u32) {
        self.pending |= u64::from(code) << self.count;
        self.count += width;
        if self.count >= 32 {
            self.bytes
                .extend_from_slice(&(self.pending as u32).to_le_bytes());
            self.pending >>= 32;
            self.count -= 32;
        }
    }

    /// Adds the first `bits` bits of what `finish` returned.
    pub fn put_stream(&mut self, stream: &[u8], bits: usize) {
        // Whole words of 8 bytes, shifted by the bits that are pending.
        let words = bits / 64;
        let shift = self.count;
        let start = self.bytes.len();
        self.bytes.resize(start + words * 8, 0);
        let mut carry = self.pending;
        let (outs, _) = self.bytes[start..].as_chunks_mut::<8>();
        for (out, word) in outs.iter_mut().zip(stream.as_chunks::<8>().0) {
            let word = u64::from_le_bytes(*word);
            out.copy_from_slice(&(carry | word << shift).to_le_bytes());
            carry = if shift == 0 { 0 } else { word >> (64 - shift) };
        }
        self.pending = carry;
        // What is left is under 64 bits.
        let mut rest = bits - words * 64;
        let mut from = words * 8;
        while rest > 0 {
            let width = rest.min(32);
            let mut part = [0; 4];
            let have = (stream.len() - from).min(4);
            part[..have].copy_from_slice(&stream[from..from + have]);
            let code = u32::from_le_bytes(part);
            self.put(
                if width == 32 {
                    code
                } else {
                    code & ((1 << width) - 1)
                },
                width as u32,
            );
            rest -= width;
            from += 4;
        }
    }

    /// The bytes, the last one filled up with zeros, and the number of bits in them.
    pub fn finish(mut self) -> (Vec<u8>, usize) {
        let bits = self.bytes.len() * 8 + self.count as usize;
        while self.count > 0 {
            self.bytes.push(self.pending as u8);
            self.pending >>= 8;
            self.count = self.count.saturating_sub(8);
        }
        (self.bytes, bits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_join_at_any_bit() {
        let pieces: Vec<(Vec<u8>, usize)> = [1_usize, 7, 8, 31, 32, 33, 63, 64, 65, 200, 1001]
            .iter()
            .map(|&bits| {
                let mut part = Bits::new(0);
                for n in 0..bits {
                    part.put(((n * 7 + bits) % 5 % 2) as u32, 1);
                }
                part.finish()
            })
            .collect();
        for first in 0..70 {
            let mut joined = Bits::new(0);
            let mut expected = Vec::new();
            for n in 0..first {
                joined.put(((n * 3) % 2) as u32, 1);
                expected.push(((n * 3) % 2) as u8);
            }
            for (bytes, bits) in &pieces {
                joined.put_stream(bytes, *bits);
                expected.extend((0..*bits).map(|n| bytes[n / 8] >> (n % 8) & 1));
            }
            let (bytes, bits) = joined.finish();
            assert_eq!(bits, expected.len(), "start {first}");
            let got: Vec<u8> = (0..bits).map(|n| bytes[n / 8] >> (n % 8) & 1).collect();
            assert_eq!(got, expected, "start {first}");
        }
    }
}
