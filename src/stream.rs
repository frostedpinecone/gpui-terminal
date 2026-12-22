//! Bounded PTY queues. Each worker owns its stream. Nonblocking streams
//! periodically check for cancellation while waiting for the peer.
use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::thread;
use std::time::Duration;

pub(crate) enum Output {
    Bytes(Vec<u8>),
    Error(String),
    Closed,
}

const RETRY: Duration = Duration::from_millis(8);
const CHUNK: usize = 4096;
const MAX_INPUT: usize = 1024 * 1024;

pub(crate) struct Input {
    sender: flume::Sender<Vec<u8>>,
    pending: Arc<AtomicUsize>,
}

impl Input {
    pub fn send(&self, bytes: Vec<u8>) -> Result<(), &'static str> {
        let size = bytes.len();
        if self.pending.fetch_add(size, Relaxed) + size > MAX_INPUT {
            self.pending.fetch_sub(size, Relaxed);
            return Err("Terminal input exceeds the 1 MiB queue limit");
        }
        self.sender.try_send(bytes).map_err(|error| {
            self.pending.fetch_sub(size, Relaxed);
            match error {
                flume::TrySendError::Full(_) => "Terminal input queue is full",
                flume::TrySendError::Disconnected(_) => "Terminal input is closed",
            }
        })
    }
}

pub(crate) fn start(
    mut writer: impl Write + Send + 'static,
    mut reader: impl Read + Send + 'static,
) -> (Input, flume::Receiver<Output>) {
    let (output, receiver) = flume::bounded(32);
    let (sender, input) = flume::bounded::<Vec<u8>>(256);
    let pending = Arc::new(AtomicUsize::new(0));
    let queued = pending.clone();
    let errors = output.clone();
    thread::spawn(move || {
        while let Ok(bytes) = input.recv() {
            let mut rest = bytes.as_slice();
            loop {
                if input.is_disconnected() {
                    return;
                }
                // Retry from the first unwritten byte, including after a
                // partial write followed by WouldBlock.
                let result = if rest.is_empty() {
                    writer.flush().map(|_| 0)
                } else {
                    writer.write(rest)
                };
                match result {
                    Ok(0) if rest.is_empty() => break,
                    Ok(0) => {
                        let _ = errors.send(Output::Error("Terminal stopped accepting input".into()));
                        return;
                    }
                    Ok(n) => rest = &rest[n..],
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(RETRY),
                    Err(e) => {
                        let _ = errors.send(Output::Error(format!("Terminal write: {e}")));
                        return;
                    }
                }
            }
            queued.fetch_sub(bytes.len(), Relaxed);
        }
    });
    thread::spawn(move || {
        let mut buffer = [0; CHUNK];
        while !output.is_disconnected() {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if output.send(Output::Bytes(buffer[..n].to_vec())).is_err() {
                        return;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(RETRY),
                Err(e) => {
                    let _ = output.send(Output::Error(format!("Terminal read: {e}")));
                    break;
                }
            }
        }
        let _ = output.send(Output::Closed);
    });
    (Input { sender, pending }, receiver)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};

    #[test]
    fn output_is_bounded_and_delivers_the_tail_in_order() {
        let mut data = vec![b'x'; CHUNK * 64];
        data.extend_from_slice(b"END");
        let (_input, output) = start(io::sink(), Cursor::new(data.clone()));
        assert_eq!(output.capacity(), Some(32));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !output.is_full() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(output.is_full());
        let mut bytes = Vec::new();
        loop {
            match output.recv_timeout(Duration::from_secs(2)).unwrap() {
                Output::Bytes(chunk) => bytes.extend(chunk),
                Output::Error(error) => panic!("{error}"),
                Output::Closed => break,
            }
        }
        assert_eq!(bytes.len(), data.len());
        assert_eq!(&bytes[CHUNK * 64..], b"END");
    }
}
