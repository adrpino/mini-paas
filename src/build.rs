use std::path::Path;
use std::process::Output;
use tokio::process::Command;

use crate::error::AppError;

/// Marks the images of an app, including old versions that no longer have a name.
const IMAGE_LABEL: &str = "mini-paas.app";

/// Pure function: Names an app's image. Uses the deployment ID because names derived from the
/// subdomain can collide ("my.app" and "my_app").
pub fn image_name(deployment_id: &str) -> String {
    format!("paas_app_{deployment_id}")
}

/// Asynchronously invokes the Nixpacks CLI to build a Docker image from a source directory.
pub async fn build_image(source_dir: &Path, image_name: &str) -> Result<(), AppError> {
    println!("[BUILD] Starting Nixpacks build for image: {}", image_name);

    // We use tokio::process::Command so the build does not block the async runtime thread.
    let status = Command::new("nixpacks")
        .arg("build")
        .arg(source_dir)
        .args(["--name", image_name])
        .args(["--label", &format!("{IMAGE_LABEL}={image_name}")])
        // The default is the source path, which is new on every deploy: the cache would never be
        // used again, only pile up
        .args(["--cache-key", image_name])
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

async fn docker(args: &[&str]) -> Result<Output, AppError> {
    Command::new("docker")
        .args(args)
        .output()
        .await
        .map_err(|e| AppError(format!("Failed to execute 'docker {}': {e}", args[0])))
}

/// Deletes the previous versions of an image, which lost their name to the current one.
pub async fn remove_old_images(image_name: &str) -> Result<(), AppError> {
    let label = format!("label={IMAGE_LABEL}={image_name}");
    let output = docker(&["image", "prune", "--force", "--filter", &label]).await?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(AppError(format!(
            "Failed to delete old versions of image {image_name}: {}",
            err.trim()
        )));
    }
    Ok(())
}

/// Deletes an app's image, its previous versions and its package cache. Succeeds if there are none.
pub async fn remove_image(image_name: &str) -> Result<(), AppError> {
    let output = docker(&["image", "rm", image_name]).await?;
    let err = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && !err.to_lowercase().contains("no such image") {
        return Err(AppError(format!(
            "Failed to delete image {image_name}: {}",
            err.trim()
        )));
    }
    remove_old_images(image_name).await?;

    // Docker also expires this by itself, so it is not worth keeping the app for
    let cache = format!("description~={image_name}");
    match docker(&["builder", "prune", "--all", "--force", "--filter", &cache]).await {
        Ok(output) if output.status.success() => {}
        _ => println!("⚠️ [BUILD] Failed to delete the build cache of {image_name}"),
    }
    Ok(())
}
