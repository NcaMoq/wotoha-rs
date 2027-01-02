use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::SystemTime,
};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::YtDlpError;

const DEFAULT_TOOLS_ROOT: &str = "/wotoha/tools/ytdlp";
const DEFAULT_CLI_PATH: &str = "/app/tools/yt-dlp-fallback";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum YtDlpOrigin {
    Explicit,
    Managed,
    Image,
}

impl YtDlpOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Managed => "managed",
            Self::Image => "image",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackendSelection {
    pub path: PathBuf,
    pub version: String,
    pub origin: YtDlpOrigin,
    pub python_zipapp: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolchainSelection {
    pub cli: BackendSelection,
    pub python: BackendSelection,
    pub image_python: BackendSelection,
}

#[derive(Clone, Debug, Deserialize)]
struct Manifest {
    schema_version: u32,
    repository: String,
    version: String,
    verified_at: String,
    files: ManifestFiles,
}

#[derive(Clone, Debug, Deserialize)]
struct ManifestFiles {
    #[serde(rename = "yt-dlp_linux")]
    cli: ManifestFile,
    #[serde(rename = "yt-dlp")]
    python_zipapp: ManifestFile,
}

#[derive(Clone, Debug, Deserialize)]
struct ManifestFile {
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug)]
struct ManagedVersion {
    directory: PathBuf,
    version: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FileStamp {
    size: u64,
    modified: Option<SystemTime>,
    inode: u64,
    #[cfg(unix)]
    change_time: (i64, i64),
    #[cfg(not(unix))]
    change_time: Option<SystemTime>,
}

static HASH_CACHE: OnceLock<Mutex<HashMap<PathBuf, (FileStamp, String)>>> = OnceLock::new();
static WARNED_MANAGED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

pub async fn resolve_toolchain() -> Result<ToolchainSelection, YtDlpError> {
    let root = match std::env::var_os("WOTOHA_YTDLP_TOOLS_DIR") {
        Some(path) => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err(YtDlpError::RelativePath(path.display().to_string()));
            }
            path
        }
        None => PathBuf::from(DEFAULT_TOOLS_ROOT),
    };
    let image_version = image_version();
    let managed = match current_managed_version(&root).await {
        Ok(version) => version,
        Err(reason) => {
            if root.join("current").exists() || fs::symlink_metadata(root.join("current")).is_ok() {
                let target = fs::read_link(root.join("current"))
                    .map(|target| target.display().to_string())
                    .unwrap_or_else(|_| "unreadable".to_owned());
                warn_managed_once(
                    format!("{}:{target}", root.display()),
                    &format!("managed yt-dlp version ignored ({reason}); using image version"),
                );
            }
            None
        }
    }
    .filter(|candidate| is_newer(&candidate.version, &image_version));

    let image_cli_path = std::env::var_os("WOTOHA_YTDLP_IMAGE_CLI_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CLI_PATH));
    let image_python_path = std::env::var_os("WOTOHA_YTDLP_PYTHON_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/bin/python3"));
    let image_python_version = std::env::var("WOTOHA_YTDLP_PYTHON_EXPECTED_VERSION")
        .unwrap_or_else(|_| image_version.clone());

    let cli = choose_cli_selection(
        std::env::var_os("WOTOHA_YTDLP_PATH").map(PathBuf::from),
        managed.as_ref(),
        image_cli_path,
        image_version,
    )?;

    let image_python = BackendSelection {
        path: image_python_path,
        version: image_python_version,
        origin: YtDlpOrigin::Image,
        python_zipapp: None,
    };
    let python = choose_python_selection(managed.as_ref(), image_python.clone());

    Ok(ToolchainSelection {
        cli,
        python,
        image_python,
    })
}

fn choose_python_selection(
    managed: Option<&ManagedVersion>,
    image_python: BackendSelection,
) -> BackendSelection {
    managed.map_or(image_python, |managed| BackendSelection {
        path: managed.directory.join("yt-dlp"),
        version: managed.version.clone(),
        origin: YtDlpOrigin::Managed,
        python_zipapp: Some(managed.directory.join("yt-dlp")),
    })
}

fn choose_cli_selection(
    explicit: Option<PathBuf>,
    managed: Option<&ManagedVersion>,
    image_path: PathBuf,
    image_version: String,
) -> Result<BackendSelection, YtDlpError> {
    if let Some(path) = explicit {
        if !path.is_absolute() {
            return Err(YtDlpError::RelativePath(path.display().to_string()));
        }
        return Ok(BackendSelection {
            path,
            version: "unknown".to_owned(),
            origin: YtDlpOrigin::Explicit,
            python_zipapp: None,
        });
    }
    if let Some(managed) = managed {
        return Ok(BackendSelection {
            path: managed.directory.join("yt-dlp_linux"),
            version: managed.version.clone(),
            origin: YtDlpOrigin::Managed,
            python_zipapp: None,
        });
    }
    if !image_path.is_absolute() {
        return Err(YtDlpError::RelativePath(image_path.display().to_string()));
    }
    Ok(BackendSelection {
        path: image_path,
        version: image_version,
        origin: YtDlpOrigin::Image,
        python_zipapp: None,
    })
}

