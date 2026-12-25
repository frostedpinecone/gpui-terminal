//! PTY and child lifetime for the single-window demo.

use anyhow::{Context, Result, anyhow, bail};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(all(test, target_os = "linux"))]
#[path = "session_tests.rs"]
mod tests;

pub struct Pty {
    pub master: Box<dyn MasterPty + Send>,
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
}

impl Pty {
    fn new(master: Box<dyn MasterPty + Send>) -> Result<Self> {
        // portable-pty's Unix writer sends a newline and EOF on drop.
        // A duplicate only closes. Its nonblocking flag is shared with the
        // reader, so both workers can stop even if the slave stays open.
        #[cfg(unix)]
        let writer = {
            let fd = master.as_raw_fd().context("missing PTY master descriptor")?;
            let mut writer = filedescriptor::FileDescriptor::dup(&fd)?;
            writer.set_non_blocking(true)?;
            Box::new(writer)
        };
        #[cfg(not(unix))]
        let writer = master.take_writer()?;
        let reader = master.try_clone_reader()?;
        Ok(Self { master, reader, writer })
    }
}

/// Keep the supervisor alive until the application loop returns, including
/// when window creation fails. GPUI's quit callbacks have a shorter timeout
/// than stopping a child that ignores SIGHUP can take.
pub fn run(command: CommandBuilder, show: impl FnOnce(Pty) -> Result<()>) -> Result<()> {
    let pair = native_pty_system().openpty(PtySize::default()).context("opening PTY")?;
    let pty = Pty::new(pair.master).context("preparing PTY streams")?;
    let (ready, started) = flume::bounded(1);
    let (running, shutdown) = flume::bounded::<()>(0);

    thread::scope(|scope| {
        let supervisor = thread::Builder::new().spawn_scoped(scope, move || -> Result<()> {
            let mut child = pair.slave.spawn_command(command).context("starting shell")?;
            drop(pair.slave);
            let _ = ready.send(());
            // Reap a natural exit even if another process still has the
            // slave open. Leave the reader free to drain any final output.
            while matches!(
                shutdown.recv_timeout(Duration::from_millis(250)),
                Err(flume::RecvTimeoutError::Timeout)
            ) {
                if child.try_wait()?.is_some() {
                    return Ok(());
                }
            }
            stop(&mut *child)
        })?;
        let result = started.recv().context("shell did not start").and_then(|()| show(pty));
        drop(running);
        supervisor.join().map_err(|_| anyhow!("shell supervisor panicked"))??;
        result
    })
}

fn stop(child: &mut dyn Child) -> Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    // On Unix portable-pty gives SIGHUP a grace period before forcing exit.
    let stopped = child.kill();
    let deadline = Instant::now() + Duration::from_secs(2);
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            stopped.context("stopping shell")?;
            bail!("timed out waiting for the shell to exit");
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
