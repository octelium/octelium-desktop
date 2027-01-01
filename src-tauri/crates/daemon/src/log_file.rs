use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

pub struct LogFile {
    path: PathBuf,
    file: Option<File>,
    len: u64,
    max_len: u64,
}

impl LogFile {
    pub fn open(path: PathBuf, max_len: u64) -> io::Result<Self> {
        let mut ret = Self {
            path,
            file: None,
            len: 0,
            max_len,
        };
        ret.reopen()?;

        Ok(ret)
    }

    fn reopen(&mut self) -> io::Result<&mut File> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.len = file.metadata()?.len();

        Ok(self.file.insert(file))
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;

        if std::fs::rename(&self.path, self.path.with_extension("log.old")).is_err() {
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&self.path)?;
        }

        Ok(())
    }
}

impl Write for LogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.len > 0 && self.len + buf.len() as u64 > self.max_len {
            self.rotate()?;
        }

        let file = match &mut self.file {
            Some(ret) => ret,
            None => self.reopen()?,
        };

        let ret = file.write(buf)?;
        self.len += ret as u64;

        Ok(ret)
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some(itm) => itm.flush(),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_log_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        let old_path = dir.path().join("daemon.log.old");
        let open = || LogFile::open(path.clone(), 8).unwrap();
        let read = |path| std::fs::read_to_string(path).unwrap();

        let mut file = open();
        file.write_all(b"1111").unwrap();
        file.write_all(b"2222").unwrap();
        assert_eq!(read(&path), "11112222");
        assert!(!old_path.exists());

        file.write_all(b"3333").unwrap();
        assert_eq!(read(&path), "3333");
        assert_eq!(read(&old_path), "11112222");
        drop(file);

        let mut file = open();
        file.write_all(b"4444").unwrap();
        file.write_all(b"5555").unwrap();
        file.flush().unwrap();
        assert_eq!(read(&path), "5555");
        assert_eq!(read(&old_path), "33334444");

        file.write_all(b"666666666666").unwrap();
        assert_eq!(read(&path), "666666666666");
        assert_eq!(read(&old_path), "5555");

        std::fs::remove_file(&old_path).unwrap();
        std::fs::create_dir(&old_path).unwrap();
        file.write_all(b"7777").unwrap();
        assert_eq!(read(&path), "7777");
    }
}
