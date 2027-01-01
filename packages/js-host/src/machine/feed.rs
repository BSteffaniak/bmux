//! What comes over a stream of the script's own, for what reads on another thread.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::sockets::{Held, Weighed};

/// How many bytes may wait before the script is to pause.
const MOST: usize = 64 * 1024;

#[derive(Default)]
struct Waiting {
    pieces: VecDeque<Weighed>,
    /// How much of the first is read.
    read: usize,
    /// Of all pieces.
    size: usize,
    has_ended: bool,
    /// The script waits until all is read.
    is_full: bool,
    reader: Option<Waker>,
}

/// The script's end.
#[derive(Default)]
pub struct Feed(Mutex<Waiting>);

impl Feed {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        // (Nothing panics while it is locked.)
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds what came, which counts as held until it is read. Whether the script may go on; if not,
    /// it is told when.
    pub fn add(&self, bytes: Vec<u8>, held: &Held) -> bool {
        let mut waiting = self.lock();
        waiting.size += bytes.len();
        // (To read nothing is to be at the end.)
        if !bytes.is_empty() {
            waiting.pieces.push_back(Weighed::new(bytes, held));
        }
        waiting.is_full |= waiting.size > MOST;
        let goes_on = !waiting.is_full;
        let reader = waiting.reader.take();
        drop(waiting);
        if let Some(reader) = reader {
            reader.wake();
        }
        goes_on
    }

    /// Nothing else comes.
    pub fn end(&self) {
        let mut waiting = self.lock();
        waiting.has_ended = true;
        let reader = waiting.reader.take();
        drop(waiting);
        if let Some(reader) = reader {
            reader.wake();
        }
    }
}

/// The end that reads. What is sent goes another way: the script writes that to its stream.
pub struct Fed {
    pub feed: Arc<Feed>,
    /// Tells the script that there is room again.
    pub tell: Box<dyn Fn() + Send>,
}

impl Fed {
    /// What nobody has read.
    pub fn rest(&self) -> Vec<u8> {
        let mut waiting = self.feed.lock();
        let read = std::mem::take(&mut waiting.read);
        let pieces = std::mem::take(&mut waiting.pieces);
        waiting.size = 0;
        drop(waiting);
        let mut rest: Vec<u8> = pieces.into_iter().flat_map(Weighed::into_bytes).collect();
        rest.drain(..read);
        rest
    }
}

impl AsyncRead for Fed {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        room: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut waiting = self.feed.lock();
        let Some(first) = waiting.pieces.front() else {
            if waiting.has_ended {
                return Poll::Ready(Ok(()));
            }
            waiting.reader = Some(cx.waker().clone());
            return Poll::Pending;
        };
        let rest = first.bytes().get(waiting.read..).unwrap_or_default();
        let (piece, others) = rest.split_at(rest.len().min(room.remaining()));
        room.put_slice(piece);
        let (size, is_read) = (piece.len(), others.is_empty());
        waiting.read += size;
        waiting.size -= size;
        if is_read {
            waiting.read = 0;
            waiting.pieces.pop_front();
        }
        let has_room = waiting.size == 0 && std::mem::take(&mut waiting.is_full);
        drop(waiting);
        if has_room {
            (self.tell)();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Fed {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    use switchy_async::io::{AsyncRead as _, ReadBuf};

    use super::super::sockets::Held;
    use super::{Fed, Feed, MOST};

    /// Reads at most `most` bytes; `None` if there are none yet.
    fn read(fed: &mut Fed, most: usize) -> Option<Vec<u8>> {
        let mut bytes = vec![0; most];
        let mut room = ReadBuf::new(&mut bytes);
        match Pin::new(fed).poll_read(&mut Context::from_waker(Waker::noop()), &mut room) {
            Poll::Pending => None,
            Poll::Ready(result) => {
                result.unwrap();
                Some(room.filled().to_vec())
            }
        }
    }

    #[test]
    fn pieces_are_read_in_order_and_told_when_there_is_room() {
        let (held, told) = (Held::default(), Arc::new(AtomicUsize::new(0)));
        let tells = Arc::clone(&told);
        let mut fed = Fed {
            feed: Arc::new(Feed::default()),
            tell: Box::new(move || {
                tells.fetch_add(1, Ordering::Relaxed);
            }),
        };
        let input = Arc::clone(&fed.feed);
        assert_eq!(read(&mut fed, 4), None);
        assert!(input.add(b"abcdef".to_vec(), &held));
        assert!(input.add(Vec::new(), &held));
        assert!(!input.add(vec![b'x'; MOST], &held));
        assert_eq!(held.load(Ordering::Relaxed), MOST + 6);
        assert_eq!(read(&mut fed, 4).unwrap(), b"abcd");
        assert_eq!(read(&mut fed, 4).unwrap(), b"ef");
        assert_eq!(read(&mut fed, MOST).unwrap().len(), MOST);
        assert_eq!(told.load(Ordering::Relaxed), 1);
        assert_eq!(held.load(Ordering::Relaxed), 0);
        assert!(input.add(b"ghi".to_vec(), &held));
        assert!(input.add(b"jk".to_vec(), &held));
        assert_eq!(read(&mut fed, 1).unwrap(), b"g");
        assert_eq!(fed.rest(), b"hijk");
        input.end();
        assert_eq!(read(&mut fed, 4).unwrap(), b"");
        assert_eq!(told.load(Ordering::Relaxed), 1);
    }
}
