use core::cmp::min;
use std::io;

pub(crate) struct FixedCircularBuffer {
    buffer: Vec<u8>,
    position: usize,
}

impl FixedCircularBuffer {
    pub(crate) fn new(size: usize) -> Self {
        Self {
            buffer: vec![0; size],
            position: 0,
        }
    }

    pub(crate) fn read_with_offset(&self, offset: usize, length: usize, output: &mut Vec<u8>) -> io::Result<()> {
        // A zero offset would seed an empty period, so the doubling loop could never advance.
        // An offset larger than the ring would underflow the wrapped position.
        if offset == 0 || self.buffer.len() < offset {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("circular buffer offset {offset} outside 1..={}", self.buffer.len()),
            ));
        }

        let position = if offset <= self.position {
            self.position - offset
        } else {
            self.position + (self.buffer.len() - offset)
        };

        // Seed the output with up to one complete period, borrowing at
        // most two spans if it wraps around the history ring.
        // For an overlapping match, double the copied run on each subsequent step.
        let start = output.len();
        let period = min(offset, length);
        let first = min(self.buffer.len() - position, period);
        output.reserve(length);
        output.extend_from_slice(&self.buffer[position..position + first]);
        output.extend_from_slice(&self.buffer[..period - first]);
        let mut written = period;
        while written < length {
            let chunk = min(written, length - written);
            output.extend_from_within(start..start + chunk);
            written += chunk;
        }
        Ok(())
    }

    /// A single literal needs one store and a wrap check, without the slice writer's split-copy logic.
    pub(crate) fn write_literal(&mut self, byte: u8) {
        self.buffer[self.position] = byte;
        self.position += 1;
        if self.position == self.buffer.len() {
            self.position = 0;
        }
    }

    /// The byte `distance` positions before the write position.
    ///
    /// INVARIANT: `0 < distance <= self.buffer.len()`. The callers are the compressor's history,
    /// which only asks for positions it computed itself, so this is checked in debug builds only.
    pub(crate) fn byte_back(&self, distance: usize) -> u8 {
        debug_assert!(0 < distance && distance <= self.buffer.len());
        self.buffer[(self.position + self.buffer.len() - distance) % self.buffer.len()]
    }

    /// The last `count` bytes written, oldest first, in two parts where they wrap around.
    ///
    /// INVARIANT: `count` is at most the number of bytes written so far, and `count <= self.buffer.len()`.
    /// The ring doesn't count what was written, so only the second part is checked here.
    /// `History::common_prefix`, the only caller, checks the first.
    pub(crate) fn last(&self, count: usize) -> (&[u8], &[u8]) {
        debug_assert!(count <= self.buffer.len());
        match self.position.checked_sub(count) {
            Some(start) => (&self.buffer[start..self.position], &[]),
            None => (
                &self.buffer[self.position + self.buffer.len() - count..],
                &self.buffer[..self.position],
            ),
        }
    }
}

impl io::Write for FixedCircularBuffer {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let bytes_written = buf.len();

        if buf.len() > self.buffer.len() {
            let residue = buf.len() - self.buffer.len();
            buf = &buf[residue..];
            self.position = (self.position + residue) % self.buffer.len();
        }

        if self.position + buf.len() <= self.buffer.len() {
            self.buffer[self.position..self.position + buf.len()].clone_from_slice(buf);

            self.position += buf.len();
        } else {
            let (to_back, to_front) = buf.split_at(self.buffer.len() - self.position);
            self.buffer[self.position..].clone_from_slice(to_back);
            self.buffer[0..to_front.len()].clone_from_slice(to_front);

            self.position = buf.len() - to_back.len();
        }

        if self.position == self.buffer.len() {
            self.position = 0;
        }