pub(super) fn worker_selection_changed(
    current_path: &Path,
    current_version: &str,
    next: &BackendSelection,
) -> bool {
    current_path != next.path || current_version != next.version
}

pub async fn verified_directory(path: &Path) -> Result<BackendSelection, YtDlpError> {
    if !path.is_absolute() {
        return Err(YtDlpError::RelativePath(path.display().to_string()));
    }
    let directory = fs::canonicalize(path).map_err(|_| YtDlpError::UnverifiedManagedTool {
        path: path.display().to_string(),
    })?;
    let (manifest, directory) = verify_directory(directory).await?;
    Ok(BackendSelection {
        path: directory.join("yt-dlp_linux"),
        version: manifest.version,
        origin: YtDlpOrigin::Managed,
        python_zipapp: Some(directory.join("yt-dlp")),
    })
}

async fn current_managed_version(root: &Path) -> Result<Option<ManagedVersion>, String> {
    let root = match fs::canonicalize(root) {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("tools root unavailable: {error}")),
    };
    let versions = fs::canonicalize(root.join("versions"))
        .map_err(|error| format!("versions directory unavailable: {error}"))?;
    if versions.parent() != Some(root.as_path())
        || fs::symlink_metadata(root.join("versions"))
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err("versions directory resolves outside the tools root".to_owned());
    }
    let current = fs::canonicalize(root.join("current"))
        .map_err(|error| format!("current link unavailable: {error}"))?;
    if current.parent() != Some(versions.as_path()) {
        return Err("current link resolves outside versions/".to_owned());
    }
    let name = current
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "current version directory name is invalid".to_owned())?
        .to_owned();
    let (manifest, directory) = verify_directory(current)
        .await
        .map_err(|error| error.to_string())?;
    if manifest.version != name {
        return Err("manifest version does not match its directory".to_owned());
    }
    Ok(Some(ManagedVersion {
        directory,
        version: manifest.version,
    }))
}

async fn verify_directory(directory: PathBuf) -> Result<(Manifest, PathBuf), YtDlpError> {
    let manifest_path = directory.join("manifest.json");
    let metadata = fs::symlink_metadata(&manifest_path).map_err(|_| invalid(&manifest_path))?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > MAX_MANIFEST_BYTES
    {
        return Err(invalid(&manifest_path));
    }
    let bytes = fs::read(&manifest_path).map_err(|_| invalid(&manifest_path))?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| invalid(&manifest_path))?;
    if manifest.schema_version != 1
        || !matches!(
            manifest.repository.as_str(),
            "yt-dlp/yt-dlp" | "yt-dlp/yt-dlp-nightly-builds"
        )
        || !valid_version(&manifest.version)
        || manifest.verified_at.is_empty()
    {
        return Err(invalid(&manifest_path));
    }

    for (filename, expected) in [
        ("yt-dlp_linux", &manifest.files.cli),
        ("yt-dlp", &manifest.files.python_zipapp),
    ] {
        if expected.size == 0 || !valid_sha256(&expected.sha256) {
            return Err(invalid(&manifest_path));
        }
        let file_path = directory.join(filename);
        if filename == "yt-dlp_linux" && !is_executable(&file_path) {
            return Err(invalid(&file_path));
        }
        if !verified_file(&file_path, expected).await? {
            return Err(invalid(&file_path));
        }
    }
    Ok((manifest, directory))
}

