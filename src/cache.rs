//! On-disk cache
//!
//! The on-disk cache consists of the following subdirectories:
//! - `entries`: JSON-encoded [`Entry`]. Each file's name is the associated package's name.
//! - `repositories`: Cloned repositories. Each subdirectory's name is the hash of the url that was
//!   cloned.
//! - `timestamps`: Number of seconds between the Unix epoch and the time when the repository was
//!   cloned. Filenames are the same as those of the cloned repositories.
//! - `versions`: JSON-encoded array of [`crates_io_api::Version`]. Each file's name is the
//!   associated package's name.
//! - `versions_timestamps`: Number of seconds between the Unix epoch and the time when the versions
//!   were fetched. Filenames are the same as those of the fetched versions.
//!
//! A package's entry is considered current if both of the following conditions are met:
//! - A url associated with the package was successfully cloned.
//! - The clone was performed no more than `refresh_age` days ago.
//!
//! If either of the above conditions are not met, an attempt is made to refresh the entry.
//!
//! A similar statement applies to versions.
//!
//! The on-disk cache resides at `$HOME/.cache/cargo-unmaintained/v2`.

use super::{SECS_PER_DAY, USER_AGENT, urls};
use anyhow::{Context, Result, anyhow, bail, ensure};
use cargo_metadata::{Package, PackageName};
use crates_io_api::{SyncClient, Version};
use elaborate::std::{
    fs::{create_dir_all_wc, read_to_string_wc, remove_dir_all_wc, remove_file_wc, write_wc},
    path::PathContext,
    process::CommandContext,
    time::SystemTimeContext,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    borrow::Borrow,
    cell::{OnceCell, RefCell},
    collections::HashMap,
    fs::File,
    hash::Hash,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    sync::LazyLock,
    time::{Duration, SystemTime},
};
use tempfile::{TempDir, tempdir};

const DEFAULT_REFRESH_AGE: u64 = 30;
const RATE_LIMIT: Duration = Duration::from_secs(1);

struct Cached<V> {
    value: V,
    fetched: SystemTime,
}

struct Disk<V> {
    directory: PathBuf,
    filename: fn(&str) -> String,
    read: fn(&str, &Path) -> Result<V>,
    write: fn(&Path, &V) -> Result<()>,
}

/// A cache for one kind of data. Fetch callbacks run only on a cache miss;
/// failed fetches are not cached. Missing, corrupt, and expired disk entries
/// are treated as misses, while write errors are returned to the caller.
pub(crate) struct Cache<K, V> {
    memory: HashMap<K, Cached<V>>,
    disk: Option<Disk<V>>,
    expiration: Option<(PathBuf, Duration)>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Entry {
    named_url: String,
    cloned_url: String,
}

pub(crate) struct RepositoryCache {
    tempdir: Option<TempDir>,
    refresh_age: u64, // days
    entries: HashMap<PackageName, Entry>,
    repository_timestamps: HashMap<String, SystemTime>,
}

struct Storage {
    base: PathBuf,
    // Keep temporary clones alive for the lifetime of the caches.
    _tempdir: Option<TempDir>,
}

thread_local! {
    static CACHE_ONCE_CELL: RefCell<OnceCell<RepositoryCache>> = const { RefCell::new(OnceCell::new()) };
    static STORAGE: OnceCell<Storage> = const { OnceCell::new() };
}

#[cfg(all(feature = "on-disk-cache", not(windows)))]
#[allow(clippy::unwrap_used)]
static CACHE_DIRECTORY: LazyLock<PathBuf> = LazyLock::new(|| {
    elaborate::std::env::var_wc("CARGO_UNMAINTAINED_CACHE").map_or_else(
        |_| {
            let base_directories = xdg::BaseDirectories::new();
            base_directories
                .create_cache_directory("cargo-unmaintained")
                .unwrap()
        },
        PathBuf::from,
    )
});

#[cfg(all(feature = "on-disk-cache", not(windows)))]
/// The current version of the cache structure
const VERSION: &str = "v2";

#[allow(clippy::unwrap_used)]
static CRATES_IO_SYNC_CLIENT: LazyLock<SyncClient> =
    LazyLock::new(|| SyncClient::new(USER_AGENT, RATE_LIMIT).unwrap());

fn with_storage<T>(f: impl FnOnce(&Path) -> T) -> T {
    STORAGE.with(|cell| {
        let storage = cell.get_or_init(|| {
            #[cfg(all(feature = "on-disk-cache", not(windows)))]
            let temporary = crate::opts::get().no_cache;
            #[cfg(any(not(feature = "on-disk-cache"), windows))]
            let temporary = true;
            #[allow(clippy::expect_used)]
            let tempdir = temporary.then(|| tempdir().expect("failed to create temporary cache"));
            Storage {
                base: base_dir(tempdir.as_ref()),
                _tempdir: tempdir,
            }
        });
        f(&storage.base)
    })
}

fn refresh_age() -> Duration {
    Duration::from_secs(
        std::cmp::min(DEFAULT_REFRESH_AGE, crate::opts::get().max_age) * SECS_PER_DAY,
    )
}

pub fn with_cache<T>(f: impl FnOnce(&mut RepositoryCache) -> T) -> T {
    CACHE_ONCE_CELL.with_borrow_mut(|once_cell| {
        let _: &RepositoryCache = once_cell.get_or_init(|| {
            #[cfg(all(feature = "on-disk-cache", not(windows)))]
            let temporary = crate::opts::get().no_cache;

            #[cfg(any(not(feature = "on-disk-cache"), windows))]
            let temporary = true;

            #[allow(clippy::panic)]
            RepositoryCache::new(
                temporary,
                std::cmp::min(DEFAULT_REFRESH_AGE, crate::opts::get().max_age),
            )
            .unwrap_or_else(|error| panic!("failed to create on-disk repository cache: {error}"))
        });

        #[allow(clippy::unwrap_used)]
        let cache = once_cell.get_mut().unwrap();

        f(cache)
    })
}

impl RepositoryCache {
    fn new(temporary: bool, refresh_age: u64) -> Result<Self> {
        let tempdir = if temporary {
            tempdir()
                .map(Option::Some)
                .with_context(|| "failed to create temporary directory")?
        } else {
            None
        };
        Ok(Self {
            tempdir,
            refresh_age,
            entries: HashMap::new(),
            repository_timestamps: HashMap::new(),
        })
    }

