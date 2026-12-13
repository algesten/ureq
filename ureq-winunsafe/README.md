# ureq-winunsafe

This crate isolates Windows-specific `unsafe` code for [ureq]. Safe Rust
wrappers for Windows calls and their safety documentation live here so
the main ureq crate can keep `#![forbid(unsafe_code)]`.

For example, a caller shutting down a TCP connection can ask Windows to
cancel pending I/O to wake a blocked reader. The request also covers
writes and operations issued by other threads in the same process.

```no_run
use std::io;
use std::net::{Shutdown, TcpStream};

fn stop_connection(socket: &TcpStream) -> io::Result<()> {
    socket.shutdown(Shutdown::Both)?;
    ureq_winunsafe::cancel_io_ex_i_promise_no_overlapped_io(socket)
}
```

The wrapper borrows the socket and leaves it open. Success means Windows
accepted the request or found no pending I/O. Each operation reports its
own completion.

The [audited `TcpStream` reads and writes](SAFETY.md) are synchronous
even across threads. If another library submits a Windows overlapped
request on the same handle, the wrapper can cancel it too. After
Windows cancels such a request, [Winsock] recommends closing the socket
and describes further use as undefined.

[ureq]: https://github.com/algesten/ureq
[Winsock]: https://learn.microsoft.com/en-us/windows/win32/winsock/overlapped-i-o-and-event-objects-2
