// The _test feature replaces the network transport with an in-memory fixture.
#![cfg(all(feature = "default", not(feature = "_test")))]

use std::net::{TcpListener, TcpStream};
use std::thread;

use rustls::NamedGroup;
use rustls::server::Acceptor;

#[test]
fn default_https_prefers_hybrid_key_exchange() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut acceptor = Acceptor::default();
        loop {
            assert_ne!(
                acceptor.read_tls(&mut socket).unwrap(),
                0,
                "missing ClientHello"
            );
            if let Some(accepted) = acceptor.accept().unwrap() {
                let hello = accepted.client_hello();
                assert_eq!(
                    hello.named_groups().unwrap().first(),
                    Some(&NamedGroup::X25519MLKEM768)
                );
                break;
            }
        }
    });

    // Bypass environment proxies for loopback. Use the default TLS settings.
    let result = ureq::get(format!("https://{address}/"))
        .config()
        .proxy(None)
        .build()
        .call();
    // Wake the listener if the client failed before connecting.
    let _ = TcpStream::connect(address);
    server.join().unwrap();
    assert!(result.is_err(), "the server closes after the ClientHello");
}
