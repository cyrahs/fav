//! Chromium profile housekeeping.
//!
//! Python origin: `PROFILE_SINGLETON_FILES` and `clear_stale_profile_locks` in
//! `src/web/rednote_browser.py`, and `profile_lock_name` in `src/web/rednote.py` (the
//! lock a RedNote run and a 登录态 login on its profile both take). The cache trimming
//! (D196) is Rust's own.

use std::io;
use std::path::{Component, Path, PathBuf};

use fav_core::logging;
use fav_net::download::PyOsError;

/// Chromium writes these into the profile and stamps them with `hostname-pid`. Every pod
/// gets a new hostname, so after a SIGKILL the next one reads them as a lock held by
/// another machine and either refuses to start or hangs.
pub const PROFILE_SINGLETON_FILES: [&str; 3] = ["SingletonLock", "SingletonCookie", "SingletonSocket"];

/// `clear_stale_profile_locks(user_data_dir)`: drop the singleton files a killed Chromium
/// left behind, and name the ones that were there.
///
/// Safe only because the caller holds the advisory lock on this profile: nothing else
/// can be using it, so a lock file here is by definition stale. A broken symlink counts
/// (`SingletonLock` is one, pointing at `hostname-pid`).
pub fn clear_stale_profile_locks(user_data_dir: &Path) -> Result<Vec<String>, PyOsError> {
    let mut cleared = Vec::new();
    for name in PROFILE_SINGLETON_FILES {
        let path = user_data_dir.join(name);
        if std::fs::symlink_metadata(&path).is_ok() {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(PyOsError::from_io(&error, Some(&path))),
            }
            cleared.push(name.to_owned());
        }
    }
    Ok(cleared)
}

/// The caches Chromium keeps in a profile, relative to its user-data directory. They are
/// refilled from the network and the GPU as pages load; the sign-in a profile is kept for
/// (cookies, local storage, `IndexedDB`, service workers) lives elsewhere and is never touched.
pub const PROFILE_CACHE_DIRS: [&str; 9] = [
    "Default/Cache",
    "Default/Code Cache",
    "Default/GPUCache",
    "Default/DawnWebGPUCache",
    "Default/DawnGraphiteCache",
    "GraphiteDawnCache",
    "GPUPersistentCache",
    "GrShaderCache",
    "ShaderCache",
];

/// A profile whose caches add up to more than this has them removed (D196). Chromium sizes
/// its HTTP and code caches from the free space of the volume, so left alone every profile
/// on the small `data` volume grows towards a couple of hundred MiB.
pub const PROFILE_CACHE_LIMIT_BYTES: u64 = 32 * 1024 * 1024;

/// Remove the profile's caches ([`PROFILE_CACHE_DIRS`]) when together they hold more than
/// `limit` bytes, and return how many bytes they held then; 0 when they were within it and
/// were left alone. Safe only while no Chromium runs on the profile.
pub fn trim_profile_caches(user_data_dir: &Path, limit: u64) -> io::Result<u64> {
    let dirs: Vec<PathBuf> = PROFILE_CACHE_DIRS.iter().map(|dir| user_data_dir.join(dir)).collect();
    let mut total = 0;
    for dir in &dirs {
        total += tree_size(dir)?;
    }
    if total <= limit {
        return Ok(0);
    }
    for dir in &dirs {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(total)
}

/// [`trim_profile_caches`] with [`PROFILE_CACHE_LIMIT_BYTES`] off the async runtime, logged.
/// A failure is only logged: a cache left in place costs disk space, never the run.
pub async fn trim_profile_caches_logged(user_data_dir: &Path) {
    let dir = user_data_dir.to_path_buf();
    let trimmed = tokio::task::spawn_blocking(move || trim_profile_caches(&dir, PROFILE_CACHE_LIMIT_BYTES))
        .await
        .map_err(|error| error.to_string())
        .and_then(|trimmed| trimmed.map_err(|error| error.to_string()));
    let log = logging::get("browser");
    match trimmed {
        Ok(0) => {}
        Ok(bytes) => {
            let tenths_of_mib = bytes * 10 / (1024 * 1024);
            log.info(format!(
                "Removed {}.{} MiB of Chromium caches from {}",
                tenths_of_mib / 10,
                tenths_of_mib % 10,
                user_data_dir.display()
            ));
        }
        Err(error) => log.warning(format!(
            "Could not trim the Chromium caches of {}: {error}",
            user_data_dir.display()
        )),
    }
}

/// The bytes of the files under `path` (the file's own length if it is one; 0 if it does not
/// exist). Symlinks are counted, never followed.
fn tree_size(path: &Path) -> io::Result<u64> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        total += tree_size(&entry?.path())?;
    }
    Ok(total)
}

/// `Path.expanduser().resolve()` (non-strict): `~` expanded from `HOME`, made absolute
/// against the working directory, symlinks of the part that exists resolved, `..` and
/// `.` folded.
pub fn resolve_path(path: &Path) -> PathBuf {
    let expanded = expand_user(path);
    let absolute = std::path::absolute(&expanded).unwrap_or(expanded);
    // `os.path.realpath(strict=False)`: component by component, each prefix that exists
    // replaced by its real path; one that does not is kept as written, and a later `..`
    // steps back out of it.
    let mut resolved = PathBuf::from("/");
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                if let Ok(real) = std::fs::canonicalize(&resolved) {
                    resolved = real;
                }
            }
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
        }
    }
    resolved
}