        Ok(bytes_written)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn repeated_matches_preserve_prefix_across_history_wraps() {
        // oracle: spec MS-RDPEGFX §3.1.9.1.2, copy a byte at the given distance
        // and immediately make that byte available to the next copy.
        let mut history = FixedCircularBuffer::new(7);
        let mut stream = Vec::new();
        for byte in 1..=21 {
            history.write_literal(byte);
            stream.push(byte);
            for distance in 1..=7.min(stream.len()) {
                for length in [0, 1, 3, 7, 8, 14, 31, 517] {
                    let mut expected = stream.clone();
                    for _ in 0..length {
                        expected.push(expected[expected.len() - distance]);
                    }
                    let mut actual = stream.clone();
                    history.read_with_offset(distance, length, &mut actual).unwrap();
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    // oracle: mutant treating zero as a valid history distance instead of reserving it for raw runs.
    #[test]
    fn zero_is_not_a_history_distance() {
        let history = FixedCircularBuffer::new(7);
        assert!(history.read_with_offset(0, 1, &mut Vec::new()).is_err());
    }

    proptest::proptest! {
        // oracle: reference an unbounded stream growing one byte at a time, including overlapping copies.
        #[test]
        fn match_copies_agree_with_a_linear_history(
            seed in proptest::collection::vec(proptest::num::u8::ANY, 1..=512),
            capacity in 1usize..=256,
            offset in 0usize..256,
            length in 0usize..=4096,
        ) {
            let distance = 1 + offset % capacity.min(seed.len());
            let mut history = FixedCircularBuffer::new(capacity);
            history.write_all(&seed).unwrap();
            let mut actual = seed.clone();
            history.read_with_offset(distance, length, &mut actual).unwrap();
            let mut expected = seed;
            for _ in 0..length {
                expected.push(expected[expected.len() - distance]);
            }
            proptest::prop_assert_eq!(actual, expected);
        }
    }

    #[test]
    fn fixed_circular_buffer_correctly_writes_buffer_less_then_internal_buffer_size() {
        let size = 8;
        let mut circular_buffer = FixedCircularBuffer::new(size);
        let to_write = [1, 2, 3];

        circular_buffer.write_all(to_write.as_ref()).unwrap();

        assert_eq!(vec![1, 2, 3, 0, 0, 0, 0, 0], circular_buffer.buffer);
        assert_eq!(to_write.len(), circular_buffer.position);
    }

    #[test]
    fn fixed_circular_buffer_correctly_writes_buffer_less_then_internal_buffer_size_to_end() {
        let size = 8;
        let mut circular_buffer = FixedCircularBuffer::new(size);
        circular_buffer.position = 5;
        let to_write = [1, 2, 3];

        circular_buffer.write_all(to_write.as_ref()).unwrap();

        assert_eq!(vec![0, 0, 0, 0, 0, 1, 2, 3], circular_buffer.buffer);
        assert_eq!(0, circular_buffer.position);
    }

    #[test]
    fn fixed_circular_buffer_correctly_writes_buffer_bigger_then_position_with_remaining_size() {
        let size = 8;
        let mut circular_buffer = FixedCircularBuffer::new(size);
        circular_buffer.position = 6;
        let to_write = [1, 2, 3];

        circular_buffer.write_all(to_write.as_ref()).unwrap();

        assert_eq!(vec![3, 0, 0, 0, 0, 0, 1, 2], circular_buffer.buffer);
        assert_eq!(1, circular_buffer.position);
    }

    #[test]
    fn fixed_circular_buffer_correctly_writes_buffer_bigger_then_internal_buffer_size() {
        let size = 8;
        let mut circular_buffer = FixedCircularBuffer::new(size);
        let to_write = (1..=10).collect::<Vec<_>>();

        circular_buffer.write_all(to_write.as_ref()).unwrap();

        assert_eq!(vec![9, 10, 3, 4, 5, 6, 7, 8], circular_buffer.buffer);
        assert_eq!(2, circular_buffer.position);
    }

    #[test]
    fn fixed_circular_buffer_correctly_writes_buffer_bigger_then_internal_buffer_size_with_position_at_end() {
        let size = 8;
        let mut circular_buffer = FixedCircularBuffer::new(size);
        circular_buffer.position = 6;
        let to_write = (1..=10).collect::<Vec<_>>();

        circular_buffer.write_all(to_write.as_ref()).unwrap();

        assert_eq!(vec![3, 4, 5, 6, 7, 8, 9, 10], circular_buffer.buffer);
        assert_eq!(0, circular_buffer.position);
    }

    #[test]
    fn fixed_circular_buffer_correctly_reads_buffer_with_length_not_greater_then_buffer_length() {
        let circular_buffer = FixedCircularBuffer {
            buffer: vec![11, 12, 13, 14, 15, 16, 7, 8, 9, 10],
            position: 6,
        };
        let expected = vec![11, 12, 13, 14];

        let mut output = Vec::with_capacity(expected.len());
        circular_buffer.read_with_offset(6, 4, &mut output).unwrap();
        assert_eq!(expected, output);
    }

    #[test]
    fn fixed_circular_buffer_correctly_reads_buffer_from_end_to_start() {
        let circular_buffer = FixedCircularBuffer {
            buffer: vec![11, 12, 13, 14, 15, 16, 7, 8, 9, 10],
            position: 6,
        };
        let expected = vec![8, 9, 10, 11, 12, 13, 14];

        let mut output = Vec::with_capacity(expected.len());
        circular_buffer.read_with_offset(9, 7, &mut output).unwrap();
        assert_eq!(expected, output);
    }

    #[test]
    fn fixed_circular_buffer_correctly_reads_buffer_with_repeating_one_byte() {
        let circular_buffer = FixedCircularBuffer {
            buffer: vec![11, 12, 13, 14, 15, 16, 7, 8, 9, 10],
            position: 6,
        };
        let expected = vec![16; 7];

        let mut output = Vec::with_capacity(expected.len());
        circular_buffer.read_with_offset(1, 7, &mut output).unwrap();
        assert_eq!(expected, output);
    }

    #[test]
    fn fixed_circular_buffer_correctly_reads_buffer_with_repeating_multiple_bytes() {
        let circular_buffer = FixedCircularBuffer {
            buffer: vec![11, 12, 13, 14, 15, 16, 7, 8, 9, 10],
            position: 6,
        };
        let expected = vec![14, 15, 16, 14, 15, 16, 14];

        let mut output = Vec::with_capacity(expected.len());
        circular_buffer.read_with_offset(3, 7, &mut output).unwrap();
        assert_eq!(expected, output);
    }

    #[test]
    fn fixed_circular_buffer_correctly_reads_buffer_with_repeating_multiple_bytes_from_end_to_start() {
        let circular_buffer = FixedCircularBuffer {
            buffer: vec![11, 12, 3, 4, 5, 6, 7, 8, 9, 10],
            position: 2,
        };
        let expected = vec![9, 10, 11, 12, 9, 10, 11];

        let mut output = Vec::with_capacity(expected.len());
        circular_buffer.read_with_offset(4, 7, &mut output).unwrap();
        assert_eq!(expected, output);
    }
}
