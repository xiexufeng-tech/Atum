use super::rollout::MAX_LINE;
use serde_json::Value;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAX_BATCH: u64 = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Jsonl {
    pub(super) offset: u64,
    partial: Vec<u8>,
    skipping_line: bool,
}

impl Jsonl {
    pub(super) fn complete(&self) -> bool {
        !self.skipping_line && self.partial.is_empty()
    }

    // None tells the projection to reset after a truncation.
    pub(super) fn read(
        &mut self,
        path: &Path,
        mut apply: impl FnMut(Option<&Value>) -> bool,
    ) -> std::io::Result<(bool, bool)> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        let truncated = length < self.offset;
        if truncated {
            *self = Self::default();
            apply(None);
        }
        if length == self.offset {
            return Ok((truncated, false));
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut input = file.take(MAX_BATCH);
        let mut buf = [0; 16384];
        let mut changed = truncated;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            self.offset += n as u64;
            for part in buf[..n].split_inclusive(|b| *b == b'\n') {
                if !self.skipping_line {
                    if part.len() + self.partial.len() > MAX_LINE {
                        self.skipping_line = true;
                        self.partial.clear();
                    } else {
                        self.partial.extend_from_slice(part);
                    }
                }
                if part.ends_with(b"\n") {
                    if !self.skipping_line {
                        if let Ok(event) = serde_json::from_slice::<Value>(&self.partial) {
                            changed |= apply(Some(&event));
                        }
                    }
                    // A large attachment is exceptional. Release its backing buffer
                    // after the line instead of retaining it for the pane lifetime.
                    if self.partial.capacity() > MAX_BATCH as usize {
                        self.partial = Vec::new();
                    } else {
                        self.partial.clear();
                    }
                    self.skipping_line = false;
                }
            }
        }
        Ok((changed, self.offset < length))
    }
}