    #[cfg_attr(dylint_lib = "general", allow(non_local_effect_before_unhandled_error))]
    pub fn clone_repository(&mut self, pkg: &Package) -> Result<(String, PathBuf)> {
        // smoelius: Ignore any errors that may occur while reading/deserializing.
        if let Ok(entry) = self.entry(pkg)
            && self
                .repository_is_current(&entry.cloned_url)
                .unwrap_or_default()
        {
            let repo_dir = self.repositories_dir().join(url_digest(&entry.cloned_url));
            return Ok((entry.cloned_url, repo_dir));
        }

        let url_and_dir = self.clone_repository_uncached(pkg)?;

        #[allow(clippy::unwrap_used)]
        let entry = Entry {
            named_url: pkg.repository.clone().unwrap(),
            cloned_url: url_and_dir.0.as_str().to_owned(),
        };
        self.write_entry(&pkg.name, &entry)?;
        self.entries.insert(pkg.name.clone(), entry);

        let digest = url_digest(&url_and_dir.0);
        let timestamp = SystemTime::now();
        self.write_repository_timestamp(&digest, timestamp)?;
        self.repository_timestamps.insert(digest, timestamp);

        Ok(url_and_dir)
    }

    fn clone_repository_uncached(&mut self, pkg: &Package) -> Result<(String, PathBuf)> {
        // smoelius: The next `lock_path` locks the entire cache. This is needed for the `snapbox`
        // tests, because they run concurrently. I am not sure how much contention this locking
        // causes.
        let _lock: File;
        #[cfg(all(
            feature = "on-disk-cache",
            feature = "crates-index",
            not(feature = "tame-index"),
            not(windows)
        ))]
        if self.tempdir.is_none() {
            _lock = crate::flock::lock_path(&CACHE_DIRECTORY)
                .with_context(|| format!("failed to lock `{}`", CACHE_DIRECTORY.display()))?;
        }

        let mut errors = Vec::new();
        let mut urls = urls(pkg).into_iter().peekable();
        while let Some(url) = urls.peek() {
            let repo_dir = self.repositories_dir().join(url_digest(url.as_str()));
            let exists = repository_existence(&repo_dir)?;
            let mut command = if exists {
                let branch_name = branch_name(&repo_dir)?;
                let mut command = Command::new("git");
                command.args([
                    "fetch",
                    "--update-head-ok",
                    "origin",
                    &format!("{branch_name}:{branch_name}"),
                ]);
                command.current_dir(&repo_dir);
                command
            } else {
                let mut command = Command::new("git");
                // smoelius: The full repository is no longer checked out.
                command.args([
                    "clone",
                    "--depth=1",
                    "--no-checkout",
                    "--quiet",
                    url.as_str(),
                    &repo_dir.to_string_lossy(),
                ]);
                command
            };
            command
                .env("GCM_INTERACTIVE", "never")
                .env("GIT_ASKPASS", "echo")
                .env("GIT_TERMINAL_PROMPT", "0")
                .stderr(Stdio::piped());
            let output = command.output_wc()?;
            if output.status.success() {
                return Ok((url.as_str().to_owned(), repo_dir));
            }
            let error = String::from_utf8(output.stderr)?;
            if exists && error.starts_with("fatal: couldn't find remote ref ") {
                self.purge_one_entry(pkg)?;
                // smoelius: Verify repository no longer exists and retry with same url.
                debug_assert!(!repository_existence(&repo_dir)?);
                continue;
            }
            errors.push(error);
            let _: Option<crate::url::Url> = urls.next();
        }
        // smoelius: Don't emit duplicate errors.
        errors.dedup();
        Err(anyhow!("{errors:#?}"))
    }

    pub fn purge_one_entry(&mut self, pkg: &Package) -> Result<()> {
        let entry = self.entry(pkg)?;
        let digest = url_digest(&entry.cloned_url);

        let path_buf = self.repository_timestamps_dir().join(&digest);
        remove_file_wc(&path_buf)?;
        self.repository_timestamps.remove(&digest);

        let path_buf = self.entries_dir().join(pkg.name.as_str());
        remove_file_wc(&path_buf)?;
        self.entries.remove(&pkg.name);

        // smoelius: Finally, remove the cloned repository.
        let path_buf = self.repositories_dir().join(digest);
        remove_dir_all_wc(&path_buf)?;

        Ok(())
    }

    fn entry(&mut self, pkg: &Package) -> Result<Entry> {
        if !self.entries.contains_key(&pkg.name) {
            let path_buf = self.entries_dir().join(pkg.name.as_str());
            let contents = read_to_string_wc(&path_buf)?;
            let entry = serde_json::from_str::<Entry>(&contents)?;
            ensure!(
                pkg.repository.as_ref() == Some(&entry.named_url),
                "`pkg.repository` and `entry.named_url` differ"
            );
            self.entries.insert(pkg.name.clone(), entry);
        }
        #[allow(clippy::unwrap_used)]
        Ok(self.entries.get(&pkg.name).cloned().unwrap())
    }

    fn repository_is_current(&mut self, url: &str) -> Result<bool> {
        self.repository_timestamp(url).and_then(|timestamp| {
            let duration = SystemTime::now().duration_since_wc(timestamp)?;
            Ok(duration.as_secs() < self.refresh_age * SECS_PER_DAY)
        })
    }

    fn repository_timestamp(&mut self, url: &str) -> Result<SystemTime> {
        let digest = url_digest(url);
        if !self.repository_timestamps.contains_key(&digest) {
            let path_buf = self.repository_timestamps_dir().join(url_digest(url));
            let contents = read_to_string_wc(&path_buf)?;
            let secs = u64::from_str(&contents)?;
            let timestamp = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
            self.repository_timestamps.insert(digest.clone(), timestamp);
        }
        #[allow(clippy::unwrap_used)]
        Ok(*self.repository_timestamps.get(&digest).unwrap())
    }

    fn repositories_dir(&self) -> PathBuf {
        self.base_dir().join("repositories")
    }

    fn write_entry(&self, pkg_name: &str, entry: &Entry) -> Result<()> {
        create_dir_all_wc(self.entries_dir())?;
        let path_buf = self.entries_dir().join(pkg_name);
        let json = serde_json::to_string_pretty(entry)?;
        write_wc(&path_buf, json)?;
        Ok(())
    }

    fn write_repository_timestamp(&self, digest: &str, timestamp: SystemTime) -> Result<()> {
        create_dir_all_wc(self.repository_timestamps_dir())?;
        let path_buf = self.repository_timestamps_dir().join(digest);
        let duration = timestamp.duration_since_wc(SystemTime::UNIX_EPOCH)?;
        write_wc(&path_buf, duration.as_secs().to_string())?;
        Ok(())
    }

    // smoelius: FIXME: Rename this directory to "repository_timestamps".
    fn repository_timestamps_dir(&self) -> PathBuf {
        self.base_dir().join("timestamps")
    }

    fn entries_dir(&self) -> PathBuf {
        self.base_dir().join("entries")
    }

    fn base_dir(&self) -> PathBuf {
        let base_dir = self.tempdir.as_ref().map(TempDir::path);

        #[cfg(all(feature = "on-disk-cache", not(windows)))]
        {
            base_dir.unwrap_or(&CACHE_DIRECTORY).join(VERSION)
        }

        #[cfg(any(not(feature = "on-disk-cache"), windows))]
        #[allow(clippy::unwrap_used)]
        base_dir.unwrap().to_path_buf()
    }
}

