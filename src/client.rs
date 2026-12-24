//! Asking rustysd, for systemctl.

use crate::control::{self, Reply, Request};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// Where rustysd is, unless `RUSTYSD_RUNTIME_DIR` says otherwise.
pub fn runtime_directory() -> PathBuf {
    std::env::var_os("RUSTYSD_RUNTIME_DIR")
        .map_or_else(|| PathBuf::from("/run/rustysd"), PathBuf::from)
}

pub fn ask(runtime: &Path, request: &Request) -> io::Result<Reply> {
    let mut stream = UnixStream::connect(runtime.join(control::SOCKET))?;
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer)?;
    if answer.is_empty() {
        let text = "rustysd ended before it answered";
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, text));
    }
    Ok(serde_json::from_str(&answer)?)
}
