//! SOME/IP over byte streams (TCP and Unix domain sockets).
//!
//! A [`ServiceServer`] accepts connections and runs one thread per connection. Requests go to a
//! [`MethodHandler`]; events are sent to connections that subscribed to them. Subscription uses a
//! SOME/IP-SD `SubscribeEventgroup` entry sent over the same connection, with the event id as the
//! event group id, and is acknowledged with `SubscribeEventgroupAck`.
//!
//! A [`ServiceClient`] has one reader thread that routes responses to the waiting caller by
//! session id and notifications to the subscriber's channel, so calls from several threads can be
//! in flight at once.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::ComError;
use crate::message::{HEADER_LEN, Header, Message, MessageType, ReturnCode, SessionCounter};
use crate::sd::{Entry, EntryData, EntryKind, SD_SERVICE_ID, SdMessage};
use crate::tp;
use crate::wire::{Deserialize, Serialize, from_bytes, to_bytes};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A bidirectional byte stream that can be duplicated and shut down.
pub trait Stream: Read + Write + Send + 'static {
    /// A second handle to the same connection.
    fn duplicate(&self) -> io::Result<Box<dyn Stream>>;
    /// Shuts the connection down in both directions.
    fn close(&self);
}

impl Stream for TcpStream {
    fn duplicate(&self) -> io::Result<Box<dyn Stream>> {
        Ok(Box::new(self.try_clone()?))
    }
    fn close(&self) {
        let _ = self.shutdown(std::net::Shutdown::Both);
    }
}

impl Stream for UnixStream {
    fn duplicate(&self) -> io::Result<Box<dyn Stream>> {
        Ok(Box::new(self.try_clone()?))
    }
    fn close(&self) {
        let _ = self.shutdown(std::net::Shutdown::Both);
    }
}

/// A connected UDP socket presented as a stream of whole SOME/IP messages: every `write` must hold
/// one complete message (as [`write_message`] produces), and reads return reassembled messages.
struct UdpStream {
    socket: Arc<UdpSocket>,
    closed: Arc<AtomicBool>,
    pending: Vec<u8>,
    reassembler: tp::Reassembler,
}

impl UdpStream {
    fn connect(addr: SocketAddr) -> io::Result<Self> {
        let local: SocketAddr = if addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        }
        .parse()
        .map_err(io::Error::other)?;
        let socket = UdpSocket::bind(local)?;
        socket.connect(addr)?;
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;
        Ok(Self {
            socket: Arc::new(socket),
            closed: Arc::new(AtomicBool::new(false)),
            pending: Vec::new(),
            reassembler: tp::Reassembler::default(),
        })
    }
}

impl Read for UdpStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut buf = vec![0u8; 65_536];
        while self.pending.is_empty() {
            if self.closed.load(Ordering::Acquire) {
                return Ok(0);
            }
            let n = match self.socket.recv(&mut buf) {
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            if let Ok(Some(msg)) = self.reassembler.feed(buf.get(..n).unwrap_or_default()) {
                self.pending = msg.encode().map_err(io::Error::other)?;
            }
        }
        let n = out.len().min(self.pending.len());
        out.get_mut(..n)
            .unwrap_or_default()
            .copy_from_slice(self.pending.get(..n).unwrap_or_default());
        self.pending.drain(..n);
        Ok(n)
    }
}

impl Write for UdpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match Message::decode(buf) {
            Ok(msg) => {
                for d in tp::segment(&msg, tp::DEFAULT_SEGMENT).map_err(io::Error::other)? {
                    self.socket.send(&d)?;
                }
            }
            Err(_) => {
                self.socket.send(buf)?;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Stream for UdpStream {
    fn duplicate(&self) -> io::Result<Box<dyn Stream>> {
        Ok(Box::new(Self {
            socket: Arc::clone(&self.socket),
            closed: Arc::clone(&self.closed),
            pending: Vec::new(),
            reassembler: tp::Reassembler::default(),
        }))
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

/// Reads complete SOME/IP messages from a byte stream.
#[derive(Debug)]
pub struct MessageReader<R> {
    inner: R,
    buf: Vec<u8>,
}

impl<R: Read> MessageReader<R> {
    /// Wraps `inner`.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
        }
    }

    /// The next message, or `None` when the peer closed the connection cleanly.
    pub fn read_message(&mut self) -> Result<Option<Message>, ComError> {
        loop {
            if let Some((msg, used)) = Message::decode_prefix(&self.buf)? {
                self.buf.drain(..used);
                return Ok(Some(msg));
            }
            let mut chunk = [0u8; 4096];
            let n = match self.inner.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            if n == 0 {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(ComError::Truncated)
                };
            }
            self.buf
                .extend_from_slice(chunk.get(..n).unwrap_or_default());
        }
    }
}

/// Writes one message.
pub fn write_message(w: &mut (impl Write + ?Sized), msg: &Message) -> Result<(), ComError> {
    w.write_all(&msg.encode()?)?;
    w.flush()?;
    Ok(())
}

/// Handles the method calls of one service.
pub trait MethodHandler: Send {
    /// Handles `method_id` with the serialized arguments; returns the serialized result or the
    /// return code of an error response.
    fn handle(&mut self, method_id: u16, payload: &[u8]) -> Result<Vec<u8>, ReturnCode>;
}

impl<F> MethodHandler for F
where
    F: FnMut(u16, &[u8]) -> Result<Vec<u8>, ReturnCode> + Send,
{
    fn handle(&mut self, method_id: u16, payload: &[u8]) -> Result<Vec<u8>, ReturnCode> {
        self(method_id, payload)
    }
}

/// Where a server listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalAddr {
    /// A TCP socket address.
    Tcp(SocketAddr),
    /// A Unix domain socket path.
    Unix(PathBuf),
    /// A UDP socket address (see [`ServiceServer::add_udp`]).
    Udp(SocketAddr),
}

