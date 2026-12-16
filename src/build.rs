use std::path::Path;
use tokio::process::Command;
use uuid::Uuid;

use crate::error::AppError;

/// Marks the images of an app, including old versions that no longer have a name.
const IMAGE_LABEL: &str = "mini-paas.app";

/// Pure function: Names an app's images, without the version. Uses the deployment ID because names
/// derived from the subdomain can collide ("my.app" and "my_app").
pub fn image_repository(deployment_id: &str) -> String {
    format!("paas_app_{deployment_id}")
}

/// Names the image of a new version, so building it leaves the one in use alone.
pub fn new_image_name(deployment_id: &str) -> String {
    let version = Uuid::new_v4().simple();
    format!("{}:{version}", image_repository(deployment_id))
}

/// Pure function: Splits an image name into what its versions have in common and its version.
fn split_version(image_name: &str) -> (&str, &str) {
    image_name.split_once(':').unwrap_or((image_name, "latest"))
}

/// Asynchronously invokes the Nixpacks CLI to build a Docker image from a source directory.
pub async fn build_image(source_dir: &Path, image_name: &str) -> Result<(), AppError> {
    println!("[BUILD] Starting Nixpacks build for image: {}", image_name);

    let (repository, _) = split_version(image_name);

    // We use tokio::process::Command so the build does not block the async runtime thread.
    let status = Command::new("nixpacks")
        .arg("build")
        .arg(source_dir)
        .args(["--name", image_name])
        .args(["--label", &format!("{IMAGE_LABEL}={repository}")])
        // The default is the source path, which is new on every deploy: the cache would never be
        // used again, only pile up
        .args(["--cache-key", repository])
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

/// Runs a Docker command and returns its output. Fails with `purpose` if the command does.
async fn docker(args: &[&str], purpose: &str) -> Result<String, AppError> {
    let output = Command::new("docker")
        .args(args)
        .output()
        .await
        .map_err(|e| AppError(format!("Failed to execute 'docker {}': {e}", args[0])))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(AppError(format!("Failed to {purpose}: {}", err.trim())));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Deletes the images of an app, except the one to keep.
pub async fn remove_images(deployment_id: &str, keep: Option<&str>) -> Result<(), AppError> {
    let repository = image_repository(deployment_id);
    let label = format!("label={IMAGE_LABEL}={repository}");
    let format = "{{.Repository}}:{{.Tag}}";
    let purpose = format!("list the images of {repository}");
    let images = docker(
        &["image", "ls", "--filter", &label, "--format", format],
        &purpose,
    )
    .await?;

    for image in images.lines() {
        let is_kept = keep.is_some_and(|keep| split_version(keep) == split_version(image));
        // The others have no name, and are deleted below
        if !is_kept && split_version(image).0 == repository {
            docker(&["image", "rm", image], &format!("delete image {image}")).await?;
        }
    }
    let purpose = format!("delete old images of {repository}");
    docker(&["image", "prune", "--force", "--filter", &label], &purpose).await?;
    Ok(())
}

/// Deletes the package cache of an app's builds.
pub async fn remove_build_cache(deployment_id: &str) {
    let cache = format!("description~={}", image_repository(deployment_id));
    // Docker also expires this by itself, so it is not worth keeping the app for
    if let Err(e) = docker(
        &["builder", "prune", "--all", "--force", "--filter", &cache],
        "delete the build cache",
    )
    .await
    {
        println!("⚠️ [BUILD] {}", e.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_versions_share_everything_but_their_version() {
        let (first, second) = (new_image_name("id"), new_image_name("id"));
        assert_ne!(first, second);
        assert_eq!(split_version(&first).0, image_repository("id"));
        // Docker adds the version to names without one
        assert_eq!(split_version("app"), split_version("app:latest"));
    }
}
