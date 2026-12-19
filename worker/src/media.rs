use std::cell::{Ref, RefCell};
use std::cmp::PartialEq;
use std::collections::HashSet;
use std::env::home_dir;
use std::fmt::Debug;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use serde::{Deserialize, Serialize};
use ulid::Ulid;
use walkdir::WalkDir;
use crate::tmdb::TmdbCache;

pub struct MediaState {
    pub(crate) tmdb_cache: TmdbCache,
    pub(crate) tmdb_api_key: Option<String>,
    pub(crate) media_dir: PathBuf,
    pub(crate) config_dir: PathBuf,
    pub(crate) hashes_dir: PathBuf,
    pub(crate) stills_dir: PathBuf,
    pub(crate) file_backed_titles: RefCell<Vec<FileBackedTitle>>,
    pub(crate) films: RefCell<Vec<Film>>,
    pub(crate) film_videos: RefCell<Vec<FilmVideo>>,
    pub(crate) tv_shows: RefCell<Vec<TvShow>>,
    pub(crate) tv_show_episodes: RefCell<Vec<TvShowEpisode>>,
    pub(crate) confirmed_plays: RefCell<HashSet<PathBuf>>,
    pub(crate) rsynced_paths: RefCell<HashSet<PathBuf>>,
    pub(crate) stitch_list: RefCell<Vec<String>>,
    pub(crate) cut_session: RefCell<Option<CutSession>>,
}

impl Debug for MediaState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaState")
            .field("media_dir", &self.media_dir)
            .field("config_dir", &self.config_dir)
            .finish()
    }
}

impl MediaState {
    fn get_config() -> PathBuf {
        let cfg = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .and_then(|e| PathBuf::from_str(&e).ok());

        if let Some(cfg) = cfg {
            return cfg.join("rkworkbench");
        }

        let Some(dir) = home_dir() else {
            panic!("Can't locate home directory. Sorry.");
        };

        dir.join(".config").join("rkworkbench")
    }

    pub fn new(media_dir: PathBuf) -> Self {
        let mut media_dir = media_dir;
        let config_dir = Self::get_config();
        if !media_dir.exists() {
            println!("Launch media directory does not exist, attempting to load from config file.");
            let wd_file = config_dir.join("wd.txt");
            println!("Config file :{:?}", wd_file);
            if wd_file.exists() {
                if let Ok(wd) = std::fs::read_to_string(&wd_file) {
                    media_dir = PathBuf::from_str(wd.trim()).unwrap();
                }
            }
        } else {
            // Launch media dir exists, we should write it to disk.
            let wd_file = config_dir.join("wd.txt");
            std::fs::create_dir_all(&config_dir).ok();
            std::fs::write(&wd_file, media_dir.to_string_lossy().as_bytes()).ok();
        }

        if !media_dir.exists() {
            panic!("Cannot find media.");
        }

        // Canonicalize to absolute path if possible
        if let Ok(abs) = std::fs::canonicalize(&media_dir) {
            media_dir = abs;
        }

        // Read api key
        let tmdb_key_file = config_dir.join("tmdb.key");
        let tmdb_api_key = if tmdb_key_file.exists() {
            std::fs::read_to_string(&tmdb_key_file).map(|n| Some(n)).unwrap_or(None)
        } else {
            None
        };

        let hashes_dir = config_dir.join("still_hashes_v5");
        std::fs::create_dir_all(&hashes_dir).ok();

        let stills_dir = config_dir.join("stills");
        std::fs::create_dir_all(&stills_dir).ok();

        Self {
            tmdb_cache: TmdbCache {
                dir: config_dir.clone(),
                tmdb_base_url: "https://api.themoviedb.org/3".to_string(),
            },
            tmdb_api_key,
            media_dir,
            config_dir,
            hashes_dir,
            stills_dir,
            file_backed_titles: Default::default(),
            films: Default::default(),
            film_videos: Default::default(),
            tv_shows: Default::default(),
            tv_show_episodes: Default::default(),
            confirmed_plays: Default::default(),
            rsynced_paths: Default::default(),
            stitch_list: Default::default(),
            cut_session: Default::default(),
        }
    }

    pub fn load_confirmed_plays(&self) {
        let plays_file = self.config_dir.join("plays.txt");
        self.confirmed_plays.borrow_mut().clear();
        if plays_file.exists() {
            if let Ok(content) = std::fs::read_to_string(&plays_file) {
                let mut confirmed = self.confirmed_plays.borrow_mut();
                for line in content.lines() {
                    let path = PathBuf::from(line.trim());
                    if !path.as_os_str().is_empty() {
                        confirmed.insert(path);
                    }
                }
            }
        }
    }

    /// Loads the set of files known to have been successfully rsynced to a remote
    /// server, from the append-only log written by `rsync_show`.
    pub fn load_rsynced_paths(&self) {
        let log_file = self.config_dir.join("rsynced_files.txt");
        self.rsynced_paths.borrow_mut().clear();
        if log_file.exists() {
            if let Ok(content) = std::fs::read_to_string(&log_file) {
                let mut rsynced = self.rsynced_paths.borrow_mut();
                for line in content.lines() {
                    let path = PathBuf::from(line.trim());
                    if !path.as_os_str().is_empty() {
                        rsynced.insert(path);
                    }
                }
            }
        }
    }

    pub fn get_still_hash(&self, still_path: &str) -> Option<Vec<u8>> {
        let filename = Path::new(still_path).file_name()?.to_str()?;
        let hash_path = self.hashes_dir.join(format!("{}.bin", filename));
        if hash_path.exists() {
            std::fs::read(hash_path).ok()
        } else {
            None
        }
    }

