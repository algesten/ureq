// Request bodies that end before, or exactly at, the content-length we promised the server.

use std::fs::File;
use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{NextTimeout, TcpConnector};
use ureq::{Agent, AsSendBody, Error, SendBody};

/// The default resolver returns a fake address under the `_test` feature.
#[derive(Debug)]
struct LoopbackResolver;

impl Resolver for LoopbackResolver {
    fn resolve(&self, uri: &Uri, _: &Config, _: NextTimeout) -> Result<ResolvedSocketAddrs, Error> {
        let mut addrs = self.empty();
        addrs.push(SocketAddr::from(([127, 0, 0, 1], uri.port_u16().unwrap())));
        Ok(addrs)
    }
}

fn agent() -> Agent {
    let config = Agent::config_builder()
        .proxy(None)
        // Sending a body that never completes must not hang the test.
        .timeout_send_body(Some(Duration::from_secs(3)))
        .timeout_global(Some(Duration::from_secs(10)))
        .build();
    // Exercise real sockets even when CI enables the _test transport.
    Agent::with_parts(config, TcpConnector::default(), LoopbackResolver)
}

/// Receives `count` requests, over as many connections as the client wants to use. Returns
/// the connection number and the raw body of each request.
fn server(count: usize) -> (String, JoinHandle<Vec<(usize, String)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}/", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut received = Vec::new();
        for connection in 0.. {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            while let Some((body, complete)) = read_request(&mut stream) {
                received.push((connection, body));
                if complete {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .unwrap();
                }
                if received.len() == count {
                    return received;
                }
            }
        }
        unreachable!()
    });
    (uri, server)
}

/// Returns the raw body and whether all of it arrived, or `None` if the client hung up.
fn read_request(stream: &mut TcpStream) -> Option<(String, bool)> {
    let (head, true) = read_until(stream, |v| v.ends_with(b"\r\n\r\n")) else {
        return None;
    };
    let head = head.to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map(|v| v.parse::<usize>().unwrap());
    let body = match length {
        Some(length) => read_until(stream, |v| v.len() == length),
        None => read_until(stream, |v| v.ends_with(b"0\r\n\r\n")),
    };
    Some(body)
}

fn read_until(stream: &mut TcpStream, done: impl Fn(&[u8]) -> bool) -> (String, bool) {
    let mut data = Vec::new();
    let mut byte = [0];
    while !done(&data) {
        if stream.read(&mut byte).unwrap() == 0 {
            return (String::from_utf8(data).unwrap(), false);
        }
        data.push(byte[0]);
    }
    (String::from_utf8(data).unwrap(), true)
}

/// Sends `body` in a single request. Returns the raw body as seen by the server.
fn send(content_length: Option<&str>, body: impl AsSendBody) -> (Result<(), Error>, String) {
    let (uri, server) = server(1);
    let mut request = agent().post(uri);
    if let Some(v) = content_length {
        request = request.header("content-length", v);
    }
    let result = request.send(body).map(|_| ());
    let (_, body) = server.join().unwrap().remove(0);
    (result, body)
}

fn assert_ends_early(result: Result<(), Error>) {
    match result {
        Err(Error::Io(e)) => assert_eq!(e.kind(), ErrorKind::UnexpectedEof),
        v => panic!("expected UnexpectedEof, got {:?}", v),
    }
}

/// A file holding "hello" with the cursor at `position`.
fn hello_file(name: &str, position: u64) -> File {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let mut file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap();
    file.write_all(b"hello").unwrap();
    file.seek(SeekFrom::Start(position)).unwrap();
    file
}

/// Returns one byte per read.
struct OneByte(Cursor<&'static [u8]>);

impl Read for OneByte {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = buf.len().min(1);
        self.0.read(&mut buf[..max])
    }
}

#[test]
fn file_not_at_the_start() {
    // The declared length counts from the cursor, so only the remaining
    // bytes are promised and sent.
    let (result, body) = send(None, hello_file("at-the-end", 5));
    result.unwrap();
    assert_eq!(body, "");

    let (result, body) = send(None, hello_file("in-the-middle", 2));
    result.unwrap();
    assert_eq!(body, "llo");
}

#[test]
fn rewound_file() {
    let (result, body) = send(None, hello_file("rewound", 0));
    result.unwrap();
    assert_eq!(body, "hello");
}

#[test]
fn content_length_larger_than_body() {
    let (result, body) = send(Some("10"), "hello");
    assert_ends_early(result);
    assert_eq!(body, "hello");
}

#[test]
fn content_length_matches_body() {
    let (result, body) = send(Some("5"), "hello");
    result.unwrap();
    assert_eq!(body, "hello");

    let (result, body) = send(Some("0"), "");
    result.unwrap();
    assert_eq!(body, "");

    let (result, body) = send(None, "");
    result.unwrap();
    assert_eq!(body, "");
}

#[test]
fn short_reads() {
    let mut reader = OneByte(Cursor::new(b"hello"));
    let (result, body) = send(Some("5"), SendBody::from_reader(&mut reader));
    result.unwrap();
    assert_eq!(body, "hello");
}

#[test]
fn chunked_body() {
    let mut reader = Cursor::new(b"hello");
    let (result, body) = send(None, SendBody::from_reader(&mut reader));
    result.unwrap();
    assert_eq!(body, "5\r\nhello\r\n0\r\n\r\n");
}

#[test]
fn connection_is_not_reused_after_short_body() {
    let (uri, server) = server(3);
    let agent = agent();

    agent.post(&uri).send("first").unwrap();
    let result = agent
        .post(&uri)
        .header("content-length", "10")
        .send("short");
    assert_ends_early(result.map(|_| ()));
    agent.post(&uri).send("third").unwrap();

    let received = server.join().unwrap();
    let expected = [(0, "first"), (0, "short"), (1, "third")];
    assert_eq!(received, expected.map(|(c, body)| (c, body.to_string())));
}
