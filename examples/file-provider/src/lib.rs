use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use strata_provider_sdk::{Guest, ProviderError, ResourceDefinition, ResourceState};

const RESOURCE_TYPE: &str = "local_file";
const DEFAULT_ROOT: &str = "/project";
const DATA_ROOT: &str = "/data";
const INDEX_FILE: &str = "local-file-index.json";

static CONFIGURED_ROOT: OnceLock<Mutex<PathBuf>> = OnceLock::new();
static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

pub struct FileProvider {
    root: PathBuf,
    data_dir: PathBuf,
}

#[derive(Deserialize)]
struct FileConfig {
    #[serde(default = "default_root")]
    root: PathBuf,
}

#[derive(Debug, Deserialize, Serialize)]
struct LocalFileAttributes {
    filename: PathBuf,
    content: String,
    #[serde(default = "default_file_permission")]
    file_permission: String,
}

#[derive(Deserialize, Serialize)]
struct FileRecord {
    filename: PathBuf,
    file_permission: String,
}

#[derive(Deserialize, Serialize)]
struct FileIndex {
    version: u32,
    #[serde(default)]
    resources: BTreeMap<String, FileRecord>,
}

impl Default for FileIndex {
    fn default() -> Self {
        Self {
            version: 1,
            resources: BTreeMap::new(),
        }
    }
}

fn default_root() -> PathBuf {
    PathBuf::from(DEFAULT_ROOT)
}

fn default_file_permission() -> String {
    "0644".into()
}

fn provider_error(code: &str, message: impl std::fmt::Display) -> ProviderError {
    ProviderError {
        code: code.into(),
        message: message.to_string(),
        retryable: false,
    }
}

impl FileProvider {
    fn new(root: PathBuf, data_dir: PathBuf) -> Self {
        Self { root, data_dir }
    }

    fn configured() -> Result<Self, ProviderError> {
        let root = CONFIGURED_ROOT
            .get_or_init(|| Mutex::new(default_root()))
            .lock()
            .map_err(|_| provider_error("configuration_error", "Provider root is unavailable"))?
            .clone();
        Ok(Self::new(root, PathBuf::from(DATA_ROOT)))
    }

    fn configure(config: String) -> Result<(), ProviderError> {
        let config: FileConfig = serde_json::from_str(&config)
            .map_err(|error| provider_error("invalid_config", error))?;
        let root = normalize_root(config.root)?;
        let mut configured_root = CONFIGURED_ROOT
            .get_or_init(|| Mutex::new(default_root()))
            .lock()
            .map_err(|_| provider_error("configuration_error", "Provider root is unavailable"))?;
        *configured_root = root;
        Ok(())
    }

    fn resolve(&self, filename: &Path) -> Result<PathBuf, ProviderError> {
        Ok(self.root.join(normalize_filename(filename)?))
    }

    fn create(&self, definition: ResourceDefinition) -> Result<ResourceState, ProviderError> {
        validate_resource_type(&definition.resource_type)?;
        let attributes = decode_attributes(&definition.attributes, &definition.address)?;
        let path = self.resolve(&attributes.filename)?;
        let mut index = self.load_index()?;
        ensure_filename_available(&index, &definition.address, &attributes.filename)?;

        self.write_file(&path, &attributes.content, &attributes.file_permission)?;
        index.resources.insert(
            definition.address.clone(),
            FileRecord {
                filename: attributes.filename.clone(),
                file_permission: attributes.file_permission.clone(),
            },
        );
        self.store_index(&index)?;

        resource_state(&definition.address, attributes)
    }

    fn update(
        &self,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Result<ResourceState, ProviderError> {
        validate_resource_type(&desired.resource_type)?;
        if current.address != desired.address {
            return Err(provider_error(
                "invalid_resource",
                "Current and desired resource addresses do not match",
            ));
        }

        let current_attributes = decode_attributes(&current.attributes, &current.address)?;
        let desired_attributes = decode_attributes(&desired.attributes, &desired.address)?;
        let old_path = self.resolve(&current_attributes.filename)?;
        let new_path = self.resolve(&desired_attributes.filename)?;
        let mut index = self.load_index()?;
        ensure_filename_available(&index, &desired.address, &desired_attributes.filename)?;

        self.write_file(
            &new_path,
            &desired_attributes.content,
            &desired_attributes.file_permission,
        )?;
        if old_path != new_path {
            remove_file_if_present(&old_path)?;
        }

        index.resources.insert(
            desired.address.clone(),
            FileRecord {
                filename: desired_attributes.filename.clone(),
                file_permission: desired_attributes.file_permission.clone(),
            },
        );
        self.store_index(&index)?;

        resource_state(&desired.address, desired_attributes)
    }

    fn read(&self, address: String) -> Result<Option<ResourceState>, ProviderError> {
        let index = self.load_index()?;
        let Some(record) = index.resources.get(&address) else {
            return Ok(None);
        };
        let path = self.resolve(&record.filename)?;
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(provider_error(
                    "file_read_failed",
                    format!("failed to read `{}`: {error}", path.display()),
                ));
            }
        };
        let attributes = LocalFileAttributes {
            filename: record.filename.clone(),
            content,
            file_permission: record.file_permission.clone(),
        };

