use std::fmt::Display;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

use dialoguer::{Confirm, Select};
use num_traits::ToPrimitive;
use rsbts::Timestamp;

use rsbts::catalog::{EntityId, EntityKind};
use rsbts::config::Config;
use rsbts::db::{
    core_field_changes, preview_modifications, validate_modification_fields, AuditIssue, AuditMode,
    FieldChange, Library,
};
use rsbts::fixity::{FixityMode, FixitySchedule, FixityScheduleId};
use rsbts::import::{
    Action, AlbumPlan, ApprovalChoice, ApprovedAlbumPlan, ImportExecutor, ImportOptions,
    ImportPlanner,
};
use rsbts::move_files::{MoveExecutor, MovePlan};
use rsbts::naming::NamingProfile;
use rsbts::operations::PlanId;
use rsbts::providers::ProviderSet;
use rsbts::query::Query;
use rsbts::remove::{PurgeExecutor, PurgePlan, RemovalExecutor, RemovalPlan};
use rsbts::tag_projection::TagProjectionExecutor;
use rsbts::tags::{CanonicalTags, TagProfile};
use rsbts::write::{TagWriteExecutor, TagWritePlan};
use rsbts::{Error, Result};

use crate::{Commands, FixityCommand, MigrateSource, OutputFormat, PlanCommand};

mod display;

use display::DisplayTemplate;

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error(transparent)]
    Application(#[from] Error),
    #[error("cannot write command output: {0}")]
    Stdout(#[source] io::Error),
    #[error("cannot write command diagnostic: {0}")]
    Stderr(#[source] io::Error),
}

impl CliError {
    #[must_use]
    pub fn is_stdout_broken_pipe(&self) -> bool {
        matches!(self, Self::Stdout(error) if error.kind() == io::ErrorKind::BrokenPipe)
            || matches!(self, Self::Application(Error::Stdout(error)) if error.kind() == io::ErrorKind::BrokenPipe)
    }
}

impl From<serde_json::Error> for CliError {
    fn from(error: serde_json::Error) -> Self {
        Self::Application(Error::from(error))
    }
}

type CliResult<T> = std::result::Result<T, CliError>;

pub struct Streams<'a> {
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
}

impl<'a> Streams<'a> {
    pub fn new(stdout: &'a mut dyn Write, stderr: &'a mut dyn Write) -> Self {
        Self { stdout, stderr }
    }

    fn output(&mut self, arguments: std::fmt::Arguments<'_>) -> CliResult<()> {
        self.stdout
            .write_fmt(arguments)
            .and_then(|()| self.stdout.write_all(b"\n"))
            .map_err(CliError::Stdout)
    }

    fn diagnostic(&mut self, arguments: std::fmt::Arguments<'_>) -> CliResult<()> {
        self.stderr
            .write_fmt(arguments)
            .and_then(|()| self.stderr.write_all(b"\n"))
            .map_err(CliError::Stderr)
    }

    pub fn finish(&mut self) -> CliResult<()> {
        self.stderr.flush().map_err(CliError::Stderr)?;
        self.stdout.flush().map_err(CliError::Stdout)
    }
}

macro_rules! outln {
    ($streams:expr, $($arguments:tt)*) => {
        $streams.output(format_args!($($arguments)*))?
    };
}

macro_rules! errln {
    ($streams:expr, $($arguments:tt)*) => {
        $streams.diagnostic(format_args!($($arguments)*))?
    };
}

fn command_output(arguments: std::fmt::Arguments<'_>) -> Result<()> {
    let stdout = io::stdout();
    let mut lock = stdout.lock();
    lock.write_fmt(arguments)
        .and_then(|()| lock.write_all(b"\n"))
        .map_err(Error::Stdout)
}

fn command_diagnostic(arguments: std::fmt::Arguments<'_>) -> Result<()> {
    let stderr = io::stderr();
    let mut lock = stderr.lock();
    lock.write_fmt(arguments)
        .and_then(|()| lock.write_all(b"\n"))
        .map_err(Error::Stderr)
}

macro_rules! println {
    () => {
        command_output(format_args!(""))?
    };
    ($($arguments:tt)*) => {
        command_output(format_args!($($arguments)*))?
    };
}

macro_rules! eprintln {
    () => {
        command_diagnostic(format_args!(""))?
    };
    ($($arguments:tt)*) => {
        command_diagnostic(format_args!($($arguments)*))?
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Partial,
}

#[allow(clippy::future_not_send)]
#[expect(
    clippy::too_many_lines,
    reason = "the top-level dispatcher centralizes preflight, read-only opening, recovery, and command routing"
)]
pub async fn run(
    command: Commands,
    config_path: Option<PathBuf>,
    library_path: Option<PathBuf>,
    directory: Option<PathBuf>,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    let mut config = if matches!(&command, Commands::Config { defaults: true, .. }) {
        Config::default()
    } else {
        Config::load(config_path.as_deref())?
    };
    if let Some(path) = library_path {
        config.library.database = std::path::absolute(path).map_err(Error::from)?;
    }
    if let Some(path) = directory {
        config.library.directory = std::path::absolute(path).map_err(Error::from)?;
    }
    preflight(&command)?;
    if output != OutputFormat::Text
        && matches!(
            &command,
            Commands::List { path: true, .. }
                | Commands::List {
                    format: Some(_),
                    ..
                }
        )
    {
        return Err(Error::Config("list --path and --format require text output".into()).into());
    }
    match &command {
        Commands::Config { path, .. } => {
            if *path {
                let path = Config::path(config_path.as_deref())?;
                if output == OutputFormat::Text {
                    outln!(streams, "{}", terminal_safe(path.display()));
                } else {
                    emit(output, &serde_json::json!({"path": path}))?;
                }
            } else if output == OutputFormat::Text {
                let text = toml::to_string_pretty(&config)
                    .map_err(|error| Error::Config(error.to_string()))?;
                outln!(streams, "{}", text.trim_end());
            } else {
                emit(output, &config)?;
            }
            return Ok(Outcome::Success);
        }
        Commands::Fields => return fields(&config, output, streams),
        _ => {}
    }
    if output != OutputFormat::Text
        && matches!(
            &command,
            Commands::Import {
                dry_run: false,
                yes: false,
                ..
            } | Commands::Remove {
                dry_run: false,
                yes: false,
                ..
            } | Commands::Purge {
                dry_run: false,
                yes: false,
                ..
            } | Commands::ProviderRefresh {
                dry_run: false,
                yes: false,
                ..
            } | Commands::TagProject {
                dry_run: false,
                yes: false,
                ..
            } | Commands::PathProject {
                dry_run: false,
                yes: false,
                ..
            } | Commands::Write {
                dry_run: false,
                yes: false,
                ..
            } | Commands::Move {
                dry_run: false,
                yes: false,
                ..
            } | Commands::Modify {
                dry_run: false,
                yes: false,
                ..
            } | Commands::Migrate {
                source: MigrateSource::Beets {
                    dry_run: false,
                    yes: false,
                    ..
                },
            }
        )
    {
        return Err(
            Error::Config("machine-readable mutation requires --dry-run or --yes".into()).into(),
        );
    }
    match &command {
        Commands::Import { dry_run, yes, .. } => {
            require_confirmation_channel(*dry_run, *yes, "import")?;
        }
        Commands::Remove { dry_run, yes, .. } => {
            require_confirmation_channel(*dry_run, *yes, "remove")?;
        }
        Commands::Purge { dry_run, yes, .. } => {
            require_confirmation_channel(*dry_run, *yes, "purge")?;
        }
        Commands::ProviderRefresh { dry_run, yes, .. }
        | Commands::TagProject { dry_run, yes, .. }
        | Commands::PathProject { dry_run, yes, .. } => {
            require_confirmation_channel(*dry_run, *yes, "projection")?;
        }
        Commands::Write { dry_run, yes, .. } => {
            require_confirmation_channel(*dry_run, *yes, "write")?;
        }
        Commands::Move { dry_run, yes, .. } => {
            require_confirmation_channel(*dry_run, *yes, "move")?;
        }
        Commands::Modify { dry_run, yes, .. } => {
            require_confirmation_channel(*dry_run, *yes, "modify")?;
        }
        Commands::Migrate {
            source: MigrateSource::Beets { dry_run, yes, .. },
        } => {
            require_confirmation_channel(*dry_run, *yes, "migration")?;
        }
        _ => {}
    }
    let command = match command {
        Commands::Migrate { source } => return migrate(source, &config, output, streams),
        command => command,
    };
    let dry_run = matches!(
        &command,
        Commands::Import { dry_run: true, .. }
            | Commands::Remove { dry_run: true, .. }
            | Commands::Purge { dry_run: true, .. }
            | Commands::ProviderRefresh { dry_run: true, .. }
            | Commands::TagProject { dry_run: true, .. }
            | Commands::PathProject { dry_run: true, .. }
            | Commands::Write { dry_run: true, .. }
            | Commands::Move { dry_run: true, .. }
            | Commands::Modify { dry_run: true, .. }
            | Commands::Update { dry_run: true, .. }
    );
    let ordinary_read = matches!(
        &command,
        Commands::List { .. }
            | Commands::Stats { .. }
            | Commands::Integrity
            | Commands::Fixity {
                action: FixityCommand::Results { .. }
                    | FixityCommand::Schedules { .. }
                    | FixityCommand::History { .. },
            }
            | Commands::Plan {
                action: PlanCommand::Status { .. } | PlanCommand::Events { .. }
            }
    );
    let read_only_open = ordinary_read && config.library.database.exists();
    let mut library = if dry_run {
        Library::open_snapshot(&config.library.database)?
    } else if read_only_open {
        Library::open_read_only(&config.library.database)?
    } else {
        Library::open(&config.library.database)?
    };
    if !dry_run && !read_only_open {
        if matches!(&command, Commands::Audit { deep: false })
            && library.has_retained_file_conflicts()?
        {
            return audit(&library, false, output, streams);
        }
        if output == OutputFormat::Text {
            report_migration(&library, streams)?;
        }
        recover(&mut library, output, streams)?;
    }
    match command {
        Commands::Import {
            paths,
            copy,
            r#move,
            link,
            in_place,
            dry_run,
            existing_tags,
            yes,
        } => {
            let action = if copy {
                Action::Copy
            } else if r#move {
                Action::Move
            } else if link {
                Action::Link
            } else if in_place {
                Action::InPlace
            } else {
                config.import.action
            };
            import(
                &mut library,
                &config,
                &paths,
                action,
                dry_run,
                existing_tags,
                yes,
                output,
                streams,
            )
            .await
        }
        Commands::List {
            query,
            album,
            path,
            format,
            limit,
        } => list(
            &library,
            &query,
            album,
            path,
            format.as_deref(),
            limit,
            output,
        )
        .map_err(Into::into),
        Commands::Stats { query } => stats(&library, &query, output, streams),
        Commands::Audit { deep } => audit(&library, deep, output, streams),
        Commands::Integrity => integrity(&library, output).map_err(Into::into),
        Commands::Fixity { action } => {
            fixity_command(&library, &action, output).map_err(Into::into)
        }
        Commands::Verify { query, adopt } => verify(
            &mut library,
            &config.library.directory,
            &query,
            output,
            adopt,
        )
        .map_err(Into::into),
        Commands::Update { query, dry_run } => update(&library, &query, dry_run, output, streams),
        Commands::Write {
            query,
            all,
            dry_run,
            yes,
        } => write_tags(&mut library, &query, all, dry_run, yes, output, streams),
        Commands::Move {
            query,
            all,
            dry_run,
            yes,
        } => move_files(
            &mut library,
            &config,
            &query,
            all,
            dry_run,
            yes,
            output,
            streams,
        ),
        Commands::Remove {
            query,
            delete,
            dry_run,
            yes,
        } => remove(&mut library, &query, delete, dry_run, yes, output, streams),
        Commands::Purge {
            older_than_days,
            dry_run,
            yes,
        } => purge(&mut library, older_than_days, dry_run, yes, output).map_err(Into::into),
        Commands::Modify {
            arguments,
            dry_run,
            yes,
        } => {
            let (query, fields) = modification_parts(&arguments)?;
            modify(&library, query, fields, dry_run, yes, output, streams)
        }
        Commands::ProviderRefresh {
            entity_kind,
            entity_id,
            dry_run,
            yes,
        } => provider_refresh(&library, &entity_kind, &entity_id, dry_run, yes, output)
            .map_err(Into::into),
        Commands::TagProject {
            item_id,
            title,
            artists,
            album,
            album_artists,
            profile,
            dry_run,
            yes,
        } => tag_project(
            &mut library,
            item_id,
            title,
            artists,
            album,
            album_artists,
            &profile,
            dry_run,
            yes,
            output,
        )
        .map_err(Into::into),
        Commands::PathProject {
            asset_id,
            destination_relative,
            profile,
            dry_run,
            yes,
        } => path_project(
            &mut library,
            &asset_id,
            &destination_relative,
            &profile,
            dry_run,
            yes,
            output,
        )
        .map_err(Into::into),
        Commands::Plan { action } => plan_command(&library, &action, output).map_err(Into::into),
        Commands::Migrate { .. } | Commands::Config { .. } | Commands::Fields => Err(
            Error::Config("migration command was not dispatched during preflight".into()).into(),
        ),
    }
}

