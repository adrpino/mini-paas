use std::path::Path;
use tokio::process::Command;

use crate::error::AppError;

/// Asynchronously invokes the Nixpacks CLI to build a Docker image from a source directory.
pub async fn build_image(source_dir: &Path, image_name: &str) -> Result<(), AppError> {
    println!("[BUILD] Starting Nixpacks build for image: {}", image_name);

    // We use tokio::process::Command so the build does not block the async runtime thread.
    let status = Command::new("nixpacks")
        .arg("build")
        .arg(source_dir)
        .arg("--name")
        .arg(image_name)
        .status()
        .await
        .map_err(|e| AppError(format!("Failed to execute nixpacks subprocess: {}", e)))?;

    if status.success() {
        println!("[BUILD] Successfully built image: {}", image_name);
        Ok(())
    } else {
        Err(AppError(format!(
            "Nixpacks build failed with status: {}",
            status
        )))
    }
}