        resource_state(&address, attributes).map(Some)
    }

    fn delete(&self, state: ResourceState) -> Result<(), ProviderError> {
        let attributes = decode_attributes(&state.attributes, &state.address)?;
        let path = self.resolve(&attributes.filename)?;
        remove_file_if_present(&path)?;

        let mut index = self.load_index()?;
        index.resources.remove(&state.address);
        self.store_index(&index)
    }

    fn load_index(&self) -> Result<FileIndex, ProviderError> {
        let path = self.data_dir.join(INDEX_FILE);
        let contents = match fs::read(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(FileIndex::default());
            }
            Err(error) => {
                return Err(provider_error(
                    "state_read_failed",
                    format!(
                        "failed to read provider index `{}`: {error}",
                        path.display()
                    ),
                ));
            }
        };
        let index: FileIndex = serde_json::from_slice(&contents)
            .map_err(|error| provider_error("invalid_provider_state", error))?;
        if index.version != 1 {
            return Err(provider_error(
                "invalid_provider_state",
                format!("unsupported provider index version {}", index.version),
            ));
        }
        Ok(index)
    }

    fn store_index(&self, index: &FileIndex) -> Result<(), ProviderError> {
        let path = self.data_dir.join(INDEX_FILE);
        fs::create_dir_all(&self.data_dir).map_err(|error| {
            provider_error(
                "state_write_failed",
                format!("failed to create `{}`: {error}", self.data_dir.display()),
            )
        })?;
        let contents = serde_json::to_vec(index)
            .map_err(|error| provider_error("state_write_failed", error))?;
        write_atomically(&path, &contents).map_err(|error| {
            provider_error(
                "state_write_failed",
                format!(
                    "failed to store provider index `{}`: {error}",
                    path.display()
                ),
            )
        })
    }

    fn write_file(
        &self,
        path: &Path,
        content: &str,
        file_permission: &str,
    ) -> Result<(), ProviderError> {
        let mode = parse_file_permission(file_permission)?;
        let parent = path
            .parent()
            .ok_or_else(|| provider_error("invalid_path", "File path has no parent directory"))?;
        fs::create_dir_all(parent).map_err(|error| {
            provider_error(
                "directory_create_failed",
                format!("failed to create `{}`: {error}", parent.display()),
            )
        })?;
        write_atomically_with_permissions(path, content.as_bytes(), mode).map_err(|error| {
            provider_error(
                "file_write_failed",
                format!("failed to write `{}`: {error}", path.display()),
            )
        })
    }
}

impl Default for FileProvider {
    fn default() -> Self {
        Self::new(default_root(), PathBuf::from(DATA_ROOT))
    }
}

impl Guest for FileProvider {
    fn configure(config: String) -> Result<(), ProviderError> {
        Self::configure(config)
    }

    fn get_schema() -> Result<String, ProviderError> {
        Ok(serde_json::json!({
            "resource_schemas": {
                "local_file": {
                    "attributes": {
                        "filename": { "type": "string", "required": true },
                        "content": { "type": "string", "required": true },
                        "file_permission": {
                            "type": "string",
                            "optional": true,
                            "description": "Octal file mode applied on Unix; WASI does not support chmod."
                        }
                    }
                }
            }
        })
        .to_string())
    }

    fn read(address: String) -> Result<Option<ResourceState>, ProviderError> {
        Self::configured()?.read(address)
    }

    fn create(definition: ResourceDefinition) -> Result<ResourceState, ProviderError> {
        Self::configured()?.create(definition)
    }

    fn update(
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Result<ResourceState, ProviderError> {
        Self::configured()?.update(current, desired)
    }

    fn delete(state: ResourceState) -> Result<(), ProviderError> {
        Self::configured()?.delete(state)
    }
}

fn normalize_root(root: PathBuf) -> Result<PathBuf, ProviderError> {
    if root
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(provider_error(
            "invalid_config",
            "Provider root cannot contain parent-directory traversal",
        ));
    }

