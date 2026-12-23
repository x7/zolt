//! Connections, with and without encryption.
//!
//! Programs know a socket by a number that is never used again. So a socket
//! that was closed can't be mistaken for one that was opened later.

use crate::platform::{self, socket_number, Waiting};
use crate::tasks::{run_elsewhere, stop_waiting_for, wait_for_socket};
use crate::values::{bytes, describe_io_error, err, new_string, ok, text, Str};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{CertificateError, ClientConfig, ClientConnection, Connection};
use rustls::{RootCertStore, ServerConfig, ServerConnection};
use std::collections::HashMap;
use std::io::{Error, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::ptr;
use std::sync::Arc;

const CLOSED: &str = "the connection is closed";

enum Kind {
    /// With what is needed to encrypt the connections it accepts.
    Listener(TcpListener, Option<Arc<ServerConfig>>),
    Plain(TcpStream),
    Secure(TcpStream, Box<Connection>),
}

struct Socket {
    kind: Kind,
    /// The most milliseconds to wait for the other side. 0 means forever.
    timeout: i64,
    /// Encryption can't continue after anything went wrong.
    problem: Option<String>,
}

struct Sockets {
    open: HashMap<i64, Socket>,
    last: i64,
}

fn sockets() -> &'static mut Sockets {
    static mut SOCKETS: Option<Sockets> = None;
    let create = || Sockets {
        open: HashMap::new(),
        last: 0,
    };
    unsafe { (*ptr::addr_of_mut!(SOCKETS)).get_or_insert_with(create) }
}

fn add(kind: Kind) -> i64 {
    let sockets = sockets();
    sockets.last += 1;
    let socket = Socket {
        kind,
        timeout: 0,
        problem: None,
    };
    sockets.open.insert(sockets.last, socket);
    sockets.last
}

// ----- Doing things without blocking -----

/// Either finished, or it has to be tried again after waiting.
enum Step<T> {
    Done(T),
    Wait(Waiting),
}

use Step::{Done, Wait};

fn would_block(error: &Error) -> bool {
    error.kind() == ErrorKind::WouldBlock
}

fn was_interrupted(error: &Error) -> bool {
    error.kind() == ErrorKind::Interrupted
}

/// Repeats a step until it is done, letting other tasks run in between. The
/// socket is looked up each time, because it may be closed while waiting.
fn finish<T>(
    number: i64,
    mut step: impl FnMut(&mut Kind) -> std::io::Result<Step<T>>,
) -> Result<T, String> {
    loop {
        let Some(socket) = sockets().open.get_mut(&number) else {
            return Err(CLOSED.to_string());
        };
        if let Some(problem) = &socket.problem {
            return Err(problem.clone());
        }
        match step(&mut socket.kind) {
            Ok(Done(value)) => return Ok(value),
            Ok(Wait(waiting)) => {
                if !wait_for_socket(waiting, number, socket.timeout) {
                    return Err("timed out".to_string());
                }
            }
            Err(error) if was_interrupted(&error) => {}
            Err(error) => {
                let problem = describe_io_error(&error);
                if matches!(socket.kind, Kind::Secure(..)) {
                    socket.problem = Some(problem.clone());
                }
                return Err(problem);
            }
        }
    }
}

fn to_result(outcome: Result<u64, String>) -> *const u64 {
    match outcome {
        Ok(value) => ok(value),
        Err(message) => err(&message),
    }
}

// ----- Listening -----

#[no_mangle]
pub extern "C" fn zolt_net_listen(address: Str, port: i64) -> *const u64 {
    to_result(listen(&text(address), port, None))
}

/// Accepts encrypted connections. The certificate and key are PEM texts.
#[no_mangle]
pub extern "C" fn zolt_net_listen_secure(
    address: Str,
    port: i64,
    certificate: Str,
    key: Str,
) -> *const u64 {
    let outcome = server_config(bytes(certificate), bytes(key))
        .and_then(|config| listen(&text(address), port, Some(Arc::new(config))));
    to_result(outcome)
}

