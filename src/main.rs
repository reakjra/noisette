mod backup;
mod cli;
mod manifest;
mod prefix;
mod scan;
mod template;
mod ui;

use std::io::stdout;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Parser;

use backup::{ExportOptions, ImportOptions};
use cli::{Cli, Command, ListTarget, ManifestArgs, OutputArgs, SelectArgs, Target, WineArgs};
use prefix::{HostDirs, Roots};
use scan::GameSaves;
use ui::{ListHeader, ListStyle, Listed, Severity};

enum Outcome {
    Done,
    NothingFound,
}

impl Outcome {
    fn of<T>(games: &[T]) -> Self {
        if games.is_empty() {
            Self::NothingFound
        } else {
            Self::Done
        }
    }
}

impl From<Outcome> for ExitCode {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Done => ExitCode::SUCCESS,
            Outcome::NothingFound => ExitCode::from(2),
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    ui::set_report_format(cli.error_format);
    match run(cli) {
        Ok(outcome) => outcome.into(),
        Err(err) => {
            ui::print_report(Severity::Error, &err);
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<Outcome> {
    match cli.command {
        Command::List {
            source,
            snapshot,
            wine,
            select,
            output,
        } => match source.target() {
            ListTarget::Saves(target) => {
                let (roots, found) = scan_saves(&cli.manifest, &target, &wine, &select)?;
                let header = ListHeader {
                    title: target.label(),
                    note: roots.wine_user().map(str::to_owned),
                };
                report(found, &header, &select, &output)
            }
            ListTarget::Backup(from) => {
                ensure_one_game("--snapshot", snapshot.is_some(), &select.game)?;
                let found = backup::load(from, &select.filter(&wine), snapshot.as_deref())?;
                let header = ListHeader {
                    title: ui::tilde(from),
                    note: Some("backup".to_owned()),
                };
                report(found, &header, &select, &output)
            }
        },
        Command::Export {
            target,
            out,
            keep,
            wine,
            select,
            output,
            transfer,
        } => {
            let target = target.target();
            let (_, found) = scan_saves(&cli.manifest, &target, &wine, &select)?;
            let options = ExportOptions {
                keep,
                progress: transfer.progress,
            };
            let exported = backup::export(&found, &out, &options)?;
            let header = ListHeader {
                title: format!("exported from {} to {}", target.label(), ui::tilde(&out)),
                note: None,
            };
            let outcome = report(found, &header, &select, &output)?;
            if !output.json {
                ui::print_tally(&exported, "game");
            }
            Ok(outcome)
        }
        Command::Import {
            from,
            snapshot,
            target,
            force,
            dry_run,
            wine,
            select,
            output,
            transfer,
        } => {
            ensure_one_game("--snapshot", snapshot.is_some(), &select.game)?;
            let target = target.target();
            let roots = open_roots(&target, &wine, &select)?;
            let found: Vec<GameSaves> =
                backup::load(&from, &select.filter(&wine), snapshot.as_deref())?
                    .into_iter()
                    .map(|stored| stored.saves)
                    .collect();
            let options = ImportOptions {
                force,
                dry_run,
                store_user_id: wine.store_user_id.as_deref(),
                progress: transfer.progress,
            };
            let placed = backup::import(&found, &roots, &options)?;
            let header = ListHeader {
                title: format!(
                    "{} from {} to {}",
                    if dry_run { "would import" } else { "imported" },
                    ui::tilde(&from),
                    target.label()
                ),
                note: None,
            };
            let outcome = report(found, &header, &select, &output)?;
            if !output.json {
                ui::print_placements(&placed, dry_run);
            }
            Ok(outcome)
        }
        Command::Forget {
            from,
            game,
            snapshot,
        } => {
            ensure_one_game("--snapshot", snapshot.is_some(), &game)?;
            let forgotten = backup::forget(&from, &game, snapshot.as_deref())?;
            ui::print_forgotten(forgotten);
            Ok(Outcome::Done)
        }
    }
}

fn ensure_one_game(flag: &str, given: bool, games: &[String]) -> Result<()> {
    if given && games.len() != 1 {
        bail!("{flag} needs exactly one --game");
    }
    Ok(())
}

fn open_roots(target: &Target, wine: &WineArgs, select: &SelectArgs) -> Result<Roots> {
    ensure_one_game("--install-dir", wine.install_dir.is_some(), &select.game)?;
    let host = HostDirs::new(wine.install_dir.clone(), wine.store_root.clone());
    Ok(match target {
        Target::Prefix(prefix) => Roots::wine(prefix, wine.wine_user.as_deref(), host)?,
        Target::Native => Roots::native(host),
    })
}

fn scan_saves(
    source: &ManifestArgs,
    target: &Target,
    wine: &WineArgs,
    select: &SelectArgs,
) -> Result<(Roots, Vec<GameSaves>)> {
    let roots = open_roots(target, wine, select)?;
    let manifest = manifest::load(
        source.path.as_deref(),
        source.cache_dir.as_deref(),
        source.refresh,
    )?;
    let found = scan::scan(&manifest, &roots, &select.filter(wine));
    Ok((roots, found))
}

fn report<T: Listed>(
    mut games: Vec<T>,
    header: &ListHeader,
    select: &SelectArgs,
    output: &OutputArgs,
) -> Result<Outcome> {
    output.sort.apply(&mut games);
    if output.json {
        serde_json::to_writer_pretty(stdout(), &games)?;
        println!();
    } else {
        let style = ListStyle {
            long: output.long,
            tags: select.tags.len() > 1,
        };
        ui::print_list(header, &games, &style);
    }
    Ok(Outcome::of(&games))
}
