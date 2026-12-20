use std::{collections::VecDeque, sync::Mutex};

pub(crate) struct RingBuffer {
    inner: Mutex<RingBufferInner>,
    max_bytes: usize,
}

struct RingBufferInner {
    chunks: VecDeque<OutputChunk>,
    next_seq: u64,
    current_bytes: usize,
}

struct OutputChunk {
    seq: u64,
    bytes: Vec<u8>,
    truncated_prefix: bool,
}

impl RingBuffer {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(RingBufferInner {
                chunks: VecDeque::new(),
                next_seq: 1,
                current_bytes: 0,
            }),
            max_bytes,
        }
    }

    pub(crate) fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let truncated_prefix = bytes.len() > self.max_bytes;
        let retained = if truncated_prefix {
            &bytes[bytes.len() - self.max_bytes..]
        } else {
            bytes
        };
        inner.current_bytes += retained.len();
        inner.chunks.push_back(OutputChunk {
            seq,
            bytes: retained.to_vec(),
            truncated_prefix,
        });

        while inner.current_bytes > self.max_bytes {
            if let Some(old) = inner.chunks.pop_front() {
                inner.current_bytes = inner.current_bytes.saturating_sub(old.bytes.len());
            } else {
                break;
            }
        }
    }

    pub(crate) fn read_since(&self, since_seq: u64, max_bytes: usize) -> (Vec<u8>, u64, bool) {
        let inner = self.inner.lock().unwrap();
        let latest_seq = inner.next_seq.saturating_sub(1);
        let mut truncated = inner.chunks.front().is_some_and(|first| {
            since_seq.saturating_add(1) < first.seq
                || (first.truncated_prefix && first.seq > since_seq)
        });
        if max_bytes == 0 {
            let has_unread = inner.chunks.iter().any(|chunk| chunk.seq > since_seq);
            return (
                Vec::new(),
                since_seq.min(latest_seq),
                truncated || has_unread,
            );
        }

        let mut out = Vec::new();
        let mut last_seq = since_seq.min(latest_seq);
        let mut stopped_early = false;

        for chunk in inner.chunks.iter().filter(|chunk| chunk.seq > since_seq) {
            if out.len() + chunk.bytes.len() > max_bytes {
                if out.is_empty() {
                    let take = max_bytes.min(chunk.bytes.len());
                    out.extend_from_slice(&chunk.bytes[..take]);
                    last_seq = chunk.seq;
                }
                truncated = true;
                stopped_early = true;
                break;
            }
            out.extend_from_slice(&chunk.bytes);
            last_seq = chunk.seq;
            if chunk.truncated_prefix {
                truncated = true;
            }
        }

        let next_seq = if stopped_early { last_seq } else { latest_seq };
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
        assert_eq!(seq, 1);
        assert!(!truncated);

        buffer.push(b"two");
        let (second, seq, truncated) = buffer.read_since(seq, 1024);
        assert_eq!(second, b"two");
        assert_eq!(seq, 2);
        assert!(!truncated);
    }

    #[test]
    fn drops_old_chunks_when_capacity_is_exceeded() {
        let buffer = RingBuffer::new(4);
        buffer.push(b"abc");
        buffer.push(b"def");
        let (output, seq, truncated) = buffer.read_since(0, 1024);
        assert_eq!(output, b"def");
        assert_eq!(seq, 2);
        assert!(truncated);
    }

    #[test]
    fn keeps_tail_of_oversized_single_chunk() {
        let buffer = RingBuffer::new(4);
        buffer.push(b"abcdef");
        let (output, seq, truncated) = buffer.read_since(0, 1024);
        assert_eq!(output, b"cdef");
        assert_eq!(seq, 1);
        assert!(truncated);
    }

    #[test]
    fn paginates_multiple_chunks_without_skipping_unread_data() {
        let buffer = RingBuffer::new(1024);
        buffer.push(b"aaa");
        buffer.push(b"bbb");
        buffer.push(b"ccc");

        let (page1, seq1, trunc1) = buffer.read_since(0, 4);
        assert_eq!(page1, b"aaa");
        assert_eq!(seq1, 1);
        assert!(trunc1);

        let (page2, seq2, trunc2) = buffer.read_since(seq1, 4);
        assert_eq!(page2, b"bbb");
        assert_eq!(seq2, 2);
        assert!(trunc2);

        let (page3, seq3, trunc3) = buffer.read_since(seq2, 4);
        assert_eq!(page3, b"ccc");
        assert_eq!(seq3, 3);
        assert!(!trunc3);

        let (page4, seq4, trunc4) = buffer.read_since(seq3, 4);
        assert!(page4.is_empty());
        assert_eq!(seq4, 3);
        assert!(!trunc4);
    }

    #[test]
    fn handles_single_chunk_larger_than_max_bytes_without_dropping_later_chunks_or_stalling() {
        let buffer = RingBuffer::new(1024);
        buffer.push(b"ab");
        buffer.push(b"cdefgh");
        buffer.push(b"ij");

        let (page1, seq1, trunc1) = buffer.read_since(0, 4);
        assert_eq!(page1, b"ab");
        assert_eq!(seq1, 1);
        assert!(trunc1);

        let (page2, seq2, trunc2) = buffer.read_since(seq1, 4);
        assert_eq!(page2, b"cdef");
        assert_eq!(seq2, 2);
        assert!(trunc2);

        let (page3, seq3, trunc3) = buffer.read_since(seq2, 4);
        assert_eq!(page3, b"ij");
        assert_eq!(seq3, 3);
        assert!(!trunc3);

        let (page4, seq4, trunc4) = buffer.read_since(seq3, 4);
        assert!(page4.is_empty());
        assert_eq!(seq4, 3);
        assert!(!trunc4);
    }

    #[test]
    fn oversized_first_chunk_advances_cursor_and_preserves_subsequent_chunks() {
        let buffer = RingBuffer::new(1024);
        buffer.push(b"0123456789");
        buffer.push(b"tail");

        let (page1, seq1, trunc1) = buffer.read_since(0, 4);
        assert_eq!(page1, b"0123");
        assert_eq!(seq1, 1);
        assert!(trunc1);

        let (page2, seq2, trunc2) = buffer.read_since(seq1, 4);
        assert_eq!(page2, b"tail");
        assert_eq!(seq2, 2);
        assert!(!trunc2);

        let (page3, seq3, trunc3) = buffer.read_since(seq2, 4);
        assert!(page3.is_empty());
        assert_eq!(seq3, 2);
        assert!(!trunc3);
    }
}
