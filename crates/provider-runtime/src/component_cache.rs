use std::{
    fs::{self, File, OpenOptions},
    hash::{Hash, Hasher},
    io::Write,
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use wasmtime::{Engine, component::Component};

const CACHE_DIRECTORY: &str = ".strata-cache";
const CACHE_MAGIC: &[u8; 8] = b"STRATACP";
/// Strata Compiled Provider
const CACHE_HEADER_SIZE: usize = 8 + 32 + 32 + 32;
// Keep in sync with the exact Wasmtime version pinned in provider-runtime/Cargo.toml.
const WASMTIME_VERSION: &str = "51.0.1";
const COMPILATION_SETTINGS: &[u8] =
    b"wasmtime-engine-51.0.1;component-model-async;default-features";
const AUTH_KEY_SIZE: usize = 32;

type HmacSha256 = Hmac<Sha256>;

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

pub(super) fn load(engine: &Engine, wasm_path: &Path) -> Result<Component> {
    let auth_key_path = dirs::cache_dir()
        .context("failed to locate the user cache directory for provider cache authentication")?
        .join("strata")
        .join("provider-cache.key");

    load_with_auth_key_path(engine, wasm_path, &auth_key_path)
}

#[tracing::instrument(
    level = "debug",
    skip(engine, wasm_path, auth_key_path),
    fields(wasm_path = %wasm_path.display())
)]
fn load_with_auth_key_path(
    engine: &Engine,
    wasm_path: &Path,
    auth_key_path: &Path,
) -> Result<Component> {
    let wasm = fs::read(wasm_path)
        .with_context(|| format!("failed to read provider WASM `{}`", wasm_path.display()))?;
    let key = cache_key(engine, &wasm);
    let cache_path = cache_path(wasm_path, &key)?;
    let lock_path = cache_lock_path(auth_key_path, &key)?;

    let lock = open_lock_file(&lock_path)?;
    lock.lock()
        .with_context(|| format!("failed to lock provider cache `{}`", lock_path.display()))?;

    let auth_key = load_or_create_auth_key(auth_key_path)?;
    match load_cached_component(engine, &cache_path, &key, &auth_key) {
        Ok(Some(component)) => {
            tracing::debug!(
                wasm_path = %wasm_path.display(),
                "Loaded precompiled provider component from cache"
            );
            Ok(component)
        }
        Ok(None) => {
            tracing::debug!(
                wasm_path = %wasm_path.display(),
                "Provider cache miss; compiling component"
            );
            compile_and_cache(engine, wasm_path, &wasm, &cache_path, &key, &auth_key)
        }
        Err(cache_error) => {
            tracing::warn!(
                wasm_path = %wasm_path.display(),
                error = %cache_error,
                "Cached provider artifact was unusable; recompiling component"
            );
            remove_stale_cache(&cache_path)?;
            compile_and_cache(engine, wasm_path, &wasm, &cache_path, &key, &auth_key).with_context(
                || {
                    format!(
                        "cached provider artifact `{}` was unusable ({cache_error:#}); fallback compilation failed",
                        cache_path.display()
                    )
                },
            )
        }
    }
}

#[tracing::instrument(
    level = "debug",
    skip(engine, wasm_path, wasm, cache_path, key, auth_key),
    fields(wasm_path = %wasm_path.display())
)]
fn compile_and_cache(
    engine: &Engine,
    wasm_path: &Path,
    wasm: &[u8],
    cache_path: &Path,
    key: &[u8; 32],
    auth_key: &[u8; AUTH_KEY_SIZE],
) -> Result<Component> {
    let component = wasmtime::error::Context::context(
        Component::new(engine, wasm),
        format!("failed to compile provider WASM `{}`", wasm_path.display()),
    )?;
    let artifact = wasmtime::error::Context::context(
        component.serialize(),
        format!(
            "failed to serialize provider WASM `{}`",
            wasm_path.display()
        ),
    )?;

    write_cache_atomically(cache_path, key, &artifact, auth_key)?;
    tracing::debug!(
        wasm_path = %wasm_path.display(),
        artifact_bytes = artifact.len(),
        "Persisted compiled provider component to cache"
    );
    Ok(component)
}