fn listen(address: &str, port: i64, config: Option<Arc<ServerConfig>>) -> Result<u64, String> {
    let port = u16::try_from(port).map_err(|_| "the port has to be from 0 to 65535")?;
    platform::allow_many_sockets();
    let open = || {
        let listener = TcpListener::bind((address, port))?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    };
    let listener = open().map_err(|error: Error| describe_io_error(&error))?;
    Ok(add(Kind::Listener(listener, config)) as u64)
}

/// The port a listener ended up on, useful after asking for port 0. A socket
/// that is closed has port 0.
#[no_mangle]
pub extern "C" fn zolt_net_port(number: i64) -> i64 {
    let address = match sockets().open.get(&number).map(|socket| &socket.kind) {
        Some(Kind::Listener(listener, _)) => listener.local_addr(),
        Some(Kind::Plain(stream) | Kind::Secure(stream, _)) => stream.local_addr(),
        None => return 0,
    };
    address.map_or(0, |address| i64::from(address.port()))
}

#[no_mangle]
pub extern "C" fn zolt_net_accept(number: i64) -> *const u64 {
    let accepted = finish(number, |kind| {
        let Kind::Listener(listener, config) = kind else {
            return Err(Error::other("this isn't a listener"));
        };
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if would_block(&error) => {
                return Ok(Wait(platform::wait_to_read(socket_number(listener))));
            }
            Err(error) => return Err(error),
        };
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        Ok(Done(match config {
            Some(config) => {
                let connection = ServerConnection::new(config.clone()).map_err(Error::other)?;
                Kind::Secure(stream, Box::new(connection.into()))
            }
            None => Kind::Plain(stream),
        }))
    });
    to_result(accepted.map(|kind| add(kind) as u64))
}

// ----- Connecting -----

/// Connects to a host. The timeout works as in `zolt_net_set_timeout`.
#[no_mangle]
pub extern "C" fn zolt_net_connect(host: Str, port: i64, timeout: i64) -> *const u64 {
    to_result(connect(&text(host), port, timeout))
}

fn connect(host: &str, port: i64, timeout: i64) -> Result<u64, String> {
    let port = match u16::try_from(port) {
        Ok(port) if port > 0 => port,
        _ => return Err("the port has to be from 1 to 65535".to_string()),
    };
    let not_found = || format!("could not find the host {host}");
    let addresses: Vec<SocketAddr> = match host.parse() {
        Ok(address) => vec![SocketAddr::new(address, port)],
        Err(_) => {
            // Asking the system for an address can take a while.
            let host = host.to_string();
            run_elsewhere(move || (host, port).to_socket_addrs().map(Iterator::collect))
                .map_err(|_| not_found())?
        }
    };

    let mut problem = not_found();
    for address in addresses {
        match connect_to(&address, timeout) {
            Ok(number) => return Ok(number as u64),
            Err(message) => problem = message,
        }
    }
    Err(problem)
}

fn connect_to(address: &SocketAddr, timeout: i64) -> Result<i64, String> {
    let (stream, mut is_pending) =
        platform::start_connecting(address).map_err(|error| describe_io_error(&error))?;
    let number = add(Kind::Plain(stream));
    zolt_net_set_timeout(number, timeout);
    let outcome = finish(number, |kind| {
        let Kind::Plain(stream) = kind else {
            return Err(Error::other(CLOSED));
        };
        if is_pending {
            is_pending = false;
            return Ok(Wait(platform::wait_to_write(socket_number(stream))));
        }
        match stream.take_error()? {
            Some(error) => Err(error),
            None => Ok(Done(())),
        }
    });
    if outcome.is_err() {
        zolt_net_close(number);
    }
    outcome.map(|_| number)
}

/// How long reading, writing and connecting may take without any progress.
#[no_mangle]
pub extern "C" fn zolt_net_set_timeout(number: i64, milliseconds: i64) {
    if let Some(socket) = sockets().open.get_mut(&number) {
        socket.timeout = milliseconds.max(0);
    }
}

// ----- Reading and writing -----

