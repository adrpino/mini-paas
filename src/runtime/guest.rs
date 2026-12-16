//! What runs inside a Firecracker guest: the init script on the app disk, and the per-boot disk
//! that carries the app's environment variables.

use serde::Deserialize;
use std::fs::{OpenOptions, Permissions, create_dir, remove_file, set_permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use crate::error::AppError;

/// Path of the init script inside the guest. Not `/init`, which some images use themselves.
pub const INIT_PATH: &str = "/paas-init";

/// Directories the init script needs.
const GUEST_DIRS: [&str; 4] = ["proc", "sys", "dev", "etc"];

/// Block devices are read in sectors of this size.
const SECTOR_SIZE: usize = 512;

/// How an image starts its app, as reported by `docker inspect --format '{{json .Config}}'`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ImageConfig {
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub env: Option<Vec<String>>,
    pub working_dir: String,
}

/// Pure function: Quotes a value so a POSIX shell reads it literally.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Pure function: Converts `KEY=value` into a shell `export`. Returns None if a shell could not
/// hold the variable; running such a name as a command would also let it inject code.
fn export_line(variable: &str) -> Option<String> {
    let (name, value) = variable.split_once('=')?;
    let valid_name = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (valid_name && !value.contains('\0')).then(|| format!("export {name}={}\n", shell_quote(value)))
}

fn export_lines(variables: &[String]) -> String {
    let mut lines = String::new();
    for variable in variables {
        match export_line(variable) {
            Some(line) => lines.push_str(&line),
            None => println!(
                "⚠️ [FIRECRACKER RUNTIME] Ignoring environment variable with unsupported name or value: {}",
                variable.split('=').next().unwrap_or_default()
            ),
        }
    }
    lines
}

/// Pure function: Builds the script the guest kernel starts as its first process. It replaces
/// itself with the app, so the microVM shuts down when the app exits.
pub fn init_script(config: &ImageConfig) -> Result<String, AppError> {
    let command: Vec<_> = [&config.entrypoint, &config.cmd]
        .into_iter()
        .flatten()
        .flatten()
        .map(|argument| shell_quote(argument))
        .collect();
    if command.is_empty() {
        return Err(AppError("The image has no start command".to_string()));
    }
    let working_dir = if config.working_dir.is_empty() {
        "/"
    } else {
        &config.working_dir
    };

    Ok(format!(
        r#"#!/bin/sh
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin HOME=/root
mount -t proc proc /proc
mount -t sysfs sysfs /sys
echo 4 > /proc/sys/kernel/printk
[ -e /dev/vdb ] || mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/shm /dev/pts
mount -t tmpfs tmpfs /dev/shm
mount -t devpts devpts /dev/pts
ln -sf /proc/self/fd /dev/fd
ln -sf /proc/self/fd/0 /dev/stdin
ln -sf /proc/self/fd/1 /dev/stdout
ln -sf /proc/self/fd/2 /dev/stderr
rm -f /etc/resolv.conf
printf 'nameserver 1.1.1.1\nnameserver 8.8.8.8\n' > /etc/resolv.conf
printf '127.0.0.1 localhost\n' > /etc/hosts

{image_env}. /dev/vdb
cd {working_dir} || exit 1
exec {command} < /dev/null
"#,
        image_env = export_lines(config.env.as_deref().unwrap_or_default()),
        working_dir = shell_quote(working_dir),
        command = command.join(" "),
    ))
}

/// Adds the init script to an extracted image.
pub fn install_init(root: &Path, config: &ImageConfig) -> Result<(), AppError> {
    let script = init_script(config)?;
    // The files come from an untrusted image. Neither call below follows a symlink it may have
    // planted to make us write outside `root`.
    for name in GUEST_DIRS {
        match create_dir(root.join(name)) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => {
                return Err(AppError(format!("Failed to create /{name} for guest: {e}")));
            }
            _ => {}
        }
    }
    let path = root.join(INIT_PATH.trim_start_matches('/'));
    let _ = remove_file(&path);
    write_new_file(&path, script.as_bytes(), 0o755)
}

/// Writes the raw disk the init script sources as `/dev/vdb`: shell exports, padded with newlines.
pub fn write_env_disk(path: &Path, env_vars: &[String]) -> Result<(), AppError> {
    let mut content = export_lines(env_vars).into_bytes();
    let size = content.len().max(1).next_multiple_of(SECTOR_SIZE);
    content.resize(size, b'\n');
    write_new_file(path, &content, 0o600)
}

fn write_new_file(path: &Path, content: &[u8], mode: u32) -> Result<(), AppError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .and_then(|mut file| file.write_all(content))
        .and_then(|()| set_permissions(path, Permissions::from_mode(mode))) // ignore the umask
        .map_err(|e| AppError(format!("Failed to write {}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{read, read_to_string, write};
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use tempfile::tempdir;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn test_image_config_parses_docker_output() {
        let json = r#"{"Hostname":"","Env":["A=1"],"Cmd":["node","index.js"],"Entrypoint":null,"WorkingDir":"/app"}"#;
        let config: ImageConfig = serde_json::from_str(json).unwrap();
        let script = init_script(&config).unwrap();
        assert!(script.contains("export A='1'\n"));
        assert!(script.contains("cd '/app' || exit 1\nexec 'node' 'index.js' < /dev/null\n"));
    }

    #[test]
    fn test_init_script_runs_entrypoint_with_cmd_as_arguments() {
        let config = ImageConfig {
            entrypoint: Some(strings(&["/bin/bash", "-l", "-c"])),
            cmd: Some(strings(&["npm run 'start'"])),
            ..Default::default()
        };
        let script = init_script(&config).unwrap();
        assert!(script.contains(r"exec '/bin/bash' '-l' '-c' 'npm run '\''start'\''' <"));
        assert!(init_script(&ImageConfig::default()).is_err());
    }

    /// Reads the disk with a real shell, as the guest does.
    #[test]
    fn test_env_disk_keeps_values_intact_and_cannot_run_code() {
        let dir = tempdir().unwrap();
        let disk = dir.path().join("env");
        let variables = strings(&[
            "PLAIN=1",
            "SPACES=a  b",
            "TRICKY='$(touch pwned)`touch pwned`\"\\",
            "LINES=one\ntwo",
            "X;touch pwned;Y=1",
            "1BAD=1",
        ]);
        write_env_disk(&disk, &variables).unwrap();
        assert_eq!(read(&disk).unwrap().len() % SECTOR_SIZE, 0);

        let output = Command::new("sh")
            .current_dir(dir.path())
            .args([
                "-c",
                r#". ./env; printf '%s|' "$PLAIN" "$SPACES" "$TRICKY" "$LINES""#,
            ])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "1|a  b|'$(touch pwned)`touch pwned`\"\\|one\ntwo|"
        );
        assert!(!dir.path().join("pwned").exists());
    }

    #[test]
    fn test_install_init_does_not_follow_planted_symlinks() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("image");
        create_dir(&root).unwrap();
        let victim = dir.path().join("victim");
        write(&victim, "untouched").unwrap();
        symlink(&victim, root.join("paas-init")).unwrap();

        let config = ImageConfig {
            cmd: Some(strings(&["true"])),
            ..Default::default()
        };
        install_init(&root, &config).unwrap();
        assert_eq!(read_to_string(&victim).unwrap(), "untouched");
        assert!(
            read_to_string(root.join("paas-init"))
                .unwrap()
                .contains("exec 'true'")
        );
    }
}