fn load_cached_component(
    engine: &Engine,
    cache_path: &Path,
    key: &[u8; 32],
    auth_key: &[u8; AUTH_KEY_SIZE],
) -> Result<Option<Component>> {
    match fs::symlink_metadata(cache_path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            bail!("provider cache entry is not a regular file");
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect provider cache `{}`",
                    cache_path.display()
                )
            });
        }
    }

    let bytes = match fs::read(cache_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(error).with_context(|| {
                format!("failed to read provider cache `{}`", cache_path.display())
            });
        }
    };

    if bytes.len() < CACHE_HEADER_SIZE {
        bail!("provider cache artifact is truncated");
    }
    if &bytes[..8] != CACHE_MAGIC {
        bail!("provider cache artifact has an invalid header");
    }
    if &bytes[8..40] != key {
        bail!("provider cache artifact does not match the current cache key");
    }

    let payload_hash: [u8; 32] = Sha256::digest(&bytes[CACHE_HEADER_SIZE..]).into();
    if bytes[40..72] != payload_hash {
        bail!("provider cache artifact failed its integrity check");
    }

    let mut mac =
        HmacSha256::new_from_slice(auth_key).expect("HMAC-SHA-256 accepts keys of any length");
    mac.update(&bytes[..72]);
    mac.update(&bytes[CACHE_HEADER_SIZE..]);
    mac.verify_slice(&bytes[72..CACHE_HEADER_SIZE])
        .context("provider cache artifact failed authentication")?;

    let artifact = &bytes[CACHE_HEADER_SIZE..];
    // SAFETY: the HMAC is verified with a per-user key not stored in the
    // provider installation, and the authenticated payload was serialized by
    // this cache implementation using Wasmtime's Component::serialize.
    let component = wasmtime::error::Context::context(
        unsafe { Component::deserialize(engine, artifact) },
        format!(
            "failed to load compiled provider `{}`",
            cache_path.display()
        ),
    )?;

    Ok(Some(component))
}

fn write_cache_atomically(
    cache_path: &Path,
    key: &[u8; 32],
    artifact: &[u8],
    auth_key: &[u8; AUTH_KEY_SIZE],
) -> Result<()> {
    let payload_hash: [u8; 32] = Sha256::digest(artifact).into();
    let mut contents = Vec::with_capacity(CACHE_HEADER_SIZE + artifact.len());
    contents.extend_from_slice(CACHE_MAGIC);
    contents.extend_from_slice(key);
    contents.extend_from_slice(&payload_hash);

    let mut mac =
        HmacSha256::new_from_slice(auth_key).expect("HMAC-SHA-256 accepts keys of any length");
    mac.update(&contents);
    mac.update(artifact);
    contents.extend_from_slice(&mac.finalize().into_bytes());
    contents.extend_from_slice(artifact);

    write_file_atomically(cache_path, &contents)
}

fn write_file_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("cache file path does not have a parent directory")?;
    let (temporary_path, mut file) = loop {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temporary_path = parent.join(format!(".strata-cache-{}-{sequence}.tmp", process::id()));
        match private_create_new_file(&temporary_path) {
            Ok(file) => break (temporary_path, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to create temporary cache file in `{}`",
                        parent.display()
                    )
                });
            }
        }
    };

    let result = (|| -> Result<()> {
        file.write_all(contents)
            .context("failed to write temporary cache file")?;
        file.sync_all()
            .context("failed to sync temporary cache file")?;
        drop(file);
        fs::rename(&temporary_path, path).with_context(|| {
            format!(
                "failed to atomically replace provider cache `{}`",
                path.display()
            )
        })?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result
}

fn private_create_new_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn open_lock_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .with_context(|| format!("failed to open provider cache lock `{}`", path.display()))
}