    pub fn save_still_hash(&self, still_path: &str, hash: &[u8]) {
        if let Some(filename) = Path::new(still_path).file_name().and_then(|f| f.to_str()) {
            let hash_path = self.hashes_dir.join(format!("{}.bin", filename));
            std::fs::write(hash_path, hash).ok();
        }
    }

    pub fn add_confirmed_play(&self, path: PathBuf) {
        let plays_file = self.config_dir.join("plays.txt");
        let mut confirmed = self.confirmed_plays.borrow_mut();
        if confirmed.insert(path.clone()) {
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(plays_file)
            {
                let _ = writeln!(file, "{}", path.to_string_lossy());
            }
        }
    }

    pub fn save_confirmed_plays(&self) {
        let plays_file = self.config_dir.join("plays.txt");
        if let Ok(mut file) = std::fs::File::create(plays_file) {
            let confirmed = self.confirmed_plays.borrow();
            for path in confirmed.iter() {
                let _ = writeln!(file, "{}", path.to_string_lossy());
            }
        }
    }

    /// Encoded files in `output/` that are identified as an unlabeled episode or feature
    /// presentation, i.e. have no DVD / Blu-ray / 4K edition yet. A combined episode file
    /// is one entry covering several mappables.
    pub fn unformatted_titles(&self) -> Vec<UnformattedTitle> {
        let mut found: Vec<UnformattedTitle> = Vec::new();
        let mut add = |id: MappableMediaId| {
            let Some(title_id) = self.get_title_id_for_mappable(&id) else { return };
            if let Some(existing) = found.iter_mut().find(|t| t.title_id == title_id) {
                existing.mappables.push(id);
                return;
            }
            let titles = self.file_backed_titles.borrow();
            if let Some(title) = titles.iter().find(|t| t.id == title_id && self.is_in_output_dir(&t.path)) {
                found.push(UnformattedTitle { title_id, path: title.path.clone(), mappables: vec![id] });
            }
        };
        for episode in self.tv_show_episodes.borrow().iter().filter(|e| e.version.is_none()) {
            add(MappableMediaId::TvEpisode(episode.id.clone()));
        }
        for video in self.film_videos.borrow().iter().filter(|v| v.ty == "FeaturePresentation" && v.version.is_none()) {
            add(MappableMediaId::FilmVideo(video.id.clone()));
        }
        found
    }

    /// The entry for the same episode / film in a specific edition slot.
    pub fn edition_sibling(&self, id: &MappableMediaId, version: &str) -> Option<MappableMediaId> {
        match id {
            MappableMediaId::TvEpisode(eid) => {
                let episodes = self.tv_show_episodes.borrow();
                let base = episodes.iter().find(|e| e.id == *eid)?;
                episodes.iter()
                    .find(|e| e.tmdb_id == base.tmdb_id && e.show_id == base.show_id && e.version.as_deref() == Some(version))
                    .map(|e| MappableMediaId::TvEpisode(e.id.clone()))
            }
            MappableMediaId::FilmVideo(vid) => {
                let videos = self.film_videos.borrow();
                let base = videos.iter().find(|v| v.id == *vid)?;
                videos.iter()
                    .find(|v| v.film_id == base.film_id && v.ty == base.ty && v.version.as_deref() == Some(version))
                    .map(|v| MappableMediaId::FilmVideo(v.id.clone()))
            }
        }
    }

    pub fn get_mappables_for_title(&self, title_id: &FileBackedTitleId) -> Vec<MappableMediaId> {
        let titles = self.file_backed_titles.borrow();
        let Some(title) = titles.iter().find(|t| t.id == *title_id) else {
            return vec![];
        };

        if let Some(mapped) = &title.mapped_media {
            match mapped {
                MediaId::TvEpisode(id) => return vec![MappableMediaId::TvEpisode(id.clone())],
                MediaId::FilmVideo(id) => return vec![MappableMediaId::FilmVideo(id.clone())],
                MediaId::SemanticNameKey(key) => {
                    let mut result = Vec::new();
                    for episode in self.tv_show_episodes.borrow().iter() {
                        if self.episode_matches_key(key, episode) {
                            result.push(MappableMediaId::TvEpisode(episode.id.clone()));
                        }
                    }
                    for video in self.film_videos.borrow().iter() {
                        if video.matches_key(key) {
                            result.push(MappableMediaId::FilmVideo(video.id.clone()));
                        }
                    }
                    return result;
                }
                _ => {}
            }
        }
        vec![]
    }
}

#[derive(Clone)]
pub enum AvFormat {
    Audio,
    Video,
}

#[derive(Clone)]
pub enum MediaType {
    Film,
    TvShow,
    Song,
}

#[derive(Clone)]
pub enum MediaId {
    SemanticNameKey(String),
    TvShow(TvShowId),
    TvEpisode(TvEpisodeId),
    Film(FilmId),
    FilmVideo(FilmVideoId),
}

#[derive(Clone, Deserialize, Serialize, Debug)]
pub enum MappableMediaId {
    TvEpisode(TvEpisodeId),
    FilmVideo(FilmVideoId),
}

/// Represents media items that are actually playable. E.g. TV shows and albums are not directly
/// playable, you must play their episodes or tracks.
pub enum MediaItem {
    FilmVideo(FilmVideo),
    TvShowEpisode(TvShowEpisode),
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Debug)]
pub struct TvShowId(pub String);
#[derive(Clone, Deserialize, Serialize, PartialEq, Debug)]
pub struct FilmId(pub String);
#[derive(Clone, Deserialize, Serialize, PartialEq, Debug)]
pub struct FilmVideoId(pub String);
#[derive(Clone, Deserialize, Serialize, PartialEq, Debug)]
pub struct TvEpisodeId(pub String);
#[derive(Clone, Deserialize, PartialEq, Serialize, Debug)]
pub struct FileBackedTitleId(pub String);

