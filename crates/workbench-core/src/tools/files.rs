//! Local files for offline tests. The manager owns a dedicated `wordlists`
//! directory below the supplied app data directory. Imported files are private
//! and are published only after the copy completes. Built-ins are read-only.
//!
//! Operations are synchronous. Run imports and listing on a worker thread:
//! listing counts lines from disk to reflect external edits. Line readers
//! preserve arbitrary bytes, including empty lines and a final bare CR.

use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Cursor, Read, Write},
    path::{Path, PathBuf},
};

use crate::project::{create_private_new, publish_new};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Builtin {
    NumericBoundaries,
    TextBoundaries,
    CalendarDates,
}

impl Builtin {
    pub const ALL: [Self; 3] = [
        Self::NumericBoundaries,
        Self::TextBoundaries,
        Self::CalendarDates,
    ];

    fn data(self) -> &'static str {
        match self {
            Self::NumericBoundaries => include_str!("files/numbers.txt"),
            Self::TextBoundaries => include_str!("files/text.txt"),
            Self::CalendarDates => include_str!("files/dates.txt"),
        }
    }
}

/// Persist this identifier instead of an absolute path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileId {
    Builtin(Builtin),
    Imported(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub id: FileId,
    pub size: u64,
    pub lines: u64,
}

#[derive(Debug, Clone)]
pub struct FileManager {
    root: PathBuf,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn validate_name(name: &str) -> io::Result<()> {
    // Use the same names across platforms, including Windows devices and streams.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "AUX" | "NUL" | "PRN" | "CON" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s));
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with([' ', '.'])
        || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
        || device
    {
        return Err(invalid("expected a portable, non-hidden file name"));
    }
    Ok(())
}

fn regular(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_file() {
        return Err(invalid("expected a regular file"));
    }
    Ok(())
}

impl FileManager {
    pub fn new(app_data: impl AsRef<Path>) -> io::Result<Self> {
        let root = app_data.as_ref().join("wordlists");
        fs::create_dir_all(&root)?;
        if !root.symlink_metadata()?.is_dir() {
            return Err(invalid("expected a wordlists directory"));
        }
        Ok(Self {
            root: root.canonicalize()?,
        })
    }

    fn path(&self, name: &str) -> io::Result<PathBuf> {
        validate_name(name)?;
        Ok(self.root.join(name))
    }

    fn imported(&self, id: &FileId) -> io::Result<PathBuf> {
        let FileId::Imported(name) = id else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only built-in",
            ));
        };
        let path = self.path(name)?;
        regular(&path)?;
        Ok(path)
    }

    /// Imports a local regular file without changing the source or replacing an existing entry.
    pub fn import(&self, source: impl AsRef<Path>, name: &str) -> io::Result<FileInfo> {
        regular(source.as_ref())?;
        self.import_reader(File::open(source)?, name)
    }

    pub fn import_reader(&self, source: impl Read, name: &str) -> io::Result<FileInfo> {
        let dest = self.path(name)?;
        let temp = self
            .root
            .join(format!(".import-{:032x}", rand::random::<u128>()));
        let mut file = create_private_new(&temp)?;
        let result = (|| {
            let id = FileId::Imported(name.to_owned());
            let info = measure_and_copy(id, BufReader::new(source), &mut file)?;
            file.sync_all()?;
            drop(file);
            publish_new(&temp, &dest)?;
            Ok(info)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    pub fn rename(&self, id: &FileId, name: &str) -> io::Result<FileId> {
        let source = self.imported(id)?;
        let dest = self.path(name)?;
        if source != dest {
            publish_new(&source, &dest)?;
        }
        Ok(FileId::Imported(name.to_owned()))
    }

    pub fn delete(&self, id: &FileId) -> io::Result<()> {
        fs::remove_file(self.imported(id)?)
    }

    fn reader(&self, id: &FileId) -> io::Result<Box<dyn BufRead + Send>> {
        match id {
            FileId::Builtin(kind) => Ok(Box::new(Cursor::new(kind.data().as_bytes()))),
            FileId::Imported(_) => {
                let mut options = File::options();
                options.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                }
                let file = options.open(self.imported(id)?)?;
                if !file.metadata()?.is_file() {
                    return Err(invalid("expected a regular file"));
                }
                Ok(Box::new(BufReader::new(file)))
            }
        }
    }

    pub fn info(&self, id: &FileId) -> io::Result<FileInfo> {
        measure_and_copy(id.clone(), self.reader(id)?, io::sink())
    }

    /// Built-ins in declaration order followed by imported files in name order.
    pub fn list(&self) -> io::Result<Vec<FileInfo>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if let Ok(name) = entry.file_name().into_string()
                && validate_name(&name).is_ok()
                && entry.file_type()?.is_file()
            {
                names.push(name);
            }
        }
        names.sort();
        Builtin::ALL
            .into_iter()
            .map(FileId::Builtin)
            .chain(names.into_iter().map(FileId::Imported))
            .map(|id| self.info(&id))
            .collect()
    }

    /// Returns at most `max_bytes` original bytes, even for files without line breaks.
    pub fn preview(&self, id: &FileId, max_bytes: u64) -> io::Result<Vec<u8>> {
        let mut bytes = vec![];
        self.reader(id)?.take(max_bytes).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Streams one byte string at a time, stripping only LF and CRLF terminators.
    pub fn lines(
        &self,
        id: &FileId,
    ) -> io::Result<impl Iterator<Item = io::Result<Vec<u8>>> + Send + use<>> {
        let mut reader = self.reader(id)?;
        let mut failed = false;
        Ok(std::iter::from_fn(move || {
            if failed {
                return None;
            }
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => None,
                Ok(_) => {
                    if line.last() == Some(&b'\n') {
                        line.pop();
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                    }
                    Some(Ok(line))
                }
                Err(e) => {
                    failed = true;
                    Some(Err(e))
                }
            }
        }))
    }
}

fn measure_and_copy(
    id: FileId,
    mut reader: impl BufRead,
    mut output: impl Write,
) -> io::Result<FileInfo> {
    let (mut size, mut lines, mut unterminated) = (0, 0, false);
    loop {
        let bytes = reader.fill_buf()?;
        let n = bytes.len();
        if n == 0 {
            break;
        }
        output.write_all(bytes)?;
        size += n as u64;
        lines += bytes.iter().filter(|&&b| b == b'\n').count() as u64;
        unterminated = bytes.last() != Some(&b'\n');
        reader.consume(n);
    }
    Ok(FileInfo {
        id,
        size,
        lines: lines + u64::from(unterminated),
    })
}

#[cfg(test)]
mod tests;