type SharedWriter = Arc<Mutex<Box<dyn Stream>>>;

/// Where a subscriber's events go.
#[derive(Clone)]
enum Sink {
    Stream(SharedWriter),
    Udp(Arc<UdpSocket>, SocketAddr),
}

impl Sink {
    fn send(&self, msg: &Message) -> bool {
        match self {
            Self::Stream(w) => write_message(&mut **lock(w), msg).is_ok(),
            Self::Udp(socket, to) => send_datagrams(socket, *to, msg).is_ok(),
        }
    }

    fn close(&self) {
        if let Self::Stream(w) = self {
            lock(w).close();
        }
    }
}

/// Sends `msg` to `to`, segmented with SOME/IP-TP when it does not fit one datagram.
pub fn send_datagrams(socket: &UdpSocket, to: SocketAddr, msg: &Message) -> Result<(), ComError> {
    for d in tp::segment(msg, tp::DEFAULT_SEGMENT)? {
        socket.send_to(&d, to)?;
    }
    Ok(())
}

struct Subscriber {
    connection: u64,
    eventgroup: u16,
    sink: Sink,
}

struct Field {
    getter: u16,
    setter: u16,
    notifier: u16,
    value: Vec<u8>,
    validate: fn(&[u8]) -> bool,
}

struct Shared {
    service_id: u16,
    major: u8,
    handler: Mutex<Box<dyn MethodHandler>>,
    subscribers: Mutex<Vec<Subscriber>>,
    session: Mutex<SessionCounter>,
    running: AtomicBool,
    next_connection: AtomicU64,
    fields: Mutex<Vec<Field>>,
    udp: Mutex<Option<Arc<UdpSocket>>>,
}

impl Shared {
    fn notification(&self, event_id: u16, payload: Vec<u8>) -> Message {
        let (session_id, _) = lock(&self.session).next_id();
        Message {
            header: Header {
                service_id: self.service_id,
                method_id: event_id,
                client_id: 0,
                session_id,
                interface_version: self.major,
                message_type: MessageType::Notification,
                return_code: ReturnCode::Ok,
            },
            payload,
        }
    }

    fn notify(&self, event_id: u16, payload: &[u8]) -> usize {
        let msg = self.notification(event_id, payload.to_vec());
        let mut delivered = 0;
        lock(&self.subscribers).retain(|s| {
            if s.eventgroup != event_id {
                return true;
            }
            let ok = s.sink.send(&msg);
            delivered += usize::from(ok);
            ok
        });
        delivered
    }
}

fn udp_connection_id(addr: SocketAddr) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    addr.hash(&mut h);
    h.finish() | (1 << 63)
}

enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

impl Listener {
    fn accept(&self) -> io::Result<Box<dyn Stream>> {
        match self {
            Self::Tcp(l) => {
                let (s, _) = l.accept()?;
                s.set_nonblocking(false)?;
                s.set_nodelay(true)?;
                Ok(Box::new(s))
            }
            Self::Unix(l) => {
                let (s, _) = l.accept()?;
                s.set_nonblocking(false)?;
                Ok(Box::new(s))
            }
        }
    }
}

/// Offers one service over a stream socket.
pub struct ServiceServer {
    shared: Arc<Shared>,
    local: LocalAddr,
    accept_thread: Option<JoinHandle<()>>,
    udp_threads: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for ServiceServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceServer")
            .field("service_id", &self.shared.service_id)
            .field("local", &self.local)
            .finish_non_exhaustive()
    }
}