async fn verified_file(path: &Path, expected: &ManifestFile) -> Result<bool, YtDlpError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| invalid(path))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() != expected.size {
        return Ok(false);
    }
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        metadata.ino()
    };
    #[cfg(unix)]
    let change_time = {
        use std::os::unix::fs::MetadataExt;
        (metadata.ctime(), metadata.ctime_nsec())
    };
    #[cfg(not(unix))]
    let inode = 0;
    #[cfg(not(unix))]
    let change_time = metadata.created().ok();
    let stamp = FileStamp {
        size: metadata.len(),
        modified: metadata.modified().ok(),
        inode,
        change_time,
    };
    let cache = HASH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((cached_stamp, digest)) = cache
        .lock()
        .expect("yt-dlp hash cache lock poisoned")
        .get(path)
        && cached_stamp == &stamp
    {
        return Ok(digest == &expected.sha256);
    }
    let hash_path = path.to_owned();
    let digest = tokio::task::spawn_blocking(move || hash_file(&hash_path))
        .await
        .map_err(|_| invalid(path))?
        .map_err(|_| invalid(path))?;
    let after = fs::symlink_metadata(path).map_err(|_| invalid(path))?;
    #[cfg(unix)]
    let after_inode = {
        use std::os::unix::fs::MetadataExt;
        after.ino()
    };
    #[cfg(unix)]
    let after_change_time = {
        use std::os::unix::fs::MetadataExt;
        (after.ctime(), after.ctime_nsec())
    };
    #[cfg(not(unix))]
    let after_inode = 0;
    #[cfg(not(unix))]
    let after_change_time = after.created().ok();
    let after_stamp = FileStamp {
        size: after.len(),
        modified: after.modified().ok(),
        inode: after_inode,
        change_time: after_change_time,
    };
    if after_stamp != stamp {
        return Ok(false);
    }
    let mut cache = cache.lock().expect("yt-dlp hash cache lock poisoned");
    if cache.len() >= 64
        && !cache.contains_key(path)
        && let Some(oldest) = cache.keys().next().cloned()
    {
        cache.remove(&oldest);
    }
    cache.insert(path.to_owned(), (stamp, digest.clone()));
    Ok(digest == expected.sha256)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn image_version() -> String {
    std::env::var("WOTOHA_YTDLP_IMAGE_VERSION")
        .or_else(|_| std::env::var("WOTOHA_YTDLP_PYTHON_EXPECTED_VERSION"))
        .unwrap_or_else(|_| "0.0.0".to_owned())
}

