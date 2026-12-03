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
    #[cfg(unix)]
    identity: Option<(u64, u64)>,
    modified: Option<std::time::SystemTime>,
}

impl Jsonl {
    pub(super) fn complete(&self) -> bool {
        !self.skipping_line && self.partial.is_empty()
    }

    // None tells the projection to reset when the provider rewrites its transcript.
    pub(super) fn read(
        &mut self,
        path: &Path,
        mut apply: impl FnMut(Option<&Value>) -> bool,
    ) -> std::io::Result<(bool, bool)> {
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        let length = meta.len();
        let modified = meta.modified().ok();
        let mut rewritten = length < self.offset
            || (self.offset != 0 && length == self.offset && self.modified != modified);
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            let identity = (meta.dev(), meta.ino());
            rewritten |= self.identity.is_some_and(|old| old != identity);
            identity
        };
        if rewritten {
            *self = Self::default();
            apply(None);
        }
        self.modified = modified;
        #[cfg(unix)]
        {
            self.identity = Some(identity);
        }
        if length == self.offset {
            return Ok((rewritten, false));
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut input = file.take(MAX_BATCH);
        let mut buf = [0; 16384];
        let mut changed = rewritten;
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
