use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs::{self, File, FileTimes};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::prefix::Roots;
use crate::scan::{self, Filter, GameSaves, SaveFile};
use crate::ui::{Listed, Progress, ProgressMode, Tally, tilde};

const INDEX_FILE: &str = "noisette.toml";
const FILES_DIR: &str = "files";
const BACKUP_SUFFIX: &str = ".noisette-bak";
const STAGING_SUFFIX: &str = ".partial";
const SNAPSHOT_ID_FORMAT: &str = "%Y-%m-%dT%H-%M-%SZ";
const FORMAT_VERSION: u32 = 2;
const UNSAFE_NAME_CHARS: [char; 9] = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

#[derive(Serialize, Deserialize)]
struct Index<G> {
    version: u32,
    created: Timestamp,
    #[serde(flatten)]
    saves: G,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Placement {
    Created,
    Replaced,
    Overwritten,
    Unchanged,
}

impl Tally for Placement {
    fn label(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Replaced => "replaced",
            Self::Overwritten => "overwritten",
            Self::Unchanged => "unchanged",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Exported {
    Saved,
    Unchanged,
}

impl Tally for Exported {
    fn label(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::Unchanged => "unchanged",
        }
    }
}

#[derive(Serialize)]
pub struct Snapshot {
    pub id: String,
    pub created: Timestamp,
    pub files: usize,
    pub size: u64,
}

#[derive(Serialize)]
pub struct StoredGame {
    #[serde(flatten)]
    pub saves: GameSaves,
    pub snapshot: String,
    pub snapshots: Vec<Snapshot>,
}

impl Listed for StoredGame {
    fn saves(&self) -> &GameSaves {
        &self.saves
    }

    fn stored(&self) -> Option<&StoredGame> {
        Some(self)
    }
}

struct LoadedSnapshot {
    id: String,
    created: Timestamp,
    saves: GameSaves,
}

impl LoadedSnapshot {
    fn read(dir: &Path) -> Result<Self> {
        let index: Index<GameSaves> = toml::from_str(&fs::read_to_string(dir.join(INDEX_FILE))?)
            .with_context(|| format!("reading {}", tilde(dir)))?;
        if index.version != FORMAT_VERSION {
            bail!("unsupported backup version {}", index.version);
        }
        let mut saves = index.saves;
        for file in &mut saves.files {
            file.source = dir.join(FILES_DIR).join(stored_path(file));
        }
        Ok(Self {
            id: dir_name(dir),
            created: index.created,
            saves,
        })
    }

    fn summary(&self) -> Snapshot {
        Snapshot {
            id: self.id.clone(),
            created: self.created,
            files: self.saves.files.len(),
            size: self.saves.total_size(),
        }
    }

    fn stored_files(&self) -> HashMap<PathBuf, &SaveFile> {
        self.saves
            .files
            .iter()
            .map(|file| (stored_path(file), file))
            .collect()
    }
}

pub struct ExportOptions {
    pub keep: Option<NonZeroUsize>,
    pub progress: ProgressMode,
}

pub struct ImportOptions<'a> {
    pub force: bool,
    pub dry_run: bool,
    pub store_user_id: Option<&'a str>,
    pub progress: ProgressMode,
}

pub fn export(
    games: &[GameSaves],
    out: &Path,
    options: &ExportOptions,
) -> Result<BTreeMap<Exported, usize>> {
    fs::create_dir_all(out).with_context(|| format!("creating {}", tilde(out)))?;
    let mut progress = Progress::new(
        options.progress,
        games.iter().map(GameSaves::total_size).sum(),
    );
    let mut exported = BTreeMap::new();
    for game in games {
        progress.start(&game.name);
        let status = export_game(
            game,
            &out.join(folder_name(&game.name)),
            options,
            &mut progress,
        )
        .with_context(|| format!("exporting {}", game.name))?;
        *exported.entry(status).or_default() += 1;
    }
    Ok(exported)
}

fn export_game(
    game: &GameSaves,
    dir: &Path,
    options: &ExportOptions,
    progress: &mut Progress,
) -> Result<Exported> {
    remove_staging(dir)?;
    let snapshots = snapshot_dirs(dir)?;
    if snapshots.is_empty() && has_entries(dir) {
        bail!("{} exists and isn't a noisette backup", tilde(dir));
    }
    let previous = snapshots
        .last()
        .map(|newest| LoadedSnapshot::read(newest))
        .transpose()?;
    let reusable = previous
        .as_ref()
        .map(LoadedSnapshot::stored_files)
        .unwrap_or_default();
    let unchanged = previous.is_some()
        && reusable.len() == game.files.len()
        && game
            .files
            .iter()
            .all(|file| reusable_source(&reusable, file).is_some());
    let status = if unchanged {
        progress.advance(game.total_size());
        Exported::Unchanged
    } else {
        write_snapshot(game, dir, &reusable, progress)?;
        Exported::Saved
    };
    if let Some(keep) = options.keep {
        prune(dir, keep)?;
    }
    Ok(status)
}

fn write_snapshot(
    game: &GameSaves,
    dir: &Path,
    reusable: &HashMap<PathBuf, &SaveFile>,
    progress: &mut Progress,
) -> Result<()> {
    let created = Timestamp::now();
    let id = created.strftime(SNAPSHOT_ID_FORMAT).to_string();
    let dest = dir.join(&id);
    if dest.exists() {
        bail!("snapshot {id} already exists");
    }
    let staging = with_suffix(&dest, STAGING_SUFFIX);
    for file in &game.files {
        let target = staging.join(FILES_DIR).join(stored_path(file));
        match reusable_source(reusable, file) {
            Some(source) => link_or_copy(source, &target)?,
            None => copy_preserving(&file.source, &target)?,
        }
        progress.advance(file.size);
    }
    let index = Index {
        version: FORMAT_VERSION,
        created,
        saves: game,
    };
    let index_path = staging.join(INDEX_FILE);
    fs::write(&index_path, toml::to_string_pretty(&index)?)?;
    sync_path(&index_path)?;
    sync_tree(&staging)?;
    fs::rename(&staging, &dest)?;
    sync_path(dir)
}

fn reusable_source<'a>(
    reusable: &HashMap<PathBuf, &'a SaveFile>,
    file: &SaveFile,
) -> Option<&'a Path> {
    reusable
        .get(&stored_path(file))
        .filter(|old| old.size == file.size && old.modified == file.modified)
        .map(|old| old.source.as_path())
}