pub fn valid_version(version: &str) -> bool {
    let parts = version.split('.').collect::<Vec<_>>();
    (parts.len() == 3 || parts.len() == 4)
        && parts[0].len() == 4
        && parts[1].len() == 2
        && parts[2].len() == 2
        && (parts.len() == 3 || parts[3].len() == 6)
        && parts
            .iter()
            .all(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
}

pub fn version_key(version: &str) -> Option<(u32, u32, u32, u32)> {
    if !valid_version(version) {
        return None;
    }
    let parts = version
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some((parts[0], parts[1], parts[2], *parts.get(3).unwrap_or(&0)))
}

pub fn is_newer(candidate: &str, image: &str) -> bool {
    version_key(candidate)
        .zip(version_key(image))
        .is_some_and(|(left, right)| left > right)
}

fn valid_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn invalid(path: &Path) -> YtDlpError {
    YtDlpError::UnverifiedManagedTool {
        path: path.display().to_string(),
    }
}

pub fn warn_managed_once(key: impl Into<String>, message: &str) -> bool {
    let key = key.into();
    let warned = WARNED_MANAGED.get_or_init(|| Mutex::new(HashSet::new()));
    if warned
        .lock()
        .expect("yt-dlp warning lock poisoned")
        .insert(key)
    {
        tracing::warn!("{message}");
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("wotoha-ytdlp-managed-{name}-{nonce}"));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn write_version(directory: &Path, version: &str, cli: &[u8], python: &[u8]) {
        fs::create_dir_all(directory).unwrap();
        fs::write(directory.join("yt-dlp_linux"), cli).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                directory.join("yt-dlp_linux"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        fs::write(directory.join("yt-dlp"), python).unwrap();
        let manifest = serde_json::json!({
            "schema_version": 1,
            "repository": "yt-dlp/yt-dlp-nightly-builds",
            "version": version,
            "verified_at": "2026-12-27T00:00:00Z",
            "files": {
                "yt-dlp_linux": { "size": cli.len(), "sha256": digest(cli) },
                "yt-dlp": { "size": python.len(), "sha256": digest(python) }
            }
        });
        fs::write(
            directory.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn compares_official_version_components_numerically() {
        assert!(is_newer("2026.12.01.000001", "2026.12.01"));
        assert!(is_newer("2027.01.01", "2026.12.31.235959"));
        assert!(!is_newer("2026.07.23.234303", "2026.07.23.234303"));
        assert!(!is_newer("2026.07.22.999999", "2026.07.23"));
        assert!(!is_newer("2026.7.23", "2026.07.22"));
    }

    #[tokio::test]
    async fn verifies_both_managed_files_and_rejects_tampering() {
        let root = temp_dir("tamper");
        let version_dir = root.join("versions/2026.12.27.010203");
        write_version(
            &version_dir,
            "2026.12.27.010203",
            b"cli bytes",
            b"zip bytes",
        );
        assert!(verify_directory(version_dir.clone()).await.is_ok());

        let damaged_file = version_dir.join("yt-dlp");
        fs::write(&damaged_file, b"bad zip!!").unwrap();
        let damaged = File::options().write(true).open(&damaged_file).unwrap();
        damaged
            .set_times(
                fs::FileTimes::new()
                    .set_modified(SystemTime::now() + std::time::Duration::from_secs(2)),
            )
            .unwrap();
        assert!(verify_directory(version_dir).await.is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn exact_canary_directory_accepts_a_verified_staging_path() {
        let root = temp_dir("canary-version-mismatch");
        let version_dir = root.join("versions/2026.12.27");
        write_version(&version_dir, "2026.12.28", b"cli bytes", b"zip bytes");
        assert!(verified_directory(&version_dir).await.is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn hash_cache_invalidates_when_file_stamp_changes() {
        let root = temp_dir("cache");
        let version_dir = root.join("versions/2026.12.27");
        write_version(&version_dir, "2026.12.27", b"cli", b"python");
        assert!(verify_directory(version_dir.clone()).await.is_ok());
        write_version(&version_dir, "2026.12.27", b"different cli", b"python");
        assert!(verify_directory(version_dir).await.is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn current_link_cannot_escape_the_tools_root() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("escape-root");
        let outside_root = temp_dir("escape-target");
        let outside = outside_root.join("2026.12.27");
        write_version(&outside, "2026.12.27", b"cli", b"python");
        fs::create_dir_all(root.join("versions")).unwrap();
        symlink(&outside, root.join("current")).unwrap();
        assert!(current_managed_version(&root).await.is_err());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside_root).unwrap();
    }

    #[test]
    fn cli_selection_prefers_explicit_then_newer_managed_then_image() {
        let managed = ManagedVersion {
            directory: PathBuf::from("/data/tools/ytdlp/versions/2026.12.27"),
            version: "2026.12.27".to_owned(),
        };
        let image = PathBuf::from("/app/tools/yt-dlp-fallback");
        let explicit = choose_cli_selection(
            Some(PathBuf::from("/custom/yt-dlp")),
            Some(&managed),
            image.clone(),
            "2026.07.23.234303".to_owned(),
        )
        .unwrap();
        assert_eq!(explicit.origin, YtDlpOrigin::Explicit);
        let current = choose_cli_selection(
            None,
            Some(&managed),
            image.clone(),
            "2026.07.23.234303".to_owned(),
        )
        .unwrap();
        assert_eq!(current.origin, YtDlpOrigin::Managed);
        let fallback =
            choose_cli_selection(None, None, image.clone(), "2026.07.23.234303".to_owned())
                .unwrap();
        assert_eq!(fallback.origin, YtDlpOrigin::Image);
        assert_eq!(fallback.path, image);
    }

    #[test]
    fn python_selection_prefers_managed_zipapp_then_image_package() {
        let managed = ManagedVersion {
            directory: PathBuf::from("/data/tools/ytdlp/versions/2026.12.27"),
            version: "2026.12.27".to_owned(),
        };
        let image = BackendSelection {
            path: PathBuf::from("/app/python/bin/python"),
            version: "2026.07.23.234303".to_owned(),
            origin: YtDlpOrigin::Image,
            python_zipapp: None,
        };
        let selected = choose_python_selection(Some(&managed), image.clone());
        assert_eq!(selected.origin, YtDlpOrigin::Managed);
        assert_eq!(selected.version, "2026.12.27");
        assert_eq!(selected.path, managed.directory.join("yt-dlp"));
        assert_eq!(
            selected.python_zipapp,
            Some(managed.directory.join("yt-dlp"))
        );
        assert_eq!(choose_python_selection(None, image.clone()), image);
    }

    #[test]
    fn worker_selection_changes_when_version_path_changes() {
        let first = BackendSelection {
            path: PathBuf::from("/data/versions/2026.12.27/yt-dlp"),
            version: "2026.12.27".to_owned(),
            origin: YtDlpOrigin::Managed,
            python_zipapp: Some(PathBuf::from("/data/versions/2026.12.27/yt-dlp")),
        };
        let second = BackendSelection {
            path: PathBuf::from("/data/versions/2026.12.28/yt-dlp"),
            version: "2026.12.28".to_owned(),
            origin: YtDlpOrigin::Managed,
            python_zipapp: Some(PathBuf::from("/data/versions/2026.12.28/yt-dlp")),
        };
        assert!(worker_selection_changed(
            &first.path,
            &first.version,
            &second
        ));
        assert!(!worker_selection_changed(
            &second.path,
            &second.version,
            &second
        ));
    }

    #[test]
    fn managed_warning_is_once_per_key() {
        let key = format!("managed-warning-test-{}", std::process::id());
        assert!(warn_managed_once(
            key.clone(),
            "managed yt-dlp test warning"
        ));
        assert!(!warn_managed_once(
            key,
            "managed yt-dlp duplicate test warning"
        ));
    }
}
