use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use rust_decimal::Decimal;
use spotquote::{
    CatalogService, Provider,
    gpu::{GpuSelector, GpuType},
    model::{Event, Outcome, Selection},
    prices, providers,
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::io::{AsyncWriteExt, BufWriter};

mod config;
mod progress;

#[derive(Parser)]
#[command(
    name = "spotquote",
    version,
    about = "Live GPU prices from AWS, Azure, GCP and Nebius, read from each cloud's own pricing API",
    after_help = "Try it with Google Cloud credentials (gcloud auth application-default login):\n  spotquote prices --gpu H100:8 --providers gcp --gcp-project my-project"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Print current prices: one row per machine, region and market, cheapest per GPU first.
    Prices(Box<Prices>),
    /// Save the raw provider price records as JSON Lines, for audit or your own processing.
    Fetch(Box<Fetch>),
    /// Run a price service that refreshes on a schedule and serves expiring quotes over HTTP.
    #[command(after_help = "\
Reads never call cloud APIs, and the quote endpoint never returns an expired quote.
Check a configuration first: spotquote check-config --service-config FILE
The configuration format and HTTP API are described in docs/service.md.")]
    Serve {
        /// Service configuration: listen address, database, client tokens and price sources.
        #[arg(long, value_name = "FILE")]
        service_config: PathBuf,
    },
    /// Check a serve configuration and its token files, without starting the service.
    CheckConfig {
        /// Service configuration: listen address, database, client tokens and price sources.
        #[arg(long, value_name = "FILE")]
        service_config: PathBuf,
    },
}
#[derive(ValueEnum, Clone)]
enum Cloud {
    Aws,
    Azure,
    Gcp,
    Nebius,
}
#[derive(Args)]
#[command(after_help = "Examples:
  spotquote fetch --gpu H100:8 --providers gcp
  spotquote fetch --gpu H100:1 --skypilot-output h100.skypilot.json
  spotquote fetch --providers aws --aws-regions us-east-1 --stdout")]