impl ServiceServer {
    /// Offers the service on a TCP address (port 0 picks a free port).
    pub fn bind_tcp(
        addr: impl ToSocketAddrs,
        service_id: u16,
        major: u8,
        handler: impl MethodHandler + 'static,
    ) -> Result<Self, ComError> {
        let listener = TcpListener::bind(addr)?;
        let local = LocalAddr::Tcp(listener.local_addr()?);
        Self::start(
            Listener::Tcp(listener),
            local,
            service_id,
            major,
            Box::new(handler),
        )
    }

    /// Offers the service on a Unix domain socket, replacing a stale socket file.
    pub fn bind_unix(
        path: impl AsRef<Path>,
        service_id: u16,
        major: u8,
        handler: impl MethodHandler + 'static,
    ) -> Result<Self, ComError> {
        let path = path.as_ref();
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        let local = LocalAddr::Unix(path.to_owned());
        Self::start(
            Listener::Unix(listener),
            local,
            service_id,
            major,
            Box::new(handler),
        )
    }

    fn start(
        listener: Listener,
        local: LocalAddr,
        service_id: u16,
        major: u8,
        handler: Box<dyn MethodHandler>,
    ) -> Result<Self, ComError> {
        match &listener {
            Listener::Tcp(l) => l.set_nonblocking(true)?,
            Listener::Unix(l) => l.set_nonblocking(true)?,
        }
        let shared = Arc::new(Shared {
            service_id,
            major,
            handler: Mutex::new(handler),
            subscribers: Mutex::new(Vec::new()),
            session: Mutex::new(SessionCounter::new()),
            running: AtomicBool::new(true),
            next_connection: AtomicU64::new(1),
            fields: Mutex::new(Vec::new()),
            udp: Mutex::new(None),
        });
        let s = Arc::clone(&shared);
        let accept_thread = thread::spawn(move || {
            while s.running.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok(stream) => {
                        let s2 = Arc::clone(&s);
                        thread::spawn(move || serve_connection(&s2, stream));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(50)),
                }
            }
        });
        Ok(Self {
            shared,
            local,
            accept_thread: Some(accept_thread),
            udp_threads: Mutex::new(Vec::new()),
        })
    }

    /// The address the server listens on.
    #[must_use]
    pub fn local_addr(&self) -> &LocalAddr {
        &self.local
    }

    /// The service id.
    #[must_use]
    pub fn service_id(&self) -> u16 {
        self.shared.service_id
    }

    /// Number of active event subscriptions.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        lock(&self.shared.subscribers).len()
    }

    /// Sends event `event_id` to every subscriber; returns how many received it.
    pub fn notify(&self, event_id: u16, payload: &[u8]) -> Result<usize, ComError> {
        if payload.len() + HEADER_LEN > crate::message::MAX_MESSAGE_LEN {
            return Err(ComError::InvalidLength);
        }
        Ok(self.shared.notify(event_id, payload))
    }

    /// Also serves the service over UDP at `addr` (port 0 picks a free port) and returns the bound
    /// address. Large messages are segmented with SOME/IP-TP.
    pub fn add_udp(&self, addr: impl ToSocketAddrs) -> Result<SocketAddr, ComError> {
        let socket = Arc::new(UdpSocket::bind(addr)?);
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;
        let local = socket.local_addr()?;
        *lock(&self.shared.udp) = Some(Arc::clone(&socket));
        let shared = Arc::clone(&self.shared);
        lock(&self.udp_threads).push(thread::spawn(move || serve_udp(&shared, &socket)));
        Ok(local)
    }

    /// Subscribes (or with `subscribe == false` unsubscribes) the UDP endpoint `addr` to
    /// `eventgroup`. Used by service discovery; needs [`add_udp`](Self::add_udp) first.
    pub fn subscribe_udp(
        &self,
        eventgroup: u16,
        addr: SocketAddr,
        subscribe: bool,
    ) -> Result<(), ComError> {
        let socket = lock(&self.shared.udp)
            .clone()
            .ok_or(ComError::InvalidField("no UDP endpoint"))?;
        let connection = udp_connection_id(addr);
        let mut subs = lock(&self.shared.subscribers);
        subs.retain(|s| !(s.connection == connection && s.eventgroup == eventgroup));
        if subscribe {
            subs.push(Subscriber {
                connection,
                eventgroup,
                sink: Sink::Udp(socket, addr),
            });
        }
        Ok(())
    }

    /// Declares a field with `getter` and `setter` method ids and the `notifier` event id,
    /// initialised to `T::default()`.
    pub fn register_field<T: Serialize + Deserialize + Default>(
        &self,
        getter: u16,
        setter: u16,
        notifier: u16,
    ) -> Result<(), ComError> {
        let value = to_bytes(&T::default())?;
        lock(&self.shared.fields).push(Field {
            getter,
            setter,
            notifier,
            value,
            validate: |b| from_bytes::<T>(b).is_ok(),
        });
        Ok(())
    }

    /// The serialized value of the field whose getter is `getter`.
    #[must_use]
    pub fn field_value(&self, getter: u16) -> Option<Vec<u8>> {
        lock(&self.shared.fields)
            .iter()
            .find(|f| f.getter == getter)
            .map(|f| f.value.clone())
    }

    /// Sets a field and notifies its subscribers; returns how many received the update.
    pub fn set_field(&self, getter: u16, value: &[u8]) -> Result<usize, ComError> {
        let notifier = {
            let mut fields = lock(&self.shared.fields);
            let f = fields
                .iter_mut()
                .find(|f| f.getter == getter)
                .ok_or(ComError::InvalidField("field"))?;
            value.clone_into(&mut f.value);
            f.notifier
        };
        Ok(self.shared.notify(notifier, value))
    }
}

