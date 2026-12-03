//! The GeoIP database of the suspicious sign-in checks: an address's country, city
//! and coordinates, read from a local file in the MaxMind format (DB-IP Lite City
//! or GeoLite2 City). No address is ever sent to an outside service.
//!
//! DB-IP Lite is free under CC BY 4.0: the store credits "IP geolocation by DB-IP"
//! (<https://db-ip.com>), for example in its privacy notice.

use chrono::{Datelike, Utc};
use maxminddb::{geoip2, Reader};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime};

use crate::services::sign_in_risk::{Locate, Place};
use crate::{Error, Result};

/// A database file, read again when it changes
pub struct GeoIpFile {
    path: PathBuf,
    /// The file's contents and when it was last modified
    loaded: RwLock<Option<(Reader<Vec<u8>>, SystemTime)>>,
}

impl GeoIpFile {
    /// The database at `path`. A missing or unreadable file leaves every place
    /// unknown (logged) until [`reload_if_changed`](Self::reload_if_changed) reads it.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let file = Self {
            path: path.into(),
            loaded: RwLock::new(None),
        };
        file.reload_if_changed();
        file
    }

    /// The database at `path`, shared by every store of the process that names it;
    /// `true` when this call opened it
    pub fn shared(path: impl Into<PathBuf>) -> (Arc<Self>, bool) {
        static OPEN: OnceLock<Mutex<HashMap<PathBuf, Arc<GeoIpFile>>>> = OnceLock::new();
        let path = path.into();
        let mut open = OPEN
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(file) = open.get(&path) {
            return (file.clone(), false);
        }
        let file = Arc::new(Self::open(path.clone()));
        open.insert(path, file.clone());
        (file, true)
    }

    /// The file's path
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the file again if it changed since it was read; returns whether it did
    pub fn reload_if_changed(&self) -> bool {
        let modified = match std::fs::metadata(&self.path).and_then(|m| m.modified()) {
            Ok(modified) => modified,
            Err(e) => {
                tracing::warn!("GeoIP database {} not found: {}", self.path.display(), e);
                return false;
            }
        };
        let current = self
            .loaded
            .read()
            .ok()
            .and_then(|loaded| loaded.as_ref().map(|(_, at)| *at));
        if current == Some(modified) {
            return false;
        }
        match Reader::open_readfile(&self.path) {
            Ok(reader) => {
                if let Ok(mut loaded) = self.loaded.write() {
                    *loaded = Some((reader, modified));
                }
                tracing::info!("GeoIP database {} loaded", self.path.display());
                true
            }
            Err(e) => {
                tracing::error!("GeoIP database {} unreadable: {}", self.path.display(), e);
                false
            }
        }
    }
}

impl Locate for GeoIpFile {
    fn place(&self, ip: IpAddr) -> Option<Place> {
        let loaded = self.loaded.read().ok()?;
        let (reader, _) = loaded.as_ref()?;
        let found = reader.lookup(ip).ok()?;
        let city: geoip2::City = found.decode().ok()??;
        Some(Place {
            country: city.country.iso_code?.to_string(),
            city: city.city.names.english.map(str::to_string),
            latitude: city.location.latitude?,
            longitude: city.location.longitude?,
        })
    }
}

/// How far ahead of this server's clock a file may be dated and still count as
/// recent: clocks set a little differently, such as a file server's
const CLOCK_SKEW: Duration = Duration::from_secs(2 * 24 * 3600);

/// Whether the file at `path` is missing or older than `days` days. A file dated
/// ahead by up to [`CLOCK_SKEW`] counts as recent, so it is not downloaded again at
/// every check; dated further ahead its date is wrong (a restored copy, a clock
/// that was off), and it counts as old so that a download replaces it.
pub fn is_older_than(path: &Path, days: u64) -> bool {
    let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified()) else {
        return true;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age > Duration::from_secs(days * 24 * 3600),
        Err(ahead) => ahead.duration() > CLOCK_SKEW,
    }
}

/// A download of the database in progress: an operating-system lock on a
/// `<file name>.lock` file beside it, so that processes sharing the file (stores
/// served by other processes or servers) download it one at a time. The system
/// releases the lock when its holder ends, even abruptly, so no lock outlives a
/// download and no file date is trusted; the empty lock file itself stays (only
/// its owner may write it, and a link in its place is not followed).
struct DownloadLock {
    _file: Option<File>,
}

