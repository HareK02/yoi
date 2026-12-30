//! Capture stopped SQLite files without a SQLite open on the source paths.
//! The operator must exclude every writer (including across the PG commit).
//! File observations detect changes, not liveness or the provenance of missing files.

use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, BufReader, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

const SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

fn reject(reason: &str) -> Error {
    Error::Config(reason.into())
}

pub(crate) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

pub(crate) fn require_absent(path: &Path, reason: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(reject(reason)),
    }
}

pub(crate) fn require_no_sidecars(path: &Path) -> Result<()> {
    for suffix in SUFFIXES {
        require_absent(
            &sidecar(path, suffix),
            "SQLite archive must not have journal sidecars",
        )?;
    }
    Ok(())
}

fn raw_open(path: &Path) -> Result<File> {
    // O_NONBLOCK also avoids blocking on a FIFO substituted before open.
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    #[cfg(target_os = "linux")]
    let flags = flags | libc::O_NOATIME;
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?)
}

fn create_private_copy(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[derive(PartialEq, Eq)]
enum Journal {
    Rollback,
    Wal,
}

fn sqlite_header(mut file: impl Read) -> Result<(Journal, usize)> {
    let mut header = [0; 100];
    file.read_exact(&mut header)
        .map_err(|_| reject("cannot read SQLite database header"))?;
    if &header[..16] != b"SQLite format 3\0" {
        return Err(reject("invalid SQLite database header"));
    }
    let journal = match (header[18], header[19]) {
        (1, 1) => Journal::Rollback,
        (2, 2) => Journal::Wal,
        _ => return Err(reject("unsupported SQLite read/write journal versions")),
    };
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536,
        size => usize::from(size),
    };
    if page_size < 512 || !page_size.is_power_of_two() {
        return Err(reject("invalid SQLite database page size"));
    }
    Ok((journal, page_size))
}

