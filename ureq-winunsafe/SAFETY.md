# Safety audit of `cancel_io_ex_i_promise_no_overlapped_io(&TcpStream)`

The [safe signature][wrapper] accepts any live `&TcpStream`. The promise
in the name is a reminder about Windows overlapped I/O. It adds no safety
precondition for callers. The wrapper must remain [sound][sound] with
concurrent and future I/O, with or without prior shutdown. The borrow
keeps the handle alive during the call. It gives the wrapper no exclusive
control over which operations are issued.

## Concurrent calls and Windows overlapped I/O

Two threads can each read into a separate buffer through the same
[`TcpStream`][stream]. The stream is `Sync`, and Rust implements
[`Read` and `Write` for `&TcpStream`][read]. Both calls can be in progress
at once. Each still uses the same synchronous Winsock interface it would
use on a single thread.

Windows [overlapped I/O][overlapped] is a way to submit an individual
operation. For example, a single thread can pass a `WSAOVERLAPPED` structure
to [`WSARecv`][wsarecv] and receive notification of completion later.
The [standard library calls examined below](#standard-library-socket-operations)
never submit such a request, even when they run concurrently.

Rust [creates sockets][create] with `WSA_FLAG_OVERLAPPED`. This enables
overlapped I/O without submitting any. [`set_nonblocking`][nonblocking]
changes the blocking mode [independently][overlapped]. [`SO_OPENTYPE`][options]
affects subsequent sockets only. Neither clears the flag on an existing
socket. Omitting it when calling [`WSASocketW`][wsasocket] would also
disable receive and send [timeouts][options].

### Can the wrapper detect another library's overlapped I/O?

Another library can [borrow the same socket][as] and wrap an overlapped
Winsock call in a safe API. Rust's [I/O safety rules][io] permit borrowed
access that preserves the socket's lifetime. The caller can still use the
original stream. No socket duplication or violation of Rust's borrowing
rules is needed.

* [`WSAGetOverlappedResult`][result] requires the original operation's
  `WSAOVERLAPPED` pointer. The wrapper receives only a stream.
* [`GetThreadIOPendingFlag`][thread-io] reports whether a particular thread
  has pending I/O of any kind. It cannot identify overlapped requests on
  this socket across all threads.
* Even an accurate snapshot would go stale if another thread submitted a
  request after the check. [`CancelIoEx(handle, NULL)`][cancel] can select
  that request too. It has no filter for synchronous operations.

### Socket reuse after cancellation of overlapped I/O

With only the [audited `TcpStream` methods](#standard-library-socket-operations),
there is no overlapped request for `CancelIoEx` to cancel. Each synchronous
call keeps its buffer borrowed until it returns, even on error. The
[loopback tests](#windows-loopback) exercise this path.

The [Winsock guidance on socket reuse][overlapped] concerns a specific
sequence. For example, another library calls [`WSARecv`][wsarecv] with a
`WSAOVERLAPPED` structure on the same handle. Windows cancels that request
in response to [`CancelIoEx`][cancel]. A caller then reads from the socket
again. Winsock describes that subsequent use as undefined and recommends
closing the socket after canceling the overlapped request.

The [safe signature][wrapper] permits that later read. The audit identified
no [Rust memory-safety violation][sound]. The buffer lifetime argument
covers the canceled operation, while Winsock gives no safety guarantee for
the subsequent read. Concurrent `TcpStream` calls alone cannot produce this
sequence. The [appendix](#appendix-on-winsock-cancellation-in-practice)
compares reports of socket reuse, lost data and premature storage release.

## Handle identity and lifetime

* **Borrow.** The concrete [`TcpStream::as_socket` implementation][as]
  yields a [`BorrowedSocket`][borrowed]. It refers to an open socket and
  excludes `INVALID_SOCKET`. Its [raw value][raw] conveys no ownership.
  The wrapper obtains it afresh, uses it only during the call, and neither
  stores nor closes it. [Rust's I/O safety rules][io] allow borrowing for
  calls that preserve the resource lifetime. [`CancelIoEx`][cancel] leaves
  the handle open. The raw integer alone would give no such lifetime proof.
* **Concurrent use.** The shared borrow keeps the stream live for the call,
  so safe Rust cannot run its [socket destructor][drop] during that borrow.
  Other references can still issue I/O on the same socket.
  [`closesocket`][close] forbids racing a Winsock
  call on that descriptor and allows immediate descriptor reuse. Force-closing
  the borrowed socket during `recv` would violate both contracts.
* **Aliases.** [`try_clone`][clone] creates another owner via
  [`WSADuplicateSocketW` and `WSASocketW`][dup]. [Shared descriptors][shared]
  share socket state, while closing one releases only that descriptor. The
  wrapper passes exactly one handle. [`CancelIoEx`][cancel] provides no
  basis here for promising either coverage of or isolation from I/O on
  duplicates. Safe [conversion from `OwnedSocket`][from] also means the
  argument type alone proves no particular protocol, provider, connection
  state, creation flags, shutdown history or blocking mode.
* **Foreign code.** This relies on other code respecting those ownership
  rules. Examples outside that contract include closing a borrowed raw
  socket or prematurely performing the final [`WSACleanup`][cleanup], which
  can deallocate sockets process-wide. The wrapper does neither.

## ABI and provider assumptions

[Cargo.lock][lock] resolves `windows-sys` 0.61.2 and `windows-link` 0.2.1.
The linked binding sources matched the installed registry files byte for
byte. The crate's [version requirement][manifest] permits other 0.61 releases,
so recheck the declarations when changing versions.

* **Calling convention.** The [SDK declaration][sdk] (`ioapiset.h`, lines
  114–120) uses `BOOL WINAPI`. The [binding][binding] imports `kernel32.dll`
  via [`windows-link`][link] with the target's [`system` ABI][abi]. We rely
  on Windows honoring this non-unwinding ABI. We supply no callback across it.
* **Handle bits.** [Winsock `SOCKET`][sdk-socket] (`WinSock2.h`, line 122)
  is [`UINT_PTR`][types]. The [binding][socket] uses `usize`. Rust
  [`RawSocket`][raw-type] is [`u32` or `u64` by pointer width][width].
  Conversion to `usize` preserves every bit, even for
  [large values or zero][values].
* **Opaque token.** [`HANDLE`][handle] corresponds to [`PVOID`][types].
  [`without_provenance_mut`][ptr] encodes an address without permission to
  access memory. No Rust allocation backs this argument. Neither Rust nor
  a conforming handle consumer uses it as a user-space memory address.
* **Operation selector.** The SDK's optional input pointer and the binding's
  `*const OVERLAPPED` both accept [null][cancel]. There is no pointee,
  alignment, initialization, aliasing or pinning obligation for that argument.
* **Result.** The [binding's `BOOL`][bool] is a signed 32-bit integer,
  matching [Win32 `int`][types]. Every bit pattern is valid.
  [Nonzero means success][cancel], including values other than 1.

Width alone cannot establish handle identity. [Winsock descriptor allocation][allocation]
requires an IFS provider to register its file-system handle and a non-IFS
provider to obtain a handle from Winsock. [`WPUCreateSocketHandle`][wpu]
describes the latter as indistinguishable from file-system handles. This
supports passing a live identifier to a [file-handle API][fileio]. It does
not guarantee cancellation support. [Socket Handles][handles] recommends
Winsock APIs and warns that provider behavior and error mapping vary for
other calls. We depend on a conforming OS, bindings, drivers and providers
to respect handle identity and buffer lifetimes even when they reject or
cannot cancel an operation. [Microsoft gives no general driver guarantee][pending].

## What happens to outstanding I/O

1. **Request cancellation.** [`CancelIoEx(handle, NULL)`][cancel] can affect
   all outstanding requests on the handle from any thread in this process,
   including writes. It cannot single out a reader. [Driver support, request
   state and per-thread processing][pending] matter. A request may finish
   before cancellation, new work may escape it, and repeated or concurrent
   attempts may find nothing. The function provides no barrier against
   further I/O, deadline, or guarantee that a blocked thread wakes.
2. **Observe completion.** [The operation][cancel] can finish normally, be
   aborted, or fail otherwise. Neither a successful request nor an empty
   search permits storage reuse. The wrapper passes no pointer to Rust data,
   creates no operation, and frees no operation storage. The [test][test]
   waits for the reader's own result and joins it. Its timeout limits the
   observation. The syscall and subsequent cleanup can take longer.
3. **Preserve outstanding storage.** An independent issuer of overlapped I/O
   must retain each buffer, `OVERLAPPED` and notification state through
   [actual completion][fileio], including after [close][close]. Use the
   operation's chosen notification mechanism. [`WSAGetOverlappedResult`][result]
   distinguishes incomplete from completed work for event-based I/O.
   [`CancelIoEx`][cancel] distinguishes queued completion packets for
   pending asynchronous I/O from successfully canceled synchronous I/O.
   This wrapper consumes no notification and cannot discharge the issuer's
   obligations. [Socket reuse](#socket-reuse-after-cancellation-of-overlapped-io)
   is a separate issue.

### Standard library socket operations

These are implementation observations for Rust 1.100.0. The [Windows socket
source for the CI compiler][ci-std] matched the [local compiler's source][std]
byte for byte.

* [`Read` and `Write` on `&TcpStream`][read] delegate to the
  [socket implementation][delegate]. Ordinary reads call [`recv`][std]
  and ordinary writes call [`send`][send]. The caller retains its slice
  until the call returns. This trusts [`recv`][recv] to respect its length,
  return the actual byte count on success and cease using the buffer upon
  return. Rust [advances the buffer][std] only on success and treats
  `WSAESHUTDOWN` as EOF. The [older 1.89.0 implementation][old-std] also
  uses `recv`. This describes the public call boundary. The provider may
  implement a blocking call using asynchronous work internally.
* [Vectored reads][vec-read] and [vectored writes][vec-write] supply null
  overlapped and completion routine arguments. [`WSARecv`][wsarecv] and
  [`WSASend`][wsasend] document non-overlapped semantics for that pair.
  [`recv`][recv] also prohibits a nested blocking Winsock call from an APC
  interrupting a blocking call. The wrapper schedules no APC. The loopback
  tests request cancellation from a different thread.

[`CancelIo`][cancel-io] is limited to the issuing thread's overlapped work.
Microsoft [directs synchronous cancellation][fileio] to
[`CancelSynchronousIo`][sync], which requires a thread handle with
`THREAD_TERMINATE` and can [race into another call][pending] on that thread.
The [`CancelIoEx` reference][cancel] discusses synchronous cancellation too,
but gives no specific guarantee for Winsock `recv`. Success here is empirical.

## Last error

The [wrapper][wrapper] skips last-error inspection on success. On zero,
[`io::Error::last_os_error`][last] immediately reads the calling thread's
[`GetLastError`][get], as [`CancelIoEx`][cancel] requires. No logging,
allocation, formatting or destructor intervenes in the source. The Rust
[constructor][ctor] calls [`errno`][errno], which reads [`GetLastError`][api].
The reader observes its own [Winsock error][recv].

Only [`ERROR_NOT_FOUND`][code] ([1168][codes], exactly representable in
`i32`) joins the success path. It means Windows found no matching request
at that point. All other failures preserve their raw codes. The [idle test][idle]
checks that an idle connection stays usable. It cannot identify which
success path ran or establish that a socket remains usable after cancellation
of overlapped work.

## Verification

Run the following from `ureq-winunsafe/`. Native Windows behavior, generated
code and interpreted Rust answer different questions.

### Windows loopback

The [test harness][test] exercises one shutdown sequence. The reader holds
an [`Arc<TcpStream>`][arc], and the shutdown thread [upgrades a weak
reference][weak] before passing `&TcpStream` to the wrapper.

In these tests the [shutdown thread][interrupt] calls `shutdown(Both)` before
requesting cancellation. Rust [maps it to SD_BOTH][sd]. [Win32 shutdown][shutdown]
disables subsequent sends and receives and leaves the handle open. The
[Rust documentation][rust-shutdown] also describes immediate return of pending
I/O. The plain-shutdown control measures what happens to an already blocked
[`recv`][recv]. This ordering is a property of the test.

The [Windows workflow][workflow] runs six fixed tests and 2,048 randomized
cases on each of `windows-2022` and `windows-2025`. See the [CI logs][runs]
for individual runs. To reproduce the checks in PowerShell, run these
commands from the crate directory.

```powershell
cargo test --locked --test interruption -- --nocapture --skip fuzz_read_shutdown_race
$env:PROPTEST_CASES = '2048'
cargo test --locked --test interruption fuzz_read_shutdown_race -- --exact --nocapture
```

With rustc 1.100.1 (`20ddd0171`, x86_64-pc-windows-msvc), both systems
passed the fixed tests and the randomized cases. These are observations
across runs, including two possible outcomes of the race between data arrival and shutdown.

| [Test][test] | Observed on both systems |
| --- | --- |
| Silent peer with no deadline or 15 s deadline | [WSAEINTR (10004)][wsaeintr] within 2 s. |
| Shutdown before read | EOF with either deadline setting. |
| Byte sent just before shutdown | Read one byte or received [10053][wsaeintr] (`ConnectionAborted`). |
| [Plain shutdown control][controls] | The observing thread timed out after 2 s. |

The silent-peer result was `Uncategorized`, bypassing the [retry branch][retry]
for `Interrupted`. The control had no read deadline and recorded the outcome
without asserting a timeout. The reader received one byte with either
deadline setting. In another run without a deadline, [shutdown][shutdown]
raced delivery and the read returned `ConnectionAborted` on both systems.

In the blocked cases, the [reader][test] reported no result during the
150 ms before shutdown. This cannot establish kernel entry or which
request was marked. The race test samples schedules. These results cover
neither every interleaving nor arbitrary providers, writes, duplicated
sockets or independent overlapped operations.

### Compiler output

On aarch64-apple-darwin with rustc 1.100.0 (`0ef1bc386`), checks, Clippy,
rustdoc and release [MIR and LLVM IR emission][compiler] passed for four
targets. Install their standard libraries with `rustup target add`. The GNU
build also needs `x86_64-w64-mingw32-dlltool` on `PATH` (here LLVM's
`llvm-dlltool` under that name).

```sh
cargo fmt --all -- --check
for t in i686-pc-windows-msvc x86_64-pc-windows-msvc \
         aarch64-pc-windows-msvc x86_64-pc-windows-gnu
do
  cargo check --locked --all-targets --target "$t"
  cargo clippy --locked --all-targets --target "$t" -- -D warnings
  RUSTDOCFLAGS=-Dwarnings cargo doc --locked --no-deps --target "$t"
  cargo rustc --locked --lib --target "$t" --release -- --emit=mir,llvm-ir
  find "target/$t/release" -name 'ureq_winunsafe*.mir' -o -name 'ureq_winunsafe*.ll'
done
```

Inspect `cancel_io_ex_i_promise_no_overlapped_io` in each file. MIR shows
a borrowed socket, one `CancelIoEx` with a null `OVERLAPPED`, and a branch
on zero leading to last-error retrieval. IR shows a 32-bit handle on i686
(x86 stdcall, `_CancelIoEx@8`) and 64 bits elsewhere. The result is an
`i32`. The failure path calls Windows `errno` first and compares the
error code with 1168. These checks do not execute Win32 or prove its behavior.

### Miri

With nightly-2026-12-12 (`cb1dc3302`, Miri 0.1.0), both Windows targets
below stopped at unsupported `WSAStartup` in `TcpListener::bind`, before
the wrapper. [Miri][miri] cannot verify real Winsock I/O here. Running on
the macOS host alone would exclude the crate via `cfg(windows)`.

```sh
for t in i686-pc-windows-msvc x86_64-pc-windows-msvc
do
  cargo +nightly miri test --locked --target "$t" --test interruption -- \
    cancel_without_pending_io_leaves_idle_connection_open --exact
done
```

To exercise the Rust-only parts separately, use the same toolchain with
the `miri` and `rust-src` components. This temporary harness tests address
bits without fabricating a socket, then runs the actual return branches
with simulated results and [`SetLastError`][set]. Neither test calls
`CancelIoEx`. Both tests passed on both targets with strict provenance.
The original [integer-to-pointer cast][exposed] warned under default Miri
and was unsupported under strict provenance. Neither diagnostic establishes
undefined behavior. [`without_provenance_mut`][ptr]
expresses the intended use and predates [edition 2024][edition].

```sh
d=$(mktemp -d)
mkdir "$d/src"
cp Cargo.toml Cargo.lock "$d/"
cat > "$d/src/lib.rs" <<'RS'
#![cfg(windows)]
use std::io;
use std::os::windows::io::RawSocket;
use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, HANDLE};

#[test]
fn values() {
    assert_eq!(size_of::<RawSocket>(), size_of::<HANDLE>());
    for raw in [0, 1, 1 << (RawSocket::BITS - 1), RawSocket::MAX - 1] {
        let handle: HANDLE = std::ptr::without_provenance_mut(raw as usize);
        assert_eq!(handle.addr(), raw as usize);
    }
}

#[test]
fn results() {
    for (requested, code, error) in [
        (1, 5, None), (-1, 5, None), (0, 1168, None),
        (0, 5, Some(5)), (0, 995, Some(995)), (0, u32::MAX, Some(-1)),
    ] {
        // UNSAFE: SetLastError takes a DWORD and sets this thread's error.
        unsafe { windows_sys::Win32::Foundation::SetLastError(code) };
        assert_eq!(result(requested).err().and_then(|e| e.raw_os_error()), error);
    }
}

fn result(requested: i32) -> io::Result<()> {
RS
sed -n '/^    if requested != 0/,$p' src/lib.rs >> "$d/src/lib.rs"
for t in i686-pc-windows-msvc x86_64-pc-windows-msvc
do
  MIRIFLAGS=-Zmiri-strict-provenance cargo +nightly miri test \
    --manifest-path "$d/Cargo.toml" --locked --lib --target "$t"
done
```

## Appendix on Winsock cancellation in practice

The [loopback tests](#windows-loopback) interrupt synchronous reads. The
reports below also cover explicit Windows overlapped requests. They help
explain why the result of a cancellation request, completion of the
original operation and later use of the socket are separate questions.

### Canceling a send sometimes broke the connection

In [2012 experiments on the Python development list][python-dev],
Richard Oudkerk tried both `CancelIo` and `CancelIoEx`. After requesting
cancellation of an overlapped `WSARecv`, he checked the operation's result
to see whether it had already completed. He reported no trouble with
receives. After canceling a `WSASend`, later reads or writes sometimes
failed with `WSAECONNABORTED` or `WSAECONNRESET`.

This distinction matters here because [`CancelIoEx(handle, NULL)`][cancel]
can also affect pending writes, even when the caller wants to wake a reader.

### CPython lost data when a receive finished first

In [a 2019 account of an asyncio race][asyncio-race], Victor Stinner
traced 176 missing bytes to a receive that had already succeeded.
`CancelIoEx` returned `ERROR_NOT_FOUND`. The event loop later received
the completion but ignored it because the Python future was canceled.
The [CPython fix][asyncio-fix] let the pending receive finish and saved
its data until reading resumed.

Our [wrapper][wrapper] returns `Ok(())` when Windows finds nothing to
cancel. The reader can still have bytes to process.

### .NET uses a null selector during socket close

In [.NET runtime issue 16236][dotnet-discussion], a contributor cited
the [Winsock warning][overlapped] and proposed ending the connection on
cancellation. [Stephen Toub's follow-up][dotnet-triage] distinguished
interrupting calls during disposal from canceling individual asynchronous
operations. During [socket close][dotnet-close], .NET 10 calls
[`CancelIoEx(handle, null)`][dotnet-unblock] to unblock outstanding calls.
Our wrapper uses the same selector and leaves the socket open.

### .NET tests a send after canceling receives

The [.NET 10 regression test][dotnet-receive-test] starts a receive on the
server, cancels it and waits for the cancellation exception. It does this
twice, first with a zero-length buffer and then with a one-byte buffer.
It then sends one byte from the same server socket and checks that the
client receives it.

The [Windows cancellation callback][dotnet-targeted] passes the pending
operation's `OVERLAPPED` pointer. Even with this selector, [the .NET team
reported][dotnet-scope] that canceling one TCP receive on Windows could
cancel all pending receives on that socket. The test checks a later send
after targeted cancellation. It gives no general guarantee about socket
reuse after `CancelIoEx(handle, NULL)`.

### PJSIP kept operation storage alive through completion

[PJSIP issue 985][pjsip-issue] describes a crash when the application
freed memory containing a `WSAOVERLAPPED` while Windows could still write
to it. The [reproducer][pjsip-test] used UDP sockets with a separate
memory pool for each receiving socket. The [2025 fix][pjsip-fix] moved
pending operation storage into the I/O queue and [kept the registration
key alive until cancellation completed][pjsip-release].

The failure involved freeing operation storage too early. Our wrapper
neither supplies nor frees that storage. The [issuer's responsibility
to retain it](#what-happens-to-outstanding-io) continues after
`CancelIoEx` returns.

[wrapper]: src/lib.rs#L47-L103
[test]: tests/interruption.rs#L30-L105
[overlapped]: https://learn.microsoft.com/en-us/windows/win32/winsock/overlapped-i-o-and-event-objects-2
[sound]: https://doc.rust-lang.org/reference/behavior-considered-undefined.html
[stream]: https://doc.rust-lang.org/std/net/struct.TcpStream.html
[nonblocking]: https://doc.rust-lang.org/std/net/struct.TcpStream.html#method.set_nonblocking
[wsasocket]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsasocketw
[options]: https://learn.microsoft.com/en-us/windows/win32/winsock/sol-socket-socket-options
[thread-io]: https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getthreadiopendingflag
[as]: https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/os/windows/io/socket.rs#L305-L311
[io]: https://doc.rust-lang.org/std/os/windows/io/index.html
[shared]: https://learn.microsoft.com/en-us/windows/win32/winsock/shared-sockets-2
[borrowed]: https://doc.rust-lang.org/std/os/windows/io/struct.BorrowedSocket.html
[raw]: https://doc.rust-lang.org/std/os/windows/io/trait.AsRawSocket.html
[cancel]: https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelioex
[weak]: https://doc.rust-lang.org/std/sync/struct.Weak.html#method.upgrade
[arc]: https://doc.rust-lang.org/std/sync/struct.Arc.html
[drop]: https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/os/windows/io/socket.rs#L194-L202
[close]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-closesocket
[clone]: https://doc.rust-lang.org/std/net/struct.TcpStream.html#method.try_clone
[dup]: https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/os/windows/io/socket.rs#L98-L154
[from]: https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/os/windows/io/socket.rs#L322-L328
[cleanup]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsacleanup
[lock]: Cargo.lock#L421-L434
[manifest]: Cargo.toml
[sdk]:
https://github.com/microsoft/win32metadata/blob/d31cac66/generation/WinSDK/RecompiledIdlHeaders/um/ioapiset.h
[binding]:
https://github.com/microsoft/windows-rs/blob/32c3144490/crates/libs/sys/src/Windows/Win32/System/IO/mod.rs#L3
[link]: https://github.com/microsoft/windows-rs/blob/d468916ac2/crates/libs/link/src/lib.rs#L4-L27
[abi]: https://doc.rust-lang.org/reference/items/external-blocks.html
[sdk-socket]:
https://github.com/microsoft/win32metadata/blob/d31cac66/generation/WinSDK/RecompiledIdlHeaders/um/WinSock2.h
[types]: https://learn.microsoft.com/en-us/windows/win32/winprog/windows-data-types
[socket]: https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/Networking/WinSock/type.SOCKET.html
[raw-type]: https://doc.rust-lang.org/std/os/windows/io/type.RawSocket.html
[width]: https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/os/windows/raw.rs#L9-L16
[values]: https://learn.microsoft.com/en-us/windows/win32/winsock/socket-data-type-2
[handle]: https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/Foundation/type.HANDLE.html
[ptr]: https://doc.rust-lang.org/std/ptr/fn.without_provenance_mut.html
[bool]: https://github.com/microsoft/windows-rs/blob/32c3144490/crates/libs/sys/src/core/mod.rs#L6
[allocation]: https://learn.microsoft.com/en-us/windows/win32/winsock/descriptor-allocation-2
[wpu]: https://learn.microsoft.com/en-us/windows/win32/api/ws2spi/nf-ws2spi-wpucreatesockethandle
[fileio]: https://learn.microsoft.com/en-us/windows/win32/fileio/synchronous-and-asynchronous-i-o
[handles]: https://learn.microsoft.com/en-us/windows/win32/winsock/socket-handles-2
[pending]: https://learn.microsoft.com/en-us/windows/win32/fileio/canceling-pending-i-o-operations
[interrupt]: tests/interruption.rs#L117-L122
[sd]:
https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/sys/net/connection/socket/windows.rs#L396-L404
[shutdown]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-shutdown
[rust-shutdown]: https://doc.rust-lang.org/std/net/struct.TcpStream.html#method.shutdown
[recv]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-recv
[result]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsagetoverlappedresult
[ci-std]:
https://github.com/rust-lang/rust/blob/1.100.1/library/std/src/sys/net/connection/socket/windows.rs#L228-L256
[std]:
https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/sys/net/connection/socket/windows.rs#L228-L256
[create]:
https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/sys/net/connection/socket/windows.rs#L118-L144
[read]: https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/net/tcp.rs#L720-L751
[delegate]:
https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/sys/net/connection/socket/mod.rs#L426-L453
[send]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-send
[old-std]:
https://github.com/rust-lang/rust/blob/1.89.0/library/std/src/sys/net/connection/socket/windows.rs#L301-L329
[vec-read]:
https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/sys/net/connection/socket/windows.rs#L262-L278
[vec-write]:
https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/sys/net/connection/socket/windows.rs#L349-L364
[wsarecv]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsarecv
[wsasend]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsasend
[cancel-io]: https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelio
[sync]: https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelsynchronousio
[last]: https://doc.rust-lang.org/std/io/struct.Error.html#method.last_os_error
[get]: https://learn.microsoft.com/en-us/windows/win32/api/errhandlingapi/nf-errhandlingapi-getlasterror
[ctor]: https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/io/error.rs#L40-L45
[errno]: https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/sys/io/error/windows.rs#L7-L9
[api]: https://github.com/rust-lang/rust/blob/1.100.0/library/std/src/sys/pal/windows/api.rs#L242-L245
[code]: https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/Foundation/constant.ERROR_NOT_FOUND.html
[codes]: https://learn.microsoft.com/en-us/windows/win32/debug/system-error-codes--1000-1299-
[idle]: tests/interruption.rs#L160-L169
[runs]: https://github.com/algesten/ureq/actions?query=workflow%3Aureq-winunsafe
[workflow]: ../.github/workflows/ureq-winunsafe.yml
[wsaeintr]: https://learn.microsoft.com/en-us/windows/win32/winsock/windows-sockets-error-codes-2
[controls]: tests/interruption.rs#L171-L204
[retry]: tests/interruption.rs#L124-L141
[compiler]: https://doc.rust-lang.org/rustc/command-line-arguments.html
[miri]: https://github.com/rust-lang/miri
[set]: https://learn.microsoft.com/en-us/windows/win32/api/errhandlingapi/nf-errhandlingapi-setlasterror
[exposed]: https://doc.rust-lang.org/std/ptr/fn.with_exposed_provenance_mut.html
[edition]: https://doc.rust-lang.org/edition-guide/rust-2024/index.html
[python-dev]: https://mail.python.org/pipermail/python-dev/2012-November/122884.html
[asyncio-race]: https://vstinner.github.io/asyncio-proactor-wsarecv-cancellation-data-loss.html
[asyncio-fix]: https://github.com/python/cpython/commit/79790bc35fe722a49977b52647f9b5fe1deda2b7
[dotnet-discussion]: https://github.com/dotnet/runtime/issues/16236#issuecomment-412328815
[dotnet-triage]: https://github.com/dotnet/runtime/issues/16236#issuecomment-537657679
[dotnet-close]:
https://github.com/dotnet/runtime/blob/v10.0.0/src/libraries/System.Net.Sockets/src/System/Net/Sockets/SafeSocketHandle.cs#L92-L122
[dotnet-unblock]:
https://github.com/dotnet/runtime/blob/v10.0.0/src/libraries/System.Net.Sockets/src/System/Net/Sockets/SafeSocketHandle.Windows.cs#L128-L133
[dotnet-receive-test]:
https://github.com/dotnet/runtime/blob/v10.0.0/src/libraries/System.Net.Sockets/tests/FunctionalTests/SendReceive/SendReceive.cs#L1481-L1504
[dotnet-targeted]:
https://github.com/dotnet/runtime/blob/v10.0.0/src/libraries/System.Net.Sockets/src/System/Net/Sockets/SocketAsyncEventArgs.Windows.cs#L190-L218
[dotnet-scope]: https://github.com/dotnet/corefx/pull/36516
[pjsip-issue]: https://github.com/pjsip/pjproject/issues/985
[pjsip-test]:
https://github.com/pjsip/pjproject/blob/cbfbbc47b663c6bf38c0625f4b1189557895ae8d/pjlib/src/pjlib-test/ioq_iocp_unreg_test.c#L127-L151
[pjsip-fix]: https://github.com/pjsip/pjproject/pull/4136
[pjsip-release]:
https://github.com/pjsip/pjproject/blob/cbfbbc47b663c6bf38c0625f4b1189557895ae8d/pjlib/src/pj/ioqueue_winnt.c#L1084-L1108
