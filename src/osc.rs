//! Bound OSC payloads before VTE's std parser can accumulate them.
//! Keep the introducer and terminator in the stream. VTE ignores an empty
//! OSC, so a rejected command cannot dispatch even a valid prefix.

#[derive(PartialEq)]
enum State {
    Text,
    Escape,
    Payload,
    Discard,
    ShellTerminator,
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
            if self.state == ShellTerminator {
                if byte == b'\\' {
                    shell_command(&self.pending, &mut forward);
                }
                self.pending.clear();
                forward(b"\x1b");
                self.state = Escape;
            }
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
                        let tail = &bytes[start..i];
                        // Keep complete OSCs in the original read buffer.
                        let payload = if self.pending.is_empty() {
                            tail
                        } else {
                            self.pending.extend_from_slice(tail);
                            &self.pending
                        };
                        if payload.starts_with(b"7;") || payload.starts_with(b"133;") {
                            // Unlike VTE, require a full ST or BEL. CAN, SUB and
                            // a new escape must not commit a partial directory.
                            if byte == 0x1b {
                                if self.pending.is_empty() {
                                    self.pending.extend_from_slice(tail);
                                }
                                start = i + 1;
                                self.state = ShellTerminator;
                                continue;
                            }
                            if byte == 0x07 {
                                shell_command(payload, &mut forward);
                            }
                        } else {
                            forward_osc(payload, &mut forward);
                        }
                    }
                    start = i;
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
            Discard | ShellTerminator => {}
        }
    }
}

// VTE 0.15 ignores OSC 7 and 133. Carry them through its OSC 8 callback
// so VTE itself orders them with text, cursor moves and sync timeout replay.
// The handler consumes these records before Alacritty sees a hyperlink.
pub(crate) const SHELL_ID: &str = "gpui-terminal-shell";

fn shell_command(bytes: &[u8], forward: &mut impl FnMut(&[u8])) {
    if bytes.len() > 16 * 1024 || bytes.iter().any(u8::is_ascii_control) {
        return;
    }
    let Ok(payload) = std::str::from_utf8(bytes) else { return };
    let Some((selector, value)) = payload.split_once(';') else { return };
    forward(b"8;id=");
    forward(SHELL_ID.as_bytes());
    forward(b";");
    forward(selector.as_bytes());
    // Keep the entire report in one parameter, even with many literal
    // semicolons in a file name. OSC 133 options are not marker names.
    if selector == "7" {
        forward(value.replace(';', "%3B").as_bytes());
    } else {
        forward(value.split(';').next().unwrap_or_default().as_bytes());
    }
}

fn forward_osc(payload: &[u8], forward: &mut impl FnMut(&[u8])) {
    // Escape a real link with the same ID. Match VTE's handling of C0
    // bytes and use only the first id parameter, just as VTE does.
    let mut parts = payload.splitn(3, |b| *b == b';');
    let clean = |b: &u8| *b >= 0x20;
    if parts.next().is_some_and(|p| p.iter().copied().filter(clean).eq(*b"8"))
        && let Some(params) = parts.next()
        && let Some(uri) = parts.next()
        && !uri.is_empty()
        && let Some(id) = params.split(|b| *b == b':')
            .map(|kv| kv.iter().copied().filter(clean))
            .find(|kv| kv.clone().take(3).eq(*b"id="))
        && id.skip(3).eq(SHELL_ID.bytes())
    {
        forward(&payload[..payload.len() - uri.len()]);
        forward(b"8");
        forward(uri);
    } else {
        forward(payload);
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
