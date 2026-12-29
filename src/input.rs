//! Require regular, stable inputs. Callers should supply immutable copies.
use crate::Unsupported;
use anyhow::{Context, Result, ensure};
use std::fs::{self, File, Metadata, OpenOptions};
use std::path::{Path, PathBuf};

pub struct Stamp {
    path: PathBuf,
    before: Metadata,
}

fn same(a: &Metadata, b: &Metadata) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (a.dev(), a.ino(), a.ctime(), a.ctime_nsec())
            != (b.dev(), b.ino(), b.ctime(), b.ctime_nsec())
        {
            return Ok(false);
        }
    }
    Ok(b.is_file() && a.len() == b.len() && a.modified()? == b.modified()?)
}

impl Stamp {
    pub fn check(&self) -> Result<()> {
        let current = fs::symlink_metadata(&self.path)
            .map_err(|_| Unsupported("input disappeared during verification".into()))?;
        ensure!(
            same(&self.before, &current)?,
            Unsupported("input changed during verification".into())
        );
        Ok(())
    }
    pub fn len(&self) -> u64 {
        self.before.len()
    }
}

pub fn open(path: &Path) -> Result<(File, Stamp)> {
    let before = fs::symlink_metadata(path).context("cannot inspect input file")?;
    ensure!(
        before.is_file(),
        "input must be a regular file, not a link or device"
    );
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = options.open(path).context("cannot open input file")?;
    ensure!(
        same(&before, &f.metadata()?)?,
        Unsupported("input replaced before open".into())
    );
    Ok((
        f,
        Stamp {
            path: path.to_path_buf(),
            before,
        },
    ))
}
