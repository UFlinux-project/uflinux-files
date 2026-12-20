//! Private names-only snapshot. Walk order is a fast path, never an identity:
//! unmatched paths are paired across insertions and reordering. Large changes
//! or a very different enumeration order fall back to a bulk crawl.
use crate::{IndexConfig, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use ufm_index::{IndexHandle, Record};

type Row = (String, i64, i64, bool, bool);
fn row(record: &Record) -> Row {
    (
        record.path.clone(),
        record.size,
        record.modified,
        record.hidden,
        record.kind == ufm_index::Kind::Directory,
    )
}

fn charge(record: &Record) -> usize {
    2 * record.path.len()
        + record.parent.len()
        + record.name.len()
        + record.mime.as_ref().map_or(0, String::len)
        + std::mem::size_of::<Record>()
}

fn identity(config: &IndexConfig) -> Result<Vec<u8>> {
    let roots = config
        .roots
        .iter()
        .map(|root| {
            let m = root.path.metadata()?;
            Ok((m.dev(), m.ino()))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(serde_json::to_vec(&(config, roots))?)
}

struct Snapshot {
    path: PathBuf,
    file: BufWriter<NamedTempFile>,
}
impl Snapshot {
    fn new(path: &Path) -> Result<Self> {
        let file = NamedTempFile::new_in(path.parent().expect("inventory under cache"))?;
        Ok(Self {
            path: path.to_owned(),
            file: BufWriter::new(file),
        })
    }

    fn append(&mut self, line: &[u8]) -> Result<()> {
        self.file.write_all(line)?;
        Ok(())
    }

    fn publish(mut self, files: &IndexHandle, hash: Sha256) -> Result<()> {
        self.file.flush()?;
        let temp = self.file.into_inner().map_err(|e| e.into_error())?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path).map_err(|e| e.error)?;
        let state = (files.status().opstamp, hash.finalize().to_vec());
        ufm_core::atomic::write_json(&self.path.with_extension("state"), &state)
    }
}

pub struct Inventory {
    path: PathBuf,
    signature: Vec<u8>,
    hash: Sha256,
    next_hash: Sha256,
    next: Option<Snapshot>,
    previous: Option<BufReader<File>>,
    expected: Vec<u8>,
    offset: u64,
    old: BTreeMap<String, Row>,
    pub updates: BTreeMap<String, Record>,
    pub removals: Vec<String>,
    bytes: usize,
}

impl Inventory {
    pub fn start(
        stamp: &Path,
        config: &IndexConfig,
        compare: Option<&IndexHandle>,
    ) -> Result<Self> {
        let path = stamp.with_file_name("names-v1.rows");
        let signature = identity(config)?;
        let mut hash = Sha256::new();
        hash.update(&signature);
        let mut previous = None;
        let mut expected = Vec::new();
        let mut next = None;
        if let Some(files) = compare {
            let (opstamp, digest): (u64, Vec<u8>) =
                ufm_core::atomic::read_json(&path.with_extension("state"))?;
            if opstamp != files.status().opstamp || digest.len() != 32 {
                return Err(crate::Error::Search("inventory expired".into()));
            }
            previous = Some(BufReader::new(File::open(&path)?));
            expected = digest;
        } else {
            next = Some(Snapshot::new(&path)?);
        }
        Ok(Self {
            path,
            signature,
            next_hash: hash.clone(),
            hash,
            next,
            previous,
            expected,
            offset: 0,
            old: BTreeMap::new(),
            updates: BTreeMap::new(),
            removals: Vec::new(),
            bytes: 0,
        })
    }

    fn previous_row(&mut self) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        if let Some(reader) = &mut self.previous {
            reader.take(64 * 1024).read_until(b'\n', &mut data)?;
            self.hash.update(&data);
        }
        Ok(data)
    }

    // Avoid even a temporary copy when the whole walk is unchanged.
    fn begin_change(&mut self) -> Result<()> {
        if self.next.is_none() {
            let mut next = Snapshot::new(&self.path)?;
            let mut prefix = File::open(&self.path)?.take(self.offset);
            std::io::copy(&mut prefix, &mut next.file)?;
            self.next = Some(next);
        }
        Ok(())
    }

    fn bounded(&self) -> bool {
        self.old.len() + self.updates.len() <= 512 && self.bytes <= 1024 * 1024
    }

    fn take_old(&mut self, data: &[u8]) -> Result<()> {
        if !data.is_empty() {
            let was: Row = serde_json::from_slice(data)?;
            if self.updates.get(&was.0).is_some_and(|r| row(r) == was) {
                if let Some(record) = self.updates.remove(&was.0) {
                    self.bytes -= charge(&record);
                }
            } else if !self.updates.contains_key(&was.0) {
                self.bytes += 2 * was.0.len() + std::mem::size_of::<Row>();
                self.old.insert(was.0.clone(), was);
            }
        }
        Ok(())
    }

    pub fn push(&mut self, record: Record) -> Result<()> {
        let current = row(&record);
        let mut line = serde_json::to_vec(&current)?;
        line.push(b'\n');
        if self.previous.is_some() {
            let data = self.previous_row()?;
            if data != line {
                self.begin_change()?;
                self.take_old(&data)?;
                let prior = self.old.remove(&current.0);
                if let Some(old) = &prior {
                    self.bytes -= 2 * old.0.len() + std::mem::size_of::<Row>();
                }
                if prior.as_ref() != Some(&current) {
                    self.bytes += charge(&record);
                    self.updates.insert(record.path.clone(), record);
                }

                if !self.bounded() {
                    return Err(crate::Error::Search("bulk change".into()));
                }
            }
        }
        self.next_hash.update(&line);
        self.offset += line.len() as u64;
        if let Some(next) = &mut self.next {
            next.append(&line)?;
        }
        Ok(())
    }

    pub fn finish_comparison(&mut self, config: &IndexConfig) -> Result<bool> {
        loop {
            let data = self.previous_row()?;
            if data.is_empty() {
                break;
            }
            self.begin_change()?;

            self.take_old(&data)?;
            if !self.bounded() {
                return Ok(false);
            }
        }
        self.removals = std::mem::take(&mut self.old).into_keys().collect();
        Ok(self.hash.clone().finalize().as_slice() == self.expected
            && self.signature == identity(config)?)
    }

    pub fn publish(self, config: &IndexConfig, files: &IndexHandle) -> Result<()> {
        if let Some(next) = self.next {
            if self.signature != identity(config)? {
                return Err(crate::Error::Search("roots changed".into()));
            }
            next.publish(files, self.next_hash)?;
        }
        Ok(())
    }
}