fn preflight(command: &Commands) -> Result<()> {
    match command {
        Commands::List {
            query,
            format,
            limit,
            ..
        } => {
            list_limit(*limit)?;
            Query::parse_args(query)?;
            if let Some(template) = format {
                DisplayTemplate::parse(template)?;
            }
        }
        Commands::Stats { query } => {
            Query::parse_args(query)?;
        }
        Commands::Update { query, .. } | Commands::Verify { query, .. } => {
            parse_query(query)?;
        }
        Commands::Remove { query, .. } => {
            require_selection(query, "removal")?;
        }
        Commands::Modify { arguments, .. } => {
            let (query, fields) = modification_parts(arguments)?;
            require_selection(query, "modify")?;
            validate_modification_fields(fields)?;
        }
        Commands::ProviderRefresh {
            entity_kind,
            entity_id,
            ..
        } => {
            parse_entity_kind(entity_kind)?;
            EntityId::parse(entity_id.clone())?;
        }
        Commands::TagProject {
            title,
            artists,
            album,
            album_artists,
            profile,
            ..
        } => {
            parse_tag_profile(profile)?;
            CanonicalTags::new(title, artists.clone(), album, album_artists.clone())?;
        }
        Commands::PathProject {
            asset_id, profile, ..
        } => {
            uuid::Uuid::parse_str(asset_id)
                .map_err(|error| Error::Operation(format!("invalid asset ID: {error}")))?;
            parse_naming_profile(profile)?;
        }
        Commands::Plan { action } => preflight_plan(action)?,
        Commands::Fixity { action } => preflight_fixity(action)?,
        Commands::Write { query, all, .. } | Commands::Move { query, all, .. } => {
            if *all {
                if !query.is_empty() {
                    return Err(Error::Query(
                        "operation accepts either --all or a query, not both".into(),
                    ));
                }
            } else {
                require_selection(query, "operation")?;
            }
        }
        Commands::Purge {
            older_than_days, ..
        } => {
            PurgePlan::retention_cutoff(*older_than_days)?;
        }
        Commands::Import { .. }
        | Commands::Config { .. }
        | Commands::Fields
        | Commands::Audit { .. }
        | Commands::Integrity
        | Commands::Migrate { .. } => {}
    }
    Ok(())
}

fn preflight_plan(action: &PlanCommand) -> Result<()> {
    let id = match action {
        PlanCommand::Status { id }
        | PlanCommand::Events { id, .. }
        | PlanCommand::Cancel { id }
        | PlanCommand::Resume { id } => id,
    };
    PlanId::parse(id.clone())?;
    if let PlanCommand::Events {
        after_sequence,
        limit,
        ..
    } = action
    {
        if *limit == 0 || *limit > 4096 {
            return Err(Error::Operation(
                "plan event limit must be between 1 and 4096".into(),
            ));
        }
        if after_sequence.is_some_and(|sequence| i64::try_from(sequence).is_err()) {
            return Err(Error::Operation(
                "plan event cursor exceeds the stored sequence range".into(),
            ));
        }
    }
    Ok(())
}

fn preflight_fixity(action: &FixityCommand) -> Result<()> {
    match action {
        FixityCommand::Plan { .. } => {}
        FixityCommand::Approve { id }
        | FixityCommand::Run { id, .. }
        | FixityCommand::Results { id, .. } => {
            PlanId::parse(id.clone())?;
        }
        FixityCommand::Schedule {
            interval_seconds, ..
        } => {
            FixitySchedule::validate_interval(
                std::time::Duration::from_secs(*interval_seconds),
                Timestamp::now(),
            )?;
        }
        FixityCommand::Due { limit } => {
            if *limit == 0 || *limit > 256 {
                return Err(Error::Operation(
                    "due fixity schedule limit must be between 1 and 256".into(),
                ));
            }
        }
        FixityCommand::Schedules { after, limit } => {
            after.clone().map(FixityScheduleId::parse).transpose()?;
            if *limit == 0 || *limit > 4096 {
                return Err(Error::Operation(
                    "fixity schedule limit must be between 1 and 4096".into(),
                ));
            }
        }
        FixityCommand::Enable { id, .. } => {
            FixityScheduleId::parse(id.clone())?;
        }
        FixityCommand::History {
            schedule_id,
            after_plan_id,
            limit,
        } => {
            FixityScheduleId::parse(schedule_id.clone())?;
            after_plan_id.clone().map(PlanId::parse).transpose()?;
            if *limit == 0 || *limit > 4096 {
                return Err(Error::Operation(
                    "fixity history limit must be between 1 and 4096".into(),
                ));
            }
        }
    }
    if let FixityCommand::Run { page_size, .. } = action {
        if *page_size == 0 || *page_size > 4096 {
            return Err(Error::Operation(
                "fixity page size must be between 1 and 4096".into(),
            ));
        }
    }
    if let FixityCommand::Results { limit, .. } = action {
        if *limit == 0 || *limit > 4096 {
            return Err(Error::Operation(
                "fixity result limit must be between 1 and 4096".into(),
            ));
        }
    }
    Ok(())
}

fn report_migration(library: &Library, streams: &mut Streams<'_>) -> CliResult<()> {
    let report = library.migration_report();
    if let Some(path) = &report.backup_path {
        outln!(
            streams,
            "Migrated database from schema {} to {}; verified backup: {}",
            report.from_version,
            report.to_version,
            terminal_safe(path.display())
        );
    }
    Ok(())
}