impl Drop for ServiceServer {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::Release);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        for t in lock(&self.udp_threads).drain(..) {
            let _ = t.join();
        }
        for s in lock(&self.shared.subscribers).drain(..) {
            s.sink.close();
        }
        if let LocalAddr::Unix(path) = &self.local {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn serve_connection(shared: &Shared, stream: Box<dyn Stream>) {
    let connection = shared.next_connection.fetch_add(1, Ordering::Relaxed);
    let Ok(writer) = stream.duplicate() else {
        return;
    };
    let sink = Sink::Stream(Arc::new(Mutex::new(writer)));
    let mut reader = MessageReader::new(stream);
    while shared.running.load(Ordering::Acquire) {
        let Ok(Some(msg)) = reader.read_message() else {
            break;
        };
        if let Some(r) = respond(shared, connection, &sink, &msg) {
            if !sink.send(&r) {
                break;
            }
        }
    }
    lock(&shared.subscribers).retain(|s| s.connection != connection);
}

fn serve_udp(shared: &Shared, socket: &Arc<UdpSocket>) {
    let mut reassembler = tp::Reassembler::default();
    let mut buf = vec![0u8; 65_536];
    while shared.running.load(Ordering::Acquire) {
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok(r) => r,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        let Ok(Some(msg)) = reassembler.feed(buf.get(..n).unwrap_or_default()) else {
            continue;
        };
        let sink = Sink::Udp(Arc::clone(socket), from);
        if let Some(r) = respond(shared, udp_connection_id(from), &sink, &msg) {
            sink.send(&r);
        }
    }
}

fn respond(shared: &Shared, connection: u64, sink: &Sink, msg: &Message) -> Option<Message> {
    if msg.header.service_id == SD_SERVICE_ID {
        handle_subscription(shared, connection, sink, msg)
    } else {
        handle_request(shared, msg)
    }
}

fn reply(
    request: &Header,
    message_type: MessageType,
    return_code: ReturnCode,
    payload: Vec<u8>,
) -> Message {
    Message {
        header: Header {
            message_type,
            return_code,
            ..*request
        },
        payload,
    }
}

fn handle_field(
    shared: &Shared,
    method_id: u16,
    payload: &[u8],
) -> Option<Result<Vec<u8>, ReturnCode>> {
    let (notifier, value) = {
        let mut fields = lock(&shared.fields);
        let f = fields
            .iter_mut()
            .find(|f| f.getter == method_id || f.setter == method_id)?;
        if f.getter == method_id {
            return Some(Ok(f.value.clone()));
        }
        if !(f.validate)(payload) {
            return Some(Err(ReturnCode::MalformedMessage));
        }
        f.value = payload.to_vec();
        (f.notifier, f.value.clone())
    };
    shared.notify(notifier, &value);
    Some(Ok(value))
}

fn handle_request(shared: &Shared, msg: &Message) -> Option<Message> {
    let h = &msg.header;
    let expects_reply = h.message_type == MessageType::Request;
    if !matches!(
        h.message_type,
        MessageType::Request | MessageType::RequestNoReturn
    ) {
        return None;
    }
    let error = |code| expects_reply.then(|| reply(h, MessageType::Error, code, Vec::new()));
    if h.service_id != shared.service_id {
        return error(ReturnCode::UnknownService);
    }
    if h.interface_version != shared.major {
        return error(ReturnCode::WrongInterfaceVersion);
    }
    let result = handle_field(shared, h.method_id, &msg.payload)
        .unwrap_or_else(|| lock(&shared.handler).handle(h.method_id, &msg.payload));
    if !expects_reply {
        return None;
    }
    Some(match result {
        Ok(payload) => reply(h, MessageType::Response, ReturnCode::Ok, payload),
        Err(code) => reply(h, MessageType::Error, code, Vec::new()),
    })
}

fn handle_subscription(
    shared: &Shared,
    connection: u64,
    sink: &Sink,
    msg: &Message,
) -> Option<Message> {
    let sd = SdMessage::from_message(msg).ok()?;
    let mut acks = Vec::new();
    let mut initial = Vec::new();
    for e in sd
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::SubscribeEventgroup)
    {
        let EntryData::Eventgroup {
            counter,
            eventgroup_id,
        } = e.data
        else {
            continue;
        };
        let accepted = e.service_id == shared.service_id && e.major_version == shared.major;
        {
            let mut subs = lock(&shared.subscribers);
            subs.retain(|s| !(s.connection == connection && s.eventgroup == eventgroup_id));
            if accepted && e.ttl > 0 {
                subs.push(Subscriber {
                    connection,
                    eventgroup: eventgroup_id,
                    sink: sink.clone(),
                });
                // A new subscriber of a field receives its current value at once.
                if let Some(f) = lock(&shared.fields)
                    .iter()
                    .find(|f| f.notifier == eventgroup_id)
                {
                    initial.push((eventgroup_id, f.value.clone()));
                }
            }
        }
        acks.push(Entry {
            kind: EntryKind::SubscribeEventgroupAck,
            ttl: if accepted { e.ttl } else { 0 },
            data: EntryData::Eventgroup {
                counter,
                eventgroup_id,
            },
            ..*e
        });
    }
    for (event, value) in initial {
        sink.send(&shared.notification(event, value));
    }
    let (session_id, _) = lock(&shared.session).next_id();
    SdMessage {
        entries: acks,
        ..SdMessage::default()
    }
    .into_message(session_id)
    .ok()
}