impl Cache<String, Vec<Version>> {
    pub fn versions() -> Self {
        with_storage(|base| {
            Self::new(base, Some("versions"))
                .expiring(base.join("versions_timestamps"), refresh_age())
        })
    }

    pub fn fetch_versions(&mut self, name: &str) -> Result<Vec<Version>> {
        self.get_or_fetch(name.to_owned(), || {
            Ok(CRATES_IO_SYNC_CLIENT.get_crate(name)?.versions)
        })
    }
}

fn base_dir(tempdir: Option<&TempDir>) -> PathBuf {
    let base = tempdir.map(TempDir::path);
    #[cfg(all(feature = "on-disk-cache", not(windows)))]
    {
        base.unwrap_or_else(|| &CACHE_DIRECTORY).join(VERSION)
    }
    #[cfg(any(not(feature = "on-disk-cache"), windows))]
    #[allow(clippy::unwrap_used)]
    {
        base.unwrap().to_path_buf()
    }
}

fn url_digest(url: &str) -> String {
    sha1_smol::Sha1::from(url).hexdigest()
}

fn repository_existence(repo_dir: &Path) -> Result<bool> {
    repo_dir.try_exists_wc()
}

fn branch_name(repo_dir: &Path) -> Result<String> {
    let mut command = Command::new("git");
    command.args(["branch", "--show-current"]);
    command.current_dir(repo_dir);
    let output = command.output_wc()?;
    if !output.status.success() {
        let error = String::from_utf8(output.stderr)?;
        bail!(
            "failed to get `{}` branch name: {}",
            repo_dir.display(),
            error
        );
    }
    let stdout = std::str::from_utf8(&output.stdout)?;
    Ok(stdout.trim_end().to_owned())
}

