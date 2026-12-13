#![doc = include_str!("../README.md")]
#![cfg(windows)]

use std::io;
use std::net::TcpStream;
use std::os::windows::io::{AsRawSocket, AsSocket};
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, HANDLE};
use windows_sys::Win32::System::IO::CancelIoEx;

/// Ask Windows to cancel pending I/O on this handle, including writes and
/// operations issued by other threads in this process.
///
/// This function leaves the socket open. Calls to [`TcpStream::shutdown`]
/// are separate operations.
///
/// Returns `Ok(())` if Windows accepted the request or found no matching I/O.
/// Operations can complete normally, be canceled or fail for another reason.
/// Observe each operation's result. The request neither waits for completion
/// nor protects against new I/O racing it.
///
/// # What is Overlapped IO
///
/// An ordinary [`TcpStream`] read is finished when `read()` returns. If a
/// nonblocking read returns [`WouldBlock`](io::ErrorKind::WouldBlock), you
/// have to try again. Reading on one thread while another writes to the
/// same socket is still ordinary socket I/O.
///
/// Windows **overlapped I/O** lets a call return while the read is still
/// pending. Windows can fill the buffer and report completion later.
/// A library can request this by passing a `WSAOVERLAPPED` structure to
/// [`WSARecv`]. Ordinary `TcpStream` reads and writes do not do this.
///
/// The promise in the name refers to these pending Windows requests on
/// the same socket handle. This function can cancel them too. If Windows
/// cancels an overlapped request, [Winsock] recommends closing the socket
/// and describes further use as undefined.
///
/// # Errors
///
/// Returns the OS error if [CancelIoEx] fails for any other reason.
///
/// [CancelIoEx]: https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelioex
/// [`WSARecv`]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsarecv
/// [Winsock]: https://learn.microsoft.com/en-us/windows/win32/winsock/overlapped-i-o-and-event-objects-2
pub fn cancel_io_ex_i_promise_no_overlapped_io(s: &TcpStream) -> io::Result<()> {
    let socket = s.as_socket();
    let handle: HANDLE = ptr::without_provenance_mut(socket.as_raw_socket() as usize);

    // UNSAFE: We pass a live socket handle and a null operation selector.
    // SAFETY.md documents the contracts and sources for each step.
    //
    // 1. Lifetime. TcpStream's AsSocket gives us a live, borrowed SOCKET
    //    [1]. The input borrow keeps the stream live through the call.
    //    We neither cache nor close the handle.
    //    This lifetime comes from the borrow, regardless of shutdown state [1, 2].
    //
    // 2. Representation. RawSocket and UINT_PTR have pointer width on
    //    Windows. The system ABI takes a HANDLE [3], an opaque identifier
    //    here [4]. The conversion preserves its bits without granting any
    //    access to Rust memory. Neither side dereferences it as an address.
    //    This relies on a conforming OS and Winsock provider.
    //
    // 3. Selection. NULL is explicitly allowed [5]. We pass no buffer,
    //    callback, or OVERLAPPED storage. Cancellation can affect any
    //    outstanding operation on this handle in the process. It leaves
    //    ownership intact and does not synchronize with completion [5].
    //
    // 4. Storage. This wrapper passes no operation buffers. For synchronous
    //    recv, the buffer remains borrowed until the call returns [6].
    //    Issuers of overlapped I/O must likewise keep their storage alive
    //    until actual completion, even if cancellation succeeds [5, 7].
    //
    // 5. Socket reuse. Concurrent std reads remain synchronous [6].
    //    WSA_FLAG_OVERLAPPED enables overlapped I/O without issuing it [7].
    //    Another library can submit an overlapped request on the same
    //    borrowed handle [8]. NULL can select that request too [5].
    //    If Windows cancels it, Winsock recommends closing the socket and
    //    leaves further use undefined [7]. The borrow still permits reuse.
    //    SAFETY.md covers this case separately from buffer lifetime.
    //
    // [1] https://doc.rust-lang.org/std/os/windows/io/struct.BorrowedSocket.html
    // [2] https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-shutdown
    // [3] https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/System/IO/fn.CancelIoEx.html
    // [4] https://learn.microsoft.com/en-us/windows/win32/winsock/descriptor-allocation-2
    // [5] https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelioex
    // [6] SAFETY.md links to Rust 1.100.0's recv_with_flags and Winsock's recv contract.
    // [7] https://learn.microsoft.com/en-us/windows/win32/winsock/overlapped-i-o-and-event-objects-2
    // [8] https://doc.rust-lang.org/std/os/windows/io/index.html
    let requested = unsafe { CancelIoEx(handle, ptr::null()) };
    if requested != 0 {
        return Ok(());
    }

    // Capture GetLastError before another OS call can overwrite it. An empty
    // set of pending operations is an expected race with normal completion.
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
        return Ok(());
    }
    Err(error)
}
