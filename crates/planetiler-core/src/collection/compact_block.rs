//! Port of `collection/CompactBlock.java`: encodes and decodes the values of up to 64 keys from one aligned block of
//! 64 keys for [`CompactLongLongMap`](super::compact_long_long_map::CompactLongLongMap).
//!
//! Nodes with nearby ids are usually close together, so most values differ little from the one before: a few bytes per
//! node.
//!
//! Each value is treated as two 32-bit coordinates (an encoded node location's x in the high bits, y in the low bits).
//! A block's layout (all integers little-endian):
//! - count (1 byte): the number of values in this block (1-64)
//! - presence:
//!   - if count < 8: one byte per present key with its position in the block (0-63)
//!   - if count is 8-63: an 8-byte mask with bit i set if the key at position i is present
//!   - if count = 64: nothing, every key is present
//! - first value (8 bytes): first x and y value in the block
//! - rest of the x coordinates: each one's difference from the one before, zigzag-encoded so small negative
//!   differences become small positive numbers, then stored in the OptPFD variant (Yan, Ding and Suel 2009) of
//!   "patched frame of reference" (PFOR, Zukowski et al. 2006):
//!   - width (1 byte): the number of low bits stored for every value (delta)
//!   - exceptions (1 byte): the number of values that need more bits than that
//!   - differences: the low `width` bits of each value, bit-packed in order
//!   - then if there are exceptions:
//!     - exception width (1 byte): the number of extra high bits each exception needs
//!     - positions (1 byte each): the index of each exception
//!     - high bits: the extra high bits of each exception, bit-packed in order
//! - rest of the y coordinates: same format as x
//!
//! Decoding reads 8 bytes at a time, so readers need [`PADDING`] bytes after the last block of a page.

/// Bytes that decoding may read past the end of a block.
pub(crate) const PADDING: usize = 8;

/// Upper bound on the size of an encoded block: the encoder never picks a layout for a coordinate that is larger than
/// packing all 63 differences at 32 bits.
pub(crate) const MAX_BYTES: usize = 1 + 8 + 8 + 2 * (2 + 63 * 4);

/// Scratch space for [`decode`], reused between blocks.
pub(crate) type Zigzag = [u32; 2 * 64];

/// Writes the `values` of the keys present in `present_mask` (in key order) to `out` at `position` and returns the
/// position after them.
pub(crate) fn encode(out: &mut [u8], position: usize, present_mask: u64, values: &[i64; 64]) -> usize {
    let count = present_mask.count_ones() as usize;
    let mut pos = position;
    out[pos] = count as u8;
    pos += 1;
    if count < 8 {
        let mut remaining = present_mask;
        while remaining != 0 {
            out[pos] = remaining.trailing_zeros() as u8;
            pos += 1;
            remaining &= remaining - 1;
        }
    } else if count < 64 {
        out[pos..pos + 8].copy_from_slice(&present_mask.to_le_bytes());
        pos += 8;
    }
    // with count = 64 every value is used, so the presence mask is omitted
    out[pos..pos + 8].copy_from_slice(&values[0].to_le_bytes());
    pos += 8;
    if count > 1 {
        pos = encode_coordinate(out, pos, &values[..count], 32);
        pos = encode_coordinate(out, pos, &values[..count], 0);
    }
    pos
}

