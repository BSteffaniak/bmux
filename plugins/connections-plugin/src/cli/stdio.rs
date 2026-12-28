//! This process's standard streams, as bytes. Each is read or written by a
//! thread of its own, which the end of the process does not wait for.
use std::io::{Read as _, Write as _};
use switchy_async::sync::{mpsc, oneshot};

const CHUNK: usize = 64 * 1024;
const QUEUED: usize = 2;

/// Standard input in pieces, until its end or an error.
pub fn input() -> mpsc::BoundedReceiver<std::io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel(QUEUED);
    switchy_thread::thread::spawn(move || {
        let input = switchy_process::stdin();
        let mut chunk = vec![0; CHUNK];
        loop {
            let read = input.lock().read(&mut chunk);
            let read = match read {
                Ok(0) => return,
                Ok(read) => Ok(chunk[..read].to_vec()),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => Err(error),
            };
            let failed = read.is_err();
            if send.blocking_send(read).is_err() || failed {
                return;
            }
        }
    });
    receive
}

/// Where bytes go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    Output,
    Error,
}

/// Standard output and error, written in the order given.
pub struct Writer {
    pieces: mpsc::BoundedSender<(To, Vec<u8>)>,
    written: oneshot::Receiver<()>,
}

impl Writer {
    pub fn new() -> Self {
        let (pieces, mut queued) = mpsc::channel::<(To, Vec<u8>)>(QUEUED);
        let (done, written) = oneshot::channel();
        switchy_thread::thread::spawn(move || {
            while let Some((to, bytes)) = queued.blocking_recv() {
                let result = match to {
                    To::Output => {
                        let mut output = switchy_process::stdout().lock();
                        output.write_all(&bytes).and_then(|()| output.flush())
                    }
                    // Whoever closed this one still gets the output.
                    To::Error => {
                        let _ = switchy_process::stderr().lock().write_all(&bytes);
                        Ok(())
                    }
                };
                if result.is_err() {
                    return;
                }
            }
            let _ = done.send(());
        });
        Self { pieces, written }
    }

    /// Write `bytes`, as fast as they are taken; false once nobody reads the
    /// output any more.
    pub async fn write(&self, to: To, bytes: Vec<u8>) -> bool {
        self.pieces.send((to, bytes)).await.is_ok()
    }

    /// Everything is written; false when nobody read it to its end.
    pub async fn finish(self) -> bool {
        drop(self.pieces);
        self.written.await.is_ok()
    }
}