fn load_or_create_auth_key(path: &Path) -> Result<[u8; AUTH_KEY_SIZE]> {
    let parent = path
        .parent()
        .context("provider cache authentication key has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create provider cache authentication directory `{}`",
            parent.display()
        )
    })?;

    let lock_path = path.with_extension("lock");
    let lock = open_lock_file(&lock_path)?;
    lock.lock().with_context(|| {
        format!(
            "failed to lock provider cache authentication key `{}`",
            path.display()
        )
    })?;

    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            bail!(
                "provider cache authentication key `{}` is not a regular file",
                path.display()
            );
        }
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o077 != 0 {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).with_context(
                        || {
                            format!(
                                "failed to secure provider cache authentication key `{}`",
                                path.display()
                            )
                        },
                    )?;
                }
            }
            let existing = fs::read(path).with_context(|| {
                format!(
                    "failed to read provider cache authentication key `{}`",
                    path.display()
                )
            })?;
            if let Ok(key) = existing.try_into() {
                return Ok(key);
            }
            fs::remove_file(path).with_context(|| {
                format!(
                    "failed to replace invalid provider cache authentication key `{}`",
                    path.display()
                )
            })?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect provider cache authentication key `{}`",
                    path.display()
                )
            });
        }
    }

    let mut key = [0; AUTH_KEY_SIZE];
    getrandom::fill(&mut key).context("failed to generate provider cache authentication key")?;
    write_file_atomically(path, &key).with_context(|| {
        format!(
            "failed to persist provider cache authentication key `{}`",
            path.display()
        )
    })?;
    tracing::debug!(path = %path.display(), "Generated provider cache authentication key");
    Ok(key)
}

fn remove_stale_cache(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect stale provider cache `{}`",
                    path.display()
                )
            });
        }
    };
    let remove = if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    };
    match remove {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to remove stale provider cache `{}`", path.display())),
    }
}

