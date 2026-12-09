use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time;

/// Retry reads interrupted by a signal (EINTR) when a timeout applies.
///
/// Linux does not restart socket reads with SO_RCVTIMEO, even with SA_RESTART.
/// Retries use the remaining timeout; exhausted budgets return `TimedOut`.
/// Without a timeout, preserve `Interrupted` for intentional signal interruptions.
/// See <https://github.com/algesten/ureq/pull/1205> for the signal details.
///
/// With a `poll_interval`, each read blocks for at most that long and the
/// `shutdown` flag is checked between slices. This is how a blocked read is
/// woken where shutting the socket down does not complete it (Windows). The
/// caller's `timeout` stays authoritative: a slice that expires without the
/// flag set and with budget left simply issues the next read.
pub(super) fn read_retrying_interrupts<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    timeout: Option<time::Duration>,
    shutdown: &AtomicBool,
    poll_interval: Option<time::Duration>,
    mut elapsed: impl FnMut() -> time::Duration,
    mut set_timeout: impl FnMut(&mut R, time::Duration) -> io::Result<()>,
) -> io::Result<usize> {
    loop {
        if shutdown.load(Ordering::SeqCst) {
            // Not `Interrupted`: the retry loop must not swallow it, and it is
            // not the deadline, so upper layers must not report a timeout.
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "shutdown"));
        }

        if let Some(poll) = poll_interval {
            let slice = match timeout {
                Some(timeout) => {
                    let left = timeout.saturating_sub(elapsed());
                    if left.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    left.min(poll)
                }
                // No deadline: a slice is still needed so the flag is observed.
                None => poll,
            };
            // Bound this read so a shutdown is observed within one slice. The
            // cache follows the socket, so the full value is restored later.
            set_timeout(reader, slice)?;
        }

        match reader.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                let Some(timeout) = timeout else {
                    return Err(e);
                };
                let left = timeout.saturating_sub(elapsed());
                if left.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                if poll_interval.is_none() {
                    set_timeout(reader, left)?;
                }
                // With polling, the next iteration sets the slice timeout.
            }
            // A poll slice expired, not the deadline. Recheck the flag and
            // recompute the remaining budget (there may be no deadline).
            Err(e) if e.kind() == io::ErrorKind::TimedOut && poll_interval.is_some() => {}
            result => return result,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn no_shutdown() -> AtomicBool {
        AtomicBool::new(false)
    }

    // Script read outcomes and elapsed times, returning what the caller saw and every
    // timeout it was given.
    fn scripted_read(
        outcomes: Vec<io::Result<usize>>,
        timeout: Option<time::Duration>,
        elapsed: Vec<time::Duration>,
    ) -> (io::Result<usize>, Vec<time::Duration>) {
        struct Script(std::vec::IntoIter<io::Result<usize>>);
        impl Read for Script {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                self.0.next().unwrap()
            }
        }
        let mut elapsed = elapsed.into_iter();
        let mut timeouts = vec![];
        let result = read_retrying_interrupts(
            &mut Script(outcomes.into_iter()),
            &mut [0; 8],
            timeout,
            &no_shutdown(),
            None,
            || elapsed.next().unwrap(),
            |_, left| {
                timeouts.push(left);
                Ok(())
            },
        );
        (result, timeouts)
    }

    fn interrupted() -> io::Result<usize> {
        Err(io::ErrorKind::Interrupted.into())
    }

    fn secs(s: u64) -> time::Duration {
        time::Duration::from_secs(s)
    }

    #[test]
    fn interrupted_read_is_retried_with_remaining_timeout() {
        let (result, timeouts) = scripted_read(
            vec![interrupted(), interrupted(), Ok(3)],
            Some(secs(10)),
            vec![secs(3), secs(7)],
        );
        assert_eq!(result.unwrap(), 3);
        assert_eq!(timeouts, vec![secs(7), secs(3)]);
    }

    #[test]
    fn interrupted_read_past_timeout_times_out() {
        let (result, timeouts) =
            scripted_read(vec![interrupted(), Ok(3)], Some(secs(1)), vec![secs(1)]);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(timeouts.is_empty());
    }

    #[test]
    fn only_interrupted_reads_are_retried() {
        let (result, timeouts) = scripted_read(
            vec![
                interrupted(),
                Err(io::ErrorKind::ConnectionReset.into()),
                Ok(3),
            ],
            Some(secs(10)),
            vec![secs(1)],
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(timeouts, vec![secs(9)]);
    }

    // Without a timeout, only a handler installed without SA_RESTART causes EINTR. It asked
    // for the interruption, so the read must not be retried.
    #[test]
    fn interrupted_read_without_timeout_is_not_retried() {
        let (result, timeouts) = scripted_read(vec![interrupted(), Ok(3)], None, vec![]);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(timeouts.is_empty());
    }

    #[test]
    fn poll_slice_expiry_reads_again_with_the_same_deadline() {
        use std::cell::Cell;

        struct Script(Vec<io::Result<usize>>, usize);
        impl Read for Script {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                self.1 += 1;
                self.0.remove(0)
            }
        }

        let mut reader = Script(
            vec![
                Err(io::ErrorKind::TimedOut.into()),
                Err(io::ErrorKind::TimedOut.into()),
                Ok(2),
            ],
            0,
        );
        let now = Cell::new(secs(0));
        let timeouts = std::cell::RefCell::new(Vec::new());
        let result = read_retrying_interrupts(
            &mut reader,
            &mut [0; 8],
            Some(secs(10)),
            &no_shutdown(),
            Some(secs(1)),
            || now.get(),
            |_, slice| {
                timeouts.borrow_mut().push(slice);
                // Each read consumes its whole slice.
                now.set(now.get().saturating_add(slice));
                Ok(())
            },
        );
        assert_eq!(result.unwrap(), 2);
        assert_eq!(reader.1, 3);
        // Every read is capped at the poll interval.
        assert_eq!(timeouts.into_inner(), vec![secs(1), secs(1), secs(1)]);
    }

    #[test]
    fn poll_slice_expiry_past_the_deadline_times_out() {
        use std::cell::Cell;

        struct Silence;
        impl Read for Silence {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::TimedOut.into())
            }
        }

        let now = Cell::new(secs(0));
        let result = read_retrying_interrupts(
            &mut Silence,
            &mut [0; 8],
            Some(secs(2)),
            &no_shutdown(),
            Some(secs(1)),
            || now.get(),
            |_, slice| {
                now.set(now.get().saturating_add(slice));
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(now.get(), secs(2));
    }

    #[test]
    fn shutdown_flag_is_checked_before_the_read() {
        struct Panics;
        impl Read for Panics {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("must not read after shutdown");
            }
        }
        let shutdown = AtomicBool::new(true);
        let result = read_retrying_interrupts(
            &mut Panics,
            &mut [0; 8],
            Some(secs(10)),
            &shutdown,
            Some(secs(1)),
            || secs(0),
            |_, _| Ok(()),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
    }
}
