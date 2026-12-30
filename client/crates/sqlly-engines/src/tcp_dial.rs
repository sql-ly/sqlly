//! Opening a TCP connection when single attempts get lost.
//!
//! On the way to a cloud gateway, one attempt can go unanswered while the next
//! one, from another local port, connects at once. The operating system keeps
//! resending the lost attempt from the same port, which can take 35 seconds or
//! more and runs past the connect timeout. So a second attempt starts beside
//! the first after [`AGAIN_AFTER`], and whichever connects first is used.
//!
//! This is only about the socket. The other attempt is closed before
//! [`connect`] returns, so the server never gets a byte on it and sees one
//! login.

use std::future::Future;
use std::io;
use std::pin::pin;
use std::time::Duration;
use tokio::net::TcpStream;

/// How long to wait for an answer before another attempt starts.
const AGAIN_AFTER: Duration = Duration::from_secs(3);

/// Attempts beside the first one, one after the other. An address that never
/// answers gets no more.
const EXTRA_ATTEMPTS: usize = 3;

/// Connects to `address` (`host:port`). The caller bounds the whole wait.
pub async fn connect(address: &str) -> io::Result<TcpStream> {
    first_to_connect(|| TcpStream::connect(address)).await
}

/// The first attempt runs until it is answered, which keeps slow servers
/// working, and its error is the result, as without a second attempt. The
/// extra ones run beside it, each replacing the one before.
async fn first_to_connect<T, F>(mut dial: impl FnMut() -> F) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut first = pin!(dial());
    tokio::select! {
        biased;
        result = &mut first => return result,
        () = tokio::time::sleep(AGAIN_AFTER) => {}
    }
    for _ in 0..EXTRA_ATTEMPTS {
        tracing::debug!("no answer to the connection attempt yet; starting another");
        let again = tokio::time::sleep(AGAIN_AFTER);
        let extra = async {
            match dial().await {
                Ok(connected) => connected,
                // Only the first attempt decides that connecting failed.
                Err(_) => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            result = &mut first => return result,
            connected = extra => return Ok(connected),
            () = again => {}
        }
    }
    first.await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::Instant;

    /// What one attempt does: answer after some seconds, or never.
    #[derive(Clone, Copy)]
    enum Attempt {
        Connects(u64),
        Refused(u64),
        Lost,
    }

    struct Open<'a>(&'a Cell<usize>);

    impl Drop for Open<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }

    struct Outcome {
        result: io::Result<usize>,
        seconds: u64,
        started: usize,
        most_at_once: usize,
    }

    async fn run(plan: &[Attempt]) -> Outcome {
        let (started, open, most) = (Cell::new(0), Cell::new(0), Cell::new(0));
        let begin = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            first_to_connect(|| {
                let n = started.get();
                started.set(n + 1);
                let attempt = plan[n];
                let (open, most) = (&open, &most);
                async move {
                    open.set(open.get() + 1);
                    most.set(most.get().max(open.get()));
                    let _open = Open(open);
                    match attempt {
                        Attempt::Connects(after) => {
                            tokio::time::sleep(Duration::from_secs(after)).await;
                            Ok(n + 1)
                        }
                        Attempt::Refused(after) => {
                            tokio::time::sleep(Duration::from_secs(after)).await;
                            Err(io::Error::from(io::ErrorKind::ConnectionRefused))
                        }
                        Attempt::Lost => std::future::pending().await,
                    }
                }
            }),
        )
        .await
        .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut)));
        assert_eq!(open.get(), 0, "an attempt was left open");
        Outcome {
            result,
            seconds: begin.elapsed().as_secs(),
            started: started.get(),
            most_at_once: most.get(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_attempt_costs_seconds_not_the_whole_timeout() {
        let o = run(&[Attempt::Lost, Attempt::Connects(0)]).await;
        assert_eq!((o.result.unwrap(), o.seconds, o.started), (2, 3, 2));
        let o = run(&[Attempt::Lost, Attempt::Lost, Attempt::Connects(0)]).await;
        assert_eq!((o.result.unwrap(), o.seconds, o.started), (3, 6, 3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_quick_answer_starts_no_second_attempt() {
        let o = run(&[Attempt::Connects(1)]).await;
        assert_eq!((o.result.unwrap(), o.started), (1, 1));
        let o = run(&[Attempt::Refused(0)]).await;
        assert_eq!(
            o.result.unwrap_err().kind(),
            io::ErrorKind::ConnectionRefused
        );
        assert_eq!((o.seconds, o.started), (0, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_server_connects_as_before() {
        let lost = Attempt::Lost;
        let o = run(&[Attempt::Connects(20), lost, lost, lost]).await;
        assert_eq!((o.result.unwrap(), o.seconds), (1, 20));
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_first_attempt_can_fail_the_connection() {
        let no = Attempt::Refused(1);
        let o = run(&[Attempt::Connects(5), no]).await;
        assert_eq!((o.result.unwrap(), o.seconds), (1, 5));
        let o = run(&[Attempt::Refused(4), Attempt::Lost]).await;
        assert_eq!(
            o.result.unwrap_err().kind(),
            io::ErrorKind::ConnectionRefused
        );
        assert_eq!(o.seconds, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_never_answers_times_out_as_before() {
        let o = run(&[Attempt::Lost; 1 + EXTRA_ATTEMPTS]).await;
        assert_eq!(o.result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!((o.seconds, o.started), (30, 1 + EXTRA_ATTEMPTS));
        assert_eq!(o.most_at_once, 2);
    }

    /// Both attempts reach the server. The one not used is closed without a
    /// byte, so nothing can log in on it.
    #[tokio::test]
    async fn the_attempt_not_used_is_closed_before_anything_is_sent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let started = Cell::new(0);
        let mut used = first_to_connect(|| {
            started.set(started.get() + 1);
            let first = started.get() == 1;
            async move {
                let stream = TcpStream::connect(address).await?;
                if first {
                    // Connected, but the answer is still on its way.
                    std::future::pending::<()>().await;
                }
                Ok(stream)
            }
        })
        .await
        .unwrap();
        used.write_all(b"login").await.unwrap();
        let used_from = used.local_addr().unwrap();
        drop(used);

        let mut received = Vec::new();
        for _ in 0..2 {
            let (mut stream, from) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).await.unwrap();
            received.push((from == used_from, bytes));
        }
        received.sort();
        assert_eq!(received, [(false, Vec::new()), (true, b"login".to_vec())]);
    }
}