fn cache_path(wasm_path: &Path, key: &[u8; 32]) -> Result<PathBuf> {
    let install_dir = wasm_path
        .parent()
        .context("provider WASM path does not have an installation directory")?;
    let install_dir = fs::canonicalize(install_dir).with_context(|| {
        format!(
            "failed to resolve provider installation directory `{}`",
            install_dir.display()
        )
    })?;
    let cache_dir = install_dir.join(CACHE_DIRECTORY);
    fs::create_dir_all(&cache_dir).with_context(|| {
        format!(
            "failed to create provider cache directory `{}`",
            cache_dir.display()
        )
    })?;
    let metadata = fs::symlink_metadata(&cache_dir).with_context(|| {
        format!(
            "failed to inspect provider cache directory `{}`",
            cache_dir.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!(
            "provider cache path `{}` is not a directory",
            cache_dir.display()
        );
    }

    let filename = format!("{}.cwasm", hex_digest(key));
    Ok(cache_dir.join(filename))
}

fn cache_lock_path(auth_key_path: &Path, key: &[u8; 32]) -> Result<PathBuf> {
    let lock_dir = auth_key_path
        .parent()
        .context("provider cache authentication key has no parent directory")?
        .join("locks");
    fs::create_dir_all(&lock_dir).with_context(|| {
        format!(
            "failed to create provider cache lock directory `{}`",
            lock_dir.display()
        )
    })?;
    Ok(lock_dir.join(format!("{}.lock", hex_digest(key))))
}

fn cache_key(engine: &Engine, wasm: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, b"strata-provider-component-cache-v1");
    hash_field(&mut hasher, &Sha256::digest(wasm));
    hash_field(&mut hasher, WASMTIME_VERSION.as_bytes());
    hash_field(&mut hasher, std::env::consts::ARCH.as_bytes());
    hash_field(&mut hasher, std::env::consts::OS.as_bytes());
    hash_field(&mut hasher, std::env::consts::FAMILY.as_bytes());
    hash_field(
        &mut hasher,
        if cfg!(target_pointer_width = "64") {
            b"64-bit"
        } else {
            b"32-bit"
        },
    );
    hash_field(
        &mut hasher,
        if cfg!(target_endian = "little") {
            b"little-endian"
        } else {
            b"big-endian"
        },
    );
    hash_field(&mut hasher, COMPILATION_SETTINGS);

    let mut compatibility_hasher = Sha256Hasher(Sha256::new());
    engine
        .precompile_compatibility_hash()
        .hash(&mut compatibility_hasher);
    hash_field(&mut hasher, &compatibility_hasher.0.finalize());

    hasher.finalize().into()
}

fn hash_field(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
}

struct Sha256Hasher(Sha256);

impl Hasher for Sha256Hasher {
    fn finish(&self) -> u64 {
        let digest = self.0.clone().finalize();
        u64::from_le_bytes(digest[..8].try_into().expect("SHA-256 digest is 32 bytes"))
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
}

fn hex_digest(digest: &[u8; 32]) -> String {
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut output, "{byte:02x}").expect("writing to a String cannot fail");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        sync::atomic::{AtomicUsize, Ordering},
    };

    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("strata-provider-cache-test-{}-{id}", process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn wasm(&self, source: &str) -> PathBuf {
            let path = self.0.join("provider.wasm");
            fs::write(&path, source).unwrap();
            path
        }

        fn auth_key(&self) -> PathBuf {
            self.0.join("user-cache/provider-cache.key")
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn artifact_path(engine: &Engine, wasm_path: &Path) -> PathBuf {
        let wasm = fs::read(wasm_path).unwrap();
        let key = cache_key(engine, &wasm);
        cache_path(wasm_path, &key).unwrap()
    }

    #[test]
    fn compiles_component_and_persists_cache_artifact() {
        let directory = TestDirectory::new();
        let wasm_path = directory.wasm("(component)");
        let engine = Engine::default();

        let component =
            load_with_auth_key_path(&engine, &wasm_path, &directory.auth_key()).unwrap();

        drop(component);
        assert!(artifact_path(&engine, &wasm_path).is_file());
    }

    #[test]
    fn loads_existing_cached_component() {
        let directory = TestDirectory::new();
        let wasm_path = directory.wasm("(component)");
        let engine = Engine::default();
        let auth_key_path = directory.auth_key();

        load_with_auth_key_path(&engine, &wasm_path, &auth_key_path).unwrap();

        let wasm = fs::read(&wasm_path).unwrap();
        let key = cache_key(&engine, &wasm);
        let cache_path = cache_path(&wasm_path, &key).unwrap();
        let auth_key = load_or_create_auth_key(&auth_key_path).unwrap();
        let cached = load_cached_component(&engine, &cache_path, &key, &auth_key).unwrap();

        assert!(cached.is_some());
    }

    #[test]
    fn recompiles_after_provider_wasm_changes() {
        let directory = TestDirectory::new();
        let wasm_path = directory.wasm("(component)");
        let engine = Engine::default();
        let auth_key_path = directory.auth_key();

        load_with_auth_key_path(&engine, &wasm_path, &auth_key_path).unwrap();
        let first_artifact = artifact_path(&engine, &wasm_path);

        fs::write(&wasm_path, "(component $changed)").unwrap();
        load_with_auth_key_path(&engine, &wasm_path, &auth_key_path).unwrap();
        let second_artifact = artifact_path(&engine, &wasm_path);

        assert_ne!(first_artifact, second_artifact);
        assert!(first_artifact.is_file());
        assert!(second_artifact.is_file());
    }

    #[test]
    fn different_wasm_hashes_use_different_cache_keys() {
        let engine = Engine::default();

        assert_ne!(
            cache_key(&engine, b"(component)"),
            cache_key(&engine, b"(component $different)")
        );
    }

    #[test]
    fn recovers_from_corrupted_cache_artifact() {
        let directory = TestDirectory::new();
        let wasm_path = directory.wasm("(component)");
        let engine = Engine::default();
        let auth_key_path = directory.auth_key();

        load_with_auth_key_path(&engine, &wasm_path, &auth_key_path).unwrap();
        let cache_path = artifact_path(&engine, &wasm_path);
        let mut bytes = fs::read(&cache_path).unwrap();
        *bytes.last_mut().unwrap() ^= 0xff;
        fs::write(&cache_path, bytes).unwrap();

        load_with_auth_key_path(&engine, &wasm_path, &auth_key_path).unwrap();

        let wasm = fs::read(&wasm_path).unwrap();
        let key = cache_key(&engine, &wasm);
        let auth_key = load_or_create_auth_key(&auth_key_path).unwrap();
        assert!(
            load_cached_component(&engine, &cache_path, &key, &auth_key)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn recovers_when_cache_entry_is_not_a_file() {
        let directory = TestDirectory::new();
        let wasm_path = directory.wasm("(component)");
        let engine = Engine::default();
        let cache_path = artifact_path(&engine, &wasm_path);
        fs::create_dir(&cache_path).unwrap();

        load_with_auth_key_path(&engine, &wasm_path, &directory.auth_key()).unwrap();

        assert!(cache_path.is_file());
    }

    #[test]
    fn recompiles_when_authenticated_artifact_cannot_be_loaded() {
        let directory = TestDirectory::new();
        let wasm_path = directory.wasm("(component)");
        let engine = Engine::default();
        let auth_key_path = directory.auth_key();

        load_with_auth_key_path(&engine, &wasm_path, &auth_key_path).unwrap();
        let wasm = fs::read(&wasm_path).unwrap();
        let key = cache_key(&engine, &wasm);
        let cache_path = cache_path(&wasm_path, &key).unwrap();
        let auth_key = load_or_create_auth_key(&auth_key_path).unwrap();
        write_cache_atomically(&cache_path, &key, b"invalid compiled artifact", &auth_key).unwrap();

        load_with_auth_key_path(&engine, &wasm_path, &auth_key_path).unwrap();

        assert!(
            load_cached_component(&engine, &cache_path, &key, &auth_key)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn compilation_failure_does_not_create_an_artifact() {
        let directory = TestDirectory::new();
        let wasm_path = directory.wasm("not wasm");
        let engine = Engine::default();

        let error =
            load_with_auth_key_path(&engine, &wasm_path, &directory.auth_key()).unwrap_err();

        assert!(format!("{error:#}").contains("failed to compile provider WASM"));
        assert!(!artifact_path(&engine, &wasm_path).exists());
    }

    #[test]
    fn cache_access_worker() {
        let Some(wasm_path) = std::env::var_os("STRATA_PROVIDER_CACHE_WASM") else {
            return;
        };
        let Some(auth_key_path) = std::env::var_os("STRATA_PROVIDER_CACHE_AUTH_KEY") else {
            return;
        };

        let engine = Engine::default();
        load_with_auth_key_path(&engine, Path::new(&wasm_path), Path::new(&auth_key_path)).unwrap();
    }

    #[test]
    fn concurrent_processes_share_cache_entry() {
        let directory = TestDirectory::new();
        let wasm_path = directory.wasm("(component)");
        let auth_key_path = directory.auth_key();
        let executable = std::env::current_exe().unwrap();
        let workers = (0..4)
            .map(|_| {
                Command::new(&executable)
                    .arg("--exact")
                    .arg("component_cache::tests::cache_access_worker")
                    .arg("--nocapture")
                    .env("STRATA_PROVIDER_CACHE_WASM", &wasm_path)
                    .env("STRATA_PROVIDER_CACHE_AUTH_KEY", &auth_key_path)
                    .spawn()
                    .unwrap()
            })
            .collect::<Vec<_>>();

        for worker in workers {
            let output = worker.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "cache worker failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let engine = Engine::default();
        let cache_path = artifact_path(&engine, &wasm_path);
        let wasm = fs::read(&wasm_path).unwrap();
        let key = cache_key(&engine, &wasm);
        let auth_key = load_or_create_auth_key(&auth_key_path).unwrap();
        assert!(
            load_cached_component(&engine, &cache_path, &key, &auth_key)
                .unwrap()
                .is_some()
        );
    }
}