#[derive(Clone)]
pub struct TvShow {
    pub id: TvShowId,
    pub tmdb_id: usize,
    pub name: String,
    pub overview: String,
    pub original_language: String,
    pub first_air_date: String,
    pub runtime: Option<usize>,
    pub show_key: String,
    pub poster_path: Option<String>,
}

pub struct TvShowSeason {
    key: String,
    path: PathBuf,
}

#[derive(Clone)]
pub struct TvShowEpisode {
    pub id: TvEpisodeId,
    pub tmdb_id: usize,
    pub season_number: usize,
    pub number: usize,
    pub name: String,
    pub overview: String,
    pub air_date: Option<String>,
    pub runtime: Option<usize>,
    pub show_name: String,
    pub show_id: TvShowId,
    pub series_key: String,
    pub still_path: Option<String>,
    pub still_hash: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>>,
    /// Edition this entry stands for ("DVD", "Blu-ray", "4K"), or `None` for the plain,
    /// unlabeled episode. Every TMDb episode gets one entry per slot, like film editions.
    pub version: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Film {
    pub id: FilmId,
    pub tmdb_id: usize,
    pub name: String,
    pub overview: String,
    pub original_language: String,
    pub release_date: String,
    pub runtime: Option<usize>,
    pub film_key: String,
    pub poster_path: Option<String>,
}

#[derive(Clone)]

pub struct FilmVideo {
    pub(crate) id: FilmVideoId,
    pub(crate) film_id: FilmId,
    // RK: tmdb_id for FilmVideo is likely an Option<String>, feature presentations don't have one.
    pub(crate) tmdb_id: String,
    pub(crate) name: String,
    pub(crate) ty: String,
    pub(crate) film_name: String,
    pub(crate) film_key: String,
    /// Set for feature presentations that are one of several editions of the same film
    /// (e.g. "DVD", "Blu-ray"). `None` for the plain, unlabeled feature presentation and
    /// for extras.
    pub(crate) version: Option<String>,
}

/// Editions of a film that can be kept side by side. One slot per edition means a film can
/// have at most one copy at each quality tier. On disk these follow Emby's multi-version
/// naming: `<Film Folder>/<Film Folder> - <label>.mkv`.
pub const FILM_VERSIONS: &[&str] = &["DVD", "Blu-ray", "4K"];

const FEATURE_PRESENTATION: &str = "Feature Presentation";

#[derive(Clone)]
pub struct FileBackedTitle {
    pub(crate) id: FileBackedTitleId,
    pub(crate) format: AvFormat,
    pub(crate) path: PathBuf,
    pub(crate) mapped_media: Option<MediaId>,
    pub(crate) collection: String,
    pub(crate) file_name: String,
    pub(crate) file_size: u64,
}

/// An identified file with no edition label. See `MediaState::unformatted_titles`.
pub struct UnformattedTitle {
    pub title_id: FileBackedTitleId,
    pub path: PathBuf,
    pub mappables: Vec<MappableMediaId>,
}

/// Picks the edition slot a video of this size belongs in.
pub fn edition_for_resolution(width: u32, height: u32) -> &'static str {
    if width >= 3000 || height >= 2000 {
        "4K"
    } else if width >= 1200 {
        "Blu-ray"
    } else {
        "DVD"
    }
}

/// Result of `MediaState::get_combine_target`: the file to rename and the episode range
/// (`first..=last`, inclusive of the newly absorbed episode) it will cover afterwards.
pub struct CombineTarget {
    pub path: PathBuf,
    /// ` - <edition>` when the file is an edition, so renames keep it. Empty otherwise.
    pub suffix: String,
    pub version: Option<String>,
    pub next_series_key: String,
    pub show_id: TvShowId,
    pub season: usize,
    pub first: usize,
    pub last: usize,
}

/// Parses an episode file stem: `S01E01` -> (1, 1, 1), `S01E01-E03` -> (1, 1, 3).
pub fn parse_episode_range(stem: &str) -> Option<(usize, usize, usize)> {
    let rest = stem.strip_prefix('S')?;
    let (season, rest) = rest.split_once('E')?;
    let (first, last) = match rest.split_once("-E") {
        Some((first, last)) => (first, last),
        None => (rest, rest),
    };
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(season) || !all_digits(first) || !all_digits(last) {
        return None;
    }
    let (season, first, last) = (season.parse().ok()?, first.parse().ok()?, last.parse().ok()?);
    (first <= last).then_some((season, first, last))
}

/// Inverse of `parse_episode_range`: `S01E01` for a single episode, `S01E01-E03` for a range.
pub fn format_episode_range(season: usize, first: usize, last: usize) -> String {
    if first == last {
        format!("S{:0>2}E{:0>2}", season, first)
    } else {
        format!("S{:0>2}E{:0>2}-E{:0>2}", season, first, last)
    }
}

/// In-progress "cuts" operation for a single source title. Lives only in memory --
/// nothing is written to disk until `requests::process_cuts` runs. Segment bounds are
/// derived on demand from `duration_ms` + `cut_points_ms` (see
/// `requests::compute_segment_bounds`), so this struct only stores the cut points.
#[derive(Clone)]
pub struct CutSession {
    pub title_id: FileBackedTitleId,
    pub source_path: PathBuf,
    pub duration_ms: u64,
    pub chapters_ms: Vec<u64>,
    pub cut_points_ms: Vec<u64>,
    pub assignments: std::collections::HashMap<usize, MappableMediaId>,
}

impl MediaState {
    pub fn is_in_output_dir(&self, path: &Path) -> bool {
        let out_dir = self.media_dir.join("output");
        path.starts_with(out_dir)
    }

