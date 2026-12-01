//! Client for the local `memoryd` JSON-lines protocol.
//!
//! Transports: `unix:/path/to/memoryd.sock` and `tcp:127.0.0.1:7331`.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::{MemoryError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    Tcp(String),
}

impl Endpoint {
    pub fn parse(value: &str) -> Result<Self> {
        #[cfg(unix)]
        if let Some(path) = value.strip_prefix("unix:") {
            return Ok(Endpoint::Unix(PathBuf::from(path)));
        }
        if let Some(addr) = value.strip_prefix("tcp:") {
            return Ok(Endpoint::Tcp(addr.to_string()));
        }
        #[cfg(unix)]
        {
            // Bare path is treated as a Unix socket.
            if !value.contains(':') {
                return Ok(Endpoint::Unix(PathBuf::from(value)));
            }
        }
        Err(MemoryError::InvalidIntent(format!(
            "endpoint must be unix:<path> or tcp:<host:port>: {value}"
        )))
    }

    #[cfg(unix)]
    pub fn unix(path: impl AsRef<Path>) -> Self {
        Endpoint::Unix(path.as_ref().to_path_buf())
    }

    pub fn tcp(addr: impl Into<String>) -> Self {
        Endpoint::Tcp(addr.into())
    }
}

enum Connection {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    Tcp(std::net::TcpStream),
}

impl Connection {
    fn connect(endpoint: &Endpoint) -> Result<Self> {
        match endpoint {
            #[cfg(unix)]
            Endpoint::Unix(path) => Ok(Connection::Unix(
                std::os::unix::net::UnixStream::connect(path).map_err(|err| {
                    MemoryError::Other(format!("connect {}: {err}", path.display()))
                })?,
            )),
            Endpoint::Tcp(addr) => Ok(Connection::Tcp(
                std::net::TcpStream::connect(addr)
                    .map_err(|err| MemoryError::Other(format!("connect {addr}: {err}")))?,
            )),
        }
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(stream) => stream.read(buf),
            Connection::Tcp(stream) => stream.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(stream) => stream.write(buf),
            Connection::Tcp(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(stream) => stream.flush(),
            Connection::Tcp(stream) => stream.flush(),
        }
    }
}

pub struct MemoryClient {
    endpoint: Endpoint,
    token: Option<String>,
}

impl MemoryClient {
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            token: std::env::var("HARNESS_MEMORY_AUTH_TOKEN").ok(),
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Send one request and return its `data` payload.
    pub fn call(&self, mut request: Value) -> Result<Value> {
        if let Some(token) = &self.token {
            if request.get("token").is_none() {
                request["token"] = Value::String(token.clone());
            }
        }
        let mut connection = Connection::connect(&self.endpoint)?;
        writeln!(connection, "{}", serde_json::to_string(&request)?)?;
        connection.flush()?;
        let mut line = String::new();
        BufReader::new(connection).read_line(&mut line)?;
        let response: Value = serde_json::from_str(&line)
            .map_err(|err| MemoryError::Other(format!("invalid memoryd response: {err}")))?;
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(response.get("data").cloned().unwrap_or(Value::Null))
        } else {
            let code = response
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("ERROR");
            let message = response
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("memoryd error");
            Err(MemoryError::Other(format!("{code}: {message}")))
        }
    }

    pub fn health(&self) -> Result<Value> {
        self.call(json!({"op": "health"}))
    }
}
