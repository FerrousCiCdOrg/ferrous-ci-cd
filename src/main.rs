//! Ferrous CI/CD Server
//!
//! The main entry point for the Ferrous CI/CD server application.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use ferrous_ci_cd::domain::PipelineConfig;
use ferrous_ci_cd::infrastructure::pipeline_source::{self, PipelineFormat};
use ferrous_ci_cd::{init, Config};
use std::path::{Path, PathBuf};
use tracing::info;

/// Ferrous CI/CD - A modern CI/CD system built with Rust
#[derive(Parser, Debug)]
#[command(name = "ferrous-ci-cd")]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// Configuration file path
    #[arg(short, long, value_name = "FILE", default_value = "config.yaml")]
    config: PathBuf,

    /// Verbosity level (can be specified multiple times)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Start the CI/CD server
    Server {
        /// Host to bind to
        #[arg(long, default_value = "0.0.0.0")]
        host: String,

        /// Port to listen on
        #[arg(long, default_value_t = 8080)]
        port: u16,
    },

    /// Run database migrations
    Migrate {
        /// Apply migrations up to and including this version (e.g. 20261116000001).
        /// Defaults to the latest version. Downgrades are not supported.
        #[arg(long, value_name = "VERSION")]
        target: Option<i64>,
    },

    /// Manage CI/CD agents
    Agent {
        #[command(subcommand)]
        command: AgentCommands,
    },

    /// Manage projects
    Project {
        #[command(subcommand)]
        command: ProjectCommands,
    },

    /// Manage builds
    Build {
        #[command(subcommand)]
        command: BuildCommands,
    },

    /// Inspect pipeline definitions
    Pipeline {
        #[command(subcommand)]
        command: PipelineCommands,
    },
}

#[derive(Subcommand, Debug)]
enum PipelineCommands {
    /// Check that a pipeline definition parses and holds together
    Validate {
        /// Pipeline definition file (.yaml, .yml, .toml or .json)
        file: PathBuf,
    },

    /// Print a pipeline definition in the canonical intermediate representation
    ///
    /// Every front-end lowers to the same representation, so this is how a
    /// definition written in one notation becomes a definition in another --
    /// and how a generated definition becomes a static file the server can read
    /// without running anything to produce it.
    Emit {
        /// Pipeline definition file (.yaml, .yml, .toml or .json)
        file: PathBuf,

        /// Output format
        #[arg(long, value_enum, default_value_t = EmitFormat::Json)]
        format: EmitFormat,
    },
}

/// The formats the intermediate representation can be written back out in
#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum EmitFormat {
    /// JSON, the canonical encoding for generated definitions
    Json,
    /// YAML
    Yaml,
}

impl From<EmitFormat> for PipelineFormat {
    fn from(format: EmitFormat) -> Self {
        match format {
            EmitFormat::Json => PipelineFormat::Json,
            EmitFormat::Yaml => PipelineFormat::Yaml,
        }
    }
}

#[derive(Subcommand, Debug)]
enum AgentCommands {
    /// Start an agent
    Start {
        /// Agent name
        #[arg(long)]
        name: String,

        /// Labels for the agent
        #[arg(long)]
        labels: Vec<String>,
    },

    /// List all agents
    List,

    /// Register a new agent
    Register {
        /// Agent name
        name: String,
    },
}

#[derive(Subcommand, Debug)]
enum ProjectCommands {
    /// Create a new project
    Create {
        /// Project name
        #[arg(long)]
        name: String,

        /// Repository URL
        #[arg(long)]
        repo: String,
    },

    /// List all projects
    List,

    /// Delete a project
    Delete {
        /// Project name
        name: String,
    },
}

#[derive(Subcommand, Debug)]
enum BuildCommands {
    /// Trigger a new build
    Trigger {
        /// Project name
        #[arg(long)]
        project: String,

        /// Branch to build
        #[arg(long)]
        branch: String,
    },

    /// List builds
    List {
        /// Filter by project
        #[arg(long)]
        project: Option<String>,

        /// Filter by status
        #[arg(long)]
        status: Option<String>,
    },

    /// Get build logs
    Logs {
        /// Build ID
        build_id: String,

        /// Follow logs in real-time
        #[arg(short, long)]
        follow: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    // Parse command line arguments
    let cli = Cli::parse();

    // Initialize the system
    init().await?;

    // Set verbosity
    let log_level = match cli.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };

    info!("Starting Ferrous CI/CD with log level: {}", log_level);

    // A pipeline definition is an ordinary file. Reading one needs no server
    // configuration, so this subcommand is dispatched before the config is loaded.
    let command = match cli.command {
        Some(Commands::Pipeline { command }) => {
            // Loading reads the file synchronously; keep it off the async workers.
            return tokio::task::spawn_blocking(move || handle_pipeline_command(&command))
                .await
                .context("the pipeline command panicked")?;
        }
        other => other,
    };

    // Load configuration
    let config = Config::from_file(&cli.config)?;

