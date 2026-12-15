//! Private, line-framed protocol between one tab and its polkit child.
//! No application launcher, command strings or shared listening socket.
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

pub const MAX_TEXT: usize = 1024 * 1024;
const MAX_MESSAGE: u64 = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    List(PathBuf),
    Create(PathBuf, bool),
    Copy(PathBuf, PathBuf),
    Move(PathBuf, PathBuf),
    Delete(PathBuf),
    Read(PathBuf),
    Save(PathBuf, String, String),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Ready,
    Listing(PathBuf, Vec<(String, bool)>),
    Text(PathBuf, String),
    Done,
}

pub type Response = Result<Reply, String>;

pub fn send(mut out: impl Write, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() as u64 >= MAX_MESSAGE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    out.write_all(&bytes)?;
    out.write_all(b"\n")?;
    out.flush()
}

pub fn receive<T: serde::de::DeserializeOwned>(input: impl BufRead) -> io::Result<T> {
    let mut bytes = Vec::new();
    input.take(MAX_MESSAGE).read_until(b'\n', &mut bytes)?;
    if bytes.last() != Some(&b'\n') {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}
