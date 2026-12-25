//! Bound OSC payloads before VTE's std parser can accumulate them.
//! Keep the introducer and terminator in the stream. VTE ignores an empty
//! OSC, so a rejected command cannot dispatch even a valid prefix.

#[derive(PartialEq)]
enum State {
    Text,
    Escape,
    Payload,
    Discard,
}

pub(crate) struct OscFilter {
    state: State,
    pending: Vec<u8>,
    limit: usize,
}

impl OscFilter {
    pub fn new(limit: usize) -> Self {
        Self { state: State::Text, pending: Vec::new(), limit }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.limit);
    }

    pub fn feed(&mut self, bytes: &[u8], mut forward: impl FnMut(&[u8])) {
        use State::*;

        if self.state == Text && !bytes.contains(&0x1b) {
            forward(bytes);
            return;
        }

        let mut start = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            match self.state {
                Text if byte == 0x1b => self.state = Escape,
                Escape if byte == b']' => {
                    forward(&bytes[start..=i]);
                    start = i + 1;
                    self.state = Payload;
                }
                // Match VTE 0.15's advance_esc. Executing a C0 control
                // between ESC and ']' need not end the escape.
                Escape if matches!(byte, 0x18 | 0x1a | 0x20..=0x7e) => self.state = Text,
                // BEL, CAN, SUB and ESC terminate OSC in VTE. ESC can also
                // start the next command, including a split ST (ESC '\').
                Payload | Discard if matches!(byte, 0x07 | 0x18 | 0x1a | 0x1b) => {
                    if self.state == Payload && self.pending.len() + (i - start) <= self.limit {
                        // Only the prefix from earlier reads needs copying.
                        // The tail stays in the slice forwarded below.
                        forward(&self.pending);
                    } else {
                        start = i;
                    }
                    self.pending.clear();
                    self.state = if byte == 0x1b { Escape } else { Text };
                }
                _ => {}
            }
        }

        let tail = &bytes[start..];
        match self.state {
            Text | Escape => forward(tail),
            Payload if tail.len() > self.limit - self.pending.len() => {
                self.pending.clear();
                self.state = Discard;
            }
            Payload => self.pending.extend_from_slice(tail),
            Discard => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unfinished_osc_stops_accumulating_until_its_terminator() {
        let mut filter = OscFilter::new(16);
        let mut output = Vec::new();
        let mut forward = |chunk: &[u8]| output.extend_from_slice(chunk);
        // A control between ESC and ] leaves VTE in the escape state.
        filter.feed(b"A\x1b\n", &mut forward);
        filter.feed(b"]2;123456", &mut forward);
        filter.feed(b"78901234", &mut forward);
        assert_eq!(filter.pending.len(), 16);
        let capacity = filter.pending.capacity();
        for _ in 0..128 {
            filter.feed(b"x\r\n", &mut forward);
            assert!(filter.pending.is_empty(), "still buffering a rejected OSC");
            assert!(filter.pending.capacity() <= capacity);
        }
        filter.feed(b"\x1b", &mut forward);
        filter.feed(b"\\B\x1b]2;next\x07C", &mut forward);
        assert_eq!(output, b"A\x1b\n]\x1b\\B\x1b]2;next\x07C");
    }
}