impl DownloadLock {
    /// The lock of the database at `path`; None while another process holds it.
    /// When it can't be taken for any other reason (no rights on the lock file, a
    /// file system without locks, a lock service out of reach) the download goes
    /// ahead unguarded, as a lone process's would: two at once are harmless (each
    /// writes its own files and renames a checked one over the database), a
    /// database never refreshed is not.
    fn take(path: &Path) -> Option<Self> {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        let lock = path.with_file_name(name);
        let unguarded = |e: std::io::Error| {
            tracing::warn!(
                "GeoIP lock {} not taken ({}): downloading unguarded",
                lock.display(),
                e
            );
            Some(Self { _file: None })
        };
        let file = match open_lock(&lock) {
            Ok(file) => file,
            Err(e) => return unguarded(e),
        };
        match file.try_lock() {
            Ok(()) => Some(Self { _file: Some(file) }),
            Err(std::fs::TryLockError::WouldBlock) => None,
            Err(std::fs::TryLockError::Error(e)) => unguarded(e),
        }
    }
}

/// The lock file at `lock`, made when missing (readable and writable by this
/// process's user only), never through a link; read only when it belongs to
/// another user who let others read it (a lock needs no more)
fn open_lock(lock: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    match options.open(lock) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let mut read = std::fs::OpenOptions::new();
            read.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                read.custom_flags(libc::O_NOFOLLOW);
            }
            read.open(lock)
        }
        opened => opened,
    }
}

/// What [`refresh_dbip_lite`] did
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refresh {
    /// Downloaded, from this address
    Downloaded(String),
    /// Nothing to do: the file is recent (another process may just have got it)
    Fresh,
    /// Another process is downloading it
    Busy,
}

/// [`download_dbip_lite`] when the file at `path` is missing or older than `days`
/// days and no other process is downloading it. `wait_for_others` false
/// downloads even then: a download gives up within minutes, so a lock held for an
/// hour is held by something else, which must not keep the database old.
pub async fn refresh_dbip_lite(path: &Path, days: u64, wait_for_others: bool) -> Result<Refresh> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(dir).await?;
    }
    let lock = DownloadLock::take(path);
    if lock.is_none() && wait_for_others {
        return Ok(Refresh::Busy);
    }
    if !is_older_than(path, days) {
        return Ok(Refresh::Fresh);
    }
    download_dbip_lite(path).await.map(Refresh::Downloaded)
}

/// The DB-IP Lite City database of a month
fn dbip_lite_url(year: i32, month: u32) -> String {
    format!("https://download.db-ip.com/free/dbip-city-lite-{year}-{month:02}.mmdb.gz")
}

/// The largest download accepted (a few times the size of DB-IP Lite City)
const MAX_PACKED: u64 = 256 * 1024 * 1024;

/// The largest database accepted once unpacked
const MAX_UNPACKED: u64 = 512 * 1024 * 1024;

/// A file beside the database with a name of its own, removed when dropped (once
/// renamed, there is nothing left to remove)
struct TempFile(PathBuf);

impl TempFile {
    /// `<path without extension>.<what>-<random>`
    fn beside(path: &Path, what: &str) -> Self {
        Self(path.with_extension(format!("{what}-{}", uuid::Uuid::new_v4().simple())))
    }

    /// Create it, new (never through a link left there)
    fn create(&self) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.0)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Write the body of `response` to `to`, refused past [`MAX_PACKED`] bytes: the
/// download goes to disk as it comes, never whole into memory
async fn save_body(mut response: reqwest::Response, to: &TempFile) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::from_std(to.create()?);
    let mut written: u64 = 0;
    while let Some(chunk) = response.chunk().await? {
        written += chunk.len() as u64;
        if written > MAX_PACKED {
            return Err(Error::validation("GeoIP download too large"));
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(())
}

/// Download this month's DB-IP Lite City database (last month's while this month's
/// is not out yet) to `path`, over HTTPS only and within size limits. It goes to a
/// file beside `path`, is unpacked to another and checked, then renamed over
/// `path`, so readers never see half a file; the files left on the way are removed
/// whatever happens. Returns the address it came from.
pub async fn download_dbip_lite(path: &Path) -> Result<String> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::limited(3))
        .timeout(Duration::from_secs(600))
        .build()?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(dir).await?;
    }
    let today = Utc::now().date_naive();
    let last_month = today - chrono::Months::new(1);
    for day in [today, last_month] {
        let url = dbip_lite_url(day.year(), day.month());
        let response = client.get(&url).send().await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            continue;
        }
        let packed = TempFile::beside(path, "download");
        save_body(response.error_for_status()?, &packed).await?;
        let path = path.to_path_buf();
        // `packed` goes with the job, and is removed when it ends
        tokio::task::spawn_blocking(move || unpack_into(&packed, &path))
            .await
            .map_err(|e| Error::internal(format!("GeoIP unpacking stopped: {e}")))??;
        return Ok(url);
    }
    Err(Error::network(
        "No DB-IP Lite database for this month or the last",
    ))
}

