//! The oracle: an independent record of what the engine actually promised.
//!
//! A crash harness is only as good as its notion of ground truth, and the
//! engine cannot be its own witness. So the workload keeps this log outside the
//! data directory, fsynced at every step.
//!
//! Each operation is bracketed:
//!
//! ```text
//! BEG <id> PUT <name> <size> <hash>
//! END <id>
//! ```
//!
//! The bracket is what makes the log usable after a kill. An operation with both
//! records definitely completed, and the engine is held to it. An operation with
//! only a `BEG` was in flight when the process died, so its outcome is genuinely
//! unknown and enforcing either answer would be wrong. Recording only after the
//! fact would collapse that distinction and produce false violations.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use lg_core::Blake3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Put {
        name: String,
        size: u64,
        hash: Blake3,
    },
    Delete {
        name: String,
    },
}

impl Op {
    pub fn name(&self) -> &str {
        match self {
            Op::Put { name, .. } | Op::Delete { name } => name,
        }
    }
}

/// One attempted operation, and whether it was seen through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub id: u64,
    pub op: Op,
    /// False when the process died between starting the operation and recording
    /// that it finished.
    pub completed: bool,
    /// The process died during this operation and another one carried on. Its
    /// outcome stays unknown, unless a later operation settles it.
    pub abandoned: bool,
}

pub struct AckLog {
    file: File,
    next_id: u64,
}

impl AckLog {
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        file.sync_all()?;
        Ok(AckLog { file, next_id: 0 })
    }

    /// Continue the log of a process that died.
    pub fn resume(path: &Path) -> io::Result<Self> {
        let next_id = Self::read(path)?.last().map_or(0, |last| last.id + 1);
        let file = OpenOptions::new().append(true).open(path)?;
        let mut log = AckLog { file, next_id };
        log.write_durable("KILLED\n")?;
        Ok(log)
    }

    /// Announce an operation about to be attempted. Durable before it returns.
    pub fn begin(&mut self, op: &Op) -> io::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;

        let line = match op {
            Op::Put { name, size, hash } => {
                format!("BEG\t{id}\tPUT\t{name}\t{size}\t{}\n", hash.to_hex())
            }
            Op::Delete { name } => format!("BEG\t{id}\tDEL\t{name}\n"),
        };
        self.write_durable(&line)?;
        Ok(id)
    }

    /// Record that the engine returned success. Durable before it returns.
    pub fn end(&mut self, id: u64) -> io::Result<()> {
        self.write_durable(&format!("END\t{id}\n"))
    }

    fn write_durable(&mut self, line: &str) -> io::Result<()> {
        self.file.write_all(line.as_bytes())?;
        self.file.sync_all()
    }

    /// Read the log back, tolerating a torn final line.
    ///
    /// The log is fsynced per line, but a kill can still land mid-write, so a
    /// trailing fragment is expected rather than exceptional.
    pub fn read(path: &Path) -> io::Result<Vec<Attempt>> {
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let text = String::from_utf8_lossy(&raw);

        let mut lines: Vec<&str> = text.split('\n').collect();
        // A file not ending in a newline has a partial last line. Drop it.
        lines.pop();

        let mut attempts: Vec<Attempt> = Vec::new();
        for line in lines {
            let fields: Vec<&str> = line.split('\t').collect();
            match fields.as_slice() {
                ["BEG", id, "PUT", name, size, hash] => {
                    let (Ok(id), Ok(size), Some(hash)) =
                        (id.parse(), size.parse(), Blake3::from_hex(hash))
                    else {
                        continue;
                    };
                    attempts.push(Attempt {
                        id,
                        op: Op::Put {
                            name: (*name).to_string(),
                            size,
                            hash,
                        },
                        completed: false,
                        abandoned: false,
                    });
                }
                ["BEG", id, "DEL", name] => {
                    let Ok(id) = id.parse() else { continue };
                    attempts.push(Attempt {
                        id,
                        op: Op::Delete {
                            name: (*name).to_string(),
                        },
                        completed: false,
                        abandoned: false,
                    });
                }
                ["END", id] => {
                    let Ok(id) = id.parse::<u64>() else { continue };
                    if let Some(attempt) = attempts.iter_mut().find(|a| a.id == id) {
                        attempt.completed = true;
                    }
                }
                ["KILLED"] => {
                    for attempt in attempts.iter_mut().filter(|a| !a.completed) {
                        attempt.abandoned = true;
                    }
                }
                _ => {}
            }
        }
        Ok(attempts)
    }
}