    let root = if root.is_absolute() {
        root
    } else {
        Path::new(DEFAULT_ROOT).join(root)
    };
    if !root.starts_with(DEFAULT_ROOT) {
        return Err(provider_error(
            "invalid_config",
            format!("Provider root must be inside `{DEFAULT_ROOT}`"),
        ));
    }

    Ok(root)
}

fn validate_resource_type(resource_type: &str) -> Result<(), ProviderError> {
    if resource_type != RESOURCE_TYPE {
        return Err(provider_error(
            "unsupported_resource_type",
            format!("unsupported resource type `{resource_type}`"),
        ));
    }
    Ok(())
}

fn decode_attributes(
    attributes: &str,
    address: &str,
) -> Result<LocalFileAttributes, ProviderError> {
    let mut attributes: LocalFileAttributes = serde_json::from_str(attributes)
        .map_err(|error| provider_error("invalid_attributes", error))?;
    attributes.filename = normalize_filename(&attributes.filename)?;
    parse_file_permission(&attributes.file_permission).map_err(|error| {
        provider_error(
            "invalid_file_permission",
            format!("resource `{address}`: {}", error.message),
        )
    })?;
    Ok(attributes)
}

fn normalize_filename(filename: &Path) -> Result<PathBuf, ProviderError> {
    let mut normalized = PathBuf::new();
    for component in filename.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(provider_error(
                    "invalid_path",
                    "Filename must be a relative path without parent traversal",
                ));
            }
        }
    }

    if normalized.as_os_str().is_empty() {
        return Err(provider_error(
            "invalid_path",
            "Filename must not be empty or refer to the provider root",
        ));
    }

    Ok(normalized)
}

fn parse_file_permission(permission: &str) -> Result<u32, ProviderError> {
    let mode = u32::from_str_radix(permission, 8)
        .map_err(|error| provider_error("invalid_file_permission", error))?;
    if mode > 0o777 {
        return Err(provider_error(
            "invalid_file_permission",
            "File permissions must be an octal mode between 0000 and 0777",
        ));
    }
    Ok(mode)
}

fn ensure_filename_available(
    index: &FileIndex,
    address: &str,
    filename: &Path,
) -> Result<(), ProviderError> {
    if let Some((existing_address, _)) =
        index.resources.iter().find(|(existing_address, record)| {
            existing_address.as_str() != address && record.filename == filename
        })
    {
        return Err(provider_error(
            "duplicate_filename",
            format!("filename is already managed by resource `{existing_address}`"),
        ));
    }
    Ok(())
}

fn resource_state(
    address: &str,
    attributes: LocalFileAttributes,
) -> Result<ResourceState, ProviderError> {
    let attributes = serde_json::to_string(&attributes)
        .map_err(|error| provider_error("state_serialize_failed", error))?;
    Ok(ResourceState {
        address: address.to_owned(),
        attributes,
    })
}

fn remove_file_if_present(path: &Path) -> Result<(), ProviderError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(provider_error(
            "file_delete_failed",
            format!("failed to remove `{}`: {error}", path.display()),
        )),
    }
}

fn write_atomically(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    write_atomically_with(path, contents, None)
}

fn write_atomically_with_permissions(
    path: &Path,
    contents: &[u8],
    mode: u32,
) -> std::io::Result<()> {
    write_atomically_with(path, contents, Some(mode))
}

fn write_atomically_with(path: &Path, contents: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary_path = parent.join(format!(
        ".strata-file-{}.tmp",
        NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        if let Some(mode) = mode {
            set_file_permission(&temporary_path, mode)?;
        }
        fs::rename(&temporary_path, path)
    })();

    if result.is_err() && temporary_path.exists() {
        fs::remove_file(&temporary_path)?;
    }
    result
}

#[cfg(unix)]
fn set_file_permission(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(all(not(unix), not(target_os = "wasi")))]
fn set_file_permission(path: &Path, mode: u32) -> std::io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_readonly(mode & 0o222 == 0);
    fs::set_permissions(path, permissions)
}