    pub fn is_in_originals_dir(&self, path: &Path) -> bool {
        let originals_dir = self.media_dir.join("originals");
        path.starts_with(originals_dir)
    }

    fn is_mkv(&self, e: walkdir::DirEntry) -> Option<walkdir::DirEntry> {
        if e.path().extension().map_or(false, |ext| ext == "mkv") {
            Some(e)
        } else {
            None
        }
    }

    pub fn read_local_media(&self) {
        self.file_backed_titles.borrow_mut().clear();
        self.films.borrow_mut().clear();
        self.film_videos.borrow_mut().clear();
        self.tv_shows.borrow_mut().clear();
        self.tv_show_episodes.borrow_mut().clear();
        println!("[rust] scanning local media in {:?}", self.media_dir);
        for entry in WalkDir::new(&self.media_dir).into_iter().filter_map(|e| e.ok()) {
            if entry.path().is_dir() {
                continue;
            }

            let path = entry.path();

            // get the last two path parts as a tuple
            let mut components = path.components();
            let components = (components.next_back(), components.next_back());

            let (Some(file_name), Some(folder_name)) = components else {
                continue;
            };

            let (file_name, folder_name) = (file_name.as_os_str().to_str().unwrap_or_default(), folder_name.as_os_str().to_str().unwrap_or_default());

            // originals are counted towards garbage but shouldn't be mapped.
            let mapped_media = if self.is_in_output_dir(entry.path()) {
                let file_name_clean = file_name.replace(".mkv", "");
                let out_dir = self.media_dir.join("output");
                if let Ok(rel) = path.strip_prefix(&out_dir) {
                    let rel_parts: Vec<_> = rel.components().map(|c| c.as_os_str().to_str().unwrap_or_default()).collect();
                    if rel_parts.len() == 3 && rel_parts[1] == "extras" {
                        Some(MediaId::SemanticNameKey(format!("{} - {}", rel_parts[0], file_name_clean)))
                    } else {
                        Some(MediaId::SemanticNameKey(format!("{folder_name} - {file_name_clean}")))
                    }
                } else {
                    Some(MediaId::SemanticNameKey(format!("{folder_name} - {file_name_clean}")))
                }
            } else {
                None
            };

            let mut titles = self.file_backed_titles.borrow_mut();
            titles.push(FileBackedTitle {
                id: FileBackedTitleId(Ulid::new().to_string()),
                format: AvFormat::Video,
                path: path.to_owned(),
                mapped_media,
                collection: folder_name.to_owned(),
                file_name: file_name.to_owned(),
                file_size: entry.metadata().map(|m| m.len()).unwrap_or(0),
            })
        }

        let mut titles = self.file_backed_titles.borrow_mut();
        titles.sort_by_key(|title| format!("{}{}", title.collection, title.file_name));
    }

