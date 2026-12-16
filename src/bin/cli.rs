use clap::{Parser, Subcommand};
use mini_paas::settings::{AppSettings, SettingsChange};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::exit;

#[derive(Parser)]
#[command(name = "paas")]
#[command(about = "Mini-PaaS CLI - Deploy and manage your apps from the terminal", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Log in to the platform with your API Key
    Login,
    /// Initialize a new project in the current directory
    Init {
        /// The subdomain for the project (e.g. my-app.localhost)
        subdomain: Option<String>,
    },
    /// Push local environment variables to the server
    EnvPush,
    /// Deploy the current project to the server
    Deploy,
    /// Show or change the app's settings
    Settings {
        /// Memory the app may use. Changing it puts the app to sleep until its next visit
        #[arg(long, value_name = "MB")]
        memory: Option<i32>,
        /// How long the app may take to answer after it starts
        #[arg(long, value_name = "SECONDS")]
        start_timeout: Option<i32>,
    },
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
struct Config {
    pub api_key: Option<String>,
    pub server_url: String,
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
struct ProjectConfig {
    pub subdomain: String,
}

#[derive(Serialize)]
struct EnvSyncPayload {
    pub variables: HashMap<String, String>,
}

fn get_config_dir() -> PathBuf {
    dirs::home_dir()
        .expect("Could not find home directory")
        .join(".mini-paas")
}

fn get_config_path() -> PathBuf {
    get_config_dir().join("config.json")
}

fn save_config(config: &Config) -> io::Result<()> {
    let path = get_config_path();
    let dir = path.parent().unwrap();
    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(config)?;
    fs::write(path, json)?;
    Ok(())
}

/// Loads the saved config. `PAAS_SERVER_URL` overrides the server, and `paas login` saves it.
/// `PAAS_API_KEY` replaces logging in, for scripts.
fn load_config() -> Config {
    let mut config = load_saved_config();
    if let Ok(server_url) = std::env::var("PAAS_SERVER_URL") {
        config.server_url = server_url.trim_end_matches('/').to_string();
    }
    if let Ok(api_key) = std::env::var("PAAS_API_KEY") {
        config.api_key = Some(api_key);
    }
    config
}

/// Pure function: Builds the public URL of an app, which is served on the server's own port.
fn app_url(server_url: &str, subdomain: &str) -> String {
    match Url::parse(server_url).ok().and_then(|url| url.port()) {
        Some(port) => format!("http://{subdomain}:{port}"),
        None => format!("http://{subdomain}"),
    }
}

fn load_saved_config() -> Config {
    let path = get_config_path();
    if !path.exists() {
        return Config {
            api_key: None,
            server_url: "http://localhost:8080".to_string(), // Default server
        };
    }
    let json = fs::read_to_string(path).unwrap_or_default();
    serde_json::from_str(&json).unwrap_or_default()
}

fn save_project_config(config: &ProjectConfig) -> io::Result<()> {
    let json = serde_json::to_string_pretty(config)?;
    fs::write("mini-paas.json", json)?; // Using .json to avoid adding toml crate for now
    Ok(())
}

fn load_project_config() -> Option<ProjectConfig> {
    let path = Path::new("mini-paas.json");
    if !path.exists() {
        return None;
    }
    let json = fs::read_to_string(path).ok()?;
    serde_json::from_str(&json).ok()
}

fn create_archive(src_dir: &Path) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let encoder = zstd::stream::Encoder::new(io::Cursor::new(&mut buf), 3)?;
        let mut tar = tar::Builder::new(encoder);

        let walkdir = ignore::WalkBuilder::new(src_dir)
            .hidden(false) // respect .git, but let ignore handle .gitignore
            .build();