#[cfg(target_os = "wasi")]
fn set_file_permission(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

strata_provider_sdk::export!(FileProvider);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

    struct TestDirectories {
        root: PathBuf,
        data: PathBuf,
    }

    impl TestDirectories {
        fn new() -> Self {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir()
                .join(format!("strata-file-provider-{}-{id}", std::process::id()));
            let root = base.join("project");
            let data = base.join("data");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir_all(&data).unwrap();
            Self { root, data }
        }

        fn provider(&self) -> FileProvider {
            FileProvider::new(self.root.clone(), self.data.clone())
        }
    }

    impl Drop for TestDirectories {
        fn drop(&mut self) {
            if let Some(base) = self.root.parent() {
                fs::remove_dir_all(base).unwrap();
            }
        }
    }

    fn definition(address: &str, filename: &str, content: &str) -> ResourceDefinition {
        ResourceDefinition {
            address: address.to_owned(),
            resource_type: RESOURCE_TYPE.to_owned(),
            attributes: serde_json::json!({
                "filename": filename,
                "content": content,
            })
            .to_string(),
        }
    }

    #[test]
    fn create_writes_file_and_read_returns_current_content() {
        let directories = TestDirectories::new();
        let provider = directories.provider();

        let state = provider
            .create(definition("local_file.test", "nested/test.txt", "created"))
            .unwrap();
        let read = provider
            .read("local_file.test".to_owned())
            .unwrap()
            .unwrap();

        assert_eq!(
            fs::read_to_string(directories.root.join("nested/test.txt")).unwrap(),
            "created"
        );
        assert_eq!(read.address, state.address);
        let attributes: LocalFileAttributes = serde_json::from_str(&read.attributes).unwrap();
        assert_eq!(attributes.content, "created");
        assert_eq!(attributes.filename, PathBuf::from("nested/test.txt"));
        assert_eq!(attributes.file_permission, "0644");
    }

    #[test]
    fn update_rewrites_file_and_moves_it_when_filename_changes() {
        let directories = TestDirectories::new();
        let provider = directories.provider();
        let current = provider
            .create(definition("local_file.test", "old.txt", "old"))
            .unwrap();

        provider
            .update(current, definition("local_file.test", "new.txt", "updated"))
            .unwrap();

        assert!(!directories.root.join("old.txt").exists());
        assert_eq!(
            fs::read_to_string(directories.root.join("new.txt")).unwrap(),
            "updated"
        );
        let read = provider
            .read("local_file.test".to_owned())
            .unwrap()
            .unwrap();
        let attributes: LocalFileAttributes = serde_json::from_str(&read.attributes).unwrap();
        assert_eq!(attributes.content, "updated");
        assert_eq!(attributes.filename, PathBuf::from("new.txt"));
    }

    #[test]
    fn delete_removes_file_and_provider_index_entry() {
        let directories = TestDirectories::new();
        let provider = directories.provider();
        let state = provider
            .create(definition("local_file.test", "test.txt", "created"))
            .unwrap();

        provider.delete(state).unwrap();

        assert!(!directories.root.join("test.txt").exists());
        assert!(
            provider
                .read("local_file.test".to_owned())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_absolute_and_parent_traversal_paths() {
        let directories = TestDirectories::new();
        let provider = directories.provider();

        for filename in [
            "/tmp/outside.txt",
            "../outside.txt",
            "nested/../../outside.txt",
        ] {
            let error = provider
                .create(definition("local_file.test", filename, "content"))
                .unwrap_err();
            assert_eq!(error.code, "invalid_path");
        }
    }

    #[test]
    fn rejects_duplicate_managed_filenames() {
        let directories = TestDirectories::new();
        let provider = directories.provider();
        provider
            .create(definition("local_file.first", "shared.txt", "first"))
            .unwrap();

        let error = provider
            .create(definition("local_file.second", "shared.txt", "second"))
            .unwrap_err();

        assert_eq!(error.code, "duplicate_filename");
        assert_eq!(
            fs::read_to_string(directories.root.join("shared.txt")).unwrap(),
            "first"
        );
    }

    #[test]
    fn rejects_invalid_permission_modes() {
        let directories = TestDirectories::new();
        let provider = directories.provider();
        let mut definition = definition("local_file.test", "test.txt", "content");
        let mut attributes: serde_json::Value =
            serde_json::from_str(&definition.attributes).unwrap();
        attributes["file_permission"] = serde_json::json!("0899");
        definition.attributes = attributes.to_string();

        let error = provider.create(definition).unwrap_err();

        assert_eq!(error.code, "invalid_file_permission");
        assert!(!directories.root.join("test.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn create_applies_configured_unix_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let directories = TestDirectories::new();
        let provider = directories.provider();
        let mut definition = definition("local_file.test", "test.txt", "content");
        let mut attributes: serde_json::Value =
            serde_json::from_str(&definition.attributes).unwrap();
        attributes["file_permission"] = serde_json::json!("0600");
        definition.attributes = attributes.to_string();

        provider.create(definition).unwrap();

        let permissions = fs::metadata(directories.root.join("test.txt"))
            .unwrap()
            .permissions();
        assert_eq!(permissions.mode() & 0o777, 0o600);
    }
}