    pub fn file_backed_titles(&self) -> Ref<'_, [FileBackedTitle]> {
        Ref::map(self.file_backed_titles.borrow(), |v| v.as_slice())
    }

    pub fn tv_show_episodes(&self) -> Ref<'_, [TvShowEpisode]> {
        Ref::map(self.tv_show_episodes.borrow(), |v| v.as_slice())
    }

    pub fn films(&self) -> Ref<'_, [Film]> {
        Ref::map(self.films.borrow(), |v| v.as_slice())
    }

    pub fn film_videos(&self) -> Ref<'_, [FilmVideo]> {
        Ref::map(self.film_videos.borrow(), |v| v.as_slice())
    }

    pub fn get_show_by_id(&self, id: &TvShowId) -> Option<TvShow> {
        self.tv_shows.borrow().iter().find(|show| show.id == *id).cloned()
    }

    pub fn get_film_by_id(&self, id: &FilmId) -> Option<Film> {
        self.films.borrow().iter().find(|film| film.id == *id).cloned()
    }

    pub fn tv_show_key(&self, id: &TvShowId) -> Option<String> {
        self.tv_shows.borrow().iter().find(|show| show.id.0 == id.0).map(|show| show.show_key.to_owned())
    }

    /// Maps a file on disk to a verified media item. If the mapping is successful, we return the
    /// item. Otherwise we return None.
    pub fn map_media(&self, from: &FileBackedTitleId, to: &MappableMediaId) -> Option<MediaItem> {
        let mut titles = self.file_backed_titles.borrow_mut();

        for title in titles.iter_mut() {
            if title.id == *from {
                match to {
                    MappableMediaId::TvEpisode(id) => {
                        for item in self.tv_show_episodes.borrow().iter() {
                            if item.id == *id {
                                let mut new_title = title.to_owned();
                                new_title.mapped_media = Some(MediaId::TvEpisode(item.id.clone()));
                                *title = new_title;
                                return Some(MediaItem::TvShowEpisode(item.to_owned()));
                            }
                        }
                    }
                    MappableMediaId::FilmVideo(id) => {
                        for item in self.film_videos.borrow().iter() {
                            if item.id == *id {
                                let mut new_title = title.to_owned();
                                new_title.mapped_media = Some(MediaId::FilmVideo(item.id.clone()));
                                *title = new_title;
                                return Some(MediaItem::FilmVideo(item.to_owned()));
                            }
                        }
                    }
                }
            }
        }

        None
    }

    pub fn is_on_disk(&self, id: &MappableMediaId) -> bool {
        self.get_on_disk_file_size(id).is_some()
    }

    pub fn is_confirmed_play(&self, id: &MappableMediaId) -> bool {
        if let Some(tid) = self.get_title_id_for_mappable(id) {
            let titles = self.file_backed_titles.borrow();
            if let Some(title) = titles.iter().find(|t| t.id == tid) {
                let confirmed = self.confirmed_plays.borrow();
                return confirmed.contains(&title.path);
            }
        }
        false
    }

    pub fn has_original(&self, id: &MappableMediaId) -> bool {
        let titles = self.file_backed_titles.borrow();
        if let Some(tid) = self.get_title_id_for_mappable(id) {
            if let Some(title) = titles.iter().find(|t| t.id == tid && self.is_in_output_dir(&t.path)) {
                let out_dir = self.media_dir.join("output");
                if let Ok(rel) = title.path.strip_prefix(&out_dir) {
                    let originals_dir = self.media_dir.join("originals");
                    return originals_dir.join(rel).exists();
                }
            }
        }
        false
    }

    pub fn has_portable(&self, id: &MappableMediaId) -> bool {
        let titles = self.file_backed_titles.borrow();
        // Construct the expected portable filename based on the mapped title's path
        if let Some(tid) = self.get_title_id_for_mappable(id) {
            if let Some(title) = titles.iter().find(|t| t.id == tid && self.is_in_output_dir(&t.path)) {
                let file_stem = title.path.file_stem().unwrap().to_string_lossy();
                let portable_path = title.path.with_file_name(format!("{} - Portable.mkv", file_stem));
                return portable_path.exists();
            }
        }
        false
    }

    pub fn get_on_disk_file_size(&self, id: &MappableMediaId) -> Option<u64> {
        let titles = self.file_backed_titles.borrow();
        self.get_title_id_for_mappable(id).and_then(|tid| {
            titles.iter().find(|t| t.id == tid && self.is_in_output_dir(&t.path)).map(|t| t.file_size)
        })
    }

    /// Total disk footprint for a mapped item: the encoded file in `output/` plus its
    /// pre-encode backup in `originals/`, if one is still kept around.
    pub fn get_total_disk_file_size(&self, id: &MappableMediaId) -> Option<u64> {
        let titles = self.file_backed_titles.borrow();
        self.get_title_id_for_mappable(id).and_then(|tid| {
            titles.iter().find(|t| t.id == tid && self.is_in_output_dir(&t.path)).map(|t| {
                let mut total = t.file_size;
                let out_dir = self.media_dir.join("output");
                if let Ok(rel) = t.path.strip_prefix(&out_dir) {
                    let original_path = self.media_dir.join("originals").join(rel);
                    if let Ok(meta) = std::fs::metadata(&original_path) {
                        total += meta.len();
                    }
                }
                total
            })
        })
    }

    pub fn get_title_id_for_mappable(&self, id: &MappableMediaId) -> Option<FileBackedTitleId> {
        let titles = self.file_backed_titles.borrow();
        titles.iter().find(|title| {
            match &title.mapped_media {
                Some(MediaId::TvEpisode(eid)) => {
                    if let MappableMediaId::TvEpisode(id) = id {
                        return eid == id;
                    }
                }
                Some(MediaId::FilmVideo(fid)) => {
                    if let MappableMediaId::FilmVideo(id) = id {
                        return fid == id;
                    }
                }
                Some(MediaId::SemanticNameKey(key)) => {
                    match id {
                        MappableMediaId::TvEpisode(episode_id) => {
                            if let Some(episode) = self.tv_show_episodes.borrow().iter().find(|e| e.id == *episode_id) {
                                return self.episode_matches_key(key, episode);
                            }
                        }
                        MappableMediaId::FilmVideo(film_video_id) => {
                            if let Some(video) = self.film_videos.borrow().iter().find(|v| v.id == *film_video_id) {
                                return video.matches_key(key);
                            }
                        }
                    }
                }
                _ => {}
            }
            false
        }).map(|title| title.id.clone())
    }

    /// Whether a `SemanticNameKey` (`"<show_key> - <file stem>"`) refers to `episode`. Accepts
    /// `S01E01`, `S01E01 - <episode name>`, and combined files like `S01E01-E03`, which
    /// cover every episode in the range.
    fn episode_matches_key(&self, key: &str, episode: &TvShowEpisode) -> bool {
        let Some(show_key) = self.tv_show_key(&episode.show_id) else {
            return false;
        };
        let Some(stem) = key.strip_prefix(&format!("{} - ", show_key)) else {
            return false;
        };
        // Editions are stored as `<stem> - <edition>`; the stem must carry this episode's.
        let edition = FILM_VERSIONS.iter().find(|v| stem.ends_with(&format!(" - {}", v)));
        if edition.map(|v| v.to_string()) != episode.version {
            return false;
        }
        let stem = match edition {
            Some(v) => &stem[..stem.len() - v.len() - 3],
            None => stem,
        };
        if stem == episode.series_key || stem == format!("{} - {}", episode.series_key, episode.name) {
            return true;
        }
        match parse_episode_range(stem) {
            Some((season, first, last)) => season == episode.season_number && (first..=last).contains(&episode.number),
            None => false,
        }
    }

    /// Path of the file in `output/` that currently holds this episode, if any. Unlike
    /// building `<show_key>/<series_key>.mkv`, this also finds combined `S01E01-E02` files.
    pub fn get_output_path_for_episode(&self, id: &TvEpisodeId) -> Option<PathBuf> {
        let tid = self.get_title_id_for_mappable(&MappableMediaId::TvEpisode(id.clone()))?;
        self.file_backed_titles.borrow().iter()
            .find(|t| t.id == tid && self.is_in_output_dir(&t.path))
            .map(|t| t.path.clone())
    }

    /// Works out what "Combine with Next" would do for the file holding `id`: the file's
    /// current path, the episode it would absorb, and the range it would then cover.
    pub fn get_combine_target(&self, id: &TvEpisodeId) -> Result<CombineTarget, String> {
        let episodes = self.tv_show_episodes.borrow();
        let Some(episode) = episodes.iter().find(|e| e.id == *id) else {
            return Err("Episode not found.".to_owned());
        };
        let Some(path) = self.get_output_path_for_episode(id) else {
            return Err(format!("{} has no file to combine.", episode.series_key));
        };

        // The file may already be a combined range; extend from its end, not from `episode`.
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let suffix = episode.version.as_ref().map(|v| format!(" - {}", v)).unwrap_or_default();
        let stem = stem.strip_suffix(&suffix).unwrap_or(&stem).to_owned();
        let (season, first, last) = parse_episode_range(&stem)
            .unwrap_or((episode.season_number, episode.number, episode.number));

        let Some(next) = episodes.iter().find(|e| e.show_id == episode.show_id && e.season_number == season && e.number == last + 1 && e.version == episode.version) else {
            return Err(format!("{} is the last episode of the season.", format_episode_range(season, first, last)));
        };

        if let Some(next_path) = self.get_output_path_for_episode(&next.id) {
            if next_path != path {
                return Err(format!("{} already has its own file: {}", next.series_key, next_path.to_string_lossy()));
            }
        }

        Ok(CombineTarget {
            path,
            suffix,
            version: episode.version.clone(),
            next_series_key: next.series_key.clone(),
            show_id: episode.show_id.clone(),
            season,
            first,
            last: last + 1,
        })
    }

    pub fn get_mappable_text(&self, id: &MappableMediaId) -> Option<String> {
        match id {
            MappableMediaId::TvEpisode(eid) => {
                self.tv_show_episodes.borrow().iter().find(|e| e.id == *eid)
                    .map(|e| format!("{} - {}", e.series_key, e.name))
            }
            MappableMediaId::FilmVideo(fvid) => {
                self.film_videos.borrow().iter().find(|v| v.id == *fvid)
                    .map(|v| {
                        if v.ty == "FeaturePresentation" {
                            v.name.clone()
                        } else {
                            format!("{} - {}", v.ty, v.name)
                        }
                    })
            }
        }
    }

    pub fn is_mapped_to_file(&self, id: &MappableMediaId) -> bool {
        self.get_title_id_for_mappable(id).is_some()
    }

    pub fn has_confirmed_tmdb_api_key(&self) -> bool {
        self.tmdb_api_key.is_some()
    }

    pub fn get_tmdb_api_key(&self) -> &str {
        self.tmdb_api_key.as_ref().unwrap()
    }

    pub fn get_file_backed_title_path(&self, id: &FileBackedTitleId) -> Option<PathBuf> {
        self.file_backed_titles
            .borrow()
            .iter()
            .find(|title| title.id == *id)
            .map(|title| title.path.clone())
    }

    pub fn tmdb(&self) -> &TmdbCache {
        &self.tmdb_cache
    }

    pub fn get_film_by_tmdb_id(&self, tmdb_id: usize) -> Option<Film> {
        self.films.borrow().iter().find(|film| film.tmdb_id == tmdb_id).cloned()
    }

    pub fn get_show_by_tmdb_id(&self, tmdb_id: usize) -> Option<TvShow> {
        self.tv_shows.borrow().iter().find(|film| film.tmdb_id == tmdb_id).cloned()
    }

    pub fn push_film_owned(&self, film: Film) {
        self.push_film_videos(film.feature_presentation_videos());
        self.films.borrow_mut().push(film);
    }

    pub fn push_film_videos(&self, films: Vec<FilmVideo>) {
        self.film_videos.borrow_mut().extend(films);
    }

    pub fn push_tv_show(&self, show: TvShow) {
        self.tv_shows.borrow_mut().push(show);
    }

    pub fn push_tv_show_episodes(&self, episodes: Vec<TvShowEpisode>) {
        self.tv_show_episodes.borrow_mut().extend(episodes);
    }

    pub fn push_film(&self, film: &Film) {
        self.push_film_videos(film.feature_presentation_videos());
        self.films.borrow_mut().push(film.to_owned());
    }

    pub fn sort_collections(&self) {
        let mut titles = self.file_backed_titles.borrow_mut();
        titles.sort_by_key(|title| title.collection.to_lowercase());

        let mut films = self.films.borrow_mut();
        films.sort_by_key(|film| film.film_key().to_lowercase());

        let mut film_videos = self.film_videos.borrow_mut();
        film_videos.sort_by_key(|video| format!("{}{}", video.film_key, video.name));

        let mut tv_shows = self.tv_shows.borrow_mut();
        tv_shows.sort_by_key(|show| show.show_key.to_lowercase());

        let mut tv_show_episodes = self.tv_show_episodes.borrow_mut();
        tv_show_episodes.sort_by_key(|episode| format!("{}{}", episode.show_name, episode.series_key));
    }

    pub fn delete_tv_show(&self, show_id: &TvShowId) {
        let tmdb_id = &show_id.0;
        let show_file = self.config_dir.join("tv").join(format!("{tmdb_id}.json"));
        if show_file.exists() {
            let _ = std::fs::remove_file(show_file);
        }

        // Delete all seasons
        if let Ok(entries) = std::fs::read_dir(self.config_dir.join("tv")) {
            for entry in entries.filter_map(|e| e.ok()) {
                let filename = entry.file_name().to_string_lossy().into_owned();
                if filename.starts_with(&format!("{}-S", tmdb_id)) && filename.ends_with(".json") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }

        // Remove from memory
        self.tv_shows.borrow_mut().retain(|s| s.id != *show_id);
        self.tv_show_episodes.borrow_mut().retain(|e| e.show_id != *show_id);
    }

    pub fn delete_tv_season(&self, show_id: &TvShowId, season_number: usize) {
        let tmdb_id = &show_id.0;
        let season_file = self.config_dir.join("tv").join(format!("{}-S{}.json", tmdb_id, season_number));
        if season_file.exists() {
            let _ = std::fs::remove_file(season_file);
        }

        // Remove from memory
        self.tv_show_episodes.borrow_mut().retain(|e| !(e.show_id == *show_id && e.season_number == season_number));
    }

    pub fn delete_film(&self, film_id: &FilmId) {
        let tmdb_id = &film_id.0;
        let film_file = self.config_dir.join("films").join(format!("{}.json", tmdb_id));
        if film_file.exists() {
            let _ = std::fs::remove_file(film_file);
        }

        // Also remove videos
        let videos_file = self.config_dir.join("films").join(format!("{}-videos.json", tmdb_id));
        if videos_file.exists() {
            let _ = std::fs::remove_file(videos_file);
        }

        // Remove from memory
        self.films.borrow_mut().retain(|f| f.id != *film_id);
        self.film_videos.borrow_mut().retain(|v| v.film_id != *film_id);
    }

    pub fn delete_film_video(&self, video_id: &FilmVideoId) {
        // Film videos aren't usually stored in individual files, they come from the -videos.json
        // So we just remove from memory for now. 
        // TODO: If we want it to persist, we'd need to rewrite the -videos.json file.
        self.film_videos.borrow_mut().retain(|v| v.id != *video_id);
    }
}

