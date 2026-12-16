use std::fs::{self, create_dir_all, remove_file, rename};
use std::path::{Path, PathBuf};
use std::process::Command;
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::error::AppError;
use crate::runtime::guest::{ImageConfig, install_init};

/// Minimum size in MB required for a functional ext4 filesystem with journal and inode tables.
pub const MIN_EXT4_SIZE_MB: u64 = 20;

/// Default padding percentage added over raw directory size to accommodate ext4 metadata and runtime writes.
pub const DEFAULT_PADDING_PERCENT: u32 = 50;

/// Searches for the `mkfs.ext4` or `mke2fs` binary across standard system paths and Homebrew keg-only locations.
pub fn find_mkfs_binary() -> Result<PathBuf, AppError> {
    // 1. Check custom environment override
    if let Ok(custom_path) = std::env::var("MKFS_EXT4_PATH") {
        let path = PathBuf::from(custom_path);
        if path.is_file() {
            return Ok(path);
        }
    }

    // 2. Candidate binary names and known platform locations
    let candidates = [
        "mkfs.ext4",
        "mke2fs",
        "/opt/homebrew/opt/e2fsprogs/sbin/mkfs.ext4",
        "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs",
        "/opt/homebrew/sbin/mkfs.ext4",
        "/usr/local/opt/e2fsprogs/sbin/mkfs.ext4",
        "/usr/local/sbin/mkfs.ext4",
        "/sbin/mkfs.ext4",
        "/usr/sbin/mkfs.ext4",
    ];

    for candidate in candidates {
        // If it's an absolute path, check directly
        let path = PathBuf::from(candidate);
        if path.is_absolute() && path.is_file() {
            return Ok(path);
        }

        // If it's a command name, check if it's executable via standard PATH
        if !candidate.contains('/') {
            let output = Command::new("which").arg(candidate).output();
            if let Ok(out) = output
                && out.status.success()
            {
                let resolved = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !resolved.is_empty() {
                    return Ok(PathBuf::from(resolved));
                }
            }
        }
    }

    Err(AppError(
        "Could not find 'mkfs.ext4' or 'mke2fs' binary. \
        On macOS run: 'brew install e2fsprogs'. \
        On Linux run: 'sudo apt-get install e2fsprogs'."
            .to_string(),
    ))
}

/// Recursively calculates the total size of all files in a directory in bytes.
pub fn calculate_directory_size_bytes(dir: &Path) -> Result<u64, AppError> {
    if !dir.exists() {
        return Err(AppError(format!(
            "Source directory does not exist: {}",
            dir.display()
        )));
    }
    if !dir.is_dir() {
        return Err(AppError(format!(
            "Source path is not a directory: {}",
            dir.display()
        )));
    }

    let mut total_bytes = 0u64;
    let mut stack = vec![dir.to_path_buf()];

    while let Some(current_dir) = stack.pop() {
        let entries = fs::read_dir(&current_dir).map_err(|e| {
            AppError(format!(
                "Failed to read directory {}: {}",
                current_dir.display(),
                e
            ))
        })?;

        for entry in entries {
            let entry = entry.map_err(|e| AppError(format!("Directory entry error: {}", e)))?;
            let path = entry.path();
            let metadata = entry.metadata().map_err(|e| {
                AppError(format!(
                    "Failed to read metadata for {}: {}",
                    path.display(),
                    e
                ))
            })?;

            if metadata.is_dir() {
                stack.push(path);
            } else {
                total_bytes += metadata.len();
            }
        }
    }

    Ok(total_bytes)
}

/// Pure function: calculates the required ext4 disk size in megabytes including padding and minimum constraints.
pub fn calculate_disk_size_mb(content_bytes: u64, padding_percent: u32, min_size_mb: u64) -> u64 {
    let content_mb = content_bytes.div_ceil(1024 * 1024);
    let padded_mb = content_mb + (content_mb * padding_percent as u64) / 100 + 5; // +5MB base buffer for inodes/journal
    std::cmp::max(padded_mb, min_size_mb)
}

