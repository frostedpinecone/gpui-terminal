//! Bounded PTY queues. Each worker owns its stream. Nonblocking streams
//! periodically check for cancellation while waiting for the peer.
use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::thread;
use std::time::Duration;

pub(crate) enum Output {
    Bytes(Vec<u8>),
    ReadError(String),
    WriteError(String),
    Closed,
}

const RETRY: Duration = Duration::from_millis(8);
const CHUNK: usize = 4096;
const MAX_INPUT: usize = 1024 * 1024;
const MAX_MESSAGES: usize = 256;
// One slot per held button covers a modified SGR release at the largest
// PTY coordinates and a focus-out. Legacy and UTF-8 reports are shorter.
const RELEASE_BYTES: usize = b"\x1b[<30;65535;65535m\x1b[O".len();

pub(crate) struct Input {
    sender: flume::Sender<Vec<u8>>,
    pending: Arc<AtomicUsize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InputError {
    Closed,
    ByteLimit,
    Full,
}

impl From<InputError> for String {
    fn from(error: InputError) -> Self {
        match error {
            InputError::Closed => "Terminal input is closed",
            InputError::ByteLimit => "Terminal input exceeds the 1 MiB queue limit",
            InputError::Full => "Terminal input queue is full",
        }.into()
    }
}

impl Input {
    /// Accepted bytes stay reserved through partial writes and flush retries.
    pub fn has_pending(&self) -> bool {
        self.pending.load(Relaxed) != 0
    }