fn encode_coordinate(out: &mut [u8], position: usize, values: &[i64], shift: u32) -> usize {
    let deltas = values.len() - 1;
    let mut zigzag = [0u32; 63];
    let mut width_counts = [0usize; 33];
    for (z, pair) in zigzag.iter_mut().zip(values.windows(2)) {
        let delta = ((pair[1] >> shift) as i32).wrapping_sub((pair[0] >> shift) as i32);
        *z = ((delta << 1) ^ (delta >> 31)) as u32;
        width_counts[(32 - z.leading_zeros()) as usize] += 1;
    }
    let mut max_width = 32;
    while max_width > 0 && width_counts[max_width] == 0 {
        max_width -= 1;
    }
    // Pick the width that minimizes the total size: lower widths pack the common small differences tighter but turn
    // more of the large ones into exceptions. Ties go to the wider one (fewer exceptions to patch when decoding).
    let mut width = max_width;
    let mut exceptions = 0;
    let mut best_size = packed_bytes(deltas, max_width);
    let mut exceptions_below = 0;
    for w in (0..max_width).rev() {
        exceptions_below += width_counts[w + 1];
        let size = packed_bytes(deltas, w) + 1 + exceptions_below + packed_bytes(exceptions_below, max_width - w);
        if size < best_size {
            best_size = size;
            width = w;
            exceptions = exceptions_below;
        }
    }
    let mut pos = position;
    out[pos] = width as u8;
    out[pos + 1] = exceptions as u8;
    pos += 2;
    pos = pack(out, pos, &zigzag[..deltas], width);
    if exceptions > 0 {
        let exception_width = max_width - width;
        out[pos] = exception_width as u8;
        pos += 1;
        let mut high_bits = [0u32; 63];
        let mut num_high = 0;
        for (i, &z) in zigzag[..deltas].iter().enumerate() {
            // width < max_width <= 32 here, so the shift is in range
            let high = z >> width;
            if high != 0 {
                out[pos] = i as u8;
                pos += 1;
                high_bits[num_high] = high;
                num_high += 1;
            }
        }
        pos = pack(out, pos, &high_bits[..exceptions], exception_width);
    }
    pos
}

/// Writes the low `width` bits of `values`, least significant bit first.
fn pack(out: &mut [u8], position: usize, values: &[u32], width: usize) -> usize {
    let mut pos = position;
    let value_mask = (1u64 << width) - 1;
    let mut pending = 0u64;
    let mut pending_bits = 0;
    for &value in values {
        pending |= (value as u64 & value_mask) << pending_bits;
        pending_bits += width;
        if pending_bits >= 32 {
            out[pos..pos + 4].copy_from_slice(&(pending as u32).to_le_bytes());
            pos += 4;
            pending >>= 32;
            pending_bits -= 32;
        }
    }
    let mut remaining = pending_bits as isize;
    while remaining > 0 {
        out[pos] = pending as u8;
        pos += 1;
        pending >>= 8;
        remaining -= 8;
    }
    pos
}

#[inline]
fn packed_bytes(count: usize, width: usize) -> usize {
    (count * width).div_ceil(8)
}

#[inline]
fn read_u64(page: &[u8], pos: usize) -> u64 {
    u64::from_le_bytes(page[pos..pos + 8].try_into().expect("8 bytes"))
}

/// Decodes the block at `position` of `page` into `out`, and returns the mask of keys present: the value of the key at
/// bit `i` is at `out[(mask & ((1 << i) - 1)).count_ones()]`.
pub(crate) fn decode(page: &[u8], position: usize, out: &mut [i64; 64], zigzag: &mut Zigzag) -> u64 {
    let mut pos = position;
    let count = page[pos] as usize;
    pos += 1;
    let present_mask = if count < 8 {
        let mask = page[pos..pos + count].iter().fold(0u64, |mask, &key| mask | (1 << key));
        pos += count;
        mask
    } else if count < 64 {
        pos += 8;
        read_u64(page, pos - 8)
    } else {
        u64::MAX // all 64 keys present
    };
    let first = read_u64(page, pos) as i64;
    pos += 8;
    out[0] = first;
    let deltas = count.saturating_sub(1).min(63);
    if deltas > 0 {
        let (xs, ys) = zigzag.split_at_mut(64);
        pos = decode_coordinate(page, pos, &mut xs[..deltas]);
        decode_coordinate(page, pos, &mut ys[..deltas]);
        let mut x = (first >> 32) as i32;
        let mut y = first as i32;
        for ((value, &dx), &dy) in out[1..=deltas].iter_mut().zip(&xs[..deltas]).zip(&ys[..deltas]) {
            x = x.wrapping_add(unzigzag(dx));
            y = y.wrapping_add(unzigzag(dy));
            *value = (((x as u32 as u64) << 32) | y as u32 as u64) as i64;
        }
    }
    present_mask
}