// Guard the existing library archive APIs too. Opening a WAL database in
// SQLite READ_ONLY mode alone can create WAL/SHM before the first query.
pub(crate) fn require_rollback_header(path: &Path) -> Result<()> {
    let file = raw_open(path)?;
    if !file.metadata()?.is_file() || sqlite_header(file)?.0 != Journal::Rollback {
        return Err(reject(
            "expected a standalone SQLite rollback-journal archive (DELETE, not WAL)",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn checked(m: &Metadata) -> Result<Self> {
        if !m.is_file() {
            return Err(reject(
                "expected regular SQLite source files, not links or special files",
            ));
        }
        if m.nlink() != 1 {
            // Journals are named for the path, not the inode. An alias can
            // hide committed WAL frames that are adjacent to another name.
            return Err(reject(
                "expected SQLite source files with exactly one hard link",
            ));
        }
        Ok(Self {
            device: m.dev(),
            inode: m.ino(),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }
}

fn observe(path: &Path) -> Result<Option<Stamp>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Stamp::checked(&m).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

struct Observed {
    path: PathBuf,
    stamp: Option<Stamp>,
    digest: Option<[u8; 32]>,
}

impl Observed {
    fn new(path: PathBuf) -> Result<Self> {
        Ok(Self {
            stamp: observe(&path)?,
            path,
            digest: None,
        })
    }

    fn check_stamp(&self) -> Result<()> {
        if observe(&self.path)? != self.stamp {
            return Err(reject(
                "SQLite source or sidecar changed during offline import",
            ));
        }
        Ok(())
    }

    fn stream(&self, mut output: impl Write) -> Result<Option<[u8; 32]>> {
        self.check_stamp()?;
        let Some(stamp) = &self.stamp else {
            return Ok(None);
        };
        let mut file = raw_open(&self.path)?;
        if &Stamp::checked(&file.metadata()?)? != stamp {
            return Err(reject(
                "SQLite source file was replaced during offline import",
            ));
        }
        let mut hash = Sha256::new();
        let mut left = stamp.size;
        let mut buffer = vec![0; 64 * 1024];
        while left != 0 {
            let size = left.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..size])?;
            output.write_all(&buffer[..size])?;
            hash.update(&buffer[..size]);
            left -= size as u64;
        }
        if file.read(&mut buffer[..1])? != 0 || &Stamp::checked(&file.metadata()?)? != stamp {
            return Err(reject("SQLite source file changed while being read"));
        }
        self.check_stamp()?;
        Ok(Some(hash.finalize().into()))
    }
}

pub(crate) struct SealedCopy {
    _temp: tempfile::TempDir,
    source: PathBuf,
    files: [Observed; 4],
    archive: PathBuf,
}

impl SealedCopy {
    pub(crate) fn capture(path: &Path, archive_only: bool) -> Result<Self> {
        #[cfg(not(target_os = "linux"))]
        if !archive_only {
            return Err(reject(
                "import-sqlite --source requires Linux no-atime file opens",
            ));
        }
        // Select the actual parent and every sidecar in that one directory.
        // Reject symlinks including ancestor symlinks, not a redirected DB.
        let source = std::path::absolute(path)?;
        if source.canonicalize()? != source {
            return Err(reject(
                "SQLite input must not traverse symlinks or parent components",
            ));
        }
        let mut files = [
            Observed::new(source.clone())?,
            Observed::new(sidecar(&source, "-wal"))?,
            Observed::new(sidecar(&source, "-shm"))?,
            Observed::new(sidecar(&source, "-journal"))?,
        ];
        if files[0].stamp.is_none() {
            return Err(reject("SQLite input file is missing"));
        }
        if archive_only {
            require_no_sidecars(&source)?;
        }
        if files[3].stamp.is_some() {
            return Err(reject(
                "SQLite rollback journal is present; offline recovery is required",
            ));
        }
        let temp = tempfile::Builder::new()
            .prefix("yoi-sqlite-import-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let archive = temp.path().join("catalog.db");
        files[0].digest = files[0].stream(create_private_copy(&archive)?)?;
        let (journal, page_size) = sqlite_header(File::open(&archive)?)?;
        if journal == Journal::Wal && archive_only {
            return Err(reject(
                "expected a standalone SQLite rollback-journal archive (DELETE, not WAL)",
            ));
        }
        let wal = sidecar(&archive, "-wal");
        let have_wal = files[1].stamp.is_some();
        let have_shm = files[2].stamp.is_some();
        if journal == Journal::Rollback && (have_wal || have_shm) || have_shm && !have_wal {
            return Err(reject("SQLite header and WAL/SHM inventory disagree"));
        }
        if have_wal {
            files[1].digest = files[1].stream(create_private_copy(&wal)?)?;
        }
        // Ignore the cached index for reconstruction but compare its original
        // bytes. Never let SQLite create or rebuild the original index.
        let index = temp.path().join("index-evidence");
        if have_shm {
            files[2].digest = files[2].stream(create_private_copy(&index)?)?;
        }
        let copy = Self {
            _temp: temp,
            source,
            files,
            archive,
        };
        copy.check_stamps()?;
        if journal == Journal::Wal {
            let committed_frames = if have_wal {
                wal_commits(&wal, page_size, have_shm.then_some(index.as_path()))?
            } else {
                0
            };
            let private =
                Connection::open_with_flags(&copy.archive, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            private.busy_timeout(std::time::Duration::ZERO)?;
            let (busy, frames, written): (i64, i64, i64) =
                private.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            if busy != 0 || frames.max(0) != committed_frames || written != frames {
                return Err(reject(
                    "private SQLite recovery did not apply the verified WAL commit prefix",
                ));
            }
            let mode: String = private.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
            if mode != "delete" {
                return Err(reject("private SQLite copy could not be sealed"));
            }
            private.close().map_err(|(_, e)| e)?;
        }
        require_no_sidecars(&copy.archive)?;
        Ok(copy)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.archive
    }
    pub(crate) fn original(&self) -> &Path {
        &self.source
    }
    pub(crate) fn device_inode(&self) -> (u64, u64) {
        let main = self.files[0].stamp.as_ref().expect("required source");
        (main.device, main.inode)
    }

    pub(crate) fn read_sealed(&self) -> Result<Connection> {
        Ok(Connection::open_with_flags(
            &self.archive,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)
    }

    pub(crate) fn recheck(&self) -> Result<()> {
        for observed in &self.files {
            if observed.stream(io::sink())? != observed.digest {
                return Err(reject("SQLite source bytes changed during offline import"));
            }
        }
        self.check_stamps()
    }

    fn check_stamps(&self) -> Result<()> {
        if self.source.canonicalize()? != self.source {
            return Err(reject("SQLite source path changed during offline import"));
        }
        self.files.iter().try_for_each(Observed::check_stamp)
    }
}

// SQLite normally stops at the first invalid frame. A migration cannot silently
// decide whether a truncated, corrupt or recycled tail contained a commit.
// Validate structure/rolling checksums first; SQLite still applies the pages.
struct IndexCommit {
    frame: u64,
    database_pages: u32,
    sum: [u32; 2],
    salt: [u8; 8],
}

fn index_commit(path: &Path) -> Result<Option<IndexCommit>> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Ok(None);
    }
    let bad = || reject("SQLite WAL index is incomplete or disagrees with the journal");
    let mut headers = [0; 96];
    file.read_exact(&mut headers).map_err(|_| bad())?;
    let (first, second) = headers.split_at(48);
    if first != second {
        return Err(bad());
    }
    if first.iter().all(|b| *b == 0) {
        return Ok(None);
    }
    let native = |i| u32::from_ne_bytes(first[i..i + 4].try_into().expect("WAL index word"));
    let mut sum = [0, 0];
    wal_checksum(&first[..40], cfg!(target_endian = "little"), &mut sum);
    if native(0) != 3_007_000 || first[12] != 1 || sum != [native(40), native(44)] {
        return Err(bad());
    }
    let frame = u64::from(native(16));
    Ok((frame != 0).then(|| IndexCommit {
        frame,
        database_pages: native(20),
        sum: [native(24), native(28)],
        salt: first[32..40].try_into().expect("WAL salt"),
    }))
}

fn wal_commits(path: &Path, page_size: usize, index: Option<&Path>) -> Result<i64> {
    let bad =
        || reject("unsupported or ambiguous SQLite WAL (incomplete, corrupt, or recycled frames)");
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let index = index.map(index_commit).transpose()?.flatten();
    if size == 0 {
        return if index.is_none() { Ok(0) } else { Err(bad()) };
    }
    let frame_size = 24 + page_size;
    if size < 32 || !(size - 32).is_multiple_of(frame_size as u64) {
        return Err(bad());
    }
    let mut input = BufReader::new(file);
    let mut header = [0; 32];
    input.read_exact(&mut header)?;
    let little = match be_word(&header[..4]) {
        0x377f0682 => true,
        0x377f0683 => false,
        _ => return Err(bad()),
    };
    if be_word(&header[4..8]) != 3_007_000 || be_word(&header[8..12]) as usize != page_size {
        return Err(bad());
    }
    let mut sum = [0, 0];
    wal_checksum(&header[..24], little, &mut sum);
    if sum != [be_word(&header[24..28]), be_word(&header[28..32])] {
        return Err(bad());
    }
    let count = (size - 32) / frame_size as u64;
    if count > i32::MAX as u64
        || index
            .as_ref()
            .is_some_and(|i| i.frame > count || i.salt != header[16..24])
    {
        return Err(bad());
    }
    let mut frame = vec![0; frame_size];
    let mut committed = 0;
    for number in 1..=count {
        input.read_exact(&mut frame)?;
        if be_word(&frame[..4]) == 0 || frame[8..16] != header[16..24] {
            return Err(bad());
        }
        wal_checksum(&frame[..8], little, &mut sum);
        wal_checksum(&frame[24..], little, &mut sum);
        if sum != [be_word(&frame[16..20]), be_word(&frame[20..24])] {
            return Err(bad());
        }
        let pages = be_word(&frame[4..8]);
        if let Some(i) = &index
            && i.frame == number
            && (pages == 0 || pages != i.database_pages || sum != i.sum)
        {
            return Err(bad());
        }
        if pages != 0 {
            committed = number as i64;
        }
    }
    Ok(committed)
}

fn be_word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("WAL word"))
}

fn wal_checksum(bytes: &[u8], little: bool, sum: &mut [u32; 2]) {
    let word = |bytes: &[u8]| {
        let bytes = bytes.try_into().expect("WAL checksum word");
        if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        }
    };
    for pair in bytes.chunks_exact(8) {
        sum[0] = sum[0].wrapping_add(word(&pair[..4])).wrapping_add(sum[1]);
        sum[1] = sum[1].wrapping_add(word(&pair[4..])).wrapping_add(sum[0]);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn stopped_wal(path: &Path) {
        let db = Connection::open(path).unwrap();
        db.execute_batch("CREATE TABLE fixture (value INTEGER); PRAGMA journal_mode=WAL;")
            .unwrap();
        db.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        db.execute_batch("PRAGMA wal_autocheckpoint=0; INSERT INTO fixture VALUES (42);")
            .unwrap();
        db.close().unwrap();
        assert!(sidecar(path, "-wal").is_file());
        assert!(sidecar(path, "-shm").is_file());
    }

    fn assert_link_error<T>(result: Result<T>) {
        let Some(Error::Config(message)) = result.err() else {
            panic!("expected a single-link refusal");
        };
        assert!(message.contains("exactly one hard link"), "{message}");
    }

    #[test]
    fn rejects_wal_source_links_at_capture_and_recheck() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        // Owner-ledger capture uses the same path, WAL and SHM checks.
        let source = root.join(".owner.sqlite");
        stopped_wal(&source);
        let alias = root.join("alias.sqlite");
        for suffix in ["", "-wal", "-shm"] {
            let copy = SealedCopy::capture(&source, false).unwrap();
            copy.recheck().unwrap();
            fs::hard_link(sidecar(&source, suffix), &alias).unwrap();
            if suffix.is_empty() {
                assert_link_error(SealedCopy::capture(&alias, false));
            }
            assert_link_error(SealedCopy::capture(&source, false));
            assert_link_error(copy.recheck());
            fs::remove_file(&alias).unwrap();
        }
    }

    #[test]
    fn private_copy_modes_under_loose_umask() {
        const CHILD: &str = "YOI_SQLITE_IMPORT_MODES_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let parent = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap();
            // Set the mask only in the single-purpose child, never in the
            // parallel test harness or the library.
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", r#"umask 000 && exec "$@""#, "sh"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sqlite_import_files::tests::private_copy_modes_under_loose_umask",
                ])
                .env(CHILD, "1")
                .env("TMPDIR", parent.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().canonicalize().unwrap().join("source.db");
        stopped_wal(&source);
        let copy = SealedCopy::capture(&source, false).unwrap();
        let value: i64 = copy
            .read_sealed()
            .unwrap()
            .query_row("SELECT value FROM fixture", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, 42);
        let dir = copy.path().parent().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(dir), 0o700);
        assert_eq!(mode(copy.path()), 0o600);
        assert_eq!(mode(&dir.join("index-evidence")), 0o600);
        // Sealing removes the private WAL. Check its exclusive creation
        // helper directly, before any writes or SQLite opens.
        let wal = create_private_copy(&sidecar(copy.path(), "-wal")).unwrap();
        assert_eq!(wal.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
}