/// Formats and populates a rootless ext4 filesystem disk from a source directory.
pub fn create_ext4_disk_from_dir(
    source_dir: &Path,
    output_disk: &Path,
    size_mb: u64,
) -> Result<(), AppError> {
    let mkfs_bin = find_mkfs_binary()?;

    if !source_dir.exists() || !source_dir.is_dir() {
        return Err(AppError(format!(
            "Source directory does not exist or is not a directory: {}",
            source_dir.display()
        )));
    }

    // Ensure parent directory for output disk exists
    if let Some(parent) = output_disk.parent() {
        create_dir_all(parent).map_err(|e| {
            AppError(format!(
                "Failed to create parent directory for {}: {}",
                output_disk.display(),
                e
            ))
        })?;
    }

    // If target disk file already exists, remove it before generating a fresh one
    if output_disk.exists() {
        let _ = remove_file(output_disk);
    }

    let size_arg = format!("{}M", size_mb);
    let output = Command::new(&mkfs_bin)
        .arg("-d")
        .arg(source_dir)
        .arg("-E")
        .arg("no_copy_xattrs")
        .arg(output_disk)
        .arg(&size_arg)
        .output()
        .map_err(|e| AppError(format!("Failed to execute '{}': {}", mkfs_bin.display(), e)))?;

    if !output.status.success() {
        // Clean up partial/broken disk on failure
        if output_disk.exists() {
            let _ = remove_file(output_disk);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(AppError(format!(
            "mkfs.ext4 failed with exit code {:?}.\nStderr: {}\nStdout: {}",
            output.status.code(),
            stderr.trim(),
            stdout.trim()
        )));
    }

    if !output_disk.exists() {
        return Err(AppError(format!(
            "mkfs.ext4 succeeded but output file was not created at {}",
            output_disk.display()
        )));
    }

    Ok(())
}

/// Automatically calculates size and converts a source directory into an ext4 disk.
/// Returns the size in MB allocated to the disk.
pub fn transmogrify_directory(source_dir: &Path, output_disk: &Path) -> Result<u64, AppError> {
    let raw_bytes = calculate_directory_size_bytes(source_dir)?;
    let disk_size_mb = calculate_disk_size_mb(raw_bytes, DEFAULT_PADDING_PERCENT, MIN_EXT4_SIZE_MB);

    create_ext4_disk_from_dir(source_dir, output_disk, disk_size_mb)?;
    Ok(disk_size_mb)
}

/// Deletes extracted files. Images and uploads can contain read-only directories (e.g. `/nix/store`), whose
/// contents cannot be deleted until they are made writable.
pub fn remove_extracted_files(dir: &Path) {
    let _ = Command::new("chmod").args(["-R", "u+w"]).arg(dir).output();
    if let Err(e) = fs::remove_dir_all(dir) {
        println!(
            "⚠️ [TRANSMOGRIFIER] Failed to delete {}: {}",
            dir.display(),
            e
        );
    }
}

/// Reads how an image starts its app.
fn inspect_image(image_name: &str) -> Result<ImageConfig, AppError> {
    let output = Command::new("docker")
        .args([
            "image",
            "inspect",
            "--format",
            "{{json .Config}}",
            image_name,
        ])
        .output()
        .map_err(|e| AppError(format!("Failed to execute 'docker inspect': {}", e)))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(AppError(format!("Docker inspect failed: {}", err.trim())));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| AppError(format!("Unexpected 'docker inspect' output: {}", e)))
}

/// Transmogrifies a Docker image into a rootless, bootable ext4 MicroVM disk.
/// Uses a temporary container export to extract files, then builds the disk.
pub async fn transmogrify_docker_image(
    image_name: &str,
    output_disk: &Path,
) -> Result<u64, AppError> {
    let (image_name, output_disk) = (image_name.to_string(), output_disk.to_path_buf());
    // Takes many seconds, during which the server would not answer anyone
    spawn_blocking(move || convert_image(&image_name, &output_disk))
        .await
        .map_err(|e| AppError(format!("Disk generation task failed: {e}")))?
}