fn expand_user(path: &Path) -> PathBuf {
    let mut components = path.components();
    match components.next() {
        Some(Component::Normal(first)) if first == "~" => match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => {
                let mut expanded = PathBuf::from(home);
                expanded.extend(components);
                expanded
            }
            _ => path.to_path_buf(),
        },
        _ => path.to_path_buf(),
    }
}

/// `profile_lock_name(profile_path)`: the advisory lock on one Chromium profile, held by a
/// RedNote run and by a 登录态 login alike.
pub fn rednote_profile_lock_name(profile_path: &Path) -> String {
    format!("rednote-profile:{}", resolve_path(profile_path).display())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        PROFILE_CACHE_DIRS, PROFILE_SINGLETON_FILES, clear_stale_profile_locks, rednote_profile_lock_name, resolve_path,
        trim_profile_caches,
    };

    fn write_file(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        std::fs::write(path, vec![0_u8; bytes]).expect("a file");
    }

    #[test]
    fn caches_within_the_limit_are_kept() {
        let profile = tempfile::tempdir().expect("a directory");
        write_file(&profile.path().join("Default/Cache/Cache_Data/data_1"), 600);
        write_file(&profile.path().join("Default/Code Cache/js/index"), 400);

        assert_eq!(trim_profile_caches(profile.path(), 1000).expect("trimmed"), 0);

        assert!(profile.path().join("Default/Cache/Cache_Data/data_1").exists());
        assert!(profile.path().join("Default/Code Cache/js/index").exists());
    }

    #[test]
    fn caches_over_the_limit_are_removed_and_the_sign_in_is_kept() {
        let profile = tempfile::tempdir().expect("a directory");
        write_file(&profile.path().join("Default/Cache/Cache_Data/data_1"), 700);
        write_file(&profile.path().join("Default/Code Cache/js/index"), 300);
        write_file(&profile.path().join("GrShaderCache/data_0"), 1);
        for kept in [
            "Default/Cookies",
            "Default/Local Storage/leveldb/000003.log",
            "Default/IndexedDB/x/1",
            "Local State",
        ] {
            write_file(&profile.path().join(kept), 5000);
        }

        assert_eq!(trim_profile_caches(profile.path(), 1000).expect("trimmed"), 1001);

        for dir in PROFILE_CACHE_DIRS {
            assert!(!profile.path().join(dir).exists(), "{dir} is still there");
        }
        for kept in [
            "Default/Cookies",
            "Default/Local Storage/leveldb/000003.log",
            "Default/IndexedDB/x/1",
            "Local State",
        ] {
            assert!(profile.path().join(kept).exists(), "{kept} is gone");
        }
        // Nothing left to trim the second time, and a profile without caches is fine.
        assert_eq!(trim_profile_caches(profile.path(), 1000).expect("trimmed"), 0);
        assert_eq!(trim_profile_caches(&profile.path().join("missing"), 0).expect("trimmed"), 0);
    }

    // py: tests/test_rednote.py::test_a_killed_chromium_does_not_lock_the_profile_forever
    #[test]
    fn a_killed_chromium_does_not_lock_the_profile_forever() {
        let profile = tempfile::tempdir().expect("a directory");
        // Chromium's SingletonLock is a symlink to `hostname-pid`, dangling once the pod is gone.
        std::os::unix::fs::symlink("old-pod-1234", profile.path().join("SingletonLock")).expect("a symlink");
        std::fs::write(profile.path().join("SingletonCookie"), "x").expect("a file");
        std::fs::write(profile.path().join("Preferences"), "{}").expect("a file");

        let cleared = clear_stale_profile_locks(profile.path()).expect("cleared");

        assert_eq!(cleared, ["SingletonLock", "SingletonCookie"]);
        for name in PROFILE_SINGLETON_FILES {
            assert!(
                std::fs::symlink_metadata(profile.path().join(name)).is_err(),
                "{name} is still there"
            );
        }
        // The profile itself is left alone.
        assert!(profile.path().join("Preferences").exists());
        assert_eq!(clear_stale_profile_locks(profile.path()).expect("cleared"), Vec::<String>::new());
    }

    #[test]
    fn a_lock_that_cannot_be_removed_is_raised_as_python_raises_it() {
        let profile = tempfile::tempdir().expect("a directory");
        std::fs::create_dir(profile.path().join("SingletonLock")).expect("a directory");
        let error = clear_stale_profile_locks(profile.path()).expect_err("not a file");
        assert_eq!(error.class, "IsADirectoryError");
        let path = profile.path().join("SingletonLock");
        assert_eq!(error.message, format!("[Errno 21] Is a directory: '{}'", path.display()));
    }

    #[test]
    fn a_path_is_resolved_like_pathlib_resolve() {
        let root = tempfile::tempdir().expect("a directory");
        let real = std::fs::canonicalize(root.path()).expect("canonical");
        std::os::unix::fs::symlink(&real, real.join("link")).expect("a symlink");

        assert_eq!(resolve_path(&real.join("link/missing/../profile")), real.join("profile"));
        assert_eq!(
            resolve_path(Path::new("/nonexistent-root/a/./b/../c")),
            Path::new("/nonexistent-root/a/c")
        );
        assert_eq!(
            rednote_profile_lock_name(&real.join("link/p")),
            format!("rednote-profile:{}", real.join("p").display())
        );
    }
}