    /// Leave room for the buttons still held after this message. Only
    /// actual input counts as pending at EOF. This is the sole sender, so
    /// the worker can only free space between the checks and try_send.
    pub fn send(&mut self, bytes: Vec<u8>, held: usize) -> Result<(), InputError> {
        // A failed writer leaves its bytes pending for the EOF check.
        // Even if they fill the queue, waiting for space cannot help.
        if self.sender.is_disconnected() {
            return Err(InputError::Closed);
        }
        let size = bytes.len();
        if self.pending.load(Relaxed) + size + held * RELEASE_BYTES > MAX_INPUT {
            return Err(InputError::ByteLimit);
        }
        if held != 0 && self.sender.len() + held >= MAX_MESSAGES {
            return Err(InputError::Full);
        }
        self.pending.fetch_add(size, Relaxed);
        self.sender.try_send(bytes).map_err(|error| {
            self.pending.fetch_sub(size, Relaxed);
            match error {
                flume::TrySendError::Full(_) => InputError::Full,
                flume::TrySendError::Disconnected(_) => InputError::Closed,
            }
        })
    }
}

pub(crate) fn start(
    mut writer: impl Write + Send + 'static,
    mut reader: impl Read + Send + 'static,
) -> (Input, flume::Receiver<Output>) {
    let (output, receiver) = flume::bounded(32);
    let (sender, input) = flume::bounded::<Vec<u8>>(MAX_MESSAGES);
    let pending = Arc::new(AtomicUsize::new(0));
    let queued = pending.clone();
    let errors = output.clone();
    thread::spawn(move || {
        while let Ok(bytes) = input.recv() {
            let mut rest = bytes.as_slice();
            let failure = loop {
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
                    Ok(0) if rest.is_empty() => break None,
                    Ok(0) => break Some("Terminal stopped accepting input".into()),
                    Ok(n) => rest = &rest[n..],
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(RETRY),
                    Err(e) => break Some(format!("Terminal write: {e}")),
                }
            };
            if let Some(error) = failure {
                // Refuse new input even if reporting the failure has to wait
                // for space in the output queue. Leave pending bytes counted
                // in case the view receives Closed before the error.
                drop(input);
                let _ = errors.send(Output::WriteError(error));
                return;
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
                    let _ = output.send(Output::ReadError(format!("Terminal read: {e}")));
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
                Output::ReadError(error) | Output::WriteError(error) => panic!("{error}"),
                Output::Closed => break,
            }
        }
        assert_eq!(bytes.len(), data.len());
        assert_eq!(&bytes[CHUNK * 64..], b"END");
    }

    struct DropSignal(flume::Sender<()>);
    impl Drop for DropSignal {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    struct BlockedReader {
        _dropped: DropSignal,
    }
    impl Read for BlockedReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(ErrorKind::WouldBlock))
        }
    }

    struct GatedWriter {
        gate: flume::Receiver<()>,
        written: Arc<parking_lot::Mutex<Vec<u8>>>,
        _dropped: DropSignal,
    }
    impl Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let _ = self.gate.recv();
            self.written.lock().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn input_enforces_byte_and_message_limits_and_rolls_back_pending() {
        let (release, gate) = flume::unbounded();
        let (writer_done_tx, writer_done_rx) = flume::bounded(1);
        let (reader_done_tx, reader_done_rx) = flume::bounded(1);
        let written = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (mut input, output) = start(
            GatedWriter { gate, written: written.clone(), _dropped: DropSignal(writer_done_tx) },
            BlockedReader { _dropped: DropSignal(reader_done_tx) },
        );

        // An oversized message must not count as pending input.
        assert_eq!(
            input.send(vec![b'x'; MAX_INPUT + 1], 0),
            Err(InputError::ByteLimit),
        );
        assert_eq!(input.pending.load(Relaxed), 0);

        // First message blocks in GatedWriter; next 256 fill the bounded queue.
        input.send(vec![b'A'; 1], 0).unwrap();
        // Wait until the worker has popped the first message and is parked in write().
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !input.sender.is_empty() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..256 {
            input.send(vec![b'B'; 1], 0).unwrap();
        }
        assert_eq!(input.send(vec![b'C'; 4], 0), Err(InputError::Full));
        // Pending count must reflect only the 257 accepted 1-byte messages.
        assert_eq!(input.pending.load(Relaxed), 257);

        // Release all writes and check every accepted byte arrives intact.
        for _ in 0..257 {
            release.send(()).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while written.lock().len() < 257 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(written.lock().len(), 257);
        assert_eq!(written.lock()[0], b'A');
        assert!(written.lock()[1..].iter().all(|&b| b == b'B'));

        // Dropping Input and Output stops both nonblocking worker threads.
        drop(input);
        drop(output);
        drop(release);
        writer_done_rx.recv_timeout(Duration::from_secs(2)).expect("writer thread did not exit");
        reader_done_rx.recv_timeout(Duration::from_secs(2)).expect("reader thread did not exit");
    }

    struct FlakyWriter {
        step: usize,
        flushes: usize,
        written: Arc<parking_lot::Mutex<Vec<u8>>>,
        done: Option<flume::Sender<()>>,
    }
    impl Write for FlakyWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.step += 1;
            match self.step {
                1 => Err(io::Error::from(ErrorKind::Interrupted)),
                2 => {
                    let n = buf.len().min(2);
                    self.written.lock().extend_from_slice(&buf[..n]);
                    Ok(n)
                }
                3 => Err(io::Error::from(ErrorKind::WouldBlock)),
                _ => {
                    self.written.lock().extend_from_slice(buf);
                    Ok(buf.len())
                }
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if self.flushes == 1 {
                return Err(io::Error::from(ErrorKind::WouldBlock));
            }
            if let Some(done) = self.done.take() {
                let _ = done.send(());
            }
            Ok(())
        }
    }

    #[test]
    fn writer_retries_partial_interrupted_and_would_block_without_duplicating() {
        let written = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (done_tx, done_rx) = flume::bounded(1);
        let (mut input, _output) = start(
            FlakyWriter { step: 0, flushes: 0, written: written.clone(), done: Some(done_tx) },
            io::empty(),
        );
        input.send(b"hello world".to_vec(), 0).unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).expect("flaky write did not flush");
        assert_eq!(*written.lock(), b"hello world");
    }

    struct ScriptedReader {
        steps: std::collections::VecDeque<io::Result<Vec<u8>>>,
    }
    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.steps.pop_front() {
                None => Ok(0),
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Some(Err(err)) => Err(err),
            }
        }
    }

    struct FailingWriter(Option<io::Result<usize>>);
    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            self.0.take().unwrap_or(Ok(0))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn reader_and_writer_report_errors_and_close_cleanly() {
        let (mut input_zero, output_zero) = start(FailingWriter(Some(Ok(0))), BlockedReader {
            _dropped: DropSignal(flume::bounded(1).0),
        });
        input_zero.send(b"x".to_vec(), 0).unwrap();
        match output_zero.recv_timeout(Duration::from_secs(2)).unwrap() {
            Output::WriteError(msg) => assert_eq!(msg, "Terminal stopped accepting input"),
            _ => panic!("expected write-zero error"),
        }
        drop(input_zero);
        drop(output_zero);

        let (mut input_err, output_err) = start(
            FailingWriter(Some(Err(io::Error::new(ErrorKind::BrokenPipe, "pipe closed")))),
            BlockedReader { _dropped: DropSignal(flume::bounded(1).0) },
        );
        input_err.send(b"x".to_vec(), 0).unwrap();
        match output_err.recv_timeout(Duration::from_secs(2)).unwrap() {
            Output::WriteError(msg) => assert!(msg.contains("Terminal write:") && msg.contains("pipe closed"), "{msg}"),
            _ => panic!("expected write error"),
        }
        drop(input_err);
        drop(output_err);

        let mut steps = std::collections::VecDeque::new();
        steps.push_back(Err(io::Error::from(ErrorKind::Interrupted)));
        steps.push_back(Err(io::Error::from(ErrorKind::WouldBlock)));
        steps.push_back(Ok(b"ok".to_vec()));
        steps.push_back(Err(io::Error::other("boom")));
        let (_input, output) = start(io::sink(), ScriptedReader { steps });
        match output.recv_timeout(Duration::from_secs(2)).unwrap() {
            Output::Bytes(b) => assert_eq!(b, b"ok"),
            _ => panic!("expected ok chunk"),
        }
        match output.recv_timeout(Duration::from_secs(2)).unwrap() {
            Output::ReadError(msg) => assert!(msg.contains("Terminal read:") && msg.contains("boom"), "{msg}"),
            _ => panic!("expected read error"),
        }
        assert!(matches!(output.recv_timeout(Duration::from_secs(2)).unwrap(), Output::Closed));
    }
}
