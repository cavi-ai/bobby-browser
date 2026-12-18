//! Whole-line append shared by local decision and proxy diagnostic stores.
use std::{
    fs::OpenOptions,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, Instant},
};

use serde::Serialize;

/// A bounded JSONL record with its terminator already attached.
pub struct CorpusLine(Vec<u8>);

impl CorpusLine {
    pub const LIMIT: usize = 16 * 1024 * 1024;

    pub fn encode(value: &impl Serialize) -> io::Result<Self> {
        struct Limited(Vec<u8>);
        impl Write for Limited {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes.len() >= CorpusLine::LIMIT - self.0.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "corpus row too large",
                    ));
                }
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut row = Limited(Vec::new());
        serde_json::to_writer(&mut row, value)?;
        row.0.push(b'\n');
        Ok(Self(row.0))
    }

    pub fn buffered_bytes(&self) -> usize {
        self.0.capacity()
    }

    /// An OS lock serializes writers even when separate runtimes use the
    /// same directory. A stuck peer cannot hold up a proposal indefinitely.
    pub fn append(&self, path: &Path) -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.create(true).read(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error.into()),
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        // Never splice a new decision onto an interrupted write.
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut tail = [0];
            file.read_exact(&mut tail)?;
            if tail[0] != b'\n' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incomplete corpus tail",
                ));
            }
        }
        file.write_all(&self.0)
    }
}