fn prune(dir: &Path, keep: NonZeroUsize) -> Result<()> {
    let snapshots = snapshot_dirs(dir)?;
    let excess = snapshots.len().saturating_sub(keep.get());
    snapshots[..excess]
        .iter()
        .try_for_each(|old| remove_tree(old))
}

struct GameBackup {
    dir: PathBuf,
    snapshot_paths: Vec<PathBuf>,
    newest: LoadedSnapshot,
}

fn backed_up_games(from: &Path, wants: impl Fn(&GameSaves) -> bool) -> Result<Vec<GameBackup>> {
    let mut found = Vec::new();
    for dir in game_dirs(from)? {
        let snapshot_paths = snapshot_dirs(&dir)?;
        let Some(newest_path) = snapshot_paths.last() else {
            continue;
        };
        let newest = LoadedSnapshot::read(newest_path)?;
        if wants(&newest.saves) {
            found.push(GameBackup {
                dir,
                snapshot_paths,
                newest,
            });
        }
    }
    Ok(found)
}

pub fn load(from: &Path, filter: &Filter, snapshot: Option<&str>) -> Result<Vec<StoredGame>> {
    let mut games = Vec::new();
    for game in backed_up_games(from, |saves| {
        filter.wants_game(|query| saves.is_called(query))
    })? {
        games.extend(load_game(game, filter, snapshot)?);
    }
    Ok(games)
}

fn load_game(
    game: GameBackup,
    filter: &Filter,
    snapshot: Option<&str>,
) -> Result<Option<StoredGame>> {
    let older_paths = &game.snapshot_paths[..game.snapshot_paths.len() - 1];
    let mut loaded = older_paths
        .iter()
        .map(|path| LoadedSnapshot::read(path))
        .collect::<Result<Vec<_>>>()?;
    loaded.push(game.newest);
    for entry in &mut loaded {
        entry.saves.files.retain(|file| filter.keeps(file));
    }
    let snapshots = loaded.iter().map(LoadedSnapshot::summary).collect();
    let picked = loaded
        .into_iter()
        .rfind(|entry| snapshot.is_none_or(|id| entry.id == id))
        .with_context(|| {
            format!(
                "no snapshot {} in {}",
                snapshot.unwrap_or_default(),
                tilde(&game.dir)
            )
        })?;
    Ok((!picked.saves.files.is_empty()).then_some(StoredGame {
        saves: picked.saves,
        snapshot: picked.id,
        snapshots,
    }))
}

pub fn forget(from: &Path, games: &[String], snapshot: Option<&str>) -> Result<usize> {
    let mut removed = 0;
    for game in backed_up_games(from, |saves| {
        games.iter().any(|query| saves.is_called(query))
    })? {
        match snapshot {
            Some(id) => {
                let path = game
                    .snapshot_paths
                    .iter()
                    .find(|path| dir_name(path) == id)
                    .with_context(|| format!("no snapshot {id} in {}", tilde(&game.dir)))?;
                let last_one = game.snapshot_paths.len() == 1;
                remove_tree(if last_one { &game.dir } else { path })?;
                removed += 1;
            }
            None => {
                remove_tree(&game.dir)?;
                removed += game.snapshot_paths.len();
            }
        }
    }
    if removed == 0 {
        bail!("no matching backups in {}", tilde(from));
    }
    Ok(removed)
}

