use std::fs;
use std::path::Path;

use crate::error::AppError;

// Security Quotas
const MAX_EXTRACT_SIZE: u64 = 250 * 1024 * 1024; // 250 MB max uncompressed
const MAX_FILES: usize = 10_000; // Max files to prevent inode exhaustion

/// Securely extracts a .tar.zst file to the target directory.
/// Protects against Tar Bombs (size/file limits) and Path Traversal.
pub fn secure_extract(archive_path: &Path, extract_to: &Path) -> Result<(), AppError> {
    let file = fs::File::open(archive_path)
        .map_err(|e| AppError(format!("Failed to open archive: {}", e)))?;
    let decoder = zstd::stream::Decoder::new(file)
        .map_err(|e| AppError(format!("Invalid zstd stream: {}", e)))?;
    let mut archive = tar::Archive::new(decoder);

    let mut total_size = 0u64;
    let mut file_count = 0usize;

    for entry_result in archive
        .entries()
        .map_err(|e| AppError(format!("Failed to read tar entries: {}", e)))?
    {
        let mut entry =
            entry_result.map_err(|e| AppError(format!("Failed to read tar entry: {}", e)))?;

        file_count += 1;
        if file_count > MAX_FILES {
            return Err(AppError(
                "Archive contains too many files limit exceeded".to_string(),
            ));
        }

        // The tar crate inherently checks against path traversal
        // when using unpack_in, but if we do it manually, we can enforce quotas easily.

        let size = entry.header().size().unwrap_or(0);
        total_size += size;
        if total_size > MAX_EXTRACT_SIZE {
            return Err(AppError(
                "Decompressed size exceeds 250MB limit".to_string(),
            ));
        }

        entry
            .unpack_in(extract_to)
            .map_err(|e| AppError(format!("Failed to unpack entry: {}", e)))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    fn build_tar_zst(entries: Vec<(&str, &[u8])>) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let encoder = zstd::stream::Encoder::new(&mut buf, 3).unwrap();
            let mut tar = tar::Builder::new(encoder);

            for (path, content) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_cksum();
                tar.append_data(&mut header, path, content).unwrap();
            }

            let encoder = tar.into_inner().unwrap();
            encoder.finish().unwrap();
        }
        buf
    }

    #[test]
    fn test_secure_extract_success() {
        let dir = tempdir().unwrap();
        let archive_path = dir.path().join("test.tar.zst");
        let payload = build_tar_zst(vec![
            ("hello.txt", b"Hello World!"),
            ("nested/config.json", b"{\"key\":\"val\"}"),
        ]);

        let mut file = fs::File::create(&archive_path).unwrap();
        file.write_all(&payload).unwrap();

        let extract_dir = dir.path().join("out");
        fs::create_dir_all(&extract_dir).unwrap();

        secure_extract(&archive_path, &extract_dir).unwrap();

        assert_eq!(
            fs::read_to_string(extract_dir.join("hello.txt")).unwrap(),
            "Hello World!"
        );
        assert_eq!(
            fs::read_to_string(extract_dir.join("nested").join("config.json")).unwrap(),
            "{\"key\":\"val\"}"
        );
    }

    #[test]
    fn test_secure_extract_corrupted_file_fails() {
        let dir = tempdir().unwrap();
        let archive_path = dir.path().join("corrupted.tar.zst");
        fs::write(&archive_path, b"not a valid zstd stream").unwrap();

        let extract_dir = dir.path().join("out");
        let result = secure_extract(&archive_path, &extract_dir);
        assert!(result.is_err(), "Corrupted stream should fail extraction");
    }

    #[test]
    fn test_secure_extract_nonexistent_file_fails() {
        let dir = tempdir().unwrap();
        let archive_path = dir.path().join("non_existent.tar.zst");
        let extract_dir = dir.path().join("out");

        let result = secure_extract(&archive_path, &extract_dir);
        assert!(result.is_err(), "Nonexistent file must fail gracefully");
    }

    #[test]
    fn test_secure_extract_empty_archive() {
        let dir = tempdir().unwrap();
        let archive_path = dir.path().join("empty.tar.zst");
        let payload = build_tar_zst(vec![]);

        fs::write(&archive_path, &payload).unwrap();
        let extract_dir = dir.path().join("out");
        fs::create_dir_all(&extract_dir).unwrap();

        let result = secure_extract(&archive_path, &extract_dir);
        assert!(result.is_ok(), "Empty archive should extract with 0 files");
    }
}
