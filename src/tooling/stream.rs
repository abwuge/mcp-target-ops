use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard},
};

pub(crate) struct RingBuffer {
    inner: Mutex<RingBufferInner>,
    max_bytes: usize,
}

struct RingBufferInner {
    bytes: VecDeque<u8>,
    base_offset: u64,
    end_offset: u64,
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

impl RingBuffer {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(RingBufferInner {
                bytes: VecDeque::new(),
                base_offset: 0,
                end_offset: 0,
            }),
            max_bytes,
        }
    }

    pub(crate) fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut inner = lock_recover(&self.inner);
        let pushed_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        inner.end_offset = inner.end_offset.saturating_add(pushed_len);

        if self.max_bytes == 0 {
            inner.bytes.clear();
            inner.base_offset = inner.end_offset;
            return;
        }

        if bytes.len() >= self.max_bytes {
            inner.bytes.clear();
            let retained = &bytes[bytes.len() - self.max_bytes..];
            inner.bytes.extend(retained);
            inner.base_offset = inner.end_offset.saturating_sub(retained.len() as u64);
            return;
        }

        inner.bytes.extend(bytes);
        if inner.bytes.len() > self.max_bytes {
            let overflow = inner.bytes.len() - self.max_bytes;
            inner.bytes.drain(..overflow);
            inner.base_offset = inner.base_offset.saturating_add(overflow as u64);
        }
    }

    pub(crate) fn read_since(&self, since_seq: u64, max_bytes: usize) -> (Vec<u8>, u64, bool) {
        let inner = lock_recover(&self.inner);
        let latest_seq = inner.end_offset;
        let dropped_before_cursor = since_seq < inner.base_offset;
        let effective_start = since_seq.max(inner.base_offset).min(latest_seq);
        let start_idx = usize::try_from(effective_start.saturating_sub(inner.base_offset))
            .unwrap_or(inner.bytes.len())
            .min(inner.bytes.len());
        let available = inner.bytes.len().saturating_sub(start_idx);

        if max_bytes == 0 {
            return (
                Vec::new(),
                since_seq.min(latest_seq),
                dropped_before_cursor || available > 0,
            );
        }

        if available == 0 {
            return (Vec::new(), since_seq.min(latest_seq), dropped_before_cursor);
        }

        let take = available.min(max_bytes);
        let mut out = Vec::with_capacity(take);
        let (front, back) = inner.bytes.as_slices();
        if start_idx < front.len() {
            let front_take = (front.len() - start_idx).min(take);
            out.extend_from_slice(&front[start_idx..start_idx + front_take]);
            let rem = take - front_take;
            if rem > 0 {
                out.extend_from_slice(&back[..rem]);
            }
        } else {
            let back_start = start_idx - front.len();
            out.extend_from_slice(&back[back_start..back_start + take]);
        }

        let next_seq = effective_start.saturating_add(take as u64);
        let has_more = next_seq < latest_seq;
        let truncated = dropped_before_cursor || has_more;
        (out, next_seq, truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_incrementally() {
        let buffer = RingBuffer::new(1024);
        buffer.push(b"one");
        let (first, seq, truncated) = buffer.read_since(0, 1024);
        assert_eq!(first, b"one");
        assert_eq!(seq, 3);
        assert!(!truncated);

        buffer.push(b"two");
        let (second, seq, truncated) = buffer.read_since(seq, 1024);
        assert_eq!(second, b"two");
        assert_eq!(seq, 6);
        assert!(!truncated);
    }

    #[test]
    fn drops_old_bytes_when_capacity_is_exceeded() {
        let buffer = RingBuffer::new(4);
        buffer.push(b"abc");
        buffer.push(b"def");
        let (output, seq, truncated) = buffer.read_since(0, 1024);
        assert_eq!(output, b"cdef");
        assert_eq!(seq, 6);
        assert!(truncated);
    }

    #[test]
    fn keeps_tail_of_oversized_single_chunk() {
        let buffer = RingBuffer::new(4);
        buffer.push(b"abcdef");
        let (output, seq, truncated) = buffer.read_since(0, 1024);
        assert_eq!(output, b"cdef");
        assert_eq!(seq, 6);
        assert!(truncated);
    }

    #[test]
    fn paginates_multiple_chunks_without_skipping_unread_data() {
        let buffer = RingBuffer::new(1024);
        buffer.push(b"aaa");
        buffer.push(b"bbb");
        buffer.push(b"ccc");

        let (page1, seq1, trunc1) = buffer.read_since(0, 4);
        assert_eq!(page1, b"aaab");
        assert_eq!(seq1, 4);
        assert!(trunc1);

        let (page2, seq2, trunc2) = buffer.read_since(seq1, 4);
        assert_eq!(page2, b"bbcc");
        assert_eq!(seq2, 8);
        assert!(trunc2);

        let (page3, seq3, trunc3) = buffer.read_since(seq2, 4);
        assert_eq!(page3, b"c");
        assert_eq!(seq3, 9);
        assert!(!trunc3);

        let (page4, seq4, trunc4) = buffer.read_since(seq3, 4);
        assert!(page4.is_empty());
        assert_eq!(seq4, 9);
        assert!(!trunc4);
    }

    #[test]
    fn handles_single_chunk_larger_than_max_bytes_without_dropping_tail_bytes() {
        let buffer = RingBuffer::new(1024);
        buffer.push(b"ab");
        buffer.push(b"cdefgh");
        buffer.push(b"ij");

        let (page1, seq1, trunc1) = buffer.read_since(0, 4);
        assert_eq!(page1, b"abcd");
        assert_eq!(seq1, 4);
        assert!(trunc1);

        let (page2, seq2, trunc2) = buffer.read_since(seq1, 4);
        assert_eq!(page2, b"efgh");
        assert_eq!(seq2, 8);
        assert!(trunc2);

        let (page3, seq3, trunc3) = buffer.read_since(seq2, 4);
        assert_eq!(page3, b"ij");
        assert_eq!(seq3, 10);
        assert!(!trunc3);

        let (page4, seq4, trunc4) = buffer.read_since(seq3, 4);
        assert!(page4.is_empty());
        assert_eq!(seq4, 10);
        assert!(!trunc4);
    }

    #[test]
    fn oversized_first_chunk_resumes_tail_and_preserves_subsequent_chunks() {
        let buffer = RingBuffer::new(1024);
        buffer.push(b"0123456789");
        buffer.push(b"tail");

        let mut cursor = 0;
        let mut combined = Vec::new();
        loop {
            let (page, next_seq, truncated) = buffer.read_since(cursor, 4);
            assert!(page.len() <= 4);
            combined.extend_from_slice(&page);
            cursor = next_seq;
            if !truncated {
                break;
            }
        }
        assert_eq!(combined, b"0123456789tail");

        let (empty, seq_end, trunc_end) = buffer.read_since(cursor, 4);
        assert!(empty.is_empty());
        assert_eq!(seq_end, 14);
        assert!(!trunc_end);
    }

    #[test]
    fn zero_max_bytes_reports_unread_without_advancing_cursor() {
        let buffer = RingBuffer::new(64);
        buffer.push(b"hello");
        let (out, next, truncated) = buffer.read_since(0, 0);
        assert!(out.is_empty());
        assert_eq!(next, 0);
        assert!(truncated);

        let (all, next, truncated) = buffer.read_since(next, 64);
        assert_eq!(all, b"hello");
        assert_eq!(next, 5);
        assert!(!truncated);
    }

    #[test]
    fn recovers_from_poisoned_mutex() {
        let buffer = std::sync::Arc::new(RingBuffer::new(64));
        buffer.push(b"before");
        let cloned = std::sync::Arc::clone(&buffer);
        let _ = std::thread::spawn(move || {
            let _guard = cloned.inner.lock().unwrap();
            panic!("poison ring buffer mutex");
        })
        .join();

        buffer.push(b"-after");
        let (out, next, truncated) = buffer.read_since(0, 64);
        assert_eq!(out, b"before-after");
        assert_eq!(next, 12);
        assert!(!truncated);
    }
}
