#![cfg(windows)]

use proptest::prelude::*;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_secs(15);

#[test]
fn blocked_read_with_deadline() {
    check_shutdown(Some(READ_TIMEOUT), Timing::Blocked);
}

#[derive(Clone, Copy, Debug)]
enum Timing {
    BeforeRead,
    DataArrives,
    Blocked,
    Race {
        reader_yields: u8,
        closer_yields: u8,
        delay_us: u64,
    },
}

fn check_shutdown(timeout: Option<Duration>, timing: Timing) {
    let (reader, mut peer) = connection();
    reader.set_read_timeout(timeout).unwrap();
    // ureq's transport owns the Arc; the pool keeps a Weak shutdown handle.
    // Both threads operate on the exact same socket, without try_clone().
    let handle: Weak<dyn ShutdownHandle> = Arc::downgrade(&reader) as _;
    let (ready, entered) = mpsc::sync_channel(0);
    let (release, gate) = mpsc::sync_channel(0);
    let (done, completion) = mpsc::channel();
    let worker = thread::spawn(move || {
        ready.send(()).unwrap();
        gate.recv().unwrap();
        if let Timing::Race { reader_yields, .. } = timing {
            for _ in 0..reader_yields {
                thread::yield_now();
            }
        }
        let result = read_like_ureq(&reader, timeout);
        done.send(result).unwrap();
    });
    entered.recv_timeout(BOUND).unwrap();
    let socket = handle.upgrade().unwrap();
    if !matches!(timing, Timing::BeforeRead) {
        release.send(()).unwrap();
    }
    match timing {
        Timing::Blocked => {
            // The peer is silent. Verify the read has not returned before shutdown.
            assert!(matches!(
                completion.recv_timeout(Duration::from_millis(150)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
        }
        Timing::Race {
            closer_yields,
            delay_us,
            ..
        } => {
            for _ in 0..closer_yields {
                thread::yield_now();
            }
            if delay_us != 0 {
                thread::sleep(Duration::from_micros(delay_us));
            }
        }
        Timing::BeforeRead | Timing::DataArrives => {}
    }
    if matches!(timing, Timing::DataArrives) {
        peer.write_all(&[1]).unwrap();
    }
    let started = Instant::now();
    socket.interrupt().unwrap();
    if matches!(timing, Timing::BeforeRead) {
        release.send(()).unwrap();
    }
    let result = completion.recv_timeout(BOUND);
    let elapsed = started.elapsed();
    // Only close the peer after recording the outcome, even on a missed wake.
    drop(peer);
    worker.join().unwrap();
    let result = result.unwrap_or_else(|e| panic!("{timing:?}, deadline {timeout:?}: {e}"));
    assert!(elapsed < BOUND, "{timing:?}: {elapsed:?}");
    if !matches!(timing, Timing::Race { .. }) {
        eprintln!("{timing:?}, deadline {timeout:?}: {result:?} after {elapsed:?}");
    }
    match result {
        Ok(1) if matches!(timing, Timing::DataArrives) => {}
        Ok(0) => {}
        Err(e)
            if !matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) => {}
        other => panic!("unexpected read result: {other:?}"),
    }
}

fn connection() -> (Arc<TcpStream>, TcpStream) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    (Arc::new(client), listener.accept().unwrap().0)
}

trait ShutdownHandle: Send + Sync {
    fn interrupt(&self) -> io::Result<()>;
}

impl ShutdownHandle for TcpStream {
    fn interrupt(&self) -> io::Result<()> {
        self.shutdown(Shutdown::Both)?;
        ureq_winunsafe::cancel_io_ex_i_promise_no_overlapped_io(self)
    }
}

// Mirrors ureq's read_retrying_interrupts: retry Interrupted only with a
// deadline, and apply the remaining budget before each retry.
fn read_like_ureq(mut socket: &TcpStream, timeout: Option<Duration>) -> io::Result<usize> {
    let started = Instant::now();
    loop {
        match socket.read(&mut [0; 1]) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                let Some(budget) = timeout else { return Err(e) };
                let left = budget.saturating_sub(started.elapsed());
                if left.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                socket.set_read_timeout(Some(left))?;
            }
            result => return result,
        }
    }
}

#[test]
fn blocked_read_without_deadline() {
    check_shutdown(None, Timing::Blocked);
}

#[test]
fn shutdown_before_read() {
    check_shutdown(None, Timing::BeforeRead);
    check_shutdown(Some(READ_TIMEOUT), Timing::BeforeRead);
}

#[test]
fn data_arriving_during_shutdown() {
    check_shutdown(None, Timing::DataArrives);
    check_shutdown(Some(READ_TIMEOUT), Timing::DataArrives);
}

#[test]
fn cancel_without_pending_io_leaves_idle_connection_open() {
    let (reader, mut peer) = connection();
    ureq_winunsafe::cancel_io_ex_i_promise_no_overlapped_io(&reader).unwrap();
    reader.set_read_timeout(Some(BOUND)).unwrap();
    peer.write_all(&[7]).unwrap();
    let mut byte = [0];
    (&*reader).read_exact(&mut byte).unwrap();
    assert_eq!(byte, [7]);
}

#[test]
fn observe_plain_shutdown_control() {
    let (reader, peer) = connection();
    let socket = reader.clone();
    let (ready, entered) = mpsc::sync_channel(0);
    let (done, completion) = mpsc::channel();
    let worker = thread::spawn(move || {
        ready.send(()).unwrap();
        done.send(read_like_ureq(&reader, None)).unwrap();
    });
    entered.recv().unwrap();
    assert!(matches!(
        completion.recv_timeout(Duration::from_millis(150)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    socket.shutdown(Shutdown::Both).unwrap();
    let outcome = completion.recv_timeout(BOUND);
    eprintln!("plain shutdown, silent peer, {BOUND:?} observation: {outcome:?}");
    drop(peer);
    worker.join().unwrap();
}

proptest! {
    #[test]
    fn fuzz_read_shutdown_race(
        deadline in any::<bool>(), reader_yields in 0u8..32, closer_yields in 0u8..32,
        delay_us in prop_oneof![Just(0u64), 1u64..2000],
    ) {
        check_shutdown(
            deadline.then_some(READ_TIMEOUT),
            Timing::Race { reader_yields, closer_yields, delay_us },
        );
    }
}