struct Fetch {
    /// all: every compute price record. gpu: GPU machines and the records needed to price them.
    /// Default: gpu when --gpu or --skypilot-output is given, otherwise all.
    #[arg(value_enum, value_name = "all|gpu")]
    selection: Option<Selection>,
    /// Only these GPU models, optionally with GPUs per machine: H100, H100:8, A100:8.
    /// Models: H100, H200, A100, B200, B300, GB200, GB300, L4, L40S, A10G, A10, T4, T4G,
    /// V100, M60, RTXPRO6000, RTXPRO4500, MI300X, MI25, V620, V710.
    #[arg(
        long,
        num_args = 1..,
        value_delimiter = ',',
        value_name = "MODEL[:COUNT]"
    )]
    gpu: Vec<GpuSelector>,
    #[command(flatten)]
    connection: Connection,
    /// Write to FILE [default: catalog-<all|gpu>-<time>-<id>.jsonl in the current directory].
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
    /// Write to stdout instead of a file.
    #[arg(long, conflicts_with = "output")]
    stdout: bool,
    /// Also write a SkyPilot resource list ranked by these prices.
    #[arg(long, value_name = "FILE", help_heading = "SkyPilot export")]
    skypilot_output: Option<PathBuf>,
    /// SkyPilot catalog, used only for machine and region mappings [default: ~/.sky/catalogs/v8].
    #[arg(
        long,
        requires = "skypilot_output",
        value_name = "DIR",
        help_heading = "SkyPilot export"
    )]
    skypilot_catalog_dir: Option<PathBuf>,
    /// Only spot entries.
    #[arg(long, requires = "skypilot_output", help_heading = "SkyPilot export")]
    skypilot_spot_only: bool,
    /// Drop entries above this price per GPU-hour.
    #[arg(
        long,
        requires = "skypilot_output",
        value_name = "USD",
        help_heading = "SkyPilot export"
    )]
    skypilot_max_gpu_hour: Option<f64>,
}
// Which clouds to query, with which accounts, and how fast; shared by fetch and prices.
#[derive(Args)]
struct Connection {
    /// Clouds to query.
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        default_value = "aws,azure,gcp,nebius",
        value_name = "CLOUD"
    )]
    providers: Vec<Cloud>,
    /// Saved account settings [default: ~/.config/spotquote/config.json].
    #[arg(
        long,
        env = "SPOTQUOTE_CONFIG",
        value_name = "FILE",
        help_heading = "Cloud accounts"
    )]
    config: Option<PathBuf>,
    /// AWS profile [default: $AWS_PROFILE, then the saved profile, then the AWS default chain].
    #[arg(long, value_name = "NAME", help_heading = "Cloud accounts")]
    aws_profile: Option<String>,
    /// Only these AWS regions [default: every commercial region; spot prices and offerings
    /// only where the account has enabled the region].
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "REGION",
        help_heading = "Cloud accounts"
    )]
    aws_regions: Vec<String>,
    /// AWS CLI used to export credentials [default: aws].
    #[arg(long, value_name = "PATH", help_heading = "Cloud accounts")]
    aws_cli: Option<String>,
    /// GCP service-account JSON file [default: Application Default Credentials].
    #[arg(long, value_name = "FILE", help_heading = "Cloud accounts")]
    gcp_credentials: Option<PathBuf>,
    /// Only these Nebius projects [default: every project you can access].
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "PROJECT",
        help_heading = "Cloud accounts"
    )]
    nebius_projects: Vec<String>,
    /// Nebius CLI profile used to get a token when NEBIUS_IAM_TOKEN is unset.
    #[arg(long, value_name = "NAME", help_heading = "Cloud accounts")]
    nebius_profile: Option<String>,
    /// Nebius CLI used to get a token when NEBIUS_IAM_TOKEN is unset [default: nebius].
    #[arg(long, value_name = "PATH", help_heading = "Cloud accounts")]
    nebius_cli: Option<String>,
    /// Requests per second, per AWS API and region (capped at AWS's published rate) and
    /// per provider elsewhere [default: AWS's published rates; 2 elsewhere].
    #[arg(
        long,
        value_parser = clap::value_parser!(u32).range(1..=20),
        value_name = "N",
        help_heading = "Request pacing"
    )]
    requests_per_second: Option<u32>,
    /// Regions or projects fetched at once, per provider.
    #[arg(
        long,
        default_value_t = 4,
        value_parser = clap::value_parser!(u32).range(1..=16),
        value_name = "N",
        help_heading = "Request pacing"
    )]
    concurrency: u32,
    /// Fail the run if a provider takes longer than this.
    #[arg(
        long,
        default_value_t = 3600,
        value_parser = clap::value_parser!(u64).range(1..),
        value_name = "SECONDS",
        help_heading = "Request pacing"
    )]
    deadline_seconds: u64,
}

impl Connection {
    fn with_config(mut self, config: config::Config, env_profile: Option<String>) -> Self {
        self.aws_profile = self.aws_profile.or(env_profile).or(config.aws_profile);
        self.aws_cli = self.aws_cli.or(config.aws_cli);
        self.gcp_credentials = self.gcp_credentials.or(config.gcp_credentials);
        self.nebius_cli = self.nebius_cli.or(config.nebius_cli);
        self.nebius_profile = self.nebius_profile.or(config.nebius_profile);
        self
    }
}
#[derive(Args)]
#[command(after_help = "Examples:
  spotquote prices --gpu H100:8 --providers gcp
  spotquote prices --gpu H100:8 A100:8 --spot --max-gpu-hour 3
  spotquote prices --gpu H100:1 --format json
  spotquote prices --gpu H100 --raw evidence.jsonl       # keep the provider responses")]
