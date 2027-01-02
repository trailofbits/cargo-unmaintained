//! Memory caches with optional disk storage under `cargo-unmaintained/v2`.
//!
//! Repository clones use URL hashes in `repositories`, with fetch times in
//! `timestamps`. Versions use crate names in `versions` and `versions_timestamps`.
//! Existing v2 clones and timestamps remain usable; package-to-URL `entries`
//! files are no longer needed because repository lookups use URLs in both layers.

use crate::{RepoStatus, SECS_PER_DAY, USER_AGENT, url::Url, urls};
#[cfg(all(
    feature = "on-disk-cache",
    feature = "crates-index",
    not(feature = "tame-index"),
    not(windows)
))]
use anyhow::Context;
use anyhow::{Result, anyhow, bail, ensure};
use cargo_metadata::Package;
use crates_io_api::{SyncClient, Version};
use elaborate::std::{
    fs::{create_dir_all_wc, read_to_string_wc, remove_dir_all_wc, write_wc},
    path::PathContext,
    process::CommandContext,
    time::SystemTimeContext,
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    borrow::Borrow,
    cell::OnceCell,
    collections::HashMap,
    hash::Hash,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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

struct Storage {
    base: PathBuf,
    // Keep temporary clones alive for the lifetime of the caches.
    _tempdir: Option<TempDir>,
}

thread_local! {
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

impl Cache<Url<'static>, RepoStatus<'static, PathBuf>> {
    pub fn repositories() -> Self {
        with_storage(|base| Self::repositories_at(base, refresh_age()))
    }

    fn repositories_at(base: &Path, age: Duration) -> Self {
        let mut cache = Self::with_codec(
            base,
            Some("repositories"),
            |url, path| {
                ensure!(path.try_exists_wc()?, "missing repository");
                Ok(RepoStatus::Success(
                    Url::from(url).leak(),
                    path.to_path_buf(),
                ))
            },
            |path, status| {
                // Git writes the clone directly to its destination. Persist its
                // timestamp only after a successful clone or fetch.
                ensure!(
                    status.as_success().is_some_and(|(_, value)| value == path),
                    "repository was not fetched into its cache directory"
                );
                Ok(())
            },
        );
        if let Some(disk) = &mut cache.disk {
            disk.filename = url_digest;
        }
        cache.expiring(base.join("timestamps"), age)
    }

    pub fn clone_repository(&mut self, pkg: &Package) -> Result<RepoStatus<'static, PathBuf>> {
        let mut errors = Vec::new();
        for url in urls(pkg) {
            let url = url.leak();
            let disk = self
                .disk
                .as_ref()
                .ok_or_else(|| anyhow!("missing repository storage"))?;
            let path = disk.directory.join((disk.filename)(url.as_str()));
            match self.get_or_fetch(url, || {
                fetch_repository(url.as_str(), &path)?;
                Ok(RepoStatus::Success(url, path.clone()))
            }) {
                Ok(status) => return Ok(status),
                Err(error) => errors.push(error.to_string()),
            }
        }
        errors.dedup();
        Err(anyhow!("{errors:#?}"))
    }
}

fn fetch_repository(url: &str, repo_dir: &Path) -> Result<()> {
    // Serialize repository mutations across processes, as the snapshot tests
    // can use the same persistent cache concurrently.
    #[cfg(all(
        feature = "on-disk-cache",
        feature = "crates-index",
        not(feature = "tame-index"),
        not(windows)
    ))]
    let _lock = {
        let root = repo_dir.ancestors().nth(3).context("missing cache root")?;
        create_dir_all_wc(root)?;
        crate::flock::lock_path(root)
            .with_context(|| format!("failed to lock `{}`", root.display()))?
    };
    loop {
        let exists = repo_dir.try_exists_wc()?;
        let mut command = Command::new("git");
        if exists {
            let branch = branch_name(repo_dir)?;
            command.args([
                "fetch",
                "--update-head-ok",
                "origin",
                &format!("{branch}:{branch}"),
            ]);
            command.current_dir(repo_dir);
        } else {
            command.args(["clone", "--depth=1", "--no-checkout", "--quiet", url]);
            command.arg(repo_dir);
        }
        let output = command
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_ASKPASS", "echo")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stderr(Stdio::piped())
            .output_wc()?;
        if output.status.success() {
            return Ok(());
        }
        let error = String::from_utf8(output.stderr)?;
        if exists && error.starts_with("fatal: couldn't find remote ref ") {
            remove_dir_all_wc(repo_dir)?;
            continue;
        }
        bail!("{error}");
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
    use elaborate::std::{fs::read_dir_wc, path::PathContext};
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
    #[cfg(not(windows))]
    fn git(path: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(path)
                .status_wc()
                .unwrap()
                .success()
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn repositories_share_memory_and_disk_and_refresh_changed_branches() {
        let source = tempdir().unwrap();
        git(
            source.path(),
            &["init", "--quiet", "--initial-branch=before"],
        );
        git(
            source.path(),
            &[
                "-c",
                "user.name=Cache test",
                "-c",
                "user.email=cache@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "Initial commit",
            ],
        );
        let metadata = cargo_metadata::MetadataCommand::new()
            .no_deps()
            .exec()
            .unwrap();
        let mut pkg = metadata.root_package().unwrap().clone();
        pkg.repository = Some(format!("file://{}", source.path().display()));
        let url = Url::from(pkg.repository.as_deref().unwrap()).leak();
        let storage = tempdir().unwrap();
        let base = storage.path().join("v2");
        let age = Duration::from_secs(3600);
        let mut cache = Cache::repositories_at(&base, age);
        let status = cache.clone_repository(&pkg).unwrap();
        let (_, path) = status.as_success().unwrap();
        assert_eq!(branch_name(path).unwrap(), "before");
        let timestamp_path = base.join("timestamps").join(url_digest(url.as_str()));
        let fetched = read_timestamp(&timestamp_path).unwrap();
        // A second package with the same URL uses the same cached clone.
        pkg.name = serde_json::from_str("\"another-package\"").unwrap();
        assert_eq!(cache.clone_repository(&pkg).unwrap(), status);
        drop(cache);
        // A new instance can use the legacy directories without an entries file
        // or access to the remote repository.
        let hidden = source.path().join("hidden-git");
        elaborate::std::fs::rename_wc(source.path().join(".git"), &hidden).unwrap();
        let mut cache = Cache::repositories_at(&base, age);
        assert_eq!(cache.clone_repository(&pkg).unwrap(), status);
        assert_eq!(read_timestamp(&timestamp_path).unwrap(), fetched);
        elaborate::std::fs::rename_wc(&hidden, source.path().join(".git")).unwrap();
        // Expired clones fetch again; a renamed remote branch triggers a reclone.
        git(source.path(), &["branch", "-m", "after"]);
        cache.expiration = Some((base.join("timestamps"), Duration::ZERO));
        assert_eq!(cache.clone_repository(&pkg).unwrap(), status);
        assert_eq!(branch_name(path).unwrap(), "after");
        // A fresh timestamp with a missing clone is a miss, too.
        remove_dir_all_wc(path).unwrap();
        drop(cache);
        let mut cache = Cache::repositories_at(&base, age);
        assert_eq!(cache.clone_repository(&pkg).unwrap(), status);
        assert!(path.try_exists_wc().unwrap());
    }
}
