//! Bodies: whole byte sequences or streams read chunk by chunk.

use std::future::Future;
use std::pin::Pin;

use crate::error::{NetworkError, NetworkErrorKind};

/// A boxed future, as the dyn-compatible traits here return.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A body read chunk by chunk. `Sync` so requests and responses can be shared by
/// reference across await points (wrap a non-`Sync` reader in a `Mutex` and use
/// `Mutex::get_mut`).
pub trait BodyStream: Send + Sync {
    /// The next chunk, or `None` at the end.
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, NetworkError>>;
}

/// A request or response body.
pub enum Body {
    /// The whole body.
    Bytes(Vec<u8>),
    /// A stream.
    Stream(Box<dyn BodyStream>),
}

impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bytes(bytes) => f.debug_tuple("Bytes").field(&bytes.len()).finish(),
            Self::Stream(_) => f.write_str("Stream"),
        }
    }
}

impl From<Vec<u8>> for Body {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Bytes(bytes)
    }
}

impl Body {
    /// The bytes, if the body is not a stream.
    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            Self::Stream(_) => None,
        }
    }

    /// Read the whole body, failing past `limit` bytes.
    ///
    /// # Errors
    ///
    /// * [`NetworkErrorKind::Limit`] past `limit`, or the stream's error.
    pub async fn read_all(self, limit: Option<u64>) -> Result<Vec<u8>, NetworkError> {
        let over =
            |len: usize| limit.is_some_and(|limit| u64::try_from(len).unwrap_or(u64::MAX) > limit);
        match self {
            Self::Bytes(bytes) => {
                if over(bytes.len()) {
                    return Err(limit_error(limit));
                }
                Ok(bytes)
            }
            Self::Stream(mut stream) => {
                let mut out = Vec::new();
                while let Some(chunk) = stream.next_chunk().await? {
                    out.extend_from_slice(&chunk);
                    if over(out.len()) {
                        return Err(limit_error(limit));
                    }
                }
                Ok(out)
            }
        }
    }
}

pub(crate) fn limit_error(limit: Option<u64>) -> NetworkError {
    NetworkError::new(
        NetworkErrorKind::Limit,
        format!("body exceeds {} bytes", limit.unwrap_or_default()),
    )
}

/// A stream that fails once more than `limit` bytes pass, and holds a value (such as a
/// concurrency permit) until it is dropped.
pub struct LimitedStream<G: Send + Sync> {
    inner: Box<dyn BodyStream>,
    limit: Option<u64>,
    read: u64,
    _guard: G,
}

impl<G: Send + Sync> LimitedStream<G> {
    /// Wrap `inner`.
    #[must_use]
    pub fn new(inner: Box<dyn BodyStream>, limit: Option<u64>, guard: G) -> Self {
        Self {
            inner,
            limit,
            read: 0,
            _guard: guard,
        }
    }
}

impl<G: Send + Sync> BodyStream for LimitedStream<G> {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, NetworkError>> {
        Box::pin(async move {
            let chunk = self.inner.next_chunk().await?;
            if let Some(chunk) = &chunk {
                self.read += u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                if self.limit.is_some_and(|limit| self.read > limit) {
                    return Err(limit_error(self.limit));
                }
            }
            Ok(chunk)
        })
    }
}

/// A stream over chunks already in memory (for tests and simple transports).
#[derive(Debug, Clone, Default)]
pub struct ChunkStream {
    chunks: std::collections::VecDeque<Vec<u8>>,
}

impl ChunkStream {
    /// A stream yielding `chunks` in order.
    #[must_use]
    pub fn new(chunks: impl IntoIterator<Item = Vec<u8>>) -> Self {
        Self {
            chunks: chunks.into_iter().collect(),
        }
    }
}

impl BodyStream for ChunkStream {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, NetworkError>> {
        let next = self.chunks.pop_front();
        Box::pin(async move { Ok(next) })
    }
}