fn convert_image(image_name: &str, output_disk: &Path) -> Result<u64, AppError> {
    let config = inspect_image(image_name)?;
    let temp_id = format!("paas-export-{}", Uuid::new_v4());
    let temp_extract_dir = std::env::temp_dir().join(format!("paas-extract-{}", temp_id));

    create_dir_all(&temp_extract_dir).map_err(|e| {
        AppError(format!(
            "Failed to create temporary extraction directory {}: {}",
            temp_extract_dir.display(),
            e
        ))
    })?;

    // 1. Create a stopped container instance from the image
    let create_status = Command::new("docker")
        .args(["create", "--name", &temp_id, image_name])
        .output()
        .map_err(|e| AppError(format!("Failed to execute 'docker create': {}", e)))?;

    if !create_status.status.success() {
        remove_extracted_files(&temp_extract_dir);
        let err = String::from_utf8_lossy(&create_status.stderr);
        return Err(AppError(format!("Docker create failed: {}", err.trim())));
    }

    // 2. Export the container's flat filesystem and extract it
    let export_cmd = format!(
        "docker export {} | tar -C {} -xf -",
        temp_id,
        temp_extract_dir.display()
    );

    let export_status = Command::new("sh")
        .arg("-c")
        .arg(&export_cmd)
        .output()
        .map_err(|e| AppError(format!("Failed to export container filesystem: {}", e)))?;

    // 3. Always remove the temporary container
    let _ = Command::new("docker").args(["rm", &temp_id]).output();

    if !export_status.status.success() {
        remove_extracted_files(&temp_extract_dir);
        let err = String::from_utf8_lossy(&export_status.stderr);
        return Err(AppError(format!("Docker export failed: {}", err.trim())));
    }

    // 4. Build rootless ext4 disk under a temporary name, so nothing boots a half-written one and
    // a microVM still running from the old disk keeps its file
    let partial_disk = output_disk.with_extension(format!("{}.partial", temp_id));
    let result = install_init(&temp_extract_dir, &config)
        .and_then(|()| transmogrify_directory(&temp_extract_dir, &partial_disk))
        .and_then(|size_mb| {
            rename(&partial_disk, output_disk)
                .map_err(|e| AppError(format!("Failed to store disk: {}", e)))?;
            Ok(size_mb)
        });
    let _ = remove_file(&partial_disk); // only still there after a failure

    // 5. Cleanup temporary extracted files
    remove_extracted_files(&temp_extract_dir);

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_calculate_disk_size_mb_logic() {
        // 0 bytes -> should equal minimum size
        assert_eq!(
            calculate_disk_size_mb(0, DEFAULT_PADDING_PERCENT, MIN_EXT4_SIZE_MB),
            MIN_EXT4_SIZE_MB
        );

        // 10 MB content -> 10 + 5 (padding) + 5 (base buffer) = 20 MB
        let ten_mb = 10 * 1024 * 1024;
        assert_eq!(
            calculate_disk_size_mb(ten_mb, DEFAULT_PADDING_PERCENT, MIN_EXT4_SIZE_MB),
            20
        );

        // 100 MB content -> 100 + 50 + 5 = 155 MB
        let hundred_mb = 100 * 1024 * 1024;
        assert_eq!(
            calculate_disk_size_mb(hundred_mb, DEFAULT_PADDING_PERCENT, MIN_EXT4_SIZE_MB),
            155
        );
    }

    #[test]
    fn test_remove_extracted_files_handles_read_only_directories() {
        let temp = tempdir().unwrap();
        let extracted = temp.path().join("image");
        let store = extracted.join("nix/store/pkg");
        create_dir_all(&store).unwrap();
        fs::write(store.join("lib.so"), "").unwrap();
        let mut permissions = fs::metadata(&store).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&store, permissions).unwrap();

        remove_extracted_files(&extracted);
        assert!(!extracted.exists());
    }

    #[test]
    fn test_calculate_directory_size_nonexistent() {
        let path = Path::new("/nonexistent/directory/path/that/does/not/exist");
        let res = calculate_directory_size_bytes(path);
        assert!(res.is_err());
    }

    #[test]
    fn test_calculate_directory_size_nested_files() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("nested").join("deep");
        create_dir_all(&sub).unwrap();

        fs::write(dir.path().join("file1.txt"), "hello").unwrap(); // 5 bytes
        fs::write(sub.join("file2.txt"), "world!!!").unwrap(); // 8 bytes

        let total = calculate_directory_size_bytes(dir.path()).unwrap();
        assert_eq!(total, 13);
    }

    #[test]
    fn test_find_mkfs_binary_returns_file_or_install_hint() {
        // e2fsprogs is optional on development machines (macOS does not ship it)
        match find_mkfs_binary() {
            Ok(bin) => assert!(bin.is_file()),
            Err(e) => assert!(e.0.contains("e2fsprogs")),
        }
    }
}