impl FileBackedTitle {
    pub fn id(&self) -> &str {
        self.id.0.as_str()
    }

    pub fn collection(&self) -> &str {
        self.collection.as_str()
    }

    pub fn name(&self) -> &str {
        self.file_name.as_str()
    }

    pub fn size(&self) -> u64 {
        self.file_size
    }

    /// A file is garbage once it's a `.d`-marked leftover, or once the encoded copy it
    /// corresponds to (itself, if this *is* the encoded copy, or its `output/`
    /// counterpart, if this is an `originals/` backup) has both a confirmed play and a
    /// logged successful rsync. Requiring the rsync log, not just the confirmed play,
    /// means a title verified locally but never actually uploaded won't be wiped out
    /// with no remaining copy anywhere.
    pub fn marked_for_deletion(&self, confirmed_plays: &HashSet<PathBuf>, rsynced_paths: &HashSet<PathBuf>, media_dir: &Path) -> bool {
        if self.file_name.contains(".d") {
            return true;
        }

        let originals_dir = media_dir.join("originals");
        let output_dir = media_dir.join("output");

        let output_path = if self.path.starts_with(&output_dir) {
            Some(self.path.clone())
        } else if self.path.starts_with(&originals_dir) {
            self.path.strip_prefix(&originals_dir).ok().map(|rel| output_dir.join(rel))
        } else {
            None
        };

        match output_path {
            Some(output_path) => confirmed_plays.contains(&output_path) && rsynced_paths.contains(&output_path),
            None => false,
        }
    }