        for entry in walkdir.filter_map(|e| e.ok()) {
            let path = entry.path();
            let name = match path.strip_prefix(src_dir) {
                Ok(n) => n,
                Err(_) => continue,
            };

            if name.as_os_str().is_empty() {
                continue;
            }

            // Exclude .git and target specifically as a fallback
            if name.starts_with(".git") || name.starts_with("target") {
                continue;
            }

            if path.is_file() || path.is_symlink() {
                tar.append_path_with_name(path, name)?;
            } else if path.is_dir() {
                tar.append_dir(name, path)?;
            }
        }
        let encoder = tar.into_inner()?;
        encoder.finish()?;
    }
    Ok(buf)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let client = reqwest::Client::new();

    match cli.command {
        Commands::Login => {
            println!("Welcome to Mini-PaaS!");
            let api_key = rpassword::prompt_password("Enter your API Key: ")?;
            let api_key = api_key.trim().to_string();

            let mut config = load_config();
            config.api_key = Some(api_key);

            if let Err(e) = save_config(&config) {
                eprintln!("Error saving credentials: {}", e);
            } else {
                println!("✅ Successfully logged in!");
            }
        }
        Commands::Init { subdomain } => {
            let config = load_config();
            let api_key = config
                .api_key
                .as_ref()
                .ok_or("Not logged in. Run 'paas login' first.")?;

            let sub = match subdomain {
                Some(s) => s,
                None => {
                    print!("Enter the subdomain for this app (e.g. my-app.localhost): ");
                    io::stdout().flush().unwrap();
                    let mut s = String::new();
                    io::stdin().read_line(&mut s).unwrap();
                    s.trim().to_string()
                }
            };

            println!("Registering app '{}' on the server...", sub);
            let url = format!("{}/api/apps/{}", config.server_url, sub);

            let res = client
                .post(url)
                .header("Authorization", format!("Bearer {}", api_key))
                .send()
                .await?;

            if !res.status().is_success() {
                let err = res.text().await?;
                return Err(format!("Failed to register app: {}", err).into());
            }

            let p_config = ProjectConfig {
                subdomain: sub.clone(),
            };
            if let Err(e) = save_project_config(&p_config) {
                eprintln!("Error saving project config: {}", e);
            } else {
                println!(
                    "✅ Project initialized and registered! Subdomain set to: {}",
                    sub
                );
                println!(
                    "Run 'paas env-push' to sync your .env or 'paas deploy' to push your code."
                );
            }
        }
        Commands::EnvPush => {
            let config = load_config();
            let api_key = config
                .api_key
                .ok_or("Not logged in. Run 'paas login' first.")?;
            let project =
                load_project_config().ok_or("Project not initialized. Run 'paas init' first.")?;

            println!("Reading .env file...");
            let mut vars = HashMap::new();
            if let Ok(iter) = dotenvy::from_path_iter(".env") {
                for (k, v) in iter.flatten() {
                    vars.insert(k, v);
                }
            } else {
                return Err("No .env file found in current directory.".into());
            }

            println!(
                "Syncing {} variables to {}...",
                vars.len(),
                project.subdomain
            );
            let url = format!("{}/api/env/{}", config.server_url, project.subdomain);

            let res = client
                .post(url)
                .header("Authorization", format!("Bearer {}", api_key))
                .json(&EnvSyncPayload { variables: vars })
                .send()
                .await?;

            if res.status().is_success() {
                println!("✅ Environment variables synced successfully!");
            } else {
                let err = res.text().await?;
                eprintln!("❌ Failed to sync env vars: {}", err);
            }
        }
        Commands::Deploy => {
            let config = load_config();
            let api_key = config
                .api_key
                .ok_or("Not logged in. Run 'paas login' first.")?;
            let project =
                load_project_config().ok_or("Project not initialized. Run 'paas init' first.")?;

            println!("📦 Archiving project (respecting .gitignore)...");
            let archive_data = create_archive(Path::new("."))?;
            let mb_size = archive_data.len() as f64 / 1024.0 / 1024.0;
            println!("   Size: {:.2} MB", mb_size);

            println!("🚀 Uploading and building {}...", project.subdomain);
            let url = format!("{}/api/deploy/{}", config.server_url, project.subdomain);

            let res = client
                .post(url)
                .header("Authorization", format!("Bearer {}", api_key))
                .body(archive_data)
                .send()
                .await?;

            if res.status().is_success() {
                println!("✅ Deployment successful!");
                println!(
                    "🌐 Your app is live at: {}",
                    app_url(&config.server_url, &project.subdomain)
                );
            } else {
                let err = res.text().await?;
                eprintln!("❌ Deployment failed. {err}");
                exit(1);
            }
        }
        Commands::Settings {
            memory,
            start_timeout,
        } => {
            let config = load_config();
            let api_key = config
                .api_key
                .ok_or("Not logged in. Run 'paas login' first.")?;
            let project =
                load_project_config().ok_or("Project not initialized. Run 'paas init' first.")?;
            let url = format!("{}/api/settings/{}", config.server_url, project.subdomain);

            let request = if memory.is_none() && start_timeout.is_none() {
                client.get(url)
            } else {
                client.post(url).json(&SettingsChange {
                    memory_mb: memory,
                    start_timeout_secs: start_timeout,
                })
            };
            let res = request.bearer_auth(api_key).send().await?;
            if !res.status().is_success() {
                eprintln!("❌ {}", res.text().await?);
                exit(1);
            }
            let settings: AppSettings = res.json().await?;
            println!("Memory:        {} MB", settings.memory_mb);
            println!("Start timeout: {} seconds", settings.start_timeout_secs);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_serialization() {
        let config = Config {
            api_key: Some("test_key".to_string()),
            server_url: "http://localhost:8080".to_string(),
        };
        let json = serde_json::to_string(&config).unwrap();
        let decoded: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(config, decoded);
    }

    #[test]
    fn test_app_url_uses_the_server_port() {
        assert_eq!(
            app_url("http://localhost:9090", "my-app.localhost"),
            "http://my-app.localhost:9090"
        );
        assert_eq!(
            app_url("https://paas.example.com", "my-app.example.com"),
            "http://my-app.example.com"
        );
    }

    #[test]
    fn test_project_config_serialization() {
        let config = ProjectConfig {
            subdomain: "test.localhost".to_string(),
        };
        let json = serde_json::to_string(&config).unwrap();
        let decoded: ProjectConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(config, decoded);
    }
}
