use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use arrow_array::RecordBatch;
use futures::Stream;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::error::{LanceError, Result};

struct CancellableStream<S: ?Sized> {
    stream: Pin<Box<S>>,
    cancellation: CancellationToken,
    cancelled: Option<Pin<Box<WaitForCancellationFutureOwned>>>,
    finished: bool,
}

impl<S: Stream<Item = Result<RecordBatch>> + ?Sized> Stream for CancellableStream<S> {
    type Item = Result<RecordBatch>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        if this.cancellation.is_cancelled() {
            this.finished = true;
            return Poll::Ready(Some(Err(LanceError::Cancelled)));
        }
        match this.stream.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(batch))) => Poll::Ready(Some(Ok(batch))),
            Poll::Ready(Some(Err(error))) => {
                this.finished = true;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.finished = true;
                Poll::Ready(None)
            }
            Poll::Pending => {
                let cancelled = this
                    .cancelled
                    .get_or_insert_with(|| Box::pin(this.cancellation.clone().cancelled_owned()));
                if cancelled.as_mut().poll(cx).is_ready() {
                    this.finished = true;
                    Poll::Ready(Some(Err(LanceError::Cancelled)))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

pub struct BatchStream {
    inner: CancellableStream<dyn Stream<Item = Result<RecordBatch>> + Send>,
}

impl BatchStream {
    pub(crate) fn cancellable<S>(stream: S, cancellation: CancellationToken) -> Self
    where
        S: Stream<Item = Result<RecordBatch>> + Send + 'static,
    {
        Self {
            inner: CancellableStream {
                stream: Box::pin(stream),
                cancellation,
                cancelled: None,
                finished: false,
            },
        }
    }
}

impl Stream for BatchStream {
    type Item = Result<RecordBatch>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

impl fmt::Debug for BatchStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchStream").finish_non_exhaustive()
    }
}

pub(crate) async fn cancellable<F, T>(future: F, cancellation: &CancellationToken) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    if cancellation.is_cancelled() {
        return Err(LanceError::Cancelled);
    }
    tokio::select! {
        _ = cancellation.cancelled() => Err(LanceError::Cancelled),
        result = future => result,
    }
}