fn recover(
    library: &mut Library,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<()> {
    let report = library.recover_pending()?;
    if output == OutputFormat::Text && !report.recovered_operations.is_empty() {
        errln!(
            streams,
            "Recovered {} interrupted operation(s)",
            report.recovered_operations.len()
        );
    }
    if report.unresolved.is_empty() {
        Ok(())
    } else {
        Err(Error::Recovery(report.unresolved.join("; ")).into())
    }
}

#[allow(clippy::future_not_send)]
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "import keeps preview, match review, approval, execution, and machine output as one ordered protocol"
)]
async fn import(
    library: &mut Library,
    config: &Config,
    paths: &[PathBuf],
    action: Action,
    dry_run: bool,
    existing_tags: bool,
    yes: bool,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    let search_limit = config
        .providers
        .enabled
        .iter()
        .map(|provider| match provider.as_str() {
            "discogs" => config.discogs.search_limit,
            _ => config.musicbrainz.search_limit,
        })
        .max()
        .unwrap_or(config.musicbrainz.search_limit);
    let options = ImportOptions {
        action,
        fetch_art: config.import.fetch_art,
        follow_symlinks: config.import.follow_symlinks,
        path_format: config.paths.format.clone(),
        library_dir: config.library.directory.clone(),
        search_limit,
        auto_accept_threshold: config.matching.auto_accept_threshold,
        runner_up_margin: config.matching.runner_up_margin,
    };
    let provider = ProviderSet::from_config(config)?;
    let planner = ImportPlanner::new(library, &provider, options.clone());
    let plan = if existing_tags {
        planner.plan_existing_tags(paths)
    } else {
        planner.plan(paths).await
    };
    let preview = (output != OutputFormat::Text)
        .then(|| serde_json::to_value(&plan))
        .transpose()?;
    let mut execution = Vec::new();
    let mut partial = !plan.scan_issues.is_empty();
    if output == OutputFormat::Text {
        for issue in &plan.scan_issues {
            eprintln!(
                "Scan warning: {}: {}",
                terminal_safe(issue.path.display()),
                terminal_safe(&issue.message)
            );
        }
    }
    if plan.albums.is_empty() {
        if output == OutputFormat::Text {
            println!("No readable audio files found");
        } else {
            emit(
                output,
                &serde_json::json!({"plan": preview, "execution": execution}),
            )?;
        }
        return Ok(if partial {
            Outcome::Partial
        } else {
            Outcome::Success
        });
    }

    let mut pending = Vec::new();
    let mut destinations = std::collections::HashSet::new();
    for album_plan in plan.albums {
        if output == OutputFormat::Text {
            print_album_plan(&album_plan, streams)?;
        }
        streams.finish()?;
        let decision = choose_import(&album_plan, dry_run, existing_tags, yes)?;
        if decision.choice == ApprovalChoice::Skip {
            if output == OutputFormat::Text {
                if decision.reason == Some("requires-review") {
                    println!("  Skipped: requires interactive review or --existing-tags");
                    for failure in &decision.gate_failures {
                        println!("    - {}", terminal_safe(failure));
                    }
                } else {
                    println!("  Skipped");
                }
            }
            let mut result = serde_json::json!({
                "album": album_plan.source_album,
                "state": "skipped",
            });
            if let Some(reason) = decision.reason {
                result["reason"] = serde_json::json!(reason);
            }
            if !decision.gate_failures.is_empty() {
                result["gate_failures"] = serde_json::json!(decision.gate_failures);
            }
            execution.push(result);
            partial = true;
            continue;
        }
        let approved = ImportPlanner::new(library, &provider, options.clone())
            .approve(&album_plan, decision.choice)
            .await;
        let Some(approved) = (match approved {
            Ok(approved) => approved,
            Err(error) => {
                if output == OutputFormat::Text {
                    eprintln!("  Cannot approve album: {}", terminal_safe(&error));
                }
                execution.push(serde_json::json!({
                    "album": album_plan.source_album,
                    "state": "approval-failed",
                    "error": error.to_string(),
                }));
                partial = true;
                continue;
            }
        }) else {
            partial = true;
            continue;
        };
        if output == OutputFormat::Text {
            print_approved(&approved, streams)?;
        }
        for path in approved
            .tracks()
            .iter()
            .map(|t| t.destination.as_path())
            .chain(approved.artwork().map(|art| art.destination.as_path()))
        {
            if !destinations.insert(rsbts::naming::destination_key(path)?) {
                return Err(Error::Import(format!(
                    "Multiple groups target {}. Change the path format.",
                    path.display()
                ))
                .into());
            }
        }
        pending.push((album_plan.source_album, decision.selection, approved));
    }
    streams.finish()?;
    if !pending.is_empty()
        && !dry_run
        && !yes
        && !confirm("Import all listed files with these metadata and destinations?")?
    {
        return Ok(Outcome::Partial);
    }
    for (album, selection, approved) in pending {
        let files=approved.tracks().iter().map(|t| serde_json::json!({"source":t.source,"destination":t.destination,"metadata":t.item})).collect::<Vec<_>>();
        let details = serde_json::json!({"album":album,"selection":selection,"action":approved.action(),"files":files,
            "artwork":approved.artwork().map(|a| serde_json::json!({"destination":a.destination,"original":a.original.path()}))});
        if dry_run {
            if output == OutputFormat::Text {
                println!("  Dry run: no changes made");
            }
            let mut result = details;
            result["state"] = "previewed".into();
            execution.push(result);
            continue;
        }
        match ImportExecutor::new(library).execute(approved) {
            Ok(report) => {
                if output == OutputFormat::Text {
                    println!(
                        "  Imported {} track(s); {} already managed",
                        report.imported_tracks, report.already_managed_tracks
                    );
                    for warning in &report.warnings {
                        eprintln!("  Warning: {}", terminal_safe(warning));
                    }
                    if report.cleanup_recovered {
                        eprintln!("  Warning: post-commit cleanup required automatic recovery");
                    }
                }
                let mut result = serde_json::to_value(report)?;
                result["plan"] = details;
                execution.push(result);
            }
            Err(error) => {
                if output == OutputFormat::Text {
                    eprintln!("  Album failed: {}", terminal_safe(&error));
                }
                execution.push(serde_json::json!({
                    "album": album,
                    "state": "failed",
                    "error": error.to_string(),
                }));
                partial = true;
            }
        }
    }
    if output != OutputFormat::Text {
        emit(
            output,
            &serde_json::json!({"plan": preview, "execution": execution}),
        )?;
    }
    Ok(if partial {
        Outcome::Partial
    } else {
        Outcome::Success
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportDecision {
    choice: ApprovalChoice,
    selection: &'static str,
    reason: Option<&'static str>,
    gate_failures: Vec<String>,
}

impl ImportDecision {
    const fn selected(choice: ApprovalChoice, selection: &'static str) -> Self {
        Self {
            choice,
            selection,
            reason: None,
            gate_failures: Vec::new(),
        }
    }

    fn requires_review(plan: &AlbumPlan) -> Self {
        Self {
            choice: ApprovalChoice::Skip,
            selection: "requires-review",
            reason: Some("requires-review"),
            gate_failures: unattended_gate_failures(plan),
        }
    }
}

fn choose_import(
    plan: &AlbumPlan,
    dry_run: bool,
    existing_tags: bool,
    yes: bool,
) -> Result<ImportDecision> {
    if existing_tags {
        return Ok(ImportDecision::selected(
            ApprovalChoice::AsIs,
            "existing-tags",
        ));
    }

    if dry_run || yes {
        // Fuzzy provider metadata remains review-only until the calibrated
        // hard-negative attestation is wired into production. A complete direct
        // lookup by a common embedded release ID has independent uniqueness
        // evidence, but must still pass every structural confidence gate.
        return Ok(unattended_exact_candidate(plan).map_or_else(
            || ImportDecision::requires_review(plan),
            |index| {
                ImportDecision::selected(ApprovalChoice::Candidate(index), "embedded-release-id")
            },
        ));
    }

    let mut choices = plan
        .candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| {
            format!(
                "{}. {} — {} ({}, {:.1}%)",
                index + 1,
                terminal_safe(&candidate.release.artist),
                terminal_safe(&candidate.release.title),
                candidate
                    .release
                    .year
                    .map_or_else(|| "year unknown".into(), |year| year.to_string()),
                candidate.confidence.composite * 100.0
            )
        })
        .collect::<Vec<_>>();
    choices.push("Import with existing tags".into());
    choices.push("Skip album".into());
    let selected = Select::new()
        .with_prompt("Choose metadata")
        .items(&choices)
        .default(0)
        .interact()
        .map_err(|error| Error::Import(format!("cannot read selection: {error}")))?;
    Ok(match selected.cmp(&plan.candidates.len()) {
        std::cmp::Ordering::Less => {
            ImportDecision::selected(ApprovalChoice::Candidate(selected), "candidate")
        }
        std::cmp::Ordering::Equal => {
            ImportDecision::selected(ApprovalChoice::AsIs, "existing-tags")
        }
        std::cmp::Ordering::Greater => ImportDecision::selected(ApprovalChoice::Skip, "declined"),
    })
}

fn common_embedded_release_id(plan: &AlbumPlan) -> Option<(&str, &str)> {
    plan.common_embedded_release_id()
        .map(|id| (id.provider(), id.value()))
}

fn unattended_exact_candidate(plan: &AlbumPlan) -> Option<usize> {
    if plan.lookup_error.is_some() || !plan.candidate_set_complete {
        return None;
    }
    let mut matches = plan.candidates.iter().enumerate().filter(|(_, candidate)| {
        plan.matches_embedded_release_id(&candidate.release)
            && candidate.release.edition.explicit_id
            && candidate.confidence.candidate_set_complete
            && candidate.confidence.high_confidence
            && (candidate.confidence.exact_release_identity - 1.0).abs() < f64::EPSILON
    });
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(index)
}

fn unattended_gate_failures(plan: &AlbumPlan) -> Vec<String> {
    let mut failures = Vec::new();
    if let Some(error) = &plan.lookup_error {
        failures.push(format!("provider lookup failed: {error}"));
    }
    if !plan.candidate_set_complete {
        failures.push("provider candidate set is incomplete".into());
    }
    let common_id = common_embedded_release_id(plan);
    if common_id.is_none() {
        failures.push("no common embedded release ID is present on every source track".into());
    }
    if plan.candidates.is_empty() {
        failures.push("no provider candidate resolved".into());
    } else {
        failures.extend(plan.candidates[0].confidence.gate_failures.iter().cloned());
        if common_id.is_some()
            && !plan.candidates.iter().any(|candidate| {
                plan.matches_embedded_release_id(&candidate.release)
                    && candidate.release.edition.explicit_id
            })
        {
            failures.push("no provider candidate matches the common embedded release ID".into());
        }
    }
    failures.sort();
    failures.dedup();
    if failures.is_empty() {
        failures.push(
            "candidate did not satisfy the strict embedded-release-ID acceptance policy".into(),
        );
    }
    failures
}

fn print_album_plan(plan: &AlbumPlan, streams: &mut Streams<'_>) -> CliResult<()> {
    outln!(
        streams,
        "\n{} — {} ({} track(s))",
        terminal_safe(&plan.source_artist),
        terminal_safe(&plan.source_album),
        plan.items.len()
    );
    if let Some(error) = &plan.lookup_error {
        errln!(
            streams,
            "  Metadata lookup failed: {}",
            terminal_safe(error)
        );
    }
    if !plan.candidate_set_complete {
        errln!(
            streams,
            "  The provider result is incomplete. Review the candidates."
        );
    }
    if plan.candidates.is_empty() {
        outln!(
            streams,
            "  No provider candidates; existing tags are available as an explicit choice"
        );
        return Ok(());
    }
    for (index, candidate) in plan.candidates.iter().enumerate() {
        let confidence = &candidate.confidence;
        let margin = confidence
            .runner_up_margin
            .map_or_else(|| "unknown".into(), |value| format!("{:.1}", value * 100.0));
        outln!(
            streams,
            "  [{}] {} — {} | total {:.1}% (recording {:.1}, release-group {:.1}, exact-release {:.1}; artist {:.1}, album {:.1}, tracks {:.1}, provider {:.1}; margin {margin}){}",
            index + 1,
            terminal_safe(&candidate.release.artist),
            terminal_safe(&candidate.release.title),
            confidence.composite * 100.0,
            confidence.recording_identity * 100.0,
            confidence.release_group_identity * 100.0,
            confidence.exact_release_identity * 100.0,
            confidence.artist * 100.0,
            confidence.album * 100.0,
            confidence.mean_track * 100.0,
            confidence.provider * 100.0,
            if confidence.high_confidence { " [passes score gates; review required]" } else { "" }
        );
        print_candidate_changes(plan, candidate, streams)?;
        for failure in &confidence.gate_failures {
            outln!(streams, "      gate: {}", terminal_safe(failure));
        }
    }
    Ok(())
}

fn print_candidate_changes(
    plan: &AlbumPlan,
    candidate: &rsbts::import::ScoredCandidate,
    streams: &mut Streams<'_>,
) -> CliResult<()> {
    let release = &candidate.release;
    outln!(
        streams,
        "      {} / {}",
        terminal_safe(&release.provider),
        terminal_safe(&release.external_id)
    );
    let mut difference = |field: &str, before: &str, after: &str| -> CliResult<()> {
        if before != after {
            outln!(
                streams,
                "      {field}  {} -> {}",
                terminal_safe(before),
                terminal_safe(after)
            );
        }
        Ok(())
    };
    difference("Album", &plan.source_album, &release.title)?;
    difference("Album artist", &plan.source_artist, &release.artist)?;
    for assignment in &candidate.track_matches {
        let Some(item) = plan.items.get(assignment.item_index) else {
            continue;
        };
        let Some(track) = release.tracks.get(assignment.track_index) else {
            continue;
        };
        let index = assignment.item_index + 1;
        difference(
            &format!("Track {index} recording ID"),
            item.track_external_id
                .as_ref()
                .map_or("unknown", rsbts::ExternalId::value),
            if release.provider == "discogs" {
                "unassigned"
            } else {
                &track.external_id
            },
        )?;
        difference(
            &format!("Track {index} release ID"),
            item.release_external_id
                .as_ref()
                .map_or("unknown", rsbts::ExternalId::value),
            if plan.singleton {
                "no edition selected"
            } else {
                &release.external_id
            },
        )?;
        difference(
            &format!("Track {index} release-track ID"),
            item.extended
                .external_ids
                .iter()
                .find(|id| matches!(id.kind(), "release-track" | "release_track"))
                .map_or("unknown", rsbts::ExternalId::value),
            track
                .release_track_external_id
                .as_deref()
                .unwrap_or("unknown"),
        )?;
        difference(&format!("Track {index} title"), &item.title, &track.title)?;
        difference(
            &format!("Track {index} artist"),
            &item.artist,
            &track.artist,
        )?;
        let position =
            |number: Option<u32>| number.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
        for (field, before, after) in [
            ("number", item.track, track.number),
            ("disc", item.disc, track.disc),
        ] {
            if before != after {
                difference(
                    &format!("Track {index} {field}"),
                    &position(before),
                    &position(after),
                )?;
            }
        }
        if let Some(year) = release.year.filter(|year| Some(*year) != item.year) {
            let source = item
                .year
                .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
            difference(&format!("Track {index} year"), &source, &year.to_string())?;
        }
    }
    Ok(())
}

fn print_approved(plan: &ApprovedAlbumPlan, streams: &mut Streams<'_>) -> CliResult<()> {
    outln!(streams, "  Planned destinations ({:?}):", plan.action());
    for track in plan.tracks() {
        outln!(
            streams,
            "    {} -> {}{}",
            terminal_safe(track.source.display()),
            terminal_safe(track.destination.display()),
            if track.already_managed {
                " (already managed)"
            } else {
                ""
            }
        );
    }
    if let Some(artwork) = plan.artwork() {
        if !artwork.original_already_present {
            outln!(
                streams,
                "    original artwork -> {}",
                terminal_safe(artwork.original.path().display())
            );
        }
        outln!(
            streams,
            "    cover art -> {}",
            terminal_safe(artwork.destination.display())
        );
    }
    Ok(())
}

fn list_limit(limit: Option<u32>) -> Result<u32> {
    let limit = limit.unwrap_or(1_000);
    if limit == 0 || limit > 100_000 {
        return Err(Error::Query(
            "list limit must be between 1 and 100000".into(),
        ));
    }
    Ok(limit)
}

fn list(
    library: &Library,
    arguments: &[String],
    album: bool,
    path: bool,
    format: Option<&str>,
    limit: Option<u32>,
    output: OutputFormat,
) -> Result<Outcome> {
    let limit = list_limit(limit)?;
    let query = Query::parse_args(arguments)?;
    let template = format.map(DisplayTemplate::parse).transpose()?;
    let mut writer = io::BufWriter::new(io::stdout());
    let mut first = true;
    if output == OutputFormat::Json {
        writer.write_all(b"[").map_err(Error::Stdout)?;
    }
    if album {
        library.visit_albums(&query, limit, |album| {
            if output == OutputFormat::Json {
                write_json_row(&mut writer, &mut first, &album)?;
            } else if output == OutputFormat::Jsonl {
                emit(output, &album)?;
            } else if path {
                let id = album
                    .id
                    .ok_or_else(|| Error::Query("album has no catalog ID".into()))?;
                let tracks = library.query_items_page(
                    &Query::parse(&format!("album_id:={id}"))?,
                    None,
                    1,
                )?;
                if let Some(directory) = tracks.first().and_then(|item| item.path.parent()) {
                    println!("{}", terminal_safe(directory.display()));
                }
            } else if let Some(template) = &template {
                println!("{}", terminal_safe(template.album(&album)));
            } else {
                let year = album
                    .year
                    .map_or_else(String::new, |year| format!(" ({year})"));
                println!(
                    "{} - {}{year}",
                    terminal_safe(&album.albumartist),
                    terminal_safe(&album.album)
                );
            }
            Ok(())
        })?;
    } else {
        library.visit_items(&query, limit, |item| {
            if output == OutputFormat::Json {
                write_json_row(&mut writer, &mut first, &item)?;
            } else if output == OutputFormat::Jsonl {
                emit(output, &item)?;
            } else if path {
                println!("{}", terminal_safe(item.path.display()));
            } else if let Some(template) = &template {
                println!("{}", terminal_safe(template.item(&item)));
            } else {
                println!(
                    "{} - {} - {} [{}]",
                    terminal_safe(&item.artist),
                    terminal_safe(&item.album),
                    terminal_safe(&item.title),
                    format_duration(item.length)
                );
            }
            Ok(())
        })?;
    }
    if output == OutputFormat::Json {
        writer
            .write_all(b"]\n")
            .and_then(|()| writer.flush())
            .map_err(Error::Stdout)?;
    }
    Ok(Outcome::Success)
}

fn write_json_row(
    writer: &mut impl Write,
    first: &mut bool,
    value: &impl serde::Serialize,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if !*first {
        writer.write_all(b",").map_err(Error::Stdout)?;
    }
    *first = false;
    writer.write_all(&bytes).map_err(Error::Stdout)
}

fn stats(
    library: &Library,
    arguments: &[String],
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    let stats = library.stats_matching(&Query::parse_args(arguments)?)?;
    if output != OutputFormat::Text {
        emit(output, &stats)?;
        return Ok(Outcome::Success);
    }
    println!("Tracks: {}", stats.tracks);
    println!("Albums: {}", stats.albums);
    println!("Artists: {}", stats.artists);
    println!("Total time: {}", format_duration(stats.total_length));
    println!("Total size: {}", format_size(stats.total_size));
    if stats.unknown_sizes > 0 {
        outln!(streams, "Unknown file sizes: {}", stats.unknown_sizes);
    }
    Ok(Outcome::Success)
}

fn fields(config: &Config, output: OutputFormat, streams: &mut Streams<'_>) -> CliResult<Outcome> {
    let mut item = display::ITEM_FIELDS
        .iter()
        .map(|field| (*field).to_string())
        .collect::<Vec<_>>();
    let mut album = display::ALBUM_FIELDS
        .iter()
        .map(|field| (*field).to_string())
        .collect::<Vec<_>>();
    if config.library.database.exists() {
        let library = Library::open_read_only(&config.library.database)?;
        item.extend(library.flexible_field_names(false)?);
        album.extend(library.flexible_field_names(true)?);
    }
    item.sort_unstable();
    item.dedup();
    album.sort_unstable();
    album.dedup();
    if output == OutputFormat::Text {
        outln!(streams, "Item fields:");
        for field in &item {
            outln!(streams, "  {}", terminal_safe(field));
        }
        outln!(streams, "Album fields:");
        for field in &album {
            outln!(streams, "  {}", terminal_safe(field));
        }
    } else {
        emit(output, &serde_json::json!({"item": item, "album": album}))?;
    }
    Ok(Outcome::Success)
}

#[allow(clippy::too_many_lines)]
fn audit(
    library: &Library,
    deep: bool,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    if deep {
        let plan = library.plan_fixity(FixityMode::Deep)?;
        if output == OutputFormat::Text {
            println!(
                "Deep fixity plan {} covers {} managed asset(s); review it, then run `rsbts fixity approve {}`",
                plan.id().as_str(),
                plan.asset_count(),
                plan.id().as_str()
            );
        } else {
            emit(output, &plan)?;
        }
        return Ok(Outcome::Success);
    }
    let mode = if deep {
        AuditMode::Deep
    } else {
        AuditMode::Quick
    };
    let report = library.audit_with_mode(mode)?;
    if output == OutputFormat::Json {
        emit(
            output,
            &serde_json::json!({
                "mode": if deep { "deep" } else { "quick" },
                "issues": report.issues(),
                "omitted": report.omitted(),
            }),
        )?;
        return Ok(if report.is_empty() {
            Outcome::Success
        } else {
            Outcome::Partial
        });
    }
    if output == OutputFormat::Jsonl {
        for issue in report.issues() {
            emit(output, issue)?;
        }
        if report.omitted() > 0 {
            emit(
                output,
                &serde_json::json!({"summary": {"omitted": report.omitted()}}),
            )?;
        }
        return Ok(if report.is_empty() {
            Outcome::Success
        } else {
            Outcome::Partial
        });
    }
    if report.is_empty() {
        println!("Audit: no issues found");
        return Ok(Outcome::Success);
    }
    for issue in report.issues() {
        match issue {
            AuditIssue::IncompatibleCatalogLink { item_id } => {
                outln!(
                    streams,
                    "Incompatible recording or edition for item {item_id}"
                );
            }
            AuditIssue::RetainedFileOwnershipConflict {
                path,
                asset_id,
                operation_id,
            } => {
                outln!(streams, "Retained file ownership conflict: {} (asset {}, operation {}). Preserve the file for review.",
                    terminal_safe(path.display()), terminal_safe(asset_id), terminal_safe(operation_id));
            }
            AuditIssue::DatabaseIntegrity { detail } => {
                outln!(
                    streams,
                    "Database integrity check failed: {}",
                    terminal_safe(detail)
                );
            }
            AuditIssue::ForeignKeyViolations { count } => {
                outln!(streams, "Database has {count} foreign-key violation(s)");
            }
            AuditIssue::MissingFile { item_id, path } => {
                outln!(
                    streams,
                    "Missing file: item {item_id}: {}",
                    terminal_safe(path.display())
                );
            }
            AuditIssue::UnknownFileSize { item_id, path } => {
                outln!(
                    streams,
                    "Unknown file size: item {item_id}: {}",
                    terminal_safe(path.display())
                );
            }
            AuditIssue::OrphanedItem { item_id, album_id } => {
                outln!(
                    streams,
                    "Orphaned item: item {item_id}, missing album {album_id}"
                );
            }
            AuditIssue::SearchIndexInconsistent { detail } => {
                outln!(
                    streams,
                    "Search index is inconsistent: {}",
                    terminal_safe(detail)
                );
            }
            AuditIssue::InvalidTimestamp {
                table,
                row_id,
                field,
                value,
            } => {
                outln!(
                    streams,
                    "Invalid timestamp: {table} row {row_id}, {field}: {}",
                    terminal_safe(value)
                );
            }
            AuditIssue::MissingManagedAsset {
                asset_id,
                path,
                role,
            } => println!(
                "Missing managed {role}: asset {}: {}",
                terminal_safe(asset_id),
                terminal_safe(path.display())
            ),
            AuditIssue::MissingAssetRecord { item_id, path } => println!(
                "Missing managed asset record for item {item_id}: {}",
                terminal_safe(path.display())
            ),
            AuditIssue::UnverifiedAsset { asset_id, path } => println!(
                "Unverified asset {}: {}",
                terminal_safe(asset_id),
                terminal_safe(path.display())
            ),
            AuditIssue::AssetSizeMismatch {
                asset_id,
                path,
                expected,
                actual,
            } => println!(
                "Asset size mismatch {}: expected {expected}, found {actual}: {}",
                terminal_safe(asset_id),
                terminal_safe(path.display())
            ),
            AuditIssue::AssetMtimeMismatch {
                asset_id,
                path,
                expected,
                actual,
            } => println!(
                "Asset mtime mismatch {}: expected {}, found {}: {}",
                terminal_safe(asset_id),
                terminal_safe(expected),
                terminal_safe(actual),
                terminal_safe(path.display())
            ),
            AuditIssue::AssetEntryIdentityMismatch { asset_id, path } => println!(
                "Asset filesystem identity changed {}: {}",
                terminal_safe(asset_id),
                terminal_safe(path.display())
            ),
            AuditIssue::AssetDigestMismatch {
                asset_id,
                path,
                algorithm,
            } => println!(
                "Asset {algorithm} mismatch {}: {}",
                terminal_safe(asset_id),
                terminal_safe(path.display())
            ),
            AuditIssue::AssetUnreadable {
                asset_id,
                path,
                detail,
            } => println!(
                "Unreadable asset {}: {}: {}",
                terminal_safe(asset_id),
                terminal_safe(path.display()),
                terminal_safe(detail)
            ),
            AuditIssue::OrphanedManagedAsset { asset_id, path } => println!(
                "Orphaned managed asset {}: {}",
                terminal_safe(asset_id),
                terminal_safe(path.display())
            ),
            AuditIssue::ProjectionDiverged {
                asset_id,
                path,
                state,
            } => println!(
                "Asset projection {} is {}: {}",
                terminal_safe(asset_id),
                terminal_safe(state),
                terminal_safe(path.display())
            ),
            AuditIssue::MediaPropertiesMismatch { asset_id, path } => println!(
                "Asset media properties changed {}: {}",
                terminal_safe(asset_id),
                terminal_safe(path.display())
            ),
            AuditIssue::AudioEssenceMismatch { asset_id, path } => println!(
                "Asset decoded audio essence changed {}: {}",
                terminal_safe(asset_id),
                terminal_safe(path.display())
            ),
            _ => println!("Audit found an issue not recognized by this client"),
        }
    }
    println!(
        "Audit: {} issue(s) shown, {} omitted",
        report.issues().len(),
        report.omitted()
    );
    Ok(Outcome::Partial)
}

fn integrity(library: &Library, output: OutputFormat) -> Result<Outcome> {
    let report = library.integrity_check()?;
    if output == OutputFormat::Text {
        if report.is_ok() {
            println!("Database integrity: ok");
        } else {
            for message in report.messages() {
                println!("{}", terminal_safe(message));
            }
            if report.truncated() {
                println!("Additional integrity errors were omitted");
            }
        }
    } else if output == OutputFormat::Json {
        emit(output, &report)?;
    } else {
        for message in report.messages() {
            emit(output, &serde_json::json!({"integrity_error": message}))?;
        }
        emit(
            output,
            &serde_json::json!({"summary": {"ok": report.is_ok(), "truncated": report.truncated()}}),
        )?;
    }
    Ok(if report.is_ok() {
        Outcome::Success
    } else {
        Outcome::Partial
    })
}

#[allow(clippy::too_many_lines)]
fn update(
    library: &Library,
    query: &[String],
    dry_run: bool,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    let query = parse_query(query)?;
    let items = library.query_items_bounded(&query, 9_999)?;
    let mut tag_updates = Vec::new();
    let mut previews = Vec::new();
    let mut failures = Vec::new();
    for item in items {
        let result = item
            .id
            .ok_or_else(|| Error::Query("a matched item has no database ID".into()))
            .and_then(|id| rsbts::tags::read_tags_for_update(&item).map(|value| (id, value)));
        match result {
            Ok((id, value)) if dry_run => {
                let changes = core_field_changes(&item, &value);
                let extended_changed = value.extended != item.extended
                    || value.track_external_id != item.track_external_id
                    || value.release_external_id != item.release_external_id;
                if !changes.is_empty() || extended_changed {
                    previews.push(serde_json::json!({
                        "item_id": id,
                        "path": item.path,
                        "changes": changes,"partial":extended_changed,
                    }));
                    if output == OutputFormat::Text {
                        outln!(streams, "  {}", terminal_safe(item.path.display()));
                        write_field_changes(streams, &changes)?;
                        if extended_changed {
                            outln!(
                                streams,
                                "    Partial preview. Extended metadata or identifiers differ."
                            );
                        }
                    }
                }
            }
            Ok(value) => tag_updates.push(value),
            Err(error) => {
                if output == OutputFormat::Text {
                    errln!(
                        streams,
                        "Could not update {}: {}",
                        terminal_safe(item.path.display()),
                        terminal_safe(&error)
                    );
                }
                failures.push(serde_json::json!({
                    "item_id": item.id,
                    "path": item.path,
                    "error": error.to_string(),
                }));
            }
        }
    }
    if dry_run {
        if output == OutputFormat::Text {
            outln!(
                streams,
                "Update preview: {} item(s) with core field changes; {} failed",
                previews
                    .iter()
                    .filter(|p| p["changes"].as_array().is_some_and(|c| !c.is_empty()))
                    .count(),
                failures.len()
            );
            outln!(streams, "No changes made");
        } else {
            emit(
                output,
                &serde_json::json!({
                    "operation": "update",
                    "plan": previews,
                    "executed": false,
                    "failures": failures,
                }),
            )?;
        }
        return Ok(if failures.is_empty() {
            Outcome::Success
        } else {
            Outcome::Partial
        });
    }
    let updated_count = library.update_items(&tag_updates)?;
    if output == OutputFormat::Text {
        outln!(
            streams,
            "Updated {updated_count} item(s); {} failed",
            failures.len()
        );
    } else {
        emit(
            output,
            &serde_json::json!({
                "operation": "update",
                "updated": updated_count,
                "failures": failures,
            }),
        )?;
    }
    Ok(if failures.is_empty() {
        Outcome::Success
    } else {
        Outcome::Partial
    })
}

fn verify(
    library: &mut Library,
    root: &std::path::Path,
    query: &[String],
    output: OutputFormat,
    adopt: bool,
) -> Result<Outcome> {
    let query = parse_query(query)?;
    let report = library.verify_selected(&query, root, adopt)?;
    if output == OutputFormat::Text {
        println!("Verified {} asset(s)", report.verified);
        for (item_id, path, detail) in &report.skipped {
            println!(
                "Skipped item {item_id}: {}: {}",
                terminal_safe(path.display()),
                terminal_safe(detail)
            );
        }
    } else {
        emit(
            output,
            &serde_json::json!({
                "operation": "verify",
                "verified": report.verified,
                "skipped": report.skipped.iter().map(|(item_id, path, detail)| serde_json::json!({
                    "item_id": item_id,
                    "path": path,
                    "detail": detail,
                })).collect::<Vec<_>>(),
            }),
        )?;
    }
    if report.skipped.is_empty() {
        Ok(Outcome::Success)
    } else {
        Ok(Outcome::Partial)
    }
}

fn write_tags(
    library: &mut Library,
    raw_query: &[String],
    all: bool,
    dry_run: bool,
    yes: bool,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    let query = if all {
        Query::all()
    } else {
        require_selection(raw_query, "write")?
    };
    let plan = match TagWritePlan::build(library, &query) {
        Ok(plan) => plan,
        Err(error) if !dry_run && output != OutputFormat::Text => {
            if output == OutputFormat::Jsonl {
                emit(
                    output,
                    &serde_json::json!({"operation":"write","files":[],"blocked":true}),
                )?;
            }
            emit(
                output,
                &serde_json::json!({"operation":"write","written":0,"failures":[{"error":error.to_string()}]}),
            )?;
            return Ok(Outcome::Partial);
        }
        Err(error) => return Err(error.into()),
    };
    let preview = serde_json::json!({
        "operation": "write",
        "changes": plan.files.iter().map(rsbts::write::PlannedTagWrite::changes).collect::<Vec<_>>(),
        "files": plan.files.iter().map(|file| &file.item.path).collect::<Vec<_>>(),
        "dry_run": dry_run,
    });
    if output == OutputFormat::Text {
        outln!(streams, "Tag-write plan: {} file(s)", plan.files.len());
        for file in &plan.files {
            outln!(streams, "  {}", terminal_safe(file.item.path.display()));
            for (field, (before, after)) in file.changes() {
                outln!(
                    streams,
                    "    {}  {} -> {}",
                    terminal_safe(field),
                    terminal_safe(serde_json::to_string(before)?),
                    terminal_safe(serde_json::to_string(after)?)
                );
            }
        }
    } else if output == OutputFormat::Jsonl || dry_run || plan.files.is_empty() {
        emit(output, &preview)?;
    }
    if dry_run || plan.files.is_empty() {
        if output == OutputFormat::Text {
            outln!(streams, "No changes made");
        }
        return Ok(Outcome::Success);
    }
    streams.finish()?;
    if !yes
        && !Confirm::new()
            .with_prompt("Write database metadata to every listed file?")
            .default(false)
            .interact()
            .map_err(|error| Error::Import(format!("cannot read confirmation: {error}")))?
    {
        outln!(streams, "Cancelled; no changes made");
        return Ok(Outcome::Partial);
    }
    let report = TagWriteExecutor::new(library).execute(plan);
    if output == OutputFormat::Text {
        outln!(
            streams,
            "Wrote {} file(s); {} failed",
            report.written,
            report.failures.len()
        );
        for failure in &report.failures {
            errln!(
                streams,
                "Could not write {}: {}",
                terminal_safe(failure.path.display()),
                terminal_safe(&failure.error)
            );
        }
    } else {
        emit(
            output,
            &serde_json::json!({
                "operation": "write",
                "written": report.written,
                "failures": report.failures.iter().map(|failure| serde_json::json!({
                    "path": failure.path,
                    "error": failure.error,
                })).collect::<Vec<_>>(),
            }),
        )?;
    }
    Ok(if report.failures.is_empty() {
        Outcome::Success
    } else {
        Outcome::Partial
    })
}

#[allow(clippy::too_many_arguments)]
fn move_files(
    library: &mut Library,
    config: &Config,
    raw_query: &[String],
    all: bool,
    dry_run: bool,
    yes: bool,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    let query = if all {
        Query::all()
    } else {
        require_selection(raw_query, "move")?
    };
    let plan = MovePlan::build(
        library,
        &query,
        &config.library.directory,
        &config.paths.format,
    )?;
    let preview = serde_json::json!({
        "operation": "move",
        "tracks": plan.tracks.iter().map(|track| serde_json::json!({
            "source": track.source,
            "destination": track.destination,
        })).collect::<Vec<_>>(),
        "dry_run": dry_run,
    });
    if output == OutputFormat::Text {
        outln!(streams, "Move plan: {} file(s)", plan.tracks.len());
        for track in &plan.tracks {
            outln!(
                streams,
                "  {} -> {}",
                terminal_safe(track.source.display()),
                terminal_safe(track.destination.display())
            );
        }
    } else if output == OutputFormat::Jsonl || dry_run || plan.tracks.is_empty() {
        emit(output, &preview)?;
    }
    if dry_run || plan.tracks.is_empty() {
        if output == OutputFormat::Text {
            outln!(streams, "No changes made");
        }
        return Ok(Outcome::Success);
    }
    streams.finish()?;
    if !yes
        && !Confirm::new()
            .with_prompt("Move every listed file?")
            .default(false)
            .interact()
            .map_err(|error| Error::Import(format!("cannot read confirmation: {error}")))?
    {
        outln!(streams, "Cancelled; no changes made");
        return Ok(Outcome::Partial);
    }
    let report = MoveExecutor::new(library, config.library.directory.clone()).execute(plan);
    if output == OutputFormat::Text {
        outln!(
            streams,
            "Moved {} file(s); {} failed",
            report.moved,
            report.failures.len()
        );
        for failure in &report.failures {
            errln!(
                streams,
                "Could not move {}: {}",
                terminal_safe(failure.source.display()),
                terminal_safe(&failure.error)
            );
        }
    } else {
        emit(
            output,
            &serde_json::json!({
                "operation": "move",
                "moved": report.moved,
                "failures": report.failures.iter().map(|failure| serde_json::json!({
                    "source": failure.source,
                    "error": failure.error,
                })).collect::<Vec<_>>(),
            }),
        )?;
    }
    Ok(if report.failures.is_empty() {
        Outcome::Success
    } else {
        Outcome::Partial
    })
}

fn migrate(
    source: MigrateSource,
    config: &Config,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    match source {
        MigrateSource::Beets {
            beets_library,
            beets_config,
            music_directory,
            output_database,
            output_config,
            dry_run,
            yes,
        } => migrate_beets(
            config,
            &beets_library,
            beets_config.as_deref(),
            music_directory.as_deref(),
            output_database.as_deref(),
            output_config.as_deref(),
            dry_run,
            yes,
            output,
            streams,
        ),
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn migrate_beets(
    config: &Config,
    beets_library: &std::path::Path,
    beets_config: Option<&std::path::Path>,
    music_directory: Option<&std::path::Path>,
    output_database: Option<&std::path::Path>,
    output_config: Option<&std::path::Path>,
    dry_run: bool,
    yes: bool,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    let output_database = std::path::absolute(output_database.map_or_else(
        || config.library.database.clone(),
        std::path::Path::to_path_buf,
    ))
    .map_err(Error::from)?;
    let absolute_config = output_config
        .map(std::path::absolute)
        .transpose()
        .map_err(Error::from)?;
    let output_config = absolute_config.as_deref();
    if let Some(path) = output_config {
        if std::path::absolute(path).map_err(Error::from)?
            == std::path::absolute(&output_database).map_err(Error::from)?
        {
            return Err(Error::Config(
                "Use different paths for the database and the configuration file.".into(),
            )
            .into());
        }
    }
    if output_database.exists() || output_database.is_symlink() {
        return Err(Error::Config(format!(
            "migration output database already exists: {}",
            output_database.display()
        ))
        .into());
    }
    if output_config.is_some_and(|path| path.exists() || path.is_symlink()) {
        return Err(Error::Config("migration output config already exists".into()).into());
    }
    let migration = rsbts::beets::BeetsMigration::read(
        beets_library,
        beets_config,
        music_directory,
        output_database.clone(),
    )?;
    migration.validate_in_memory()?;
    let preview = serde_json::json!({
        "operation": "migrate-beets",
        "albums": migration.report.albums,
        "album_tracks": migration.report.album_tracks,
        "singletons": migration.report.singletons,
        "external_ids": migration.report.external_ids,
        "flexible_fields": migration.report.flexible_fields,
        "missing_files": migration.report.missing_files,
        "warnings": migration.report.warnings,
        "output_database": output_database,
        "output_config": output_config,
        "dry_run": dry_run,
    });
    if output == OutputFormat::Text {
        outln!(
            streams,
            "Beets migration plan: {} album(s), {} album track(s), {} singleton(s), {} external ID(s), {} flexible field(s), {} missing file(s)",
            migration.report.albums,
            migration.report.album_tracks,
            migration.report.singletons,
            migration.report.external_ids,
            migration.report.flexible_fields,
            migration.report.missing_files,
        );
        for warning in &migration.report.warnings {
            errln!(streams, "Migration warning: {}", terminal_safe(warning));
        }
    } else {
        emit(output, &preview)?;
    }
    if dry_run {
        if output == OutputFormat::Text {
            outln!(streams, "Dry run: no output files created");
        }
        return Ok(if migration.report.warnings.is_empty() {
            Outcome::Success
        } else {
            Outcome::Partial
        });
    }
    streams.finish()?;
    if !yes
        && !Confirm::new()
            .with_prompt("Create the new rsbts database from this Beets library?")
            .default(false)
            .interact()
            .map_err(|error| Error::Import(format!("cannot read confirmation: {error}")))?
    {
        outln!(streams, "Cancelled; no output files created");
        return Ok(Outcome::Partial);
    }
    let parent = output_database
        .parent()
        .ok_or_else(|| Error::Config("migration output database has no parent directory".into()))?;
    std::fs::create_dir_all(parent).map_err(Error::from)?;
    let name = output_database
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::Config("migration database filename is not valid UTF-8".into()))?;
    let temporary = parent.join(format!(
        ".{name}.rsbts-migrate-{}.tmp",
        uuid::Uuid::new_v4()
    ));
    let mut published = false;
    let import_result = (|| -> Result<()> {
        let mut library = Library::open(&temporary)?;
        library.import_migrated_groups(&migration.groups)?;
        let expected = migration.report.album_tracks + migration.report.singletons;
        if usize::try_from(library.stats()?.tracks).ok() != Some(expected) {
            return Err(Error::Recovery(
                "migrated track count changed before finalization".into(),
            ));
        }
        drop(library);
        std::fs::hard_link(&temporary, &output_database)?;
        published = true;
        std::fs::File::open(parent)?.sync_all()?;
        std::fs::remove_file(&temporary)?;
        if let Some(output_config) = output_config {
            rsbts::beets::write_config_create_new(&migration.translated_config, output_config)?;
        }
        Ok(())
    })();
    if import_result.is_err() && temporary.exists() {
        let _ = std::fs::remove_file(&temporary);
    }
    if let Err(error) = import_result {
        if published {
            return Err(Error::Recovery(format!("Migration published {}. Verify the database and set library.database to this absolute path before use. {error}",output_database.display())).into());
        }
        return Err(error.into());
    }
    if output == OutputFormat::Text {
        outln!(
            streams,
            "Created migrated rsbts database: {}",
            terminal_safe(output_database.display())
        );
    }
    Ok(if migration.report.warnings.is_empty() {
        Outcome::Success
    } else {
        Outcome::Partial
    })
}

fn remove(
    library: &mut Library,
    raw_query: &[String],
    delete: bool,
    dry_run: bool,
    yes: bool,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    let query = require_selection(raw_query, "removal")?;
    let plan = RemovalPlan::build(library, &query, delete)?;
    if output == OutputFormat::Text {
        println!(
            "Removal plan: {} database row(s), {} existing file(s) to quarantine, {} missing file(s)",
            plan.items.len(),
            plan.files.len(),
            plan.missing_files.len()
        );
        for item in &plan.items {
            println!("  row {}", terminal_safe(item.path.display()));
        }
        for file in &plan.files {
            println!(
                "  quarantine {} {}",
                terminal_safe(&file.role),
                terminal_safe(file.path.display())
            );
        }
        for path in &plan.missing_files {
            println!("  missing {}", terminal_safe(path.display()));
        }
    }
    if dry_run || plan.items.is_empty() {
        if output == OutputFormat::Text {
            println!("No changes made");
        } else {
            emit(
                output,
                &serde_json::json!({"plan": plan, "executed": false}),
            )?;
        }
        return Ok(Outcome::Success);
    }
    streams.finish()?;
    if !yes {
        let confirmed = Confirm::new()
            .with_prompt(if delete {
                "Remove all rows and quarantine all listed existing files?"
            } else {
                "Remove all listed rows from the library?"
            })
            .default(false)
            .interact()
            .map_err(|error| Error::Import(format!("cannot read confirmation: {error}")))?;
        if !confirmed {
            outln!(streams, "Cancelled; no changes made");
            return Ok(Outcome::Partial);
        }
    }
    let plan = plan.approve(library)?;
    let plan_id = plan.id().cloned();
    let report = RemovalExecutor::new(library).execute(plan)?;
    if output == OutputFormat::Text {
        println!(
            "Removed {} row(s); quarantined {} file(s)",
            report.removed_rows, report.quarantined_files
        );
        for path in &report.missing_files {
            eprintln!(
                "Missing file row removed: {}",
                terminal_safe(path.display())
            );
        }
    } else {
        emit(
            output,
            &serde_json::json!({"plan_id": plan_id, "report": report}),
        )?;
    }
    Ok(if report.missing_files.is_empty() {
        Outcome::Success
    } else {
        Outcome::Partial
    })
}

fn purge(
    library: &mut Library,
    older_than_days: u64,
    dry_run: bool,
    yes: bool,
    output: OutputFormat,
) -> Result<Outcome> {
    let plan = PurgePlan::build(library, older_than_days)?;
    if output == OutputFormat::Text {
        println!(
            "Purge plan: {} quarantined file(s) at least {older_than_days} day(s) old",
            plan.len()
        );
        for path in plan.paths() {
            println!("  {}", terminal_safe(path.display()));
        }
    } else if output == OutputFormat::Jsonl || dry_run || plan.is_empty() {
        emit(
            output,
            &serde_json::json!({
                "operation": "purge",
                "older_than_days": older_than_days,
                "paths": plan.paths().collect::<Vec<_>>(),
                "dry_run": dry_run,
                "executed": false,
            }),
        )?;
    }
    if dry_run || plan.is_empty() {
        if output == OutputFormat::Text {
            println!("No changes made");
        }
        return Ok(Outcome::Success);
    }
    if !yes {
        let confirmed = Confirm::new()
            .with_prompt("Permanently delete every listed quarantine?")
            .default(false)
            .interact()
            .map_err(|error| Error::Import(format!("cannot read confirmation: {error}")))?;
        if !confirmed {
            println!("Cancelled; no changes made");
            return Ok(Outcome::Partial);
        }
    }
    let plan = plan.approve(library)?;
    let report = PurgeExecutor::new(library).execute(&plan)?;
    if output == OutputFormat::Text {
        println!(
            "Purged {} file(s); {} were already missing",
            report.purged_files, report.already_missing
        );
    } else {
        emit(
            output,
            &serde_json::json!({
                "operation": "purge",
                "executed": true,
                "report": report,
            }),
        )?;
    }
    Ok(if report.already_missing == 0 {
        Outcome::Success
    } else {
        Outcome::Partial
    })
}

fn modify(
    library: &Library,
    raw_query: &[String],
    fields: &[String],
    dry_run: bool,
    yes: bool,
    output: OutputFormat,
    streams: &mut Streams<'_>,
) -> CliResult<Outcome> {
    let query = require_selection(raw_query, "modify")?;
    let items = library.query_items_bounded(&query, 9_999)?;
    let plan = preview_modifications(&items, fields)?;
    if output == OutputFormat::Text {
        outln!(
            streams,
            "Modification plan: {} item(s) to change",
            plan.len()
        );
        for item in &plan {
            outln!(streams, "  {}", terminal_safe(item.path.display()));
            write_field_changes(streams, &item.changes)?;
            if item.clears_track_identifiers {
                outln!(streams, "    clears stored track identifiers");
            }
            if item.clears_release_identifiers {
                outln!(streams, "    clears stored release identifiers");
            }
        }
    }
    if dry_run || plan.is_empty() {
        if output == OutputFormat::Text {
            outln!(streams, "No changes made");
        } else {
            emit(
                output,
                &serde_json::json!({
                    "operation": "modify",
                    "plan": plan,
                    "executed": false,
                    "modified": 0,
                }),
            )?;
        }
        return Ok(Outcome::Success);
    }
    streams.finish()?;
    if !yes && !confirm("Modify all listed items?")? {
        outln!(streams, "Cancelled; no changes made");
        return Ok(Outcome::Partial);
    }
    let ids = plan.iter().map(|item| item.item_id).collect::<Vec<_>>();
    let count = library.modify_items(&ids, fields)?;
    if output == OutputFormat::Text {
        outln!(streams, "Modified {count} item(s)");
    } else {
        emit(
            output,
            &serde_json::json!({
                "operation": "modify",
                "plan": plan,
                "executed": true,
                "modified": count,
            }),
        )?;
    }
    Ok(Outcome::Success)
}

fn write_field_changes(streams: &mut Streams<'_>, changes: &[FieldChange]) -> CliResult<()> {
    for change in changes {
        // JSON rendering quotes text and escapes control characters.
        outln!(
            streams,
            "    {}: {} -> {}",
            change.field,
            change.before,
            change.after
        );
    }
    Ok(())
}

fn provider_refresh(
    library: &Library,
    raw_kind: &str,
    raw_id: &str,
    dry_run: bool,
    yes: bool,
    output: OutputFormat,
) -> Result<Outcome> {
    let kind = parse_entity_kind(raw_kind)?;
    let id = EntityId::parse(raw_id.to_owned())?;
    let plan = if dry_run {
        library.preview_provider_refresh(kind, &id)?
    } else {
        library.plan_provider_refresh(kind, &id)?
    };
    if output == OutputFormat::Text {
        println!(
            "Provider refresh: {} field-level change(s)",
            plan.diffs().len()
        );
        for diff in plan.diffs() {
            println!(
                "  {}: {:?} -> {:?}",
                diff.field(),
                diff.before(),
                diff.after()
            );
        }
        if dry_run {
            println!("Dry run: canonical values and media tags are unchanged");
        }
    } else if dry_run {
        emit(
            output,
            &serde_json::json!({"plan": plan, "executed": false}),
        )?;
    }
    if dry_run {
        return Ok(Outcome::Success);
    }
    if !yes && !confirm("Apply every reviewed canonical field change (media tags stay unchanged)?")?
    {
        return Ok(Outcome::Partial);
    }
    library.approve_provider_refresh(&plan)?;
    library.execute_provider_refresh(&plan)?;
    if output == OutputFormat::Text {
        println!(
            "Applied {} canonical field change(s); media tags unchanged; plan {}",
            plan.diffs().len(),
            plan.id().as_str()
        );
    } else {
        emit(
            output,
            &serde_json::json!({"plan": plan, "state": "complete"}),
        )?;
    }
    Ok(Outcome::Success)
}

#[allow(clippy::too_many_arguments)]
fn tag_project(
    library: &mut Library,
    item_id: i64,
    title: String,
    artists: Vec<String>,
    album: String,
    album_artists: Vec<String>,
    raw_profile: &str,
    dry_run: bool,
    yes: bool,
    output: OutputFormat,
) -> Result<Outcome> {
    let profile = parse_tag_profile(raw_profile)?;
    let tags = CanonicalTags::new(title, artists, album, album_artists)?;
    let plan = library.plan_credit_edit(item_id, tags.clone(), profile, dry_run)?;
    if output == OutputFormat::Text {
        println!(
            "Tag projection {}: {} (original retained)",
            plan.id().as_str(),
            terminal_safe(plan.path().display())
        );
        let edits = serde_json::to_value(&tags)?;
        for key in ["title", "track_artists", "album", "album_artists"] {
            println!("  {key} = {}", terminal_safe(&edits[key]));
        }
        println!("All other metadata fields stay unchanged.");
    } else if dry_run {
        emit(output, &serde_json::json!({"plan":plan,"executed":false}))?;
    }
    if dry_run {
        return Ok(Outcome::Success);
    }
    if !yes && !confirm("Write this tag projection and retain the original file?")? {
        return Ok(Outcome::Partial);
    }
    library.approve_tag_projection(&plan)?;
    let receipt = TagProjectionExecutor::new(library).execute(&plan)?;
    if output == OutputFormat::Text {
        println!(
            "Tag projection complete; original retained at {}",
            terminal_safe(receipt.retained_original().display())
        );
    } else {
        emit(output, &receipt)?;
    }
    Ok(Outcome::Success)
}

#[allow(clippy::too_many_arguments)]
fn path_project(
    library: &mut Library,
    asset_id: &str,
    destination: &std::path::Path,
    raw_profile: &str,
    dry_run: bool,
    yes: bool,
    output: OutputFormat,
) -> Result<Outcome> {
    let profile = parse_naming_profile(raw_profile)?;
    let plan = if dry_run {
        library.preview_path_projection(asset_id, destination, profile)?
    } else {
        library.plan_path_projection(asset_id, destination, profile)?
    };
    if output == OutputFormat::Text {
        println!(
            "Path projection {}: {} -> {}",
            plan.id().as_str(),
            terminal_safe(plan.source().display()),
            terminal_safe(plan.destination().display())
        );
    } else if dry_run {
        emit(
            output,
            &serde_json::json!({"plan": plan, "executed": false}),
        )?;
    }
    if dry_run {
        return Ok(Outcome::Success);
    }
    if !yes && !confirm("Apply this journaled no-clobber path projection?")? {
        return Ok(Outcome::Partial);
    }
    library.approve_path_projection(&plan)?;
    let receipt = library.execute_path_projection(&plan)?;
    if output == OutputFormat::Text {
        println!(
            "Path projection complete: {}",
            terminal_safe(plan.destination().display())
        );
    } else {
        emit(output, &receipt)?;
    }
    Ok(Outcome::Success)
}

#[expect(
    clippy::too_many_lines,
    reason = "each fixity subcommand is a small view over one durable state-machine transition"
)]
fn fixity_command(
    library: &Library,
    action: &FixityCommand,
    output: OutputFormat,
) -> Result<Outcome> {
    match action {
        FixityCommand::Plan { quick } => {
            let mode = if *quick {
                FixityMode::Quick
            } else {
                FixityMode::Deep
            };
            let plan = library.plan_fixity(mode)?;
            if output == OutputFormat::Text {
                println!(
                    "Fixity plan {} ({mode:?}, {} managed assets)",
                    plan.id().as_str(),
                    plan.asset_count()
                );
            } else {
                emit(output, &plan)?;
            }
        }
        FixityCommand::Approve { id } => {
            let plan = library.fixity_plan(&PlanId::parse(id.clone())?)?;
            library.approve_fixity(&plan)?;
            if output == OutputFormat::Text {
                println!("Approved fixity plan {}", plan.id().as_str());
            } else {
                emit(output, &library.durable_plan(plan.id())?)?;
            }
        }
        FixityCommand::Run { id, page_size } => {
            let plan = library.fixity_plan(&PlanId::parse(id.clone())?)?;
            let progress = library.run_fixity_page(&plan, *page_size)?;
            if output == OutputFormat::Text {
                for result in progress.results() {
                    println!(
                        "{} {:?}: {}{}",
                        terminal_safe(result.asset_id()),
                        result.state(),
                        terminal_safe(result.path().display()),
                        result.detail().map_or_else(String::new, |detail| format!(
                            ": {}",
                            terminal_safe(detail)
                        ))
                    );
                }
                println!(
                    "Fixity {}: {}/{} checked, {} failure(s), complete={}",
                    plan.id().as_str(),
                    progress.checked(),
                    progress.total(),
                    progress.failures(),
                    progress.complete()
                );
            } else if output == OutputFormat::Json {
                emit(output, &progress)?;
            } else {
                for result in progress.results() {
                    emit(output, result)?;
                }
                emit(
                    output,
                    &serde_json::json!({
                        "summary": {
                            "plan_id": plan.id(),
                            "checked": progress.checked(),
                            "total": progress.total(),
                            "failures": progress.failures(),
                            "complete": progress.complete(),
                            "cursor": progress.cursor(),
                        }
                    }),
                )?;
            }
            return Ok(if progress.failures() == 0 {
                Outcome::Success
            } else {
                Outcome::Partial
            });
        }
        FixityCommand::Results {
            id,
            after_asset_id,
            limit,
        } => {
            let id = PlanId::parse(id.clone())?;
            let results = library.fixity_results_page(&id, after_asset_id.as_deref(), *limit)?;
            if output == OutputFormat::Json {
                emit(output, &results)?;
            } else if output == OutputFormat::Jsonl {
                for result in &results {
                    emit(output, result)?;
                }
            } else {
                for result in &results {
                    println!(
                        "{} {:?}: {}",
                        terminal_safe(result.asset_id()),
                        result.state(),
                        terminal_safe(result.path().display())
                    );
                }
            }
            return Ok(
                if results
                    .iter()
                    .all(|result| result.state() == rsbts::fixity::FixityResultState::Ok)
                {
                    Outcome::Success
                } else {
                    Outcome::Partial
                },
            );
        }
        FixityCommand::Schedule {
            interval_seconds,
            quick,
        } => {
            let mode = if *quick {
                FixityMode::Quick
            } else {
                FixityMode::Deep
            };
            let id = library.schedule_fixity(
                mode,
                std::time::Duration::from_secs(*interval_seconds),
                Timestamp::now(),
            )?;
            if output == OutputFormat::Text {
                println!("Created {mode:?} fixity schedule {}", id.as_str());
            } else {
                emit(
                    output,
                    &serde_json::json!({"schedule_id": id, "mode": mode}),
                )?;
            }
        }
        FixityCommand::Due { limit } => {
            let plans = library.plan_due_fixity(Timestamp::now(), *limit)?;
            if output == OutputFormat::Json {
                emit(output, &plans)?;
            } else if output == OutputFormat::Jsonl {
                for plan in &plans {
                    emit(output, plan)?;
                }
            } else {
                for plan in &plans {
                    println!(
                        "Due fixity plan {} ({:?}, {} assets)",
                        plan.id().as_str(),
                        plan.mode(),
                        plan.asset_count()
                    );
                }
            }
        }
        FixityCommand::Schedules { after, limit } => {
            let after = after.clone().map(FixityScheduleId::parse).transpose()?;
            let schedules = library.fixity_schedules_page(after.as_ref(), *limit)?;
            if output == OutputFormat::Json {
                emit(output, &schedules)?;
            } else if output == OutputFormat::Jsonl {
                for schedule in &schedules {
                    emit(output, schedule)?;
                }
            } else {
                for schedule in &schedules {
                    println!(
                        "{} {:?} every {}s enabled={} next={}",
                        schedule.id().as_str(),
                        schedule.mode(),
                        schedule.interval_seconds(),
                        schedule.enabled(),
                        schedule.next_run_at()
                    );
                }
            }
        }
        FixityCommand::Enable {
            id,
            disable,
            enable: _enable,
        } => {
            let id = FixityScheduleId::parse(id.clone())?;
            let enabled = !disable;
            library.set_fixity_schedule_enabled(&id, enabled)?;
            if output == OutputFormat::Text {
                println!(
                    "Fixity schedule {} {}",
                    id.as_str(),
                    if enabled { "enabled" } else { "disabled" }
                );
            } else {
                emit(
                    output,
                    &serde_json::json!({"schedule_id": id, "enabled": enabled}),
                )?;
            }
        }
        FixityCommand::History {
            schedule_id,
            after_plan_id,
            limit,
        } => {
            let schedule_id = FixityScheduleId::parse(schedule_id.clone())?;
            let after = after_plan_id.clone().map(PlanId::parse).transpose()?;
            let history = library.scheduled_fixity_history(&schedule_id, after.as_ref(), *limit)?;
            if output == OutputFormat::Json {
                emit(output, &history)?;
            } else if output == OutputFormat::Jsonl {
                for run in &history {
                    emit(output, run)?;
                }
            } else {
                for run in &history {
                    println!(
                        "{} {:?}: {} checked, {} failure(s)",
                        run.plan_id().as_str(),
                        run.state(),
                        run.checked(),
                        run.failures()
                    );
                }
            }
        }
    }
    Ok(Outcome::Success)
}

fn plan_command(library: &Library, action: &PlanCommand, output: OutputFormat) -> Result<Outcome> {
    let id = match &action {
        PlanCommand::Status { id }
        | PlanCommand::Events { id, .. }
        | PlanCommand::Cancel { id }
        | PlanCommand::Resume { id } => PlanId::parse(id.clone())?,
    };
    match action {
        PlanCommand::Status { .. } => {
            let plan = library.durable_plan(&id)?;
            if output == OutputFormat::Text {
                println!(
                    "{} {} {:?} progress {:?} cursor {:?}",
                    plan.id().as_str(),
                    plan.kind(),
                    plan.state(),
                    plan.progress(),
                    plan.resume_cursor()
                );
            } else {
                emit(output, &plan)?;
            }
        }
        PlanCommand::Events {
            after_sequence,
            limit,
            ..
        } => {
            let events = library.plan_events_page(&id, *after_sequence, *limit)?;
            if output == OutputFormat::Json {
                emit(output, &events)?;
            } else if output == OutputFormat::Jsonl {
                for event in &events {
                    emit(output, event)?;
                }
            } else {
                for event in events {
                    println!(
                        "{} {} {}",
                        event.sequence(),
                        terminal_safe(event.event_type()),
                        terminal_safe(event.detail())
                    );
                }
            }
        }
        PlanCommand::Cancel { .. } => {
            library.request_plan_cancellation(&id)?;
            if output == OutputFormat::Text {
                println!("Cancellation requested for {}", id.as_str());
            } else {
                emit(output, &library.durable_plan(&id)?)?;
            }
        }
        PlanCommand::Resume { .. } => {
            library.resume_durable_plan(&id)?;
            if output == OutputFormat::Text {
                println!(
                    "Plan {} marked running for its executor to resume",
                    id.as_str()
                );
            } else {
                emit(output, &library.durable_plan(&id)?)?;
            }
        }
    }
    Ok(Outcome::Success)
}

fn parse_entity_kind(value: &str) -> Result<EntityKind> {
    match value {
        "release-group" => Ok(EntityKind::ReleaseGroup),
        "release" => Ok(EntityKind::Release),
        "medium" => Ok(EntityKind::Medium),
        "release-track" => Ok(EntityKind::ReleaseTrack),
        "recording" => Ok(EntityKind::Recording),
        "work" => Ok(EntityKind::Work),
        "artist" => Ok(EntityKind::Artist),
        "label" => Ok(EntityKind::Label),
        "asset" => Ok(EntityKind::Asset),
        _ => Err(Error::Catalog(format!("unknown entity kind: {value}"))),
    }
}

fn parse_tag_profile(value: &str) -> Result<TagProfile> {
    match value {
        "archival-native-rich" => Ok(TagProfile::ArchivalNativeRich),
        "picard-navidrome" => Ok(TagProfile::PicardNavidrome),
        "id3v2.3-legacy" => Ok(TagProfile::Id3v23Legacy),
        "portable-player" => Ok(TagProfile::PortablePlayer),
        _ => Err(Error::Operation(format!("unknown tag profile: {value}"))),
    }
}

fn parse_naming_profile(value: &str) -> Result<NamingProfile> {
    match value {
        "portable" => Ok(NamingProfile::Portable),
        "native-filesystem" => Ok(NamingProfile::NativeFilesystem),
        "archival" => Ok(NamingProfile::Archival),
        _ => Err(Error::PathFormat(format!(
            "unknown naming profile: {value}"
        ))),
    }
}

fn confirm(prompt: &str) -> Result<bool> {
    io::stdout().flush().map_err(Error::Stdout)?;
    Confirm::new()
        .with_prompt(prompt)
        .default(false)
        .interact()
        .map_err(|error| Error::Operation(format!("cannot read confirmation: {error}")))
}

fn emit<T: serde::Serialize>(output: OutputFormat, value: &T) -> Result<()> {
    let mut bytes = match output {
        OutputFormat::Text => {
            return Err(Error::Operation(
                "internal error: structured emitter used for text output".into(),
            ));
        }
        OutputFormat::Json => serde_json::to_vec_pretty(value)?,
        OutputFormat::Jsonl => serde_json::to_vec(value)?,
    };
    bytes.push(b'\n');
    let stdout = std::io::stdout();
    stdout.lock().write_all(&bytes).map_err(Error::Stdout)
}

fn parse_query(query: &[String]) -> Result<Query> {
    if query.is_empty() {
        Ok(Query::all())
    } else {
        require_selection(query, "update or verify")
    }
}

fn require_selection(query: &[String], operation: &str) -> Result<Query> {
    if query.is_empty() || query.iter().any(|term| term.trim().is_empty()) {
        return Err(Error::Query(format!(
            "{operation} query cannot be empty; provide an explicit filter"
        )));
    }
    let query = Query::parse_args(query)?;
    query.validate_mutation()?;
    if !query.has_filters() {
        return Err(Error::Query(format!(
            "{operation} query requires an explicit filter; sort terms do not select items"
        )));
    }
    Ok(query)
}

fn modification_parts(arguments: &[String]) -> Result<(&[String], &[String])> {
    let index = arguments
        .iter()
        .position(|argument| {
            argument
                .split_once('=')
                .is_some_and(|(field, _)| !field.is_empty() && !field.contains(':'))
        })
        .ok_or_else(|| Error::Query("modify requires field=value after the query".into()))?;
    Ok(arguments.split_at(index))
}

fn require_confirmation_channel(dry_run: bool, yes: bool, operation: &str) -> Result<()> {
    if !dry_run && !yes && !std::io::stdin().is_terminal() {
        Err(Error::Config(format!(
            "{operation} requires an interactive terminal, --dry-run, or --yes"
        )))
    } else {
        Ok(())
    }
}

fn format_duration(seconds: f64) -> String {
    let total_seconds = seconds.max(0.0).to_u64().unwrap_or(u64::MAX);
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        format!(
            "{:.1} GiB",
            bytes.to_f64().unwrap_or(f64::MAX) / 1_073_741_824.0
        )
    } else if bytes >= MIB {
        format!(
            "{:.1} MiB",
            bytes.to_f64().unwrap_or(f64::MAX) / 1_048_576.0
        )
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes.to_f64().unwrap_or(f64::MAX) / 1_024.0)
    } else {
        format!("{bytes} B")
    }
}

