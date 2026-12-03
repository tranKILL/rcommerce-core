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

/// Whether the file at `path` is missing or older than `days` days
pub fn is_older_than(path: &Path, days: u64) -> bool {
    let age = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok());
    match age {
        Some(age) => age > Duration::from_secs(days * 24 * 3600),
        None => true,
    }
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
}
