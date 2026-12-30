//! Bounded framing and full-duplex transport for guest TLS connections.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

use serde_json::Value;

const MAX_FRAME: usize = 1024 * 1024;
const BUFFER_LIMIT: usize = 64 * 1024;

pub(super) fn write_frame(stream: &mut impl Write, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > MAX_FRAME { return Err(io::ErrorKind::InvalidData.into()); }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()
}

pub(super) fn read_frame(stream: &mut impl Read) -> io::Result<Value> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header)?;
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > MAX_FRAME { return Err(io::ErrorKind::InvalidData.into()); }
    let mut bytes = vec![0u8; size];
    stream.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn retry(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted)
}

/// Forwards encrypted bytes and a plaintext loopback game socket concurrently.
/// The optional validator closes an established channel on session revocation.
pub(super) fn pump<F>(
    mut tls: rustls::Connection,
    mut network: TcpStream,
    mut game: TcpStream,
    running: Arc<AtomicBool>,
    mut validate: F,
) -> io::Result<()>
where
    F: FnMut() -> Result<(), String>,
{
    network.set_nonblocking(true)?;
    game.set_nonblocking(true)?;
    let mut to_game = Vec::new();
    let mut written = 0usize;
    let mut game_eof = false;
    let mut tls_eof = false;
    let mut game_write_closed = false;
    let mut next_check = Instant::now() + Duration::from_secs(2);
    let mut buffer = [0u8; 16 * 1024];
    while running.load(Ordering::Acquire) {
        if Instant::now() >= next_check {
            validate().map_err(io::Error::other)?;
            next_check = Instant::now() + Duration::from_secs(2);
        }
        let mut progress = false;
        if !tls_eof && to_game.len().saturating_sub(written) < BUFFER_LIMIT {
            match tls.read_tls(&mut network) {
                Ok(0) => { tls_eof = true; progress = true; }
                Ok(_) => {
                    let state = tls.process_new_packets().map_err(io::Error::other)?;
                    if state.peer_has_closed() { tls_eof = true; }
                    progress = true;
                }
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error),
            }
        }
        while to_game.len().saturating_sub(written) < BUFFER_LIMIT {
            match tls.reader().read(&mut buffer) {
                Ok(0) => { tls_eof = true; break; }
                Ok(count) => {
                    if written != 0 { to_game.drain(..written); written = 0; }
                    to_game.extend_from_slice(&buffer[..count]);
                    progress = true;
                }
                Err(error) if retry(&error) => break,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => { tls_eof = true; break; }
                Err(error) => return Err(error),
            }
        }
        while written < to_game.len() {
            match game.write(&to_game[written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => { written += count; progress = true; }
                Err(error) if retry(&error) => break,
                Err(error) => return Err(error),
            }
        }
        if written == to_game.len() { to_game.clear(); written = 0; }
        if tls_eof && to_game.is_empty() && !game_write_closed {
            game.shutdown(Shutdown::Write)?;
            game_write_closed = true;
        }
        if !game_eof && !tls.wants_write() {
            match game.read(&mut buffer) {
                Ok(0) => { game_eof = true; tls.send_close_notify(); progress = true; }
                Ok(count) => { tls.writer().write_all(&buffer[..count])?; progress = true; }
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error),
            }
        }
        while tls.wants_write() {
            match tls.write_tls(&mut network) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(_) => progress = true,
                Err(error) if retry(&error) => break,
                Err(error) => return Err(error),
            }
        }
        if game_eof && tls_eof && !tls.wants_write() && to_game.is_empty() { break; }
        if !progress { std::thread::sleep(Duration::from_millis(3)); }
    }
    let _ = game.shutdown(Shutdown::Both);
    let _ = network.shutdown(Shutdown::Both);
    Ok(())
}