/// Purges the on-disk cache directory.
///
/// It removes the entire cache directory at $HOME/.cache/cargo-unmaintained.
#[cfg(all(feature = "on-disk-cache", not(windows)))]
pub fn purge_cache() -> Result<()> {
    if CACHE_DIRECTORY.try_exists_wc()? {
        // Attempt to get a lock before removing
        #[cfg(all(feature = "crates-index", not(feature = "tame-index")))]
        let _lock = crate::flock::lock_path(&CACHE_DIRECTORY)
            .with_context(|| format!("failed to lock `{}`", CACHE_DIRECTORY.display()))?;

        // Remove the entire cache directory
        remove_dir_all_wc(&*CACHE_DIRECTORY)?;

        eprintln!("Cache directory removed: {}", CACHE_DIRECTORY.display());
    } else {
        eprintln!(
            "Cache directory does not exist: {}",
            CACHE_DIRECTORY.display()
        );
    }

    Ok(())
}
impl<K: Eq + Hash, V> Cache<K, V> {
    /// Memory-only caches do not require serialization support.
    pub fn memory() -> Self {
        Self {
            memory: HashMap::new(),
            disk: None,
            expiration: None,
        }
    }

    /// Supply disk read and write callbacks for data with a custom representation.
    pub fn with_codec(
        base: &Path,
        subdirectory: Option<&str>,
        read: fn(&str, &Path) -> Result<V>,
        write: fn(&Path, &V) -> Result<()>,
    ) -> Self
    where
        K: AsRef<str>,
    {
        Self {
            disk: subdirectory.map(|name| Disk {
                directory: base.join(name),
                filename: str::to_owned,
                read,
                write,
            }),
            ..Self::memory()
        }
    }

    /// Keep freshness metadata in the existing v2 timestamp directory.
    pub fn expiring(mut self, timestamps: PathBuf, age: Duration) -> Self {
        self.expiration = Some((timestamps, age));
        self
    }