struct Prices {
    /// GPU models to price, optionally with GPUs per machine: H100, H100:8, A100:8.
    /// Models: H100, H200, A100, B200, B300, GB200, GB300, L4, L40S, A10G, A10, T4, T4G,
    /// V100, M60, RTXPRO6000, RTXPRO4500, MI300X, MI25, V620, V710 [default: all of them].
    #[arg(
        long,
        num_args = 1..,
        value_delimiter = ',',
        value_name = "MODEL[:COUNT]"
    )]
    gpu: Vec<GpuSelector>,
    #[command(flatten)]
    connection: Connection,
    /// Only spot (preemptible) prices.
    #[arg(long, conflicts_with = "on_demand")]
    spot: bool,
    /// Only on-demand prices.
    #[arg(long)]
    on_demand: bool,
    /// Only rows in these regions, e.g. us-east-1,eastus. To query fewer AWS regions, use
    /// --aws-regions.
    #[arg(long, value_delimiter = ',', value_name = "REGION")]
    regions: Vec<String>,
    /// Drop machines above this price per GPU-hour.
    #[arg(long, value_name = "USD")]
    max_gpu_hour: Option<Decimal>,
    /// Show only the N cheapest rows.
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
    /// Output format.
    #[arg(long, value_enum, default_value = "table")]
    format: prices::Format,
    /// Also save the provider responses behind these prices to FILE, as JSON Lines.
    #[arg(long, value_name = "FILE")]
    raw: Option<PathBuf>,
    /// Print every priced machine without checking that your account can launch it
    /// there, so only pricing credentials are needed. This includes machines a cloud
    /// prices in regions where it doesn't sell them. GCP rows are still checked: their
    /// machine shapes come from GCP's machine type list.
    #[arg(long)]
    price_list_only: bool,
    /// GCP project whose Compute Engine API lists where machine types are offered
    /// [default: the credential's project].
    #[arg(long, value_name = "PROJECT", help_heading = "Cloud accounts")]
    gcp_project: Option<String>,
    /// Azure subscription used to list where VM sizes are offered [default: the Azure
    /// CLI's current subscription].
    #[arg(long, value_name = "ID", help_heading = "Cloud accounts")]
    azure_subscription: Option<String>,
    /// Azure CLI used to get a token [default: az].
    #[arg(long, value_name = "PATH", help_heading = "Cloud accounts")]
    azure_cli: Option<String>,
}

