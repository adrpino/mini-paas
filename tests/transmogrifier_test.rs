use mini_paas::transmogrifier::{
    DEFAULT_PADDING_PERCENT, MIN_EXT4_SIZE_MB, calculate_directory_size_bytes,
    calculate_disk_size_mb, create_ext4_disk_from_dir, find_mkfs_binary, transmogrify_directory,
    transmogrify_docker_image,
};
use std::fs::{create_dir_all, write};
use std::path::Path;
use tempfile::tempdir;

#[test]
fn test_find_mkfs_binary() {
    let bin = find_mkfs_binary();
    assert!(
        bin.is_ok(),
        "mkfs.ext4/mke2fs binary should be found: {:?}",
        bin.err()
    );
}

#[test]
fn test_transmogrify_basic_directory() {
    let source = tempdir().unwrap();
    let output = tempdir().unwrap();
    let disk_path = output.path().join("app.ext4");

    // Setup source directory structure
    write(
        source.path().join("index.js"),
        "console.log('Hello from MicroVM');",
    )
    .unwrap();
    write(
        source.path().join("package.json"),
        r#"{"name":"test-app","version":"1.0.0"}"#,
    )
    .unwrap();

    let nested_dir = source.path().join("src").join("utils");
    create_dir_all(&nested_dir).unwrap();
    write(
        nested_dir.join("helper.js"),
        "module.exports = { test: true };",
    )
    .unwrap();

    // Transmogrify
    let disk_size_mb = transmogrify_directory(source.path(), &disk_path)
        .expect("Failed to transmogrify directory into ext4 disk");

    assert!(disk_path.exists(), "Ext4 disk file was not created");
    assert!(
        disk_size_mb >= MIN_EXT4_SIZE_MB,
        "Disk size must be at least minimum ext4 size"
    );

    let metadata = std::fs::metadata(&disk_path).unwrap();
    assert!(metadata.len() > 0, "Disk file must not be empty");
}

#[test]
fn test_transmogrify_empty_directory() {
    let source = tempdir().unwrap();
    let output = tempdir().unwrap();
    let disk_path = output.path().join("empty_app.ext4");

    let disk_size_mb = transmogrify_directory(source.path(), &disk_path)
        .expect("Empty directory should transmogrify successfully with base padding");

    assert!(disk_path.exists());
    assert_eq!(disk_size_mb, MIN_EXT4_SIZE_MB);
}

#[test]
fn test_transmogrify_special_characters_and_spaces() {
    let source = tempdir().unwrap();
    let output = tempdir().unwrap();
    let disk_path = output.path().join("special_chars.ext4");

    let nested_dir = source.path().join("carpetas con espacios y acentos ñ");
    create_dir_all(&nested_dir).unwrap();

    write(
        nested_dir.join("archivo con espacios (1).json"),
        r#"{"key": "valor con acentos y símbolos: áéíóú ñ"}"#,
    )
    .unwrap();

    write(
        source.path().join("special @#$& file.txt"),
        "special content here",
    )
    .unwrap();

    let disk_size_mb = transmogrify_directory(source.path(), &disk_path)
        .expect("Directory with special characters and spaces should transmogrify cleanly");

    assert!(disk_path.exists());
    assert!(disk_size_mb >= MIN_EXT4_SIZE_MB);
}

#[test]
fn test_transmogrify_nonexistent_directory_fails() {
    let output = tempdir().unwrap();
    let disk_path = output.path().join("fail.ext4");
    let non_existent = Path::new("/tmp/path_that_definitely_does_not_exist_12345");

    let result = transmogrify_directory(non_existent, &disk_path);
    assert!(
        result.is_err(),
        "Transmogrification should fail for non-existent source directory"
    );
    assert!(!disk_path.exists(), "No disk file should remain on failure");
}

#[test]
fn test_transmogrify_overwrites_existing_disk() {
    let source = tempdir().unwrap();
    let output = tempdir().unwrap();
    let disk_path = output.path().join("overwrite.ext4");

    // Pre-create a dummy file at the destination
    write(&disk_path, "pre-existing dummy data").unwrap();
    assert!(disk_path.exists());

    write(source.path().join("index.js"), "console.log('updated');").unwrap();

    let result = transmogrify_directory(source.path(), &disk_path);
    assert!(
        result.is_ok(),
        "Should overwrite pre-existing disk without error"
    );
    assert!(disk_path.exists());

    let metadata = std::fs::metadata(&disk_path).unwrap();
    assert!(
        metadata.len() >= MIN_EXT4_SIZE_MB * 1024 * 1024,
        "Disk file should be formatted with proper ext4 size"
    );
}

#[test]
fn test_transmogrify_size_calculation_pure_fn() {
    let size_0 = calculate_disk_size_mb(0, DEFAULT_PADDING_PERCENT, MIN_EXT4_SIZE_MB);
    assert_eq!(size_0, MIN_EXT4_SIZE_MB);

    let size_50mb =
        calculate_disk_size_mb(50 * 1024 * 1024, DEFAULT_PADDING_PERCENT, MIN_EXT4_SIZE_MB);
    // 50 + 25 (50% padding) + 5 (base buffer) = 80 MB
    assert_eq!(size_50mb, 80);
}

#[test]
fn test_calculate_directory_size_bytes_corner_cases() {
    let source = tempdir().unwrap();

    // 0 bytes initially
    let size = calculate_directory_size_bytes(source.path()).unwrap();
    assert_eq!(size, 0);

    // Add 1000 bytes
    let payload = vec![0x41u8; 1000];
    write(source.path().join("chunk.bin"), &payload).unwrap();

    let size_after = calculate_directory_size_bytes(source.path()).unwrap();
    assert_eq!(size_after, 1000);
}

#[test]
fn test_create_ext4_disk_from_dir_custom_size() {
    let source = tempdir().unwrap();
    let output = tempdir().unwrap();
    let disk_path = output.path().join("custom_size.ext4");

    write(source.path().join("server.js"), "console.log('custom');").unwrap();

    let custom_size_mb = 35;
    create_ext4_disk_from_dir(source.path(), &disk_path, custom_size_mb)
        .expect("Should format ext4 disk with explicit size");

    assert!(disk_path.exists());
    let metadata = std::fs::metadata(&disk_path).unwrap();
    assert!(
        metadata.len() >= custom_size_mb * 1024 * 1024,
        "Disk file should be formatted with requested size"
    );
}

#[tokio::test]
async fn test_transmogrify_docker_image_if_available() {
    // Check if docker daemon is running
    let docker_available = std::process::Command::new("docker")
        .arg("info")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if !docker_available {
        println!("⚠️ Skipping Docker image transmogrification test: Docker daemon not running.");
        return;
    }

    let output = tempdir().unwrap();
    let disk_path = output.path().join("docker_image.ext4");

    // Use a lightweight base image like alpine
    let image_name = "alpine:latest";
    let _ = std::process::Command::new("docker")
        .args(["pull", image_name])
        .output();

    let result = transmogrify_docker_image(image_name, &disk_path).await;
    assert!(
        result.is_ok(),
        "Docker image transmogrification should succeed: {:?}",
        result.err()
    );
    assert!(disk_path.exists());
}