/// A typed stream of event values.
#[derive(Debug)]
pub struct EventReceiver<T> {
    rx: Receiver<Vec<u8>>,
    _marker: std::marker::PhantomData<fn() -> T>,
}

impl<T: Deserialize> EventReceiver<T> {
    /// Wraps a raw payload channel.
    #[must_use]
    pub fn new(rx: Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            _marker: std::marker::PhantomData,
        }
    }

    /// Waits up to `timeout` for the next value.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, ComError> {
        match self.rx.recv_timeout(timeout) {
            Ok(bytes) => from_bytes(&bytes),
            Err(RecvTimeoutError::Timeout) => Err(ComError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(ComError::Disconnected),
        }
    }

    /// The next value if one is queued.
    pub fn try_recv(&self) -> Option<Result<T, ComError>> {
        self.rx.try_recv().ok().map(|b| from_bytes(&b))
    }
}

/// Server-side handle of a field declared with [`ServiceServer::register_field`].
#[derive(Debug)]
pub struct FieldSkeleton<'a, T> {
    server: &'a ServiceServer,
    getter: u16,
    _marker: std::marker::PhantomData<fn() -> T>,
}

impl<'a, T: Serialize + Deserialize> FieldSkeleton<'a, T> {
    /// The field of `server` whose getter is `getter`.
    #[must_use]
    pub fn new(server: &'a ServiceServer, getter: u16) -> Self {
        Self {
            server,
            getter,
            _marker: std::marker::PhantomData,
        }
    }

    /// The current value.
    pub fn get(&self) -> Result<T, ComError> {
        from_bytes(
            &self
                .server
                .field_value(self.getter)
                .ok_or(ComError::InvalidField("field"))?,
        )
    }

    /// Stores a new value and notifies subscribers; returns how many received it.
    pub fn update(&self, value: &T) -> Result<usize, ComError> {
        self.server.set_field(self.getter, &to_bytes(value)?)
    }
}

/// Client-side handle of a field: get, set and subscribe.
#[derive(Debug)]
pub struct FieldProxy<'a, T> {
    client: &'a ServiceClient,
    ids: (u16, u16, u16),
    timeout: Duration,
    _marker: std::marker::PhantomData<fn() -> T>,
}

impl<'a, T: Serialize + Deserialize> FieldProxy<'a, T> {
    /// The field with the given getter, setter and notifier ids.
    #[must_use]
    pub fn new(
        client: &'a ServiceClient,
        getter: u16,
        setter: u16,
        notifier: u16,
        timeout: Duration,
    ) -> Self {
        Self {
            client,
            ids: (getter, setter, notifier),
            timeout,
            _marker: std::marker::PhantomData,
        }
    }

    /// Reads the value.
    pub fn get(&self) -> Result<T, ComError> {
        from_bytes(&self.client.call(self.ids.0, &[], self.timeout)?)
    }

    /// Writes the value; returns the value the provider stored.
    pub fn set(&self, value: &T) -> Result<T, ComError> {
        from_bytes(
            &self
                .client
                .call(self.ids.1, &to_bytes(value)?, self.timeout)?,
        )
    }

    /// Subscribes to changes; the current value arrives first.
    pub fn subscribe(&self) -> Result<EventReceiver<T>, ComError> {
        self.client
            .subscribe(self.ids.2, self.timeout)
            .map(EventReceiver::new)
    }
}

type Pending = Arc<Mutex<HashMap<u16, Sender<Message>>>>;
type Events = Arc<Mutex<HashMap<u16, Sender<Vec<u8>>>>>;