    pub fn is_mapped(&self) -> bool {
        self.mapped_media.is_some()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl TvShowEpisode {
    pub fn id(&self) -> &str {
        self.id.0.as_str()
    }

    pub fn show_id(&self) -> &TvShowId {
        &self.show_id
    }

    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    pub fn series_key(&self) -> &str {
        self.series_key.as_str()
    }
}

impl TvShowEpisode {
    /// This episode's own entry for one edition slot, e.g. "DVD".
    pub fn with_version(&self, version: &str) -> TvShowEpisode {
        let slug: String = version
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
            .collect();
        TvShowEpisode {
            id: TvEpisodeId(format!("{}.{}", self.id.0, slug)),
            version: Some(version.to_owned()),
            ..self.clone()
        }
    }

    /// The unlabeled episode followed by one entry per edition slot.
    pub fn with_editions(self) -> Vec<TvShowEpisode> {
        let mut all: Vec<_> = FILM_VERSIONS.iter().map(|v| self.with_version(v)).collect();
        all.insert(0, self);
        all
    }

    /// File name (without extension) this episode is stored under: `S01E02`, with
    /// ` - <edition>` appended for a specific edition, as Emby expects.
    pub fn file_stem(&self) -> String {
        match &self.version {
            Some(version) => format!("{} - {}", self.series_key, version),
            None => self.series_key.clone(),
        }
    }
}

impl Film {
    pub fn id(&self) -> &str {
        self.id.0.as_str()
    }

    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    pub fn film_key(&self) -> &str {
        self.film_key.as_str()
    }

    /// Creates the default (unlabeled) presentation video for this film.
    pub fn feature_presentation_video(&self) -> FilmVideo {
        FilmVideo {
            id: FilmVideoId(format!("fp.{}", self.id())),
            film_id: FilmId(self.id().to_owned()),
            tmdb_id: self.tmdb_id.to_string(),
            name: FEATURE_PRESENTATION.to_string(),
            ty: "FeaturePresentation".to_string(),
            film_name: self.name.clone(),
            film_key: self.film_key().to_owned(),
            version: None,
        }
    }

    /// Creates the presentation video for one named edition of this film, e.g. "DVD".
    pub fn feature_presentation_version(&self, version: &str) -> FilmVideo {
        let slug: String = version
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
            .collect();
        FilmVideo {
            id: FilmVideoId(format!("fp.{}.{}", self.id(), slug)),
            name: format!("{} - {}", FEATURE_PRESENTATION, version),
            version: Some(version.to_owned()),
            ..self.feature_presentation_video()
        }
    }

    /// The unlabeled feature presentation followed by one slot per entry in `FILM_VERSIONS`.
    pub fn feature_presentation_videos(&self) -> Vec<FilmVideo> {
        std::iter::once(self.feature_presentation_video())
            .chain(FILM_VERSIONS.iter().map(|v| self.feature_presentation_version(v)))
            .collect()
    }
}

impl FilmVideo {
    pub fn id(&self) -> &str {
        self.id.0.as_str()
    }

    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    pub fn film_key(&self) -> &str {
        self.film_key.as_str()
    }

    /// File name (without extension) this video is stored under. Feature presentations are
    /// named after the film folder, with ` - <version>` appended for a specific edition,
    /// which is how Emby recognises several versions of one film. Extras use their name.
    pub fn file_stem(&self) -> String {
        if self.ty != "FeaturePresentation" {
            return self.name.clone();
        }
        match &self.version {
            Some(version) => format!("{} - {}", self.film_key, version),
            None => self.film_key.clone(),
        }
    }

    /// `SemanticNameKey` a file in `output/` gets when it sits at this video's location.
    pub fn semantic_key(&self) -> String {
        format!("{} - {}", self.film_key, self.file_stem())
    }

    pub fn matches_key(&self, key: &str) -> bool {
        key == self.semantic_key() || key == format!("{} - {}", self.film_key, self.name)
    }

    pub fn get_ideal_storage_path(&self) -> Vec<String> {
        if self.ty == "FeaturePresentation" {
            vec![
                self.film_key.to_owned(),
                format!("{}.mkv", self.file_stem())
            ]
        } else {
            vec![
                self.film_key.to_owned(),
                "extras".to_string(),
                format!("{}.mkv", self.name)
            ]
        }
    }
}

impl MappableMediaId {
    pub fn id(&self) -> &str {
        match self {
            MappableMediaId::TvEpisode(id) => id.0.as_str(),
            MappableMediaId::FilmVideo(id) => id.0.as_str(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_range_round_trips() {
        assert_eq!(parse_episode_range("S01E01"), Some((1, 1, 1)));
        assert_eq!(parse_episode_range("S01E01-E03"), Some((1, 1, 3)));
        assert_eq!(parse_episode_range("S02E09-E10"), Some((2, 9, 10)));
        assert_eq!(parse_episode_range("S01E03-E01"), None);
        assert_eq!(parse_episode_range("S01E01 - Pilot"), None);
        assert_eq!(parse_episode_range("S01E01 - Portable"), None);
        assert_eq!(format_episode_range(1, 1, 1), "S01E01");
        assert_eq!(format_episode_range(1, 1, 3), "S01E01-E03");
        assert_eq!(format_episode_range(1, 99, 100), "S01E99-E100");
    }

    fn test_film() -> Film {
        Film {
            id: FilmId("603".to_owned()),
            tmdb_id: 603,
            name: "The Matrix".to_owned(),
            overview: String::new(),
            original_language: "en".to_owned(),
            release_date: "1999-03-30".to_owned(),
            runtime: None,
            film_key: "The Matrix (1999) [tmdb=603]".to_owned(),
            poster_path: None,
        }
    }

    /// The key `read_local_media` derives for a file at `output/<rel_parts>`.
    fn key_for_path(rel_parts: &[String]) -> String {
        let file = rel_parts[1].replace(".mkv", "");
        format!("{} - {}", rel_parts[0], file)
    }

    #[test]
    fn editions_follow_resolution() {
        assert_eq!(edition_for_resolution(720, 480), "DVD");
        assert_eq!(edition_for_resolution(720, 576), "DVD");
        assert_eq!(edition_for_resolution(1280, 720), "Blu-ray");
        assert_eq!(edition_for_resolution(1920, 800), "Blu-ray");
        assert_eq!(edition_for_resolution(1920, 1080), "Blu-ray");
        assert_eq!(edition_for_resolution(3840, 2160), "4K");
        assert_eq!(edition_for_resolution(3840, 1600), "4K");
    }

    #[test]
    fn film_versions_use_emby_names_and_round_trip() {
        let film = test_film();
        let videos = film.feature_presentation_videos();
        assert_eq!(videos.len(), 1 + FILM_VERSIONS.len());

        let paths: Vec<_> = videos.iter().map(|v| v.get_ideal_storage_path()).collect();
        assert_eq!(paths[0], ["The Matrix (1999) [tmdb=603]", "The Matrix (1999) [tmdb=603].mkv"]);
        assert_eq!(paths[1], ["The Matrix (1999) [tmdb=603]", "The Matrix (1999) [tmdb=603] - DVD.mkv"]);
        assert_eq!(paths[2], ["The Matrix (1999) [tmdb=603]", "The Matrix (1999) [tmdb=603] - Blu-ray.mkv"]);

        // Ids are unique, and each file maps back to exactly its own slot.
        for (i, video) in videos.iter().enumerate() {
            let key = key_for_path(&paths[i]);
            for (j, other) in videos.iter().enumerate() {
                assert_eq!(other.matches_key(&key), i == j, "{} vs {}", video.name, other.name);
            }
            assert_eq!(videos.iter().filter(|v| v.id == video.id).count(), 1);
        }
    }

    #[test]
    fn film_extras_are_unaffected_by_versions() {
        let film = test_film();
        let extra = FilmVideo {
            id: FilmVideoId("abc".to_owned()),
            film_id: film.id.clone(),
            tmdb_id: "abc".to_owned(),
            name: "Official Trailer".to_owned(),
            ty: "Trailer".to_owned(),
            film_name: film.name.clone(),
            film_key: film.film_key.clone(),
            version: None,
        };
        assert_eq!(extra.get_ideal_storage_path(), ["The Matrix (1999) [tmdb=603]", "extras", "Official Trailer.mkv"]);
        assert!(extra.matches_key("The Matrix (1999) [tmdb=603] - Official Trailer"));
        for v in film.feature_presentation_videos() {
            assert!(!extra.matches_key(&v.semantic_key()));
            assert!(!v.matches_key("The Matrix (1999) [tmdb=603] - Official Trailer"));
        }
    }
}