fn game_dirs(from: &Path) -> Result<Vec<PathBuf>> {
    if !snapshot_dirs(from)?.is_empty() {
        return Ok(vec![from.to_owned()]);
    }
    child_dirs(from, |dir| {
        snapshot_dirs(dir).is_ok_and(|snapshots| !snapshots.is_empty())
    })
}

fn snapshot_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    child_dirs(dir, |child| child.join(INDEX_FILE).is_file())
}

fn child_dirs(dir: &Path, keep: impl Fn(&Path) -> bool) -> Result<Vec<PathBuf>> {
    let entries = fs::read_dir(dir).with_context(|| format!("reading {}", tilde(dir)))?;
    let mut dirs: Vec<_> = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.is_dir() && keep(path))
        .collect();
    dirs.sort();
    Ok(dirs)
}

fn has_entries(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
}

fn remove_staging(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    child_dirs(dir, |child| dir_name(child).ends_with(STAGING_SUFFIX))?
        .iter()
        .try_for_each(|stale| remove_tree(stale))
}

fn remove_tree(path: &Path) -> Result<()> {
    fs::remove_dir_all(path).with_context(|| format!("removing {}", tilde(path)))?;
    path.parent().map_or(Ok(()), sync_path)
}

pub fn import(
    games: &[GameSaves],
    roots: &Roots,
    options: &ImportOptions,
) -> Result<BTreeMap<Placement, usize>> {
    let mut placed = BTreeMap::new();
    let mut touched_dirs = BTreeSet::new();
    let mut progress = Progress::new(
        options.progress,
        games.iter().map(GameSaves::total_size).sum(),
    );
    for game in games {
        progress.start(&game.name);
        for file in &game.files {
            let Some(root) = roots.resolve(file.root) else {
                bail!(
                    "{} needs {}",
                    game.name,
                    file.root.flag().unwrap_or(file.root.as_str())
                );
            };
            let target = root.join(file.rel_for(options.store_user_id));
            let placement = placement_of(file, &target, options.force);
            if !options.dry_run && placement != Placement::Unchanged {
                place(file, &target, placement)
                    .with_context(|| format!("importing {}", tilde(&target)))?;
                touched_dirs.extend(target.parent().map(Path::to_path_buf));
            }
            *placed.entry(placement).or_default() += 1;
            progress.advance(file.size);
        }
    }
    for dir in &touched_dirs {
        sync_path(dir)?;
    }
    Ok(placed)
}

fn placement_of(file: &SaveFile, target: &Path, force: bool) -> Placement {
    match fs::metadata(target) {
        Err(_) => Placement::Created,
        Ok(meta) if meta.len() == file.size && scan::unix_mtime(&meta) == file.modified => {
            Placement::Unchanged
        }
        Ok(_) if force => Placement::Overwritten,
        Ok(_) => Placement::Replaced,
    }
}

fn place(file: &SaveFile, target: &Path, placement: Placement) -> Result<()> {
    match placement {
        Placement::Unchanged => return Ok(()),
        Placement::Replaced => fs::rename(target, with_suffix(target, BACKUP_SUFFIX))?,
        Placement::Created | Placement::Overwritten => {}
    }
    copy_preserving(&file.source, target)
}

fn link_or_copy(source: &Path, target: &Path) -> Result<()> {
    create_parent(target)?;
    if fs::hard_link(source, target).is_ok() {
        return Ok(());
    }
    copy_preserving(source, target)
}

fn copy_preserving(source: &Path, target: &Path) -> Result<()> {
    create_parent(target)?;
    fs::copy(source, target).with_context(|| format!("copying {}", tilde(source)))?;
    let modified = fs::metadata(source)?.modified()?;
    fs::set_times(target, FileTimes::new().set_modified(modified))?;
    sync_path(target)
}

fn create_parent(path: &Path) -> Result<()> {
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        .with_context(|| format!("creating {}", tilde(path)))
}

fn sync_path(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|handle| handle.sync_all())
        .with_context(|| format!("syncing {}", tilde(path)))
}

fn sync_tree(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_tree(&entry.path())?;
        }
    }
    sync_path(dir)
}

fn stored_path(file: &SaveFile) -> PathBuf {
    Path::new(file.root.as_str()).join(file.rel_for(None))
}

fn folder_name(game: &str) -> String {
    let name: String = game
        .chars()
        .map(|c| {
            if UNSAFE_NAME_CHARS.contains(&c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    name.trim_end_matches(['.', ' ']).to_owned()
}

fn dir_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}