/// Unpack the gzipped database `packed` beside `path` (within [`MAX_UNPACKED`]),
/// check it reads, and rename it over `path`
fn unpack_into(packed: &TempFile, path: &Path) -> Result<()> {
    let part = TempFile::beside(path, "part");
    let mut out = part.create()?;
    let gz = flate2::read::GzDecoder::new(std::io::BufReader::new(File::open(&packed.0)?));
    let unpacked = std::io::copy(&mut gz.take(MAX_UNPACKED + 1), &mut out)?;
    if unpacked > MAX_UNPACKED {
        return Err(Error::validation("GeoIP database too large"));
    }
    out.sync_all()?;
    drop(out);
    Reader::open_readfile(&part.0)
        .map_err(|e| Error::validation(format!("Not a GeoIP database: {e}")))?;
    std::fs::rename(&part.0, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new empty directory
    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("geoip-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn gzipped(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(bytes).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn a_download_that_is_no_database_is_refused_and_leaves_nothing_behind() {
        let dir = scratch();
        let path = dir.join("city.mmdb");
        for body in [gzipped(b"not a database"), b"not even gzip".to_vec()] {
            let packed = TempFile::beside(&path, "download");
            std::fs::write(&packed.0, body).unwrap();
            assert!(unpack_into(&packed, &path).is_err());
            drop(packed);
            let left: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
            assert!(left.is_empty(), "{left:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn processes_sharing_the_file_download_it_one_at_a_time() {
        let dir = scratch();
        let path = dir.join("city.mmdb");
        let first = DownloadLock::take(&path);
        assert!(first.is_some());
        assert!(DownloadLock::take(&path).is_none());
        drop(first);
        let again = DownloadLock::take(&path);
        assert!(again.is_some(), "free once the first is done");
        drop(again);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_lock_is_named_after_the_whole_file_name() {
        let dir = scratch();
        // a database whose name ends in .lock is never taken for its own lock
        let path = dir.join("geo.lock");
        std::fs::write(&path, b"database").unwrap();
        let lock = DownloadLock::take(&path);
        assert!(lock.is_some());
        assert!(dir.join("geo.lock.lock").exists());
        drop(lock);
        assert_eq!(std::fs::read(&path).unwrap(), b"database");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_held_lock_is_respected_whatever_its_file_date() {
        let dir = scratch();
        let path = dir.join("city.mmdb");
        let held = DownloadLock::take(&path);
        assert!(held.is_some());
        // as another server would see it, with its clock ahead or behind
        let lock = std::fs::File::options()
            .write(true)
            .open(dir.join("city.mmdb.lock"))
            .unwrap();
        let hour = Duration::from_secs(3600);
        for date in [SystemTime::now() + hour, SystemTime::now() - 24 * hour] {
            lock.set_modified(date).unwrap();
            assert!(DownloadLock::take(&path).is_none(), "{date:?}");
        }
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lock_file_whose_holder_ended_is_free() {
        let dir = scratch();
        let path = dir.join("city.mmdb");
        std::fs::write(dir.join("city.mmdb.lock"), b"").unwrap();
        assert!(DownloadLock::take(&path).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_is_private_to_its_user_and_never_reached_through_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        let path = dir.join("city.mmdb");
        let lock = DownloadLock::take(&path);
        assert!(lock.is_some());
        let mode = std::fs::metadata(dir.join("city.mmdb.lock"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(lock);
        // a link planted in its place: not followed, the download goes ahead unguarded
        std::fs::remove_file(dir.join("city.mmdb.lock")).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("city.mmdb.lock")).unwrap();
        assert!(DownloadLock::take(&path).is_some());
        assert!(!dir.join("elsewhere").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_database_dated_a_little_ahead_counts_as_recent_far_ahead_as_old() {
        let dir = scratch();
        let path = dir.join("city.mmdb");
        assert!(is_older_than(&path, 32), "missing");
        let file = std::fs::File::create(&path).unwrap();
        let day = Duration::from_secs(24 * 3600);
        file.set_modified(SystemTime::now() + day).unwrap();
        assert!(!is_older_than(&path, 32), "a day ahead");
        file.set_modified(SystemTime::now() + 30 * day).unwrap();
        assert!(is_older_than(&path, 32), "a month ahead");
        file.set_modified(SystemTime::now() - 40 * day).unwrap();
        assert!(is_older_than(&path, 32), "40 days old");
        drop(file);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