    // Execute command
    match command {
        None | Some(Commands::Server { .. }) => {
            run_server(config).await?;
        }
        Some(Commands::Migrate { target }) => {
            run_migrations(config, target).await?;
        }
        Some(Commands::Agent { command }) => {
            handle_agent_command(config, command).await?;
        }
        Some(Commands::Project { command }) => {
            handle_project_command(config, command).await?;
        }
        Some(Commands::Build { command }) => {
            handle_build_command(config, command).await?;
        }
        Some(Commands::Pipeline { .. }) => unreachable!("dispatched before the config is loaded"),
    }

    Ok(())
}

/// Load and validate a pipeline definition, naming the file in any error
fn load_pipeline(file: &Path) -> Result<PipelineConfig> {
    pipeline_source::from_path(file)
        .with_context(|| format!("failed to load pipeline definition '{}'", file.display()))
}

fn handle_pipeline_command(command: &PipelineCommands) -> Result<()> {
    match command {
        PipelineCommands::Validate { file } => {
            let config = load_pipeline(file)?;
            let jobs: usize = config.stages.iter().map(|stage| stage.jobs.len()).sum();

            println!(
                "{} is valid: version {}, {} stage(s), {} job(s), {} trigger(s)",
                file.display(),
                config.version,
                config.stages.len(),
                jobs,
                config.triggers.len()
            );
        }
        PipelineCommands::Emit { file, format } => {
            let config = load_pipeline(file)?;
            let emitted = pipeline_source::to_string(&config, (*format).into())?;
            // YAML already ends with a newline and JSON does not; end with exactly one.
            println!("{}", emitted.trim_end_matches('\n'));
        }
    }

    Ok(())
}

async fn run_server(config: Config) -> Result<()> {
    let host = config.server.host.clone();
    let port = config.server.port;

    info!("Starting Ferrous CI/CD server on {}:{}", host, port);

    // Validate the whole configuration before any side effect on the
    // database, so a bad port or storage path cannot leave a migrated database
    // behind a server that then refuses to start. `Config::validate` creates
    // the storage directories (blocking filesystem work), so it runs off the
    // async runtime threads.
    let to_validate = config.clone();
    tokio::task::spawn_blocking(move || to_validate.validate())
        .await
        .context("configuration validation task failed")?
        .context("invalid configuration")?;

    // Apply pending schema migrations before serving when enabled.
    ferrous_ci_cd::presentation::cli::auto_migrate(&config.database)
        .await
        .context("database migration failed during server startup")?;

    // Create application instance
    let app = ferrous_ci_cd::application::Application::new(config).await?;

    // Create router
    let router = ferrous_ci_cd::presentation::api::create_server(app).await?;

    // Create listener
    let addr = format!("{}:{}", host, port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;

    info!("Server listening on {}", addr);

    // Start server
    axum::serve(listener, router).await?;

    info!("Server shut down gracefully");
    Ok(())
}

async fn run_migrations(config: Config, target: Option<i64>) -> Result<()> {
    // Only the database settings are validated here: the full
    // `Config::validate` also creates the server's storage directories, which a
    // standalone migration job (for example a Kubernetes init container
    // without the storage volume) must not need.
    config
        .database
        .validate()
        .context("invalid database configuration")?;
    ferrous_ci_cd::presentation::cli::migrate(&config.database, target)
        .await
        .context("database migration failed")?;
    info!("Migrations completed successfully");
    Ok(())
}

async fn handle_agent_command(_config: Config, command: AgentCommands) -> Result<()> {
    match command {
        AgentCommands::Start { name, labels } => {
            info!("Starting agent '{}' with labels: {:?}", name, labels);
            // TODO: Implement agent start logic
        }
        AgentCommands::List => {
            info!("Listing all agents...");
            // TODO: Implement agent list logic
        }
        AgentCommands::Register { name } => {
            info!("Registering agent '{}'", name);
            // TODO: Implement agent registration logic
        }
    }
    Ok(())
}

async fn handle_project_command(_config: Config, command: ProjectCommands) -> Result<()> {
    match command {
        ProjectCommands::Create { name, repo } => {
            info!("Creating project '{}' with repo: {}", name, repo);
            // TODO: Implement project creation logic
        }
        ProjectCommands::List => {
            info!("Listing all projects...");
            // TODO: Implement project list logic
        }
        ProjectCommands::Delete { name } => {
            info!("Deleting project '{}'", name);
            // TODO: Implement project deletion logic
        }
    }
    Ok(())
}

async fn handle_build_command(_config: Config, command: BuildCommands) -> Result<()> {
    match command {
        BuildCommands::Trigger { project, branch } => {
            info!(
                "Triggering build for project '{}' on branch '{}'",
                project, branch
            );
            // TODO: Implement build trigger logic
        }
        BuildCommands::List { project, status } => {
            info!(
                "Listing builds (project: {:?}, status: {:?})",
                project, status
            );
            // TODO: Implement build list logic
        }
        BuildCommands::Logs { build_id, follow } => {
            info!("Getting logs for build '{}' (follow: {})", build_id, follow);
            // TODO: Implement build logs logic
        }
    }
    Ok(())
}