/// Where `prices` checks which machines the account can launch in each region.
struct Inventory {
    gcp_project: Option<String>,
    azure_cli: String,
    azure_subscription: Option<String>,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run(Cli::parse()).await {
        Ok(true) => std::process::ExitCode::SUCCESS,
        Ok(false) => std::process::ExitCode::from(2),
        Err(error) => {
            eprintln!("spotquote: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
async fn run(cli: Cli) -> Result<bool> {
    let args = match cli.command {
        Command::Fetch(args) => *args,
        Command::Prices(args) => return prices(*args).await,
        Command::CheckConfig { service_config } => {
            spotquote::service::check_config(&service_config)?;
            return Ok(true);
        }
        Command::Serve { service_config } => {
            spotquote::service::serve(&service_config).await?;
            return Ok(true);
        }
    };
    let wants_gpu = !args.gpu.is_empty() || args.skypilot_output.is_some();
    let selection = args.selection.unwrap_or(if wants_gpu {
        Selection::Gpu
    } else {
        Selection::All
    });
    anyhow::ensure!(
        !wants_gpu || selection == Selection::Gpu,
        "--gpu and --skypilot-output collect GPU prices; drop `all`"
    );
    anyhow::ensure!(
        args.skypilot_max_gpu_hour
            .is_none_or(|p| p.is_finite() && p > 0.0),
        "--skypilot-max-gpu-hour must be a positive finite USD price"
    );
    if let Some(path) = &args.skypilot_output {
        anyhow::ensure!(
            !path.exists(),
            "SkyPilot output already exists: {}",
            path.display()
        );
    }
    let export_selectors = args.gpu.clone();
    let export_path = args.skypilot_output.clone();
    let export_dir = args.skypilot_catalog_dir.clone().or_else(|| {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".sky/catalogs/v8"))
    });
    let capture = export_path.is_some();
    let config = config::Config::load(args.connection.config.as_deref())?;
    let connection = args
        .connection
        .with_config(config, std::env::var("AWS_PROFILE").ok());
    let output: Box<dyn tokio::io::AsyncWrite + Unpin + Send> = if args.stdout {
        Box::new(tokio::io::stdout())
    } else {
        let path = args.output.unwrap_or_else(|| {
            let selection = if selection == Selection::Gpu {
                "gpu"
            } else {
                "all"
            };
            PathBuf::from(format!(
                "catalog-{selection}-{}-{}.jsonl",
                chrono::Utc::now().format("%Y%m%d-%H%M%S"),
                &uuid::Uuid::new_v4().to_string()[..8]
            ))
        });
        let file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await?;
        eprintln!("Catalog: {}", std::path::absolute(&path)?.display());
        Box::new(file)
    };
    let (outcomes, events) = collect(
        connection, selection, args.gpu, output, capture, None, false,
    )
    .await?;
    let complete = outcomes.iter().all(|o| o.status == "complete");
    if complete && let Some(path) = export_path {
        let dir =
            export_dir.ok_or_else(|| anyhow::anyhow!("set --skypilot-catalog-dir or HOME"))?;
        let export = spotquote::skypilot::build(
            &events,
            &dir,
            &export_selectors,
            args.skypilot_max_gpu_hour,
            args.skypilot_spot_only,
        )
        .await?;
        spotquote::skypilot::write_new(&path, &export.resources)?;
        eprintln!(
            "SkyPilot: {} (ordered by USD/GPU-hour, then USD/VM-hour)",
            std::path::absolute(&path)?.display()
        );
        for (cloud, count) in export.included {
            eprintln!("  {cloud}: {count} placements");
        }
        for (reason, count) in export.excluded {
            eprintln!("  excluded {count}: {reason}");
        }
    } else if export_path.is_some() {
        eprintln!("SkyPilot file not written: catalog fetch failed");
    }
    Ok(complete)
}

async fn prices(args: Prices) -> Result<bool> {
    anyhow::ensure!(
        args.max_gpu_hour.is_none_or(|p| p > Decimal::ZERO),
        "--max-gpu-hour must be a positive USD price"
    );
    if args.price_list_only
        && args
            .connection
            .providers
            .iter()
            .any(|c| matches!(c, Cloud::Gcp))
    {
        eprintln!(
            "GCP rows are always checked: their machine shapes come from GCP's machine type list."
        );
    }
    let selectors = if args.gpu.is_empty() {
        <GpuType as clap::ValueEnum>::value_variants()
            .iter()
            .map(|&model| GpuSelector { model, count: None })
            .collect()
    } else {
        args.gpu
    };
    let config = config::Config::load(args.connection.config.as_deref())?;
    let inventory = Inventory {
        gcp_project: args.gcp_project.or(config.gcp_project.clone()),
        azure_cli: args
            .azure_cli
            .or(config.azure_cli.clone())
            .unwrap_or_else(|| "az".into()),
        azure_subscription: args
            .azure_subscription
            .or(config.azure_subscription.clone()),
    };
    let connection = args
        .connection
        .with_config(config, std::env::var("AWS_PROFILE").ok());
    let output: Box<dyn tokio::io::AsyncWrite + Unpin + Send> = match &args.raw {
        Some(path) => {
            let file = tokio::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)
                .await?;
            eprintln!("Raw catalog: {}", std::path::absolute(path)?.display());
            Box::new(file)
        }
        None => Box::new(tokio::io::sink()),
    };
    let query = prices::Query {
        selectors: selectors.clone(),
        nebius_projects: connection.nebius_projects.clone(),
        spot: (args.spot || args.on_demand).then_some(args.spot),
        regions: args.regions,
        max_gpu_hour: args.max_gpu_hour,
        limit: args.limit,
        distinct_table_lines: args.format == prices::Format::Table,
        price_list_only: args.price_list_only,
    };
    let started = chrono::Utc::now();
    let (outcomes, events) = collect(
        connection,
        Selection::Gpu,
        selectors,
        output,
        true,
        Some(inventory),
        args.price_list_only,
    )
    .await?;
    let failed: Vec<_> = outcomes
        .iter()
        .filter(|o| o.status != "complete")
        .map(|o| format!("{} {}", o.provider, o.status))
        .collect();
    if !failed.is_empty() {
        eprintln!("Prices not printed: {}", failed.join(", "));
        return Ok(false);
    }
    let priced = prices::build(&events, &query, started)?;
    prices::write(&priced.rows, args.format, tokio::io::stdout()).await?;
    eprintln!(
        "Prices: {} of {} matching offerings, USD per VM-hour, cheapest per GPU first",
        priced.rows.len(),
        priced.matched
    );
    if !priced.excluded.is_empty() {
        let excluded: Vec<_> = priced
            .excluded
            .iter()
            .map(|(reason, count)| format!("{count} {reason}"))
            .collect();
        eprintln!("Excluded: {}", excluded.join(", "));
    }
    Ok(true)
}

/// Collects one run with progress on stderr, streaming events to `output` and
/// retaining them in memory only when `capture` is set. With `inventory`, GCP and
/// Azure also list where each machine is offered. With `price_list_only`, Azure
/// and AWS list nothing; GCP still does, for its machine shapes.
async fn collect(
    args: Connection,
    selection: Selection,
    selectors: Vec<GpuSelector>,
    output: Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
    capture: bool,
    inventory: Option<Inventory>,
    price_list_only: bool,
) -> Result<(Vec<Outcome>, Vec<Event>)> {
    let mut providers: Vec<Arc<dyn Provider>> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for cloud in args.providers {
        let provider: Arc<dyn Provider> = match cloud {
            Cloud::Aws => Arc::new(providers::aws::Aws {
                cli: args.aws_cli.clone().unwrap_or_else(|| "aws".into()),
                profile: args.aws_profile.clone(),
                regions: args.aws_regions.clone(),
                market: spotquote::model::Market::Both,
                price_list_only,
            }),
            Cloud::Azure => Arc::new(providers::azure::Azure {
                inventory: inventory.as_ref().filter(|_| !price_list_only).map(|i| {
                    providers::azure::Account {
                        cli: i.azure_cli.clone(),
                        subscription: i.azure_subscription.clone(),
                    }
                }),
            }),
            Cloud::Gcp => Arc::new(providers::gcp::Gcp {
                credentials: args.gcp_credentials.clone(),
                inventory: inventory.is_some(),
                machine_types: vec![],
                project: inventory.as_ref().and_then(|i| i.gcp_project.clone()),
            }),
            Cloud::Nebius => Arc::new(providers::nebius::Nebius {
                cli: args.nebius_cli.clone().unwrap_or_else(|| "nebius".into()),
                profile: args.nebius_profile.clone(),
                projects: args.nebius_projects.clone(),
            }),
        };
        if seen.insert(provider.name()) {
            providers.push(provider);
        }
    }
    let names = providers.iter().map(|p| p.name().to_owned()).collect();
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let writer = tokio::spawn(async move {
        let mut events = Vec::new();
        let mut progress = progress::Progress::new(names);
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut output = BufWriter::new(output);
        loop {
            tokio::select! {
                _ = tick.tick() => progress.draw(),
                event = rx.recv() => {
                    let Some(event) = event else { break; };
                    let mut line = serde_json::to_vec(&event)?;
                    line.push(b'\n');
                    output.write_all(&line).await?;
                    progress.observe(&event);
                    if capture { events.push(event); }
                }
            }
        }
        output.flush().await?;
        Ok::<_, anyhow::Error>(events)
    });
    let service = CatalogService {
        selection,
        types: selectors.iter().map(|s| s.model).collect(),
        gpu_selectors: selectors,
        providers,
        requests_per_second: args.requests_per_second,
        region_concurrency: args.concurrency as usize,
        deadline: Duration::from_secs(args.deadline_seconds),
    };
    let result = service.fetch(tx).await;
    let events = writer.await??;
    Ok((result?, events))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_types_accept_spaces_commas_and_case_without_consuming_options() {
        use spotquote::gpu::GpuType::{A100, H100, H200};
        for values in [vec!["H100", "A100", "H200"], vec!["h100,a100,h200"]] {
            let mut command = vec!["spotquote", "fetch", "gpu", "--gpu"];
            command.extend(values);
            command.extend(["--providers", "aws"]);
            let Command::Fetch(args) = Cli::try_parse_from(command).unwrap().command else {
                panic!("expected fetch")
            };
            assert_eq!(
                args.gpu.iter().map(|s| s.model).collect::<Vec<_>>(),
                [H100, A100, H200]
            );
        }
        assert!(Cli::try_parse_from(["spotquote", "fetch", "gpu", "--gpu", "H1000"]).is_err());
        assert!(Cli::try_parse_from(["spotquote", "fetch", "gpu", "--gpu"]).is_err());
    }

    #[test]
    fn gpu_counts_and_export_options_parse_together() {
        let Command::Fetch(args) = Cli::try_parse_from([
            "spotquote",
            "fetch",
            "gpu",
            "--gpu",
            "H100:1",
            "A100:8",
            "--skypilot-output",
            "ordered.json",
            "--skypilot-max-gpu-hour",
            "3",
            "--skypilot-spot-only",
        ])
        .unwrap()
        .command
        else {
            panic!("expected fetch")
        };
        assert_eq!(args.gpu[0].count, Some(1));
        assert_eq!(args.gpu[1].count, Some(8));
        assert_eq!(args.skypilot_output, Some(PathBuf::from("ordered.json")));
        assert!(args.skypilot_spot_only);
        for value in ["H100:0", "H100:-1", "H100:1.5"] {
            assert!(Cli::try_parse_from(["spotquote", "fetch", "gpu", "--gpu", value]).is_err());
        }
    }

    #[test]
    fn fetch_defaults_to_all_and_accepts_gpu_with_options() {
        for (args, expected) in [
            (vec!["spotquote", "fetch"], None),
            (
                vec!["spotquote", "fetch", "gpu", "--providers", "azure,gcp"],
                Some(Selection::Gpu),
            ),
            (vec!["spotquote", "fetch", "gpus"], Some(Selection::Gpu)),
        ] {
            let Command::Fetch(fetch) = Cli::try_parse_from(args).unwrap().command else {
                panic!("expected fetch")
            };
            assert_eq!(fetch.selection, expected);
        }
    }

    #[test]
    fn catalog_output_requires_explicit_stdout_and_rejects_conflicting_destinations() {
        let Command::Fetch(args) = Cli::try_parse_from(["spotquote", "fetch"]).unwrap().command
        else {
            panic!("expected fetch")
        };
        assert!(!args.stdout);
        assert!(args.output.is_none());
        let Command::Fetch(args) = Cli::try_parse_from(["spotquote", "fetch", "--stdout"])
            .unwrap()
            .command
        else {
            panic!("expected fetch")
        };
        assert!(args.stdout);
        assert!(
            Cli::try_parse_from(["spotquote", "fetch", "--stdout", "--output", "data.jsonl"])
                .is_err()
        );
    }

    #[test]
    fn aws_profile_precedence_is_flag_then_environment_then_saved() {
        for (flag, env, expected) in [
            (Some("flag-profile"), Some("shell-profile"), "flag-profile"),
            (None, Some("shell-profile"), "shell-profile"),
            (None, None, "saved-profile"),
        ] {
            let mut command = vec!["spotquote", "fetch"];
            if let Some(profile) = flag {
                command.extend(["--aws-profile", profile]);
            }
            let Command::Fetch(args) = Cli::try_parse_from(command).unwrap().command else {
                panic!("expected fetch")
            };
            let defaults = config::Config {
                aws_profile: Some("saved-profile".into()),
                ..Default::default()
            };
            let resolved = args
                .connection
                .with_config(defaults, env.map(str::to_owned));
            assert_eq!(resolved.aws_profile.as_deref(), Some(expected));
        }
    }

    #[test]
    fn explicit_flags_override_saved_connection_defaults() {
        let config = serde_json::from_value(serde_json::json!({
            "aws_profile":"saved-profile",
            "gcp_credentials":"/saved/gcp.json",
            "nebius_cli":"/saved/nebius",
            "nebius_profile":"saved-nebius"
        }))
        .unwrap();
        let Command::Fetch(args) = Cli::try_parse_from([
            "spotquote",
            "fetch",
            "--aws-profile",
            "explicit-profile",
            "--gcp-credentials",
            "/explicit/gcp.json",
        ])
        .unwrap()
        .command
        else {
            panic!("expected fetch")
        };
        let args = args.connection.with_config(config, None);
        assert_eq!(args.aws_profile.as_deref(), Some("explicit-profile"));
        assert_eq!(
            args.gcp_credentials,
            Some(PathBuf::from("/explicit/gcp.json"))
        );
        assert_eq!(args.nebius_cli.as_deref(), Some("/saved/nebius"));
        assert_eq!(args.nebius_profile.as_deref(), Some("saved-nebius"));
    }
}