/// A connection to one service.
pub struct ServiceClient {
    service_id: u16,
    major: u8,
    client_id: u16,
    writer: Mutex<Box<dyn Stream>>,
    session: Mutex<SessionCounter>,
    pending: Pending,
    acks: Arc<Mutex<HashMap<u16, Sender<u32>>>>,
    events: Events,
    reader: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ServiceClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceClient")
            .field("service_id", &self.service_id)
            .finish_non_exhaustive()
    }
}

static NEXT_CLIENT_ID: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(1);

impl ServiceClient {
    /// Connects over TCP.
    pub fn connect_tcp(
        addr: impl ToSocketAddrs,
        service_id: u16,
        major: u8,
    ) -> Result<Self, ComError> {
        let s = TcpStream::connect(addr)?;
        s.set_nodelay(true)?;
        Self::start(Box::new(s), service_id, major)
    }

    /// Connects over a Unix domain socket.
    pub fn connect_unix(
        path: impl AsRef<Path>,
        service_id: u16,
        major: u8,
    ) -> Result<Self, ComError> {
        Self::start(Box::new(UnixStream::connect(path)?), service_id, major)
    }

    /// Talks to a server's UDP endpoint. Messages larger than one datagram use SOME/IP-TP.
    pub fn connect_udp(addr: SocketAddr, service_id: u16, major: u8) -> Result<Self, ComError> {
        Self::start(Box::new(UdpStream::connect(addr)?), service_id, major)
    }

    /// Connects to wherever `addr` points.
    pub fn connect(addr: &LocalAddr, service_id: u16, major: u8) -> Result<Self, ComError> {
        match addr {
            LocalAddr::Tcp(a) => Self::connect_tcp(a, service_id, major),
            LocalAddr::Unix(p) => Self::connect_unix(p, service_id, major),
            LocalAddr::Udp(a) => Self::connect_udp(*a, service_id, major),
        }
    }