pub fn terminal_safe(value: impl Display) -> String {
    let mut output = String::new();
    for character in value.to_string().chars() {
        if character.is_control() {
            output.extend(character.escape_default());
        } else {
            output.push(character);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::path::PathBuf;

    use rsbts::import::{AlbumPlan, ApprovalChoice, ConfidenceBreakdown, ScoredCandidate};
    use rsbts::provider::{EditionEvidence, ReleaseCandidate};
    use rsbts::Timestamp;
    use rsbts::{AudioFormat, ExtendedMetadata, ExternalId, Item};

    use super::{choose_import, terminal_safe, CliError, Streams};

    struct BrokenWriter;

    impl Write for BrokenWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "reader closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn terminal_output_escapes_control_characters() {
        assert_eq!(terminal_safe("title\n\u{1b}[2J"), "title\\n\\u{1b}[2J");
    }

    #[test]
    fn stdout_broken_pipe_is_distinct_from_other_io_errors(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut stdout = BrokenWriter;
        let mut stderr = Vec::new();
        let error = match Streams::new(&mut stdout, &mut stderr).output(format_args!("record")) {
            Ok(()) => return Err("the synthetic writer unexpectedly accepted output".into()),
            Err(error) => error,
        };
        assert!(error.is_stdout_broken_pipe());

        let application = CliError::Application(rsbts::Error::Io(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "application pipe",
        )));
        assert!(!application.is_stdout_broken_pipe());
        Ok(())
    }

    #[test]
    fn output_and_diagnostics_use_separate_streams() -> Result<(), CliError> {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut streams = Streams::new(&mut stdout, &mut stderr);
        streams.output(format_args!("record"))?;
        streams.diagnostic(format_args!("warning"))?;
        assert_eq!(stdout, b"record\n");
        assert_eq!(stderr, b"warning\n");
        Ok(())
    }

    fn decision_plan() -> Result<AlbumPlan, rsbts::Error> {
        let release_id = ExternalId::new_typed("test", "release", "release-1")?;
        let item = Item {
            id: None,
            album_id: None,
            path: PathBuf::from("track.flac"),
            title: "Track".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            albumartist: Some("Artist".into()),
            genre: None,
            year: Some(2026),
            track: Some(1),
            disc: Some(1),
            format: AudioFormat::Flac,
            bitrate: 1,
            length: 180.0,
            file_size: Some(4),
            track_external_id: None,
            release_external_id: Some(release_id),
            added: Timestamp::now(),
            mtime: Timestamp::now(),
            singleton: false,
            extended: ExtendedMetadata::default(),
        };
        Ok(AlbumPlan {
            evidence: rsbts::import::ScanEvidence::default(),
            source_artist: "Artist".into(),
            source_album: "Album".into(),
            items: vec![item],
            candidates: vec![ScoredCandidate {
                release: ReleaseCandidate {
                    provider: "test".into(),
                    external_id: "release-1".into(),
                    title: "Album".into(),
                    artist: "Artist".into(),
                    year: Some(2026),
                    provider_score: 1.0,
                    tracks: Vec::new(),
                    edition: EditionEvidence {
                        explicit_id: true,
                        ..EditionEvidence::default()
                    },
                },
                confidence: ConfidenceBreakdown {
                    artist: 1.0,
                    album: 1.0,
                    mean_track: 1.0,
                    provider: 1.0,
                    composite: 1.0,
                    recording_identity: 1.0,
                    release_group_identity: 1.0,
                    exact_release_identity: 1.0,
                    runner_up_margin: None,
                    candidate_set_complete: true,
                    high_confidence: true,
                    gate_failures: Vec::new(),
                },
                track_matches: Vec::new(),
            }],
            candidate_set_complete: true,
            lookup_error: None,
            singleton: false,
        })
    }

    #[test]
    fn match_review_shows_differences_and_failures_for_each_candidate(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut plan = decision_plan()?;
        let mut second = plan.candidates[0].clone();
        second.release.title = "Reissue\n2026".into();
        second.release.external_id = "release-2".into();
        second.confidence.high_confidence = false;
        second
            .confidence
            .gate_failures
            .push("The country differs.".into());
        plan.candidates.push(second);
        plan.candidate_set_complete = false;
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        super::print_album_plan(&plan, &mut Streams::new(&mut output, &mut diagnostics))?;
        let text = std::str::from_utf8(&output)?;
        assert!(text.contains("release-1"));
        assert!(text.contains("release-2"));
        assert!(text.contains("Album -> Reissue\\n2026"));
        assert!(text.contains("The country differs."));
        assert!(std::str::from_utf8(&diagnostics)?.contains("incomplete"));
        Ok(())
    }

    #[test]
    fn unattended_import_accepts_only_a_strict_direct_release_id() -> Result<(), rsbts::Error> {
        let plan = decision_plan()?;
        let dry_run = choose_import(&plan, true, false, false)?;
        let confirmed = choose_import(&plan, false, false, true)?;

        assert_eq!(dry_run, confirmed);
        assert_eq!(confirmed.choice, ApprovalChoice::Candidate(0));
        assert_eq!(confirmed.selection, "embedded-release-id");
        Ok(())
    }

    #[test]
    fn unattended_extended_release_id_conflict_rejects_stale_confidence() -> Result<(), rsbts::Error>
    {
        let mut plan = decision_plan()?;
        plan.items[0]
            .extended
            .external_ids
            .push(ExternalId::new_typed("test", "release", "release-2")?);

        let decision = choose_import(&plan, false, false, true)?;

        assert_eq!(decision.choice, ApprovalChoice::Skip);
        assert_eq!(decision.reason, Some("requires-review"));
        assert!(decision
            .gate_failures
            .iter()
            .any(|failure| failure.contains("no common embedded release ID")));
        Ok(())
    }

    #[test]
    fn unattended_musicbrainz_release_id_uuid_alias_is_accepted() -> Result<(), rsbts::Error> {
        let mut plan = decision_plan()?;
        let value = "abcdef12-3456-4789-8123-123456789abc";
        plan.items[0].release_external_id = Some(ExternalId::new_typed(
            "musicbrainz",
            "release",
            format!("{{{value}}}"),
        )?);
        plan.candidates[0].release.provider = "musicbrainz".into();
        plan.candidates[0].release.external_id = value.into();

        assert_eq!(
            choose_import(&plan, false, false, true)?.choice,
            ApprovalChoice::Candidate(0)
        );
        plan.candidates[0].confidence.high_confidence = false;
        let decision = choose_import(&plan, false, false, true)?;
        assert!(decision
            .gate_failures
            .iter()
            .all(|failure| !failure.contains("no common embedded")
                && !failure.contains("no provider candidate matches")));
        Ok(())
    }

    #[test]
    fn unattended_fuzzy_and_failed_gate_candidates_require_review() -> Result<(), rsbts::Error> {
        let mut fuzzy = decision_plan()?;
        fuzzy.items[0].release_external_id = None;
        let decision = choose_import(&fuzzy, false, false, true)?;
        assert_eq!(decision.choice, ApprovalChoice::Skip);
        assert_eq!(decision.reason, Some("requires-review"));

        let mut failed_gate = decision_plan()?;
        failed_gate.candidates[0].confidence.high_confidence = false;
        failed_gate.candidates[0]
            .confidence
            .gate_failures
            .push("track count differs".into());
        let decision = choose_import(&failed_gate, true, false, false)?;
        assert_eq!(decision.choice, ApprovalChoice::Skip);
        assert!(decision
            .gate_failures
            .contains(&"track count differs".into()));

        let mut incomplete = decision_plan()?;
        incomplete.candidate_set_complete = false;
        let decision = choose_import(&incomplete, false, false, true)?;
        assert_eq!(decision.choice, ApprovalChoice::Skip);
        assert!(decision
            .gate_failures
            .contains(&"provider candidate set is incomplete".into()));
        Ok(())
    }

    #[test]
    fn existing_tags_is_an_explicit_unattended_selection() -> Result<(), rsbts::Error> {
        let mut plan = decision_plan()?;
        plan.candidates[0].confidence.high_confidence = false;

        for decision in [
            choose_import(&plan, true, true, false)?,
            choose_import(&plan, false, true, true)?,
        ] {
            assert_eq!(decision.choice, ApprovalChoice::AsIs);
            assert_eq!(decision.selection, "existing-tags");
            assert_eq!(decision.reason, None);
        }
        Ok(())
    }
}