/// Reads whatever is available. An empty string means the other side closed.
#[no_mangle]
pub extern "C" fn zolt_net_read(number: i64) -> *const u64 {
    let mut buffer = [0; 16 * 1024];
    let outcome = finish(number, |kind| match kind {
        Kind::Plain(stream) => match stream.read(&mut buffer) {
            Err(error) if would_block(&error) => {
                Ok(Wait(platform::wait_to_read(socket_number(stream))))
            }
            outcome => outcome.map(Done),
        },
        Kind::Secure(stream, connection) => read_secure(stream, connection, &mut buffer),
        Kind::Listener(..) => Err(Error::other("a listener can't be read from")),
    });
    to_result(outcome.map(|count| new_string(&buffer[..count]) as u64))
}

#[no_mangle]
pub extern "C" fn zolt_net_write(number: i64, contents: Str) -> *const u64 {
    let mut rest = bytes(contents);
    let outcome = finish(number, |kind| match kind {
        Kind::Plain(stream) => {
            while !rest.is_empty() {
                match stream.write(rest) {
                    Ok(count) => rest = &rest[count..],
                    Err(error) if would_block(&error) => {
                        return Ok(Wait(platform::wait_to_write(socket_number(stream))));
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(Done(()))
        }
        Kind::Secure(stream, connection) => write_secure(stream, connection, &mut rest),
        Kind::Listener(..) => Err(Error::other("a listener can't be written to")),
    });
    to_result(outcome.map(|_| 0))
}

/// Closing a socket again does nothing.
#[no_mangle]
pub extern "C" fn zolt_net_close(number: i64) {
    let Some(socket) = sockets().open.remove(&number) else {
        return;
    };
    stop_waiting_for(number);
    let mut stream = match socket.kind {
        Kind::Listener(..) => return,
        Kind::Plain(stream) => stream,
        Kind::Secure(mut stream, mut connection) => {
            connection.send_close_notify();
            let _ = connection.write_tls(&mut stream);
            stream
        }
    };
    // When there is unread input, closing would also throw away output that
    // is still on its way. So read what is there.
    let _ = stream.shutdown(Shutdown::Write);
    let mut unread = [0; 16 * 1024];
    for _ in 0..16 {
        if !stream.read(&mut unread).is_ok_and(|count| count > 0) {
            break;
        }
    }
}

// ----- Encryption -----

/// Encrypts a connection from here on, after making sure that the other side
/// really is `host`.
#[no_mangle]
pub extern "C" fn zolt_net_secure(number: i64, host: Str) -> *const u64 {
    to_result(secure(number, &text(host)).map(|_| 0))
}

fn secure(number: i64, host: &str) -> Result<(), String> {
    let name = ServerName::try_from(host.to_string())
        .map_err(|_| format!("{host} isn't a valid host name"))?;
    let connection =
        ClientConnection::new(client_config()?, name).map_err(|error| describe_tls(&error))?;
    let sockets = sockets();
    let Some(mut socket) = sockets.open.remove(&number) else {
        return Err(CLOSED.to_string());
    };
    let is_plain = matches!(socket.kind, Kind::Plain(_));
    if let Kind::Plain(stream) = socket.kind {
        socket.kind = Kind::Secure(stream, Box::new(connection.into()));
    }
    sockets.open.insert(number, socket);
    if !is_plain {
        return Err("this connection can't be encrypted".to_string());
    }
    finish(number, |kind| match kind {
        Kind::Secure(stream, connection) => shake_hands(stream, connection),
        _ => Err(Error::other(CLOSED)),
    })
}

fn client_config() -> Result<Arc<ClientConfig>, String> {
    static mut CONFIG: Option<Arc<ClientConfig>> = None;
    let config = unsafe { &mut *ptr::addr_of_mut!(CONFIG) };
    if let Some(config) = config {
        return Ok(config.clone());
    }
    let builder = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| describe_tls(&error))?;
    let created = builder
        .with_root_certificates(trusted_certificates()?)
        .with_no_client_auth();
    Ok(config.insert(Arc::new(created)).clone())
}

/// The other provider that rustls comes with also protects against future
/// quantum computers, but needs far more tools to build Zolt from source.
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The authorities that Firefox trusts, or the ones in the file that
/// `SSL_CERT_FILE` names.
fn trusted_certificates() -> Result<RootCertStore, String> {
    let mut store = RootCertStore::empty();
    let Some(path) = std::env::var_os("SSL_CERT_FILE").filter(|path| !path.is_empty()) else {
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        return Ok(store);
    };
    let contents = std::fs::read(&path).map_err(|error| {
        let reason = describe_io_error(&error);
        format!("could not read {}: {reason}", path.to_string_lossy())
    })?;
    store.add_parsable_certificates(CertificateDer::pem_slice_iter(&contents).flatten());
    if store.is_empty() {
        return Err(format!("there are no certificates in {}", path.to_string_lossy()));
    }
    Ok(store)
}

fn server_config(certificate: &[u8], key: &[u8]) -> Result<ServerConfig, String> {
    let chain: Vec<_> = CertificateDer::pem_slice_iter(certificate)
        .collect::<Result<_, _>>()
        .map_err(|_| "the certificate isn't valid PEM text")?;
    if chain.is_empty() {
        return Err("there is no certificate in this text".to_string());
    }
    let key = PrivateKeyDer::from_pem_slice(key).map_err(|_| "the key isn't valid PEM text")?;
    ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_no_client_auth().with_single_cert(chain, key))
        .map_err(|error| describe_tls(&error))
}

fn describe_tls(error: &rustls::Error) -> String {
    let rustls::Error::InvalidCertificate(problem) = error else {
        return format!("the encryption failed: {error}");
    };
    let reason = match problem {
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => "has expired",
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            "isn't valid yet"
        }
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "belongs to another host"
        }
        CertificateError::UnknownIssuer => "isn't from a trusted authority",
        CertificateError::Revoked => "was revoked",
        _ => return format!("the certificate can't be trusted: {problem}"),
    };
    format!("the certificate {reason}")
}