    pub fn get<Q: ?Sized + Eq + Hash>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let entry = self.memory.get(key)?;
        if let Some((_, age)) = &self.expiration {
            let elapsed = SystemTime::now().duration_since_wc(entry.fetched).ok()?;
            if elapsed >= *age {
                return None;
            }
        }
        Some(&entry.value)
    }

    /// Insert into memory only, e.g. to seed URL aliases from a batch response.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.memory
            .insert(
                key,
                Cached {
                    value,
                    fetched: SystemTime::now(),
                },
            )
            .map(|entry| entry.value)
    }
}

impl<K: Eq + Hash + AsRef<str>, V: Serialize + DeserializeOwned> Cache<K, V> {
    /// `base` is the v2 cache root (or a temporary root when persistence is
    /// disabled). `None` selects memory-only storage.
    pub fn new(base: &Path, subdirectory: Option<&str>) -> Self {
        Self::with_codec(
            base,
            subdirectory,
            |_, path| Ok(serde_json::from_str(&read_to_string_wc(path)?)?),
            |path, value| {
                write_wc(path, serde_json::to_string_pretty(value)?)?;
                Ok(())
            },
        )
    }
}

impl<K: Eq + Hash + Clone + AsRef<str>, V: Clone> Cache<K, V> {
    pub fn load(&mut self, key: &K) -> Option<V> {
        if let Some(value) = self.get(key) {
            return Some(value.clone());
        }
        let disk = self.disk.as_ref()?;
        let fetched = if let Some((directory, age)) = &self.expiration {
            let fetched = read_timestamp(&directory.join((disk.filename)(key.as_ref()))).ok()?;
            if SystemTime::now().duration_since_wc(fetched).ok()? >= *age {
                return None;
            }
            fetched
        } else {
            SystemTime::now()
        };
        let value = (disk.read)(
            key.as_ref(),
            &disk.directory.join((disk.filename)(key.as_ref())),
        )
        .ok()?;
        self.memory.insert(
            key.clone(),
            Cached {
                value: value.clone(),
                fetched,
            },
        );
        Some(value)
    }

    pub fn store(&mut self, key: K, value: V) -> Result<()> {
        let fetched = SystemTime::now();
        if let Some(disk) = &self.disk {
            create_dir_all_wc(&disk.directory)?;
            (disk.write)(&disk.directory.join((disk.filename)(key.as_ref())), &value)?;
            if let Some((directory, _)) = &self.expiration {
                create_dir_all_wc(directory)?;
                write_timestamp(&directory.join((disk.filename)(key.as_ref())), &fetched)?;
            }
        }
        self.memory.insert(key, Cached { value, fetched });
        Ok(())
    }

    pub fn get_or_fetch(&mut self, key: K, fetch: impl FnOnce() -> Result<V>) -> Result<V> {
        if let Some(value) = self.load(&key) {
            return Ok(value);
        }
        let value = fetch()?;
        self.store(key, value.clone())?;
        Ok(value)
    }
}

pub(crate) fn read_timestamp(path: &Path) -> Result<SystemTime> {
    let secs = read_to_string_wc(path)?.parse()?;
    SystemTime::UNIX_EPOCH.checked_add_wc(Duration::from_secs(secs))
}

