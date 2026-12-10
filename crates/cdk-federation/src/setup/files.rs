//! Protected files of the setup ceremony: secrets, invitations and final
//! configs are regular, bounded, owner-only files.

use std::io::{Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};

const MAX_PROTECTED_FEDERATION_FILE_BYTES: u64 = 1024 * 1024;

#[cfg(unix)]
static PRIVATE_FILE_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Write `value` as pretty JSON; when `private` is true, restricts permissions to owner-only.
pub fn write_json_file<T>(path: &Path, value: &T, force: bool, private: bool) -> Result<()>
where
    T: serde::Serialize + ?Sized,
{
    if private {
        return write_private_json_file(path, value, force);
    }
    let json = serde_json::to_string_pretty(value)
        .with_context(|| format!("failed to serialize {}", path.display()))?;
    write_file_contents(path, &format!("{json}\n"), !force, false)
}

/// Write `value` as pretty JSON to a file only the owner can read.
pub fn write_private_json_file<T>(path: &Path, value: &T, force: bool) -> Result<()>
where
    T: serde::Serialize + ?Sized,
{
    let json = serde_json::to_string_pretty(value)?;
    write_private_text_file(path, &format!("{json}\n"), force)
}

/// Write a file only the owner can read; `force` replaces an existing file atomically.
pub fn write_private_text_file(path: &Path, contents: &str, force: bool) -> Result<()> {
    if u64::try_from(contents.len()).unwrap_or(u64::MAX) > MAX_PROTECTED_FEDERATION_FILE_BYTES {
        bail!("protected federation output exceeds the federation file size limit");
    }
    if path.exists() && !force {
        bail!(
            "{} already exists; pass --force to overwrite generated federation material",
            path.display()
        );
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    #[cfg(unix)]
    if force {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("federation-private");
        let sequence = PRIVATE_FILE_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary_path = path.with_file_name(format!(
            ".{file_name}.{}.{sequence}.tmp",
            std::process::id()
        ));
        let result = (|| {
            write_private_file_contents(&temporary_path, contents, true)?;
            std::fs::rename(&temporary_path, path).with_context(|| {
                format!(
                    "failed to atomically replace private file {}",
                    path.display()
                )
            })
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary_path);
        }
        return result;
    }

    write_private_file_contents(path, contents, !force)
}

/// Read JSON from a bounded regular file that only the owner can read.
pub fn read_private_json_file<T>(path: &Path, label: &str) -> Result<T>
where
    T: serde::de::DeserializeOwned,
{
    let mut file = open_protected_file(path, label)?;
    let mut contents = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_PROTECTED_FEDERATION_FILE_BYTES + 1)
        .read_to_end(&mut contents)
        .with_context(|| format!("failed to read protected {label}"))?;
    if u64::try_from(contents.len()).unwrap_or(u64::MAX) > MAX_PROTECTED_FEDERATION_FILE_BYTES {
        bail!("protected {label} exceeds the federation file size limit");
    }
    serde_json::from_slice(&contents).with_context(|| format!("failed to parse protected {label}"))
}

/// Read a bounded regular file that only the owner can read.
pub fn read_private_text_file(path: &Path, label: &str) -> Result<String> {
    let mut file = open_protected_file(path, label)?;
    let mut contents = String::new();
    Read::by_ref(&mut file)
        .take(MAX_PROTECTED_FEDERATION_FILE_BYTES + 1)
        .read_to_string(&mut contents)
        .with_context(|| format!("failed to read protected {label}"))?;
    if u64::try_from(contents.len()).unwrap_or(u64::MAX) > MAX_PROTECTED_FEDERATION_FILE_BYTES {
        bail!("protected {label} exceeds the federation file size limit");
    }
    Ok(contents)
}

fn open_protected_file(path: &Path, label: &str) -> Result<std::fs::File> {
    let symlink_metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect protected {label}"))?;
    if symlink_metadata.file_type().is_symlink() || !symlink_metadata.file_type().is_file() {
        bail!("protected {label} must be a regular non-symlink file");
    }
    let file =
        std::fs::File::open(path).with_context(|| format!("failed to open protected {label}"))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect opened protected {label}"))?;
    if metadata.len() > MAX_PROTECTED_FEDERATION_FILE_BYTES {
        bail!("protected {label} exceeds the federation file size limit");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if metadata.permissions().mode() & 0o077 != 0 {
            bail!("protected {label} permissions allow group or other access");
        }
    }
    Ok(file)
}

fn write_private_file_contents(path: &Path, contents: &str, create_new: bool) -> Result<()> {
    write_file_contents(path, contents, create_new, true)
}

fn write_file_contents(path: &Path, contents: &str, create_new: bool, private: bool) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    match create_new {
        true => {
            options.create_new(true);
        }
        false => {
            options.create(true).truncate(true);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(if private { 0o600 } else { 0o644 });
    }
    let kind = if private { "private file" } else { "file" };
    let mut file = options
        .open(path)
        .with_context(|| format!("failed to create {kind} {}", path.display()))?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;

        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to restrict private file {}", path.display()))?;
    }
    file.write_all(contents.as_bytes())
        .with_context(|| format!("failed to write {kind} {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync {kind} {}", path.display()))
}

/// Read and parse a JSON file.
pub fn read_federation_json<T>(path: &Path, label: &str) -> Result<T>
where
    T: serde::de::DeserializeOwned,
{
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {label} from {}", path.display()))?;
    serde_json::from_str(&contents)
        .with_context(|| format!("failed to parse {label} JSON from {}", path.display()))
}