/// Sends what is waiting to be sent. Returns what to wait for if that
/// doesn't all fit.
fn send_waiting(
    stream: &mut TcpStream,
    connection: &mut Connection,
) -> std::io::Result<Option<Waiting>> {
    while connection.wants_write() {
        match connection.write_tls(stream) {
            Ok(_) => {}
            Err(error) if would_block(&error) => {
                return Ok(Some(platform::wait_to_write(socket_number(stream))));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Takes in more encrypted data. Returns what to wait for if there is none.
fn receive_more(
    stream: &mut TcpStream,
    connection: &mut Connection,
) -> std::io::Result<Option<Waiting>> {
    match connection.read_tls(stream) {
        Ok(0) if connection.is_handshaking() => return Err(ErrorKind::UnexpectedEof.into()),
        Ok(_) => {}
        Err(error) if would_block(&error) => {
            return Ok(Some(platform::wait_to_read(socket_number(stream))));
        }
        Err(error) => return Err(error),
    }
    if let Err(error) = connection.process_new_packets() {
        // Tell the other side what is wrong before giving up.
        let _ = connection.write_tls(stream);
        return Err(Error::other(describe_tls(&error)));
    }
    Ok(None)
}

fn shake_hands(stream: &mut TcpStream, connection: &mut Connection) -> std::io::Result<Step<()>> {
    loop {
        if let Some(waiting) = send_waiting(stream, connection)? {
            return Ok(Wait(waiting));
        }
        if !connection.is_handshaking() {
            return Ok(Done(()));
        }
        if let Some(waiting) = receive_more(stream, connection)? {
            return Ok(Wait(waiting));
        }
    }
}

fn read_secure(
    stream: &mut TcpStream,
    connection: &mut Connection,
    buffer: &mut [u8],
) -> std::io::Result<Step<usize>> {
    loop {
        if let Wait(waiting) = shake_hands(stream, connection)? {
            return Ok(Wait(waiting));
        }
        match connection.reader().read(buffer) {
            Err(error) if would_block(&error) => {}
            outcome => return outcome.map(Done),
        }
        if let Some(waiting) = receive_more(stream, connection)? {
            return Ok(Wait(waiting));
        }
    }
}

fn write_secure(
    stream: &mut TcpStream,
    connection: &mut Connection,
    rest: &mut &[u8],
) -> std::io::Result<Step<()>> {
    loop {
        if let Wait(waiting) = shake_hands(stream, connection)? {
            return Ok(Wait(waiting));
        }
        if rest.is_empty() {
            return Ok(Done(()));
        }
        let count = connection.writer().write(rest)?;
        *rest = &rest[count..];
    }
}
