//! Raw data stream (`ara::rds`, AUTOSAR AP R25-11).
//!
//! Unframed byte streams between a sensor and an application, for data that does not fit
//! service-oriented communication (camera, radar or lidar raw data). A [`RawDataStreamServer`]
//! waits for a client; both ends then read and write bytes on a [`RawDataStream`] with timeouts,
//! and either end can shut the stream down. Nothing is added to the bytes on the wire: framing,
//! if any, is the application's.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// Errors of a raw data stream.
#[derive(Debug)]
pub enum RdsError {
    /// The stream is not connected (never connected, or shut down).
    NotConnected,
    /// Nothing happened within the timeout.
    Timeout,
    /// The other end closed the stream.
    EndOfStream,
    /// An operating-system error.
    Io(io::Error),
}

impl fmt::Display for RdsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("raw data stream is not connected"),
            Self::Timeout => f.write_str("raw data stream timed out"),
            Self::EndOfStream => f.write_str("the other end closed the raw data stream"),
            Self::Io(e) => write!(f, "raw data stream I/O error: {e}"),
        }
    }
}

impl std::error::Error for RdsError {}

impl From<io::Error> for RdsError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Self::Timeout,
            io::ErrorKind::NotConnected => Self::NotConnected,
            io::ErrorKind::UnexpectedEof => Self::EndOfStream,
            _ => Self::Io(e),
        }
    }
}

/// Bytes moved by a stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Statistics {
    /// Bytes read.
    pub bytes_read: u64,
    /// Bytes written.
    pub bytes_written: u64,
}

/// One connected stream (either end).
#[derive(Debug)]
pub struct RawDataStream {
    stream: Option<TcpStream>,
    peer: SocketAddr,
    stats: Statistics,
}

impl RawDataStream {
    fn new(stream: TcpStream) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        Ok(Self {
            peer: stream.peer_addr()?,
            stream: Some(stream),
            stats: Statistics::default(),
        })
    }

    fn socket(&mut self) -> Result<&mut TcpStream, RdsError> {
        self.stream.as_mut().ok_or(RdsError::NotConnected)
    }

    /// The other end.
    #[must_use]
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Whether the stream is still usable.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// Bytes moved so far.
    #[must_use]
    pub fn statistics(&self) -> Statistics {
        self.stats
    }

    /// Reads up to `max` bytes, waiting up to `timeout` for the first byte (`ReadData`).
    pub fn read_data(&mut self, max: usize, timeout: Duration) -> Result<Vec<u8>, RdsError> {
        let socket = self.socket()?;
        socket.set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        let mut buf = vec![0u8; max];
        let n = socket.read(&mut buf)?;
        if n == 0 && max > 0 {
            self.stream = None;
            return Err(RdsError::EndOfStream);
        }
        buf.truncate(n);
        self.stats.bytes_read += n as u64;
        Ok(buf)
    }

    /// Reads exactly `len` bytes, waiting up to `timeout` in total.
    pub fn read_exact(&mut self, len: usize, timeout: Duration) -> Result<Vec<u8>, RdsError> {
        let deadline = Instant::now() + timeout;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(RdsError::Timeout);
            }
            out.extend(self.read_data(len - out.len(), left)?);
        }
        Ok(out)
    }

    /// Writes all of `data`, waiting up to `timeout` (`WriteData`).
    pub fn write_data(&mut self, data: &[u8], timeout: Duration) -> Result<(), RdsError> {
        let socket = self.socket()?;
        socket.set_write_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        socket.write_all(data)?;
        self.stats.bytes_written += data.len() as u64;
        Ok(())
    }

    /// Closes the stream in both directions (`Shutdown`); later calls fail with
    /// [`RdsError::NotConnected`].
    pub fn shutdown(&mut self) -> Result<(), RdsError> {
        let socket = self.stream.take().ok_or(RdsError::NotConnected)?;
        match socket.shutdown(Shutdown::Both) {
            Err(e) if e.kind() != io::ErrorKind::NotConnected => Err(e.into()),
            _ => Ok(()),
        }
    }
}

/// The sensor side: offers a stream and waits for a client.
#[derive(Debug)]
pub struct RawDataStreamServer {
    listener: TcpListener,
}

impl RawDataStreamServer {
    /// Listens on `addr`.
    pub fn bind(addr: impl ToSocketAddrs) -> Result<Self, RdsError> {
        Ok(Self {
            listener: TcpListener::bind(addr)?,
        })
    }

    /// The bound address.
    pub fn local_addr(&self) -> Result<SocketAddr, RdsError> {
        Ok(self.listener.local_addr()?)
    }

    /// Waits up to `timeout` for a client (`WaitForConnection`).
    pub fn wait_for_connection(&self, timeout: Duration) -> Result<RawDataStream, RdsError> {
        self.listener.set_nonblocking(true)?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    return Ok(RawDataStream::new(stream)?);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(RdsError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// The application side.
#[derive(Debug, Clone, Copy)]
pub struct RawDataStreamClient;

impl RawDataStreamClient {
    /// Connects to a server within `timeout` (`Connect`).
    pub fn connect(addr: SocketAddr, timeout: Duration) -> Result<RawDataStream, RdsError> {
        Ok(RawDataStream::new(TcpStream::connect_timeout(
            &addr, timeout,
        )?)?)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    const T: Duration = Duration::from_secs(2);

    #[test]
    fn bytes_flow_both_ways_unchanged() {
        let server = RawDataStreamServer::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let sensor = thread::spawn(move || {
            let mut s = server.wait_for_connection(T).unwrap();
            let frame: Vec<u8> = (0..=255).cycle().take(100_000).collect();
            s.write_data(&frame, T).unwrap();
            let ack = s.read_exact(3, T).unwrap();
            assert_eq!(ack, b"ack");
            s.statistics()
        });
        let mut app = RawDataStreamClient::connect(addr, T).unwrap();
        let frame = app.read_exact(100_000, T).unwrap();
        assert!(
            frame
                .iter()
                .enumerate()
                .all(|(i, &b)| u8::try_from(i % 256) == Ok(b))
        );
        app.write_data(b"ack", T).unwrap();
        let sensor_stats = sensor.join().unwrap();
        assert_eq!(
            sensor_stats,
            Statistics {
                bytes_read: 3,
                bytes_written: 100_000
            }
        );
        assert_eq!(app.statistics().bytes_read, 100_000);
    }

    #[test]
    fn timeouts_end_of_stream_and_shutdown() {
        let server = RawDataStreamServer::bind("127.0.0.1:0").unwrap();
        assert!(matches!(
            server.wait_for_connection(Duration::from_millis(20)),
            Err(RdsError::Timeout)
        ));
        let addr = server.local_addr().unwrap();
        let mut app = RawDataStreamClient::connect(addr, T).unwrap();
        let mut sensor = server.wait_for_connection(T).unwrap();
        assert!(matches!(
            app.read_data(10, Duration::from_millis(20)),
            Err(RdsError::Timeout)
        ));
        sensor.shutdown().unwrap();
        assert!(!sensor.is_connected());
        assert!(matches!(
            sensor.write_data(b"x", T),
            Err(RdsError::NotConnected)
        ));
        assert!(matches!(sensor.shutdown(), Err(RdsError::NotConnected)));
        assert!(matches!(app.read_data(10, T), Err(RdsError::EndOfStream)));
        assert!(matches!(app.read_data(10, T), Err(RdsError::NotConnected)));
        assert_eq!(app.peer(), addr);
    }
}