#[inline]
fn unzigzag(z: u32) -> i32 {
    (z >> 1) as i32 ^ -((z & 1) as i32)
}

fn decode_coordinate(page: &[u8], position: usize, zigzag: &mut [u32]) -> usize {
    let width = page[position] as usize;
    let exceptions = page[position + 1] as usize;
    let mut pos = position + 2;
    unpack(page, pos, width, zigzag);
    pos += packed_bytes(zigzag.len(), width);
    if exceptions > 0 {
        let exception_width = page[pos] as usize;
        pos += 1;
        let high_bits = pos + exceptions;
        let value_mask = (1u64 << exception_width) - 1;
        for (i, &index) in page[pos..high_bits].iter().enumerate() {
            let bit = i * exception_width;
            let high = (read_u64(page, high_bits + (bit >> 3)) >> (bit & 7)) & value_mask;
            zigzag[index as usize] |= (high as u32) << width;
        }
        pos = high_bits + packed_bytes(exceptions, exception_width);
    }
    pos
}

#[inline]
fn unpack(page: &[u8], position: usize, width: usize, out: &mut [u32]) {
    let value_mask = (1u64 << width) - 1;
    for (i, value) in out.iter_mut().enumerate() {
        let bit = i * width;
        // width <= 32 and bit & 7 <= 7, so one unaligned 8-byte read always holds the whole value
        *value = ((read_u64(page, position + (bit >> 3)) >> (bit & 7)) & value_mask) as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(x: i32, y: i32) -> i64 {
        (((x as u32 as u64) << 32) | y as u32 as u64) as i64
    }

    fn check(present_mask: u64, values: &[i64]) -> usize {
        let mut input = [0i64; 64];
        input[..values.len()].copy_from_slice(values);
        assert_eq!(values.len(), present_mask.count_ones() as usize);
        let offset = 3;
        let mut page = vec![0xffu8; offset + MAX_BYTES + PADDING];
        let end = encode(&mut page, offset, present_mask, &input);
        assert!(end - offset <= MAX_BYTES, "{}", end - offset);
        let mut out = [0i64; 64];
        let mask = decode(&page, offset, &mut out, &mut [0; 128]);
        assert_eq!(present_mask, mask);
        assert_eq!(values, &out[..values.len()]);
        end - offset
    }

    fn mask_of(count: usize) -> u64 {
        if count == 64 { u64::MAX } else { (1 << count) - 1 }
    }

    #[test]
    fn round_trip_every_count() {
        for count in 1..=64usize {
            let values: Vec<i64> =
                (0..count as i32).map(|i| location(1_000_000 + i * 13 - (i % 3) * 40, -500 - i * 7)).collect();
            check(mask_of(count), &values);
            // sparse positions
            check(mask_of(count).reverse_bits(), &values);
        }
    }

    #[test]
    fn exceptions_and_extremes() {
        // mostly small differences with a few huge ones
        let values: Vec<i64> =
            (0..64).map(|i| if i % 17 == 5 { location(i32::MIN, i32::MAX) } else { location(i, -i) }).collect();
        check(u64::MAX, &values);
        // every difference needs 32 bits
        let values: Vec<i64> =
            (0..64).map(|i| if i % 2 == 0 { location(i32::MAX, 0) } else { location(-1, i32::MIN) }).collect();
        check(u64::MAX, &values);
        check(1 << 63 | 1, &[i64::MIN, i64::MAX]);
        check(1, &[-1]);
    }

    #[test]
    fn identical_values_take_no_space_per_value() {
        assert_eq!(1 + 8 + 2 * 2, check(u64::MAX, &[location(5, 6); 64]));
    }

    #[test]
    fn pseudo_random() {
        let mut seed = 1u64;
        let mut next = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed
        };
        for _ in 0..2000 {
            let mask = next() & next() | 1 << (next() >> 58);
            let shift = (next() >> 59) as u32;
            let values: Vec<i64> = (0..mask.count_ones())
                .map(|_| location((next() >> 32) as i32 >> shift, (next() >> 32) as i32 >> (next() >> 59)))
                .collect();
            check(mask, &values);
        }
    }
}