    fn start(stream: Box<dyn Stream>, service_id: u16, major: u8) -> Result<Self, ComError> {
        let writer = stream.duplicate()?;
        let pending: Pending = Arc::default();
        let events: Events = Arc::default();
        let acks: Arc<Mutex<HashMap<u16, Sender<u32>>>> = Arc::default();
        let (p, e, a) = (Arc::clone(&pending), Arc::clone(&events), Arc::clone(&acks));
        let reader = thread::spawn(move || {
            let mut reader = MessageReader::new(stream);
            while let Ok(Some(msg)) = reader.read_message() {
                let h = msg.header;
                if h.service_id == SD_SERVICE_ID {
                    let Ok(sd) = SdMessage::from_message(&msg) else {
                        continue;
                    };
                    for entry in sd
                        .entries
                        .iter()
                        .filter(|x| x.kind == EntryKind::SubscribeEventgroupAck)
                    {
                        if let EntryData::Eventgroup { eventgroup_id, .. } = entry.data {
                            if let Some(tx) = lock(&a).remove(&eventgroup_id) {
                                let _ = tx.send(entry.ttl);
                            }
                        }
                    }
                    continue;
                }
                match h.message_type {
                    MessageType::Response | MessageType::Error => {
                        if let Some(tx) = lock(&p).remove(&h.session_id) {
                            let _ = tx.send(msg);
                        }
                    }
                    MessageType::Notification => {
                        let mut ev = lock(&e);
                        if let Some(tx) = ev.get(&h.method_id) {
                            if tx.send(msg.payload).is_err() {
                                ev.remove(&h.method_id);
                            }
                        }
                    }
                    MessageType::Request | MessageType::RequestNoReturn => {}
                }
            }
            // Dropping the senders wakes every waiter with "disconnected".
            lock(&p).clear();
            lock(&e).clear();
            lock(&a).clear();
        });
        let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            service_id,
            major,
            client_id,
            writer: Mutex::new(writer),
            session: Mutex::new(SessionCounter::new()),
            pending,
            acks,
            events,
            reader: Some(reader),
        })
    }

    fn header(&self, method_id: u16, message_type: MessageType) -> Header {
        let (session_id, _) = lock(&self.session).next_id();
        Header {
            service_id: self.service_id,
            method_id,
            client_id: self.client_id,
            session_id,
            interface_version: self.major,
            message_type,
            return_code: ReturnCode::Ok,
        }
    }

    /// Calls a method and waits up to `timeout` for the result.
    pub fn call(
        &self,
        method_id: u16,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, ComError> {
        let header = self.header(method_id, MessageType::Request);
        let (tx, rx) = mpsc::channel();
        lock(&self.pending).insert(header.session_id, tx);
        let sent = write_message(
            &mut **lock(&self.writer),
            &Message {
                header,
                payload: payload.to_vec(),
            },
        );
        if let Err(e) = sent {
            lock(&self.pending).remove(&header.session_id);
            return Err(e);
        }
        match rx.recv_timeout(timeout) {
            Ok(resp) if resp.header.return_code == ReturnCode::Ok => Ok(resp.payload),
            Ok(resp) => Err(ComError::Remote(resp.header.return_code)),
            Err(RecvTimeoutError::Timeout) => {
                lock(&self.pending).remove(&header.session_id);
                Err(ComError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => Err(ComError::Disconnected),
        }
    }

    /// Calls a fire-and-forget method.
    pub fn send(&self, method_id: u16, payload: &[u8]) -> Result<(), ComError> {
        let header = self.header(method_id, MessageType::RequestNoReturn);
        write_message(
            &mut **lock(&self.writer),
            &Message {
                header,
                payload: payload.to_vec(),
            },
        )
    }

    /// Subscribes to `event_id` and returns the raw payload channel.
    pub fn subscribe(
        &self,
        event_id: u16,
        timeout: Duration,
    ) -> Result<Receiver<Vec<u8>>, ComError> {
        let (ack_tx, ack_rx) = mpsc::channel();
        lock(&self.acks).insert(event_id, ack_tx);
        let (tx, rx) = mpsc::channel();
        lock(&self.events).insert(event_id, tx);
        let entry = Entry {
            kind: EntryKind::SubscribeEventgroup,
            first_option: 0,
            second_option: 0,
            first_count: 0,
            second_count: 0,
            service_id: self.service_id,
            instance_id: 1,
            major_version: self.major,
            ttl: crate::sd::TTL_INFINITE,
            data: EntryData::Eventgroup {
                counter: 0,
                eventgroup_id: event_id,
            },
        };
        let (session_id, _) = lock(&self.session).next_id();
        let msg = SdMessage {
            entries: vec![entry],
            ..SdMessage::default()
        }
        .into_message(session_id)?;
        write_message(&mut **lock(&self.writer), &msg)?;
        match ack_rx.recv_timeout(timeout) {
            Ok(ttl) if ttl > 0 => Ok(rx),
            Ok(_) => {
                lock(&self.events).remove(&event_id);
                Err(ComError::Remote(ReturnCode::NotOk))
            }
            Err(RecvTimeoutError::Timeout) => Err(ComError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(ComError::Disconnected),
        }
    }
}

impl Drop for ServiceClient {
    fn drop(&mut self) {
        lock(&self.writer).close();
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::to_bytes;

    const T: Duration = Duration::from_secs(2);

    fn echo_server() -> ServiceServer {
        ServiceServer::bind_tcp(
            "127.0.0.1:0",
            0x1234,
            1,
            |method: u16, payload: &[u8]| match method {
                1 => Ok(payload.to_vec()),
                2 => Err(ReturnCode::NotReady),
                _ => Err(ReturnCode::UnknownMethod),
            },
        )
        .unwrap()
    }

    #[test]
    fn method_calls_over_tcp() {
        let server = echo_server();
        let client = ServiceClient::connect(server.local_addr(), 0x1234, 1).unwrap();
        assert_eq!(client.call(1, b"ping", T).unwrap(), b"ping");
        assert_eq!(
            client.call(2, b"", T),
            Err(ComError::Remote(ReturnCode::NotReady))
        );
        assert_eq!(
            client.call(9, b"", T),
            Err(ComError::Remote(ReturnCode::UnknownMethod))
        );
        client.send(1, b"no reply").unwrap();
        assert_eq!(client.call(1, b"still works", T).unwrap(), b"still works");
    }

    #[test]
    fn wrong_service_and_version_are_rejected() {
        let server = echo_server();
        let other = ServiceClient::connect(server.local_addr(), 0x9999, 1).unwrap();
        assert_eq!(
            other.call(1, b"", T),
            Err(ComError::Remote(ReturnCode::UnknownService))
        );
        let old = ServiceClient::connect(server.local_addr(), 0x1234, 2).unwrap();
        assert_eq!(
            old.call(1, b"", T),
            Err(ComError::Remote(ReturnCode::WrongInterfaceVersion))
        );
    }

    #[test]
    fn concurrent_calls_are_matched_by_session() {
        let server = echo_server();
        let client = Arc::new(ServiceClient::connect(server.local_addr(), 0x1234, 1).unwrap());
        let threads: Vec<_> = (0..8u32)
            .map(|i| {
                let c = Arc::clone(&client);
                thread::spawn(move || {
                    for j in 0..50u32 {
                        let p = to_bytes(&(i, j)).unwrap();
                        assert_eq!(c.call(1, &p, T).unwrap(), p);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
    }

    #[test]
    fn events_reach_subscribers_only() {
        let server = echo_server();
        let a = ServiceClient::connect(server.local_addr(), 0x1234, 1).unwrap();
        let b = ServiceClient::connect(server.local_addr(), 0x1234, 1).unwrap();
        let rx = EventReceiver::<u32>::new(a.subscribe(0x8001, T).unwrap());
        assert_eq!(server.subscriber_count(), 1);
        assert_eq!(
            server.notify(0x8001, &to_bytes(&42u32).unwrap()).unwrap(),
            1
        );
        assert_eq!(server.notify(0x8002, &[]).unwrap(), 0);
        assert_eq!(rx.recv_timeout(T).unwrap(), 42);
        drop(b);
        drop(a);
        // The server notices the closed connection and forgets the subscription.
        for _ in 0..100 {
            if server.subscriber_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(server.subscriber_count(), 0);
    }

    #[test]
    fn subscription_to_another_version_is_refused() {
        let server = echo_server();
        let client = ServiceClient::connect(server.local_addr(), 0x1234, 7).unwrap();
        assert_eq!(
            client.subscribe(0x8001, T).unwrap_err(),
            ComError::Remote(ReturnCode::NotOk)
        );
    }

    #[test]
    fn unix_sockets_work_like_tcp() {
        let path = std::env::temp_dir().join(format!("ap-com-{}.sock", std::process::id()));
        let server = ServiceServer::bind_unix(&path, 7, 1, |_: u16, p: &[u8]| {
            Ok(p.iter().rev().copied().collect())
        })
        .unwrap();
        let client = ServiceClient::connect_unix(&path, 7, 1).unwrap();
        assert_eq!(client.call(1, &[1, 2, 3], T).unwrap(), [3, 2, 1]);
        drop(client);
        drop(server);
        assert!(!path.exists(), "socket file is removed");
    }

    #[test]
    fn slow_handlers_time_out() {
        let server = ServiceServer::bind_tcp("127.0.0.1:0", 1, 1, |_: u16, _: &[u8]| {
            thread::sleep(Duration::from_millis(300));
            Ok(Vec::new())
        })
        .unwrap();
        let client = ServiceClient::connect(server.local_addr(), 1, 1).unwrap();
        assert_eq!(
            client.call(1, b"", Duration::from_millis(50)),
            Err(ComError::Timeout)
        );
    }

    #[test]
    fn methods_and_events_over_udp_with_tp() {
        let server = echo_server();
        let udp = server.add_udp("127.0.0.1:0").unwrap();
        let client = ServiceClient::connect(&LocalAddr::Udp(udp), 0x1234, 1).unwrap();
        assert_eq!(client.call(1, b"ping", T).unwrap(), b"ping");
        let big: Vec<u8> = (0..20_000u32).map(|i| (i % 253) as u8).collect();
        assert_eq!(client.call(1, &big, T).unwrap(), big, "segmented both ways");
        assert_eq!(
            client.call(2, b"", T),
            Err(ComError::Remote(ReturnCode::NotReady))
        );
        let rx = EventReceiver::<Vec<u8>>::new(client.subscribe(0x8001, T).unwrap());
        assert_eq!(server.notify(0x8001, &to_bytes(&big).unwrap()).unwrap(), 1);
        assert_eq!(rx.recv_timeout(T).unwrap(), big);
    }

    #[test]
    fn fields_get_set_and_notify() {
        let server = echo_server();
        server.register_field::<u32>(0x10, 0x11, 0x8010).unwrap();
        let client = ServiceClient::connect(server.local_addr(), 0x1234, 1).unwrap();
        let field = FieldProxy::<u32>::new(&client, 0x10, 0x11, 0x8010, T);
        assert_eq!(field.get().unwrap(), 0);
        let changes = field.subscribe().unwrap();
        assert_eq!(
            changes.recv_timeout(T).unwrap(),
            0,
            "initial value on subscription"
        );
        assert_eq!(field.set(&42).unwrap(), 42);
        assert_eq!(changes.recv_timeout(T).unwrap(), 42);
        FieldSkeleton::<u32>::new(&server, 0x10).update(&7).unwrap();
        assert_eq!(changes.recv_timeout(T).unwrap(), 7);
        assert_eq!(field.get().unwrap(), 7);
        assert_eq!(
            client.call(0x11, &[1], T),
            Err(ComError::Remote(ReturnCode::MalformedMessage))
        );
    }

    #[test]
    fn reader_rejects_garbage_streams() {
        let mut r = MessageReader::new(&[0xFFu8; 32][..]);
        assert_eq!(r.read_message(), Err(ComError::InvalidLength));
        let mut r = MessageReader::new(&[0u8; 0][..]);
        assert_eq!(r.read_message(), Ok(None));
        let mut r = MessageReader::new(&[0x12u8, 0x34, 0, 0][..]);
        assert_eq!(r.read_message(), Err(ComError::Truncated));
    }
}