pub(crate) fn write_timestamp(path: &Path, timestamp: &SystemTime) -> Result<()> {
    let secs = timestamp
        .duration_since_wc(SystemTime::UNIX_EPOCH)?
        .as_secs();
    write_wc(path, secs.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use elaborate::std::fs::read_dir_wc;
    use std::cell::Cell;
    use tempfile::tempdir;

    #[test]
    fn memory_then_disk_then_fetch() {
        let dir = tempdir().unwrap();
        let calls = Cell::new(0);
        let fetch = || {
            calls.set(calls.get() + 1);
            Ok(vec![42_u64])
        };
        let key = "crate".to_owned();
        let mut cache = Cache::new(dir.path(), Some("versions"));
        assert_eq!(cache.get_or_fetch(key.clone(), fetch).unwrap(), vec![42]);
        // A disk edit must not override an in-memory hit.
        write_wc(dir.path().join("versions/crate"), "[7]").unwrap();
        assert_eq!(cache.get_or_fetch(key.clone(), fetch).unwrap(), vec![42]);
        drop(cache);
        let mut cache = Cache::new(dir.path(), Some("versions"));
        assert_eq!(cache.get_or_fetch(key, fetch).unwrap(), vec![7]);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn memory_only_neither_reads_nor_writes_disk() {
        let dir = tempdir().unwrap();
        let mut cache = Cache::<String, Vec<u64>>::new(dir.path(), None);
        let key = "crate".to_owned();
        cache.get_or_fetch(key.clone(), || Ok(vec![42])).unwrap();
        assert_eq!(
            cache
                .get_or_fetch(key, || anyhow::bail!("unexpected fetch"))
                .unwrap(),
            vec![42]
        );
        assert_eq!(read_dir_wc(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn reads_legacy_json_and_timestamp_without_resetting_age() {
        let dir = tempdir().unwrap();
        let timestamps = dir.path().join("versions_timestamps");
        create_dir_all_wc(dir.path().join("versions")).unwrap();
        create_dir_all_wc(&timestamps).unwrap();
        write_wc(dir.path().join("versions/crate"), "[42]").unwrap();
        let fetched = SystemTime::now() - Duration::from_secs(60);
        write_timestamp(&timestamps.join("crate"), &fetched).unwrap();
        let mut cache = Cache::<String, Vec<u64>>::new(dir.path(), Some("versions"))
            .expiring(timestamps.clone(), Duration::from_secs(120));
        let key = "crate".to_owned();
        assert_eq!(
            cache
                .get_or_fetch(key.clone(), || anyhow::bail!("unexpected fetch"))
                .unwrap(),
            vec![42]
        );
        assert_eq!(
            cache.memory[&key].fetched,
            read_timestamp(&timestamps.join("crate")).unwrap()
        );
        // Expiration applies to memory hits too, using the original disk age.
        cache.expiration = Some((timestamps, Duration::from_secs(30)));
        assert_eq!(cache.get_or_fetch(key, || Ok(vec![7])).unwrap(), vec![7]);
    }

    #[test]
    fn invalid_disk_entries_are_refetched() {
        let dir = tempdir().unwrap();
        let timestamps = dir.path().join("versions_timestamps");
        create_dir_all_wc(dir.path().join("versions")).unwrap();
        create_dir_all_wc(&timestamps).unwrap();
        let key = "crate".to_owned();
        for (data, timestamp) in [
            ("not json", "0".to_owned()),
            ("[42]", "not a timestamp".to_owned()),
            ("[42]", "0".to_owned()),
            ("[42]", "18446744073709551615".to_owned()),
            (
                "[42]",
                (SystemTime::now()
                    .duration_since_wc(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    + 3600)
                    .to_string(),
            ),
            (
                "not json",
                SystemTime::now()
                    .duration_since_wc(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    .to_string(),
            ),
        ] {
            write_wc(dir.path().join("versions/crate"), data).unwrap();
            write_wc(timestamps.join("crate"), timestamp).unwrap();
            let mut cache = Cache::<String, Vec<u64>>::new(dir.path(), Some("versions"))
                .expiring(timestamps.clone(), Duration::from_secs(120));
            assert_eq!(
                cache.get_or_fetch(key.clone(), || Ok(vec![7])).unwrap(),
                vec![7]
            );
            assert_eq!(
                serde_json::from_str::<Vec<u64>>(
                    &read_to_string_wc(dir.path().join("versions/crate")).unwrap()
                )
                .unwrap(),
                vec![7]
            );
        }
    }

    #[test]
    fn failed_fetch_is_retried() {
        let mut cache = Cache::<String, Vec<u64>>::memory();
        let key = "crate".to_owned();
        assert!(
            cache
                .get_or_fetch(key.clone(), || anyhow::bail!("network failure"))
                .is_err()
        );
        assert!(cache.load(&key).is_none());
        assert_eq!(cache.get_or_fetch(key, || Ok(vec![42])).unwrap(), vec![42]);
    }
}

#[cfg(all(test, not(windows)))]
mod repository_tests {
    // smoelius: The clippy.toml that the `elaborate_disallowed_methods` test uses doesn't have
    // `allow-unwrap-in-tests = true`.
    #![allow(clippy::unwrap_used)]

    use super::{DEFAULT_REFRESH_AGE, RepositoryCache};
    use cargo_metadata::MetadataCommand;

    #[test]
    fn purge_one_entry() {
        let mut cache = RepositoryCache::new(false, DEFAULT_REFRESH_AGE).unwrap();
        let metadata = MetadataCommand::new().exec().unwrap();
        // smoelius: Any package will do. Use the first one that `cargo-unmaintained` relies on.
        let pkg = metadata.packages.first().unwrap();
        cache.clone_repository(pkg).unwrap();
        cache.purge_one_entry(pkg).unwrap();
    }
}
