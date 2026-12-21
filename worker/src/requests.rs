use crate::media::{format_episode_range, MappableMediaId, FileBackedTitleId, Film, FilmId, FilmVideoId, MediaId, TvShow, TvShowEpisode, TvShowId, TvEpisodeId};
use crate::tmdb::{TmdbItem, TmdbTvShow, TmdbTvShowSeason};
use crate::ui::{build_files_tree, build_films_tree, build_tv_shows_tree, get_add_tree_item_for_film, get_add_tree_item_for_tv_show, get_garbage_size, get_tmdb_key_event, get_tree_change_action_for_mappable, get_tree_change_action_for_mapping_file, BulkMatch, Tree, TreeItem, TreeItemChange::Update, ItemStatus, RowLabel, UiEvent, MediaMetadata, MkvTrack, CutSegmentInfo, InventoryEntry};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;
use std::collections::HashSet;
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::PathBuf;
use std::thread;
use rayon::prelude::*;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use crate::convert::{FilmVideoBuilder, TvShowEpisodeBuilder};
use crate::framematch;

type MediaState = OnceLock<Mutex<crate::media::MediaState>>;

#[derive(Clone, Serialize, Deserialize)]
pub enum IncomingRequest {
    LookupFilm(String, Option<String>, bool),
    LookupTv(String, Option<String>, bool),
    /// ID, API key, skip season 0, skip special features. Works out whether the ID is a film or a show.
    LookupTmdb(String, Option<String>, bool, bool),
    MapMedia(FileBackedTitleId, MappableMediaId),
    PerformInitialLoad,
    DetectFormats,
    RsyncRequest(String, String, String),
    RsyncFromNasRequest(String, String, String),
    PortableEncodeRequest(String),
    ConfirmPlay(MappableMediaId),
    DeleteTvShow(String),
    DeleteTvSeason(String, usize),
    DeleteFilm(String),
    DeleteFilmVideo(String),
    DeleteFilmSpecialFeatures(String),
    DeleteTitle(FileBackedTitleId),
    UndeleteTitle(FileBackedTitleId),
    Unidentify(TvEpisodeId),
    CombineWithNext(TvEpisodeId),
    UnidentifyFilm(FilmVideoId),
    ReencodeRequest(TvEpisodeId, String, bool, String),
    ReencodeFilmRequest(FilmVideoId, String, bool, String),
    CollectGarbage,
    RestoreOriginal(MappableMediaId),
    MatchScan(FileBackedTitleId, String),
    BulkMatchScan(String, String),
    FetchTmdbStill(MappableMediaId),
    FetchMkvInfo(String),
    CopyFromUsb(bool),
    ImportPath(String),
    AddToStitch(String),
    RemoveFromStitch(usize),
    ReorderStitch(usize, usize),
    ClearStitch,
    PerformStitch,
    FileInventory,
    DeleteInventoryFile(FileBackedTitleId),
    StartCut(FileBackedTitleId),
    AddCutPoint(u64),
    RemoveCutPoint(usize),
    AssignCutSegment(usize, MappableMediaId),
    UnassignCutSegment(usize),
    CancelCut,
    ProcessCuts(String),
}

/// Macro to help conveniently unlock the media state. I used a single expression over let-else
/// because single expressions tend to play nicer with macros.
macro_rules! unlock_media {
    ($m: expr) => {
        unlock_media!($m, vec![])
    };
    // `$fallback` is what the enclosing function returns if the state isn't there.
    ($m: expr, $fallback: expr) => {
        match (match $m.get() {
            Some(m) => m.lock(),
            None => {
                println!("Media state not initialized, aborting request.");
                return $fallback;
            },
        }) {
            Ok(m) => m,
            // A request that panicked while holding the lock poisons it. The worker survives
            // those now, so carry on with the state as it was left rather than dying for good.
            Err(e) => e.into_inner(),
        }
    };
}

/// Adds an item to the media library. If the item cannot be added, it returns the item back to the
/// sender, to transfer ownership back. I admit this is a gross pattern.
/// Internal monologue: I'd like this function to exist on MediaState, but that'd require MediaState
/// to accept Tmdb* objects. Need to think through the cleanest way to do this.
fn add_to_library(media: &crate::media::MediaState, item: TmdbItem) -> Option<TmdbItem> {
    match item {
        TmdbItem::Film(film) => {
            media.push_film_owned(film.into());
            None
        },
        TmdbItem::FilmVideos(videos) => {
            // TODO: Rust 1.95 adds let bindings in match guards. That'll clean this way up.
            if let Some(film) = media.get_film_by_tmdb_id(videos.id) {
                let film_videos = videos.results.into_iter().map(|v| {
                    let builder = FilmVideoBuilder::from(v);
                    builder.build_with_film(&film)
                }).collect();
                media.push_film_videos(film_videos);
                None
            } else {
                Some(TmdbItem::FilmVideos(videos))
            }
        },
        TmdbItem::TvShow(tv_show) => {
            media.push_tv_show(tv_show.into());
            None
        }
        TmdbItem::TvShowSeason(season) if !&season.episodes.is_empty() => {
            // TODO: Rust 1.95 adds let bindings in match guards. That'll clean this way up.
            if let Some(show) = media.get_show_by_tmdb_id(season.episodes[0].show_id) {
                let episodes = season.episodes.into_iter().map(|v| {
                    let builder = TvShowEpisodeBuilder::from(v);
                    builder.build_with_show(&show)
                }).flat_map(|e| e.with_editions()).collect();
                media.push_tv_show_episodes(episodes);
                None
            } else {
                Some(TmdbItem::TvShowSeason(season))
            }
        },
        _ => Some(item),
    }
}

fn strip_id_prefix(id: &str) -> String {
    if id.starts_with("show.") {
        id[5..].to_owned()
    } else if id.starts_with("ep.") {
        id[3..].to_owned()
    } else if id.starts_with("film.") {
        id[5..].to_owned()
    } else {
        id.to_owned()
    }
}

/// Rescans local media on disk, reprocesses the tmdb cache to rebuild films/tv shows from it,
/// and rebuilds the Files/Films/TvShows trees. Used both for the initial load and any time a
/// file operation invalidates the in-memory library (e.g. restoring an original file).
fn reload_local_media(media: &crate::media::MediaState) -> Vec<UiEvent> {
    // This should be moved.
    media.read_local_media();

    // We need to do 2 passes through the cache. Iteration order is not guaranteed so we may
    // encounter an episode before its associated series. If we do that, we can't properly construct
    // the object, at least, not without hurting ergonomics later (such as needing to query 2
    // objects to construct that episode). Also, even if we found a way to guarantee the order,
    // nothing stops a series file being deleted and leaving behind its season file. This would
    // simply pass over those.
    let mut unprocessable = Vec::new();
    // One bad cache file (say, an incomplete TMDB entry) must not stop the rest loading.
    let safely_add = |entry: TmdbItem| -> Option<TmdbItem> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| add_to_library(media, entry)))
            .unwrap_or_else(|_| {
                println!("Skipping a TMDB cache entry that couldn't be loaded (see panic above).");
                None
            })
    };

    for entry in media.tmdb().iterate_cache() {
        println!("Processing cache entry (1/2): {:?}", entry);
        if let Some(entry) = safely_add(entry) {
            unprocessable.push(entry);
        }
    }

    for entry in unprocessable {
        println!("Processing cache entry (2/2): {:?}", entry);
        if let Some(entry) = safely_add(entry) {
            println!("Failed to add item to media library: {:?}", entry);
        }
    }

    media.sort_collections();

    let mut events = vec![UiEvent::ClearTrees];
    events.extend(build_files_tree(media));
    events.extend(build_films_tree(media));
    events.extend(build_tv_shows_tree(media));
    events.push(get_garbage_size(media));

    if media.has_confirmed_tmdb_api_key() {
        events.push(get_tmdb_key_event());
    }

    let unformatted = media.unformatted_titles().len();
    if unformatted > 0 {
        events.push(UiEvent::UnformattedTitles { count: unformatted });
    }

    events
}

/// Width and height of a file's first video stream, via ffprobe.
fn probe_dimensions(path: &std::path::Path) -> Option<(u32, u32)> {
    let output = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0:s=x"])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (w, h) = text.lines().next()?.trim().split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Labels identified files that have no edition by their resolution (DVD / Blu-ray / 4K),
/// renaming each to `<stem> - <edition>.mkv` along with its original backup and portable copy.
pub fn detect_formats(media: &MediaState) -> Vec<UiEvent> {
    // Probing is slow, so don't hold the media lock while doing it.
    let candidates = {
        let media = unlock_media!(media);
        media.unformatted_titles()
    };

    let probed: Vec<_> = candidates.into_iter().map(|c| {
        let edition = probe_dimensions(&c.path).map(|(w, h)| crate::media::edition_for_resolution(w, h));
        (c, edition)
    }).collect();

    let media = unlock_media!(media);
    let output_dir = media.media_dir.join("output");
    let originals_dir = media.media_dir.join("originals");
    let (mut renamed, mut skipped) = (0, 0);
    let mut events = Vec::new();

    for (candidate, edition) in probed {
        let Some(edition) = edition else { skipped += 1; continue };
        let old_path = candidate.path.clone();
        let (Some(stem), Some(folder)) = (
            old_path.file_stem().map(|s| s.to_string_lossy().to_string()),
            old_path.parent().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().to_string()),
        ) else { skipped += 1; continue };

        let new_stem = format!("{} - {}", stem, edition);
        let new_path = old_path.with_file_name(format!("{}.mkv", new_stem));
        if new_path.exists() {
            println!("Not renaming {:?}: {:?} already exists", old_path, new_path);
            skipped += 1;
            continue;
        }
        if let Err(e) = fs::rename(&old_path, &new_path) {
            println!("Error renaming {:?} to {:?}: {:?}", old_path, new_path, e);
            skipped += 1;
            continue;
        }

        // Companions keyed off the output file's name.
        if let (Ok(old_rel), Ok(new_rel)) = (old_path.strip_prefix(&output_dir), new_path.strip_prefix(&output_dir)) {
            let (old_original, new_original) = (originals_dir.join(old_rel), originals_dir.join(new_rel));
            if old_original.exists() && !new_original.exists() {
                if let Err(e) = fs::rename(&old_original, &new_original) {
                    println!("Error renaming original {:?} to {:?}: {:?}", old_original, new_original, e);
                }
            }
        }
        let old_portable = old_path.with_file_name(format!("{} - Portable.mkv", stem));
        let new_portable = old_path.with_file_name(format!("{} - Portable.mkv", new_stem));
        if old_portable.exists() && !new_portable.exists() {
            if let Err(e) = fs::rename(&old_portable, &new_portable) {
                println!("Error renaming portable {:?} to {:?}: {:?}", old_portable, new_portable, e);
            }
        }

        if media.confirmed_plays.borrow_mut().remove(&old_path) {
            media.confirmed_plays.borrow_mut().insert(new_path.clone());
            media.save_confirmed_plays();
        }

        for title in media.file_backed_titles.borrow_mut().iter_mut() {
            if title.id == candidate.title_id {
                title.path = new_path.clone();
                title.file_name = format!("{}.mkv", new_stem);
                title.mapped_media = Some(MediaId::SemanticNameKey(format!("{} - {}", folder, new_stem)));
            }
        }

        // The unlabeled entries lose the file; their edition entries gain it.
        for id in &candidate.mappables {
            events.extend(get_tree_change_action_for_mappable(&media, id.clone()));
            if let Some(sibling) = media.edition_sibling(id, edition) {
                events.extend(get_tree_change_action_for_mappable(&media, sibling));
            }
        }
        renamed += 1;
    }

    events.push(get_garbage_size(&media));
    events.push(UiEvent::FormatDetectionFinished { renamed, skipped });
    events
}

pub fn read_local_media(media: &MediaState) -> Vec<UiEvent> {
    let media = unlock_media!(media);

    media.load_confirmed_plays();
    media.load_rsynced_paths();

    reload_local_media(&media)
}

/// Lists every file under the media directory, garbage-collectable ones first and then by
/// size, largest first. The point is to surface the redundant copies (originals, leftovers,
/// duplicate editions) that the trees don't show.
pub fn file_inventory(media: &MediaState) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let confirmed = media.confirmed_plays.borrow();

    let mut entries: Vec<InventoryEntry> = media.file_backed_titles().iter().map(|t| InventoryEntry {
        id: t.id.0.clone(),
        path: t.path.strip_prefix(&media.media_dir).unwrap_or(&t.path).to_string_lossy().to_string(),
        size: t.size(),
        collectable: t.marked_for_deletion(&confirmed, &media.media_dir),
    }).collect();
    entries.sort_by(|a, b| b.collectable.cmp(&a.collectable).then(b.size.cmp(&a.size)).then(a.path.cmp(&b.path)));

    vec![UiEvent::FileInventory { entries }]
}

/// Permanently deletes one file picked from the inventory, e.g. a title that has come
/// apart from its metadata, and fixes up whatever pointed at it.
pub fn delete_inventory_file(media: &MediaState, id: FileBackedTitleId) -> Vec<UiEvent> {
    let media = unlock_media!(media);

    let Some(path) = media.file_backed_titles().iter().find(|t| t.id == id).map(|t| t.path.clone()) else {
        return vec![];
    };
    if !path.starts_with(&media.media_dir) {
        return vec![UiEvent::ShowError { message: format!("Refusing to delete {}: it is outside the media directory.", path.to_string_lossy()) }];
    }

    let mappables = media.get_mappables_for_title(&id);

    println!("[rust] Deleting from inventory: {:?}", path);
    if path.exists() {
        if let Err(e) = fs::remove_file(&path) {
            return vec![UiEvent::ShowError { message: format!("Couldn't delete {}: {}", path.to_string_lossy(), e) }];
        }
    }

    if media.confirmed_plays.borrow_mut().remove(&path) {
        media.save_confirmed_plays();
    }
    media.file_backed_titles.borrow_mut().retain(|t| t.id != id);

    let mut events = vec![UiEvent::RemoveTreeItemById { tree: Tree::Files, id: id.0.clone() }];
    for mappable in mappables {
        events.extend(get_tree_change_action_for_mappable(&media, mappable));
    }
    events.push(get_garbage_size(&media));
    events.push(UiEvent::InventoryFileDeleted { id: id.0 });
    events
}

pub fn map_media(media: &MediaState, from: FileBackedTitleId, to: MappableMediaId) -> Vec<UiEvent> {
    let media = unlock_media!(media);

    let Some(_mapping) = media.map_media(&from, &to) else {
        println!("Mapping failed for file {:?} to {:?}", from, to);
        return vec![];
    };

    let mut events = Vec::new();

    let media_dir = media.media_dir.clone();
    let output_dir = media_dir.join("output");

    let mut target_path = None;

    {
        let titles = media.file_backed_titles.borrow();
        if let Some(title) = titles.iter().find(|t| t.id == from) {
            if let Some(mapped_id) = &title.mapped_media {
                let target_rel_path = match mapped_id {
                    MediaId::TvEpisode(ep_id) => {
                        let episodes = media.tv_show_episodes.borrow();
                        if let Some(episode) = episodes.iter().find(|e| e.id == *ep_id) {
                            if let Some(show_key) = media.tv_show_key(&episode.show_id) {
                                Some(vec![show_key, format!("{}.mkv", episode.file_stem())])
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    MediaId::FilmVideo(fv_id) => {
                        let videos = media.film_videos.borrow();
                        if let Some(video) = videos.iter().find(|v| v.id == *fv_id) {
                            Some(video.get_ideal_storage_path())
                        } else {
                            None
                        }
                    }
                    _ => None,
                };

                if let Some(rel_path) = target_rel_path {
                    let mut tp = output_dir.clone();
                    for part in rel_path {
                        tp = tp.join(part);
                    }
                    target_path = Some((title.path.clone(), tp));
                }
            }
        }
    }

    if let Some((source, dest)) = target_path {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).ok();
        }

        println!("Renaming {:?} to {:?}", source, dest);
        if let Err(e) = fs::rename(&source, &dest) {
            println!("Error renaming file {:?} to {:?}: {:?}", source, dest, e);
        } else {
            // Successfully renamed. Update path in media state.
            if let Some(title) = media.file_backed_titles.borrow_mut().iter_mut().find(|t| t.id == from) {
                title.path = dest.clone();
            }
            events.push(UiEvent::RemoveTreeItemById {
                tree: Tree::Files,
                id: from.0.clone(),
            });
        }
    }

    events.extend(get_tree_change_action_for_mappable(&media, to));
    events.push(get_garbage_size(&media));
    events
}

pub fn lookup_film(media: &MediaState, tmdb_id: String, tmdb_api_key: Option<String>, skip_special_features: bool) -> Vec<UiEvent> {
    let media = unlock_media!(media);

    if tmdb_api_key.is_none() && !media.has_confirmed_tmdb_api_key() {
        println!("No API key found, aborting film lookup");
        return vec![];
    }

    let tmdb_api_key = tmdb_api_key.as_ref();
    let api_key = tmdb_api_key.map(|s| &s[..]).unwrap_or_else(|| media.get_tmdb_api_key());

    let Ok((film, videos)) = media.tmdb().query_film(api_key, &tmdb_id, skip_special_features) else {
        println!("Error querying TMDB for film: {}", tmdb_id);
        return vec![];
    };

    let film: Film = film.into();

    media.push_film(&film);

    let mut results: Vec<UiEvent> = film.feature_presentation_videos().into_iter()
        .map(|video| get_add_tree_item_for_film(&media, video.id.0.clone(), film.id.0.to_string(), film.name.clone(), RowLabel::film_video(&video, Some(&film))))
        .collect();

    let first_id = film.feature_presentation_videos().first().map(|v| v.id.0.clone());

    results.extend(
        videos.results.into_iter().map(|video| get_add_tree_item_for_film(&media, video.id, film.id.0.to_string(), film.name.clone(), RowLabel { title: video.name, tag: Some(video.r#type), show_formats: false, format: None, group: None, runtime_secs: None, year: None }))
    );

    // Land the highlight on what was just imported.
    if let Some(id) = first_id {
        results.push(UiEvent::SelectTreeItem { tree: Tree::Films, id });
    }

    results
}

/// Looks the ID up as both a film and a show. If only one exists it's imported; if both do,
/// the UI is asked which was meant.
pub fn lookup_tmdb(media: &MediaState, tmdb_id: String, tmdb_api_key: Option<String>, skip_season_0: bool, skip_special_features: bool) -> Vec<UiEvent> {
    let (film, tv) = {
        let media = unlock_media!(media);

        if tmdb_api_key.is_none() && !media.has_confirmed_tmdb_api_key() {
            println!("No API key found, aborting TMDB lookup");
            return vec![];
        }
        let api_key = tmdb_api_key.as_deref().unwrap_or_else(|| media.get_tmdb_api_key());
        (media.tmdb().peek(api_key, "movie", &tmdb_id), media.tmdb().peek(api_key, "tv", &tmdb_id))
    };

    match (film, tv) {
        (Some(_), None) => lookup_film(media, tmdb_id, tmdb_api_key, skip_special_features),
        (None, Some(_)) => lookup_tv(media, tmdb_id, tmdb_api_key, skip_season_0),
        (Some(film), Some(tv)) => vec![UiEvent::ChooseTmdbMatch { tmdb_id, film, tv, skip_season_0, skip_special_features }],
        (None, None) => vec![UiEvent::ShowError {
            message: format!("TMDB has no film or TV show with ID {}. Check the ID, your API key and your connection.", tmdb_id),
        }],
    }
}

pub fn lookup_tv(media: &MediaState, tmdb_id: String, tmdb_api_key: Option<String>, skip_season_0: bool) -> Vec<UiEvent> {
    let media = unlock_media!(media);

    if tmdb_api_key.is_none() && !media.has_confirmed_tmdb_api_key() {
        println!("No API key found, aborting TV lookup");
        return vec![];
    }

    let tmdb_api_key = tmdb_api_key.as_ref();
    let api_key = tmdb_api_key.map(|s| &s[..]).unwrap_or_else(|| media.get_tmdb_api_key());

    let Ok((show_json, seasons_json)) = media.tmdb().query_tv(api_key, &tmdb_id) else {
        println!("Error querying TMDB for TV show: {}", tmdb_id);
        return vec![];
    };

    let show: TmdbTvShow = serde_json::from_slice(&show_json).unwrap();
    let show: TvShow = show.into();
    media.push_tv_show(show.clone());

    let mut results = Vec::new();

    for season_json in seasons_json {
        let season: TmdbTvShowSeason = serde_json::from_slice(&season_json).unwrap();
        if season.episodes.is_empty() { continue; }
        if skip_season_0 && season.episodes[0].season_number == 0 { continue; }

        let episodes: Vec<TvShowEpisode> = season.episodes.into_iter().map(|v| {
            let builder = TvShowEpisodeBuilder::from(v);
            builder.build_with_show(&show)
        }).flat_map(|e| e.with_editions()).collect();

        for episode in &episodes {
            results.push(get_add_tree_item_for_tv_show(
                &media,
                episode.id.0.to_string(),
                show.id.0.to_string(),
                show.name.clone(),
                RowLabel::episode(episode),
            ));
        }
        media.push_tv_show_episodes(episodes);
    }

    if results.is_empty() {
        return vec![UiEvent::ShowError {
            message: format!("TMDB lists no episodes for \"{}\" (ID {}), so there is nothing to add.", show.name, tmdb_id),
        }];
    }

    // Land the highlight on what was just imported.
    if let Some(UiEvent::AddTreeItem { item, .. }) = results.first() {
        let id = item.id.clone();
        results.push(UiEvent::SelectTreeItem { tree: Tree::TvShows, id });
    }

    results
}


pub fn rsync_show(media: &MediaState, id: String, tv_loc: String, movie_loc: String, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let raw_id = strip_id_prefix(&id);
    let (folder_name, source, destination, config_dir) = {
        let media = unlock_media!(media);

        let (folder_name, remote_base) = if let Some(show) = media.get_show_by_id(&TvShowId(raw_id.clone())) {
            (show.show_key.clone(), tv_loc)
        } else if let Some(film) = media.get_film_by_id(&FilmId(raw_id.clone())) {
            (film.film_key().to_owned(), movie_loc)
        } else {
            println!("Media not found for rsync: {:?}", raw_id);
            return vec![];
        };

        let source = media.media_dir.join("output").join(&folder_name);
        
        // Ensure trailing slash is handled for remote_base
        let remote_base = if remote_base.ends_with('/') {
            remote_base
        } else {
            format!("{}/", remote_base)
        };
        
        let destination = format!("{}{}/", remote_base, folder_name);
        (folder_name, source, destination, media.config_dir.clone())
    };

    if !source.exists() {
        println!("[rust] rsync source directory does not exist: {:?}", source);
        return vec![];
    }

    println!("[rust] rsyncing {:?} to {:?}", source, destination);

    // Spawn rsync
    let child_res = std::process::Command::new("rsync")
        .arg("-aP")
        .arg(format!("{}/", source.to_string_lossy()))
        .arg(&destination)
        .stdout(Stdio::piped())
        .spawn();

    let mut events = Vec::new();

    match child_res {
        Ok(mut child) => {
            if let Some(stdout) = child.stdout.take() {
                handle_rsync_progress(stdout, &on_progress);
            }

            let status = child.wait();

            match status {
                Ok(s) if s.success() => {
                    println!("[rust] rsync successful for {}", folder_name);
                    // Log rsynced files, and record them in memory so garbage
                    // collection can immediately see this show as uploaded.
                    let log_file = config_dir.join("rsynced_files.txt");
                    if let Ok(mut file) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(log_file)
                    {
                        let synced = unlock_media!(media);
                        let mut rsynced_paths = synced.rsynced_paths.borrow_mut();

                        // We should log all files in the source directory
                        for entry in WalkDir::new(&source).into_iter().filter_map(|e| e.ok()) {
                            if entry.path().is_file() {
                                let _ = writeln!(file, "{}", entry.path().to_string_lossy());
                                rsynced_paths.insert(entry.path().to_owned());
                            }
                        }

                        drop(rsynced_paths);
                        events.push(get_garbage_size(&synced));
                    }
                }
                Ok(s) => {
                    println!("[rust] rsync failed for {} with status: {:?}", folder_name, s);
                    on_progress(UiEvent::RsyncOutput(format!("Error: rsync exited with status {:?}", s)));
                }
                Err(e) => {
                    println!("[rust] failed to wait for rsync: {:?}", e);
                    on_progress(UiEvent::RsyncOutput(format!("Error: failed to wait for rsync: {:?}", e)));
                }
            }
        }
        Err(e) => {
            println!("[rust] failed to execute rsync: {:?}", e);
            on_progress(UiEvent::RsyncOutput(format!("Error: failed to execute rsync: {:?}", e)));
        }
    }

    events
}

pub fn rsync_from_nas(media: &MediaState, id: String, tv_loc: String, movie_loc: String, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let raw_id = strip_id_prefix(&id);
    let (folder_name, source, destination) = {
        let media = unlock_media!(media);

        let (folder_name, remote_base) = if let Some(show) = media.get_show_by_id(&TvShowId(raw_id.clone())) {
            (show.show_key.clone(), tv_loc)
        } else if let Some(film) = media.get_film_by_id(&FilmId(raw_id.clone())) {
            (film.film_key().to_owned(), movie_loc)
        } else {
            println!("Media not found for rsync from nas: {:?}", raw_id);
            return vec![];
        };

        // Ensure trailing slash is handled for remote_base
        let remote_base = if remote_base.ends_with('/') {
            remote_base
        } else {
            format!("{}/", remote_base)
        };

        let source = format!("{}{}/", remote_base, folder_name);
        let destination = media.media_dir.join("output").join(&folder_name);

        (folder_name, source, destination)
    };

    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).ok();
    }

    println!("[rust] rsyncing from nas {:?} to {:?}", source, destination);

    // Spawn rsync with --ignore-existing
    let child_res = std::process::Command::new("rsync")
        .arg("-aP")
        .arg("--ignore-existing")
        .arg(&source)
        .arg(format!("{}/", destination.to_string_lossy()))
        .stdout(Stdio::piped())
        .spawn();

    match child_res {
        Ok(mut child) => {
            if let Some(stdout) = child.stdout.take() {
                handle_rsync_progress(stdout, &on_progress);
            }

            let status = child.wait();

            match status {
                Ok(s) if s.success() => {
                    println!("[rust] rsync from nas successful for {}", folder_name);
                    // After successful rsync, we want to reload local media so items turn green
                    return read_local_media(media);
                }
                Ok(s) => {
                    println!("[rust] rsync from nas failed for {} with status: {:?}", folder_name, s);
                    on_progress(UiEvent::RsyncOutput(format!("Error: rsync exited with status {:?}", s)));
                }
                Err(e) => {
                    println!("[rust] failed to wait for rsync from nas: {:?}", e);
                    on_progress(UiEvent::RsyncOutput(format!("Error: failed to wait for rsync: {:?}", e)));
                }
            }
        }
        Err(e) => {
            println!("[rust] failed to execute rsync from nas: {:?}", e);
            on_progress(UiEvent::RsyncOutput(format!("Error: failed to execute rsync: {:?}", e)));
        }
    }

    vec![]
}

pub fn confirm_play(media: &MediaState, id: MappableMediaId) -> Vec<UiEvent> {
    let media = unlock_media!(media);

    let path_to_confirm = media.get_title_id_for_mappable(&id).and_then(|tid| {
        let titles = media.file_backed_titles.borrow();
        titles.iter().find(|t| t.id == tid).map(|t| t.path.clone())
    });

    if let Some(path) = path_to_confirm {
        media.add_confirmed_play(path);
        
        let mut events = get_tree_change_action_for_mappable(&media, id);
        events.push(get_garbage_size(&media));

        // Update Files tree for any titles that are now marked for deletion (confirmed or its original)
        let titles = media.file_backed_titles.borrow();
        let confirmed = media.confirmed_plays.borrow();
        for title in titles.iter() {
            if !title.is_mapped() && title.marked_for_deletion(&confirmed, &media.media_dir) {
                events.push(UiEvent::ChangeTreeItem {
                    tree: Tree::Files,
                    id: title.id.0.clone(),
                    change: Update { status: if title.file_name.contains(".d") { ItemStatus::Condemned } else { ItemStatus::Garbage } }
                });
            }
        }
        events
    } else {
        println!("Failed to find file to confirm play for {:?}", id.id());
        vec![]
    }
}

/// Names of files matching any of `ids` that aren't yet safe to lose, i.e. not both
/// confirmed played and rsynced. Removing metadata unmaps a file with no way to re-map
/// it, so it can never be confirmed played again and would be abandoned forever; gating
/// removal on this keeps every unmapped file on the path to eventual GC.
///
/// Goes through `get_title_id_for_mappable` (not a raw `mapped_media` match) since most
/// on-disk files are associated by filename pattern (`MediaId::SemanticNameKey`) rather
/// than an explicit map action — that's the path every other on-disk check in this file
/// (`is_confirmed_play`, `get_on_disk_file_size`, `has_original`) already uses.
fn files_not_yet_safe_to_delete(
    media: &crate::media::MediaState,
    confirmed_plays: &HashSet<PathBuf>,
    ids: &[MappableMediaId],
) -> Vec<String> {
    ids.iter()
        .filter_map(|id| media.get_title_id_for_mappable(id))
        .filter_map(|tid| media.file_backed_titles.borrow().iter().find(|t| t.id == tid).cloned())
        .filter(|t| !t.marked_for_deletion(confirmed_plays, &media.media_dir))
        .map(|t| t.name().to_string())
        .collect()
}

fn metadata_removal_blocked_error(kind: &str, blocking: Vec<String>) -> UiEvent {
    UiEvent::ShowError {
        message: format!(
            "Can't remove this {kind}'s metadata yet — {} file(s) haven't been rsynced and confirmed played, and would be abandoned: {}",
            blocking.len(),
            blocking.join(", "),
        ),
    }
}

pub fn delete_tv_show(media: &MediaState, id: String) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let raw_id = strip_id_prefix(&id);
    let show_id = TvShowId(raw_id.clone());

    let mut events = Vec::new();

    // 1. Identify all episodes to be removed and their mappings
    let mut episodes_to_remove = Vec::new();
    {
        let episodes = media.tv_show_episodes.borrow();
        for ep in episodes.iter() {
            if ep.show_id == show_id {
                episodes_to_remove.push(ep.id.clone());
            }
        }
    }

    // 2. Unmap files in Files tree
    {
        let mut titles = media.file_backed_titles.borrow_mut();
        for title in titles.iter_mut() {
            if let Some(MediaId::TvEpisode(ep_id)) = &title.mapped_media {
                if episodes_to_remove.contains(ep_id) {
                    title.mapped_media = None;
                    events.push(get_tree_change_action_for_mapping_file(title.id.clone(), false));
                }
            }
        }
    }

    // 3. Remove show from tree (this removes all episodes in Qt)
    events.push(UiEvent::RemoveTreeItemById {
        tree: Tree::TvShows,
        id: raw_id,
    });

    media.delete_tv_show(&show_id);
    events.push(get_garbage_size(&media));
    events
}

pub fn delete_tv_season(media: &MediaState, id: String, season: usize) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let raw_id = strip_id_prefix(&id);
    let show_id = TvShowId(raw_id);

    let mut episodes_to_remove = Vec::new();
    {
        let episodes = media.tv_show_episodes.borrow();
        for ep in episodes.iter() {
            if ep.show_id == show_id && ep.season_number == season {
                episodes_to_remove.push(ep.id.clone());
            }
        }
    }

    {
        let confirmed = media.confirmed_plays.borrow();
        let ids: Vec<MappableMediaId> = episodes_to_remove.iter().cloned().map(MappableMediaId::TvEpisode).collect();
        let blocking = files_not_yet_safe_to_delete(&media, &confirmed, &ids);
        if !blocking.is_empty() {
            return vec![metadata_removal_blocked_error("season", blocking)];
        }
    }

    let mut events = Vec::new();
    for ep_id in &episodes_to_remove {
        events.push(UiEvent::RemoveTreeItemById {
            tree: Tree::TvShows,
            id: ep_id.0.clone(),
        });
    }

    // Unmap files
    {
        let mut titles = media.file_backed_titles.borrow_mut();
        for title in titles.iter_mut() {
            if let Some(MediaId::TvEpisode(ep_id)) = &title.mapped_media {
                if episodes_to_remove.contains(ep_id) {
                    title.mapped_media = None;
                    events.push(get_tree_change_action_for_mapping_file(title.id.clone(), false));
                }
            }
        }
    }

    media.delete_tv_season(&show_id, season);
    events.push(get_garbage_size(&media));
    events
}

pub fn delete_title(media: &MediaState, id: FileBackedTitleId) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut events = Vec::new();

    let mut title_to_update = None;
    {
        let titles = media.file_backed_titles.borrow();
        if let Some(title) = titles.iter().find(|t| t.id == id) {
            title_to_update = Some((title.path.clone(), title.file_name.clone()));
        }
    }

    if let Some((old_path, old_file_name)) = title_to_update {
        let mut new_file_name = old_file_name;
        new_file_name.push_str(".d");
        let mut new_path = old_path.clone();
        new_path.set_file_name(&new_file_name);

        println!("[rust] Renaming {:?} to {:?}", old_path, new_path);
        if let Err(e) = fs::rename(&old_path, &new_path) {
            println!("Error renaming file: {:?}", e);
            return vec![];
        }

        // Update state
        if let Some(title) = media.file_backed_titles.borrow_mut().iter_mut().find(|t| t.id == id) {
            title.path = new_path;
            title.file_name = new_file_name;
        }

        events.push(UiEvent::ChangeTreeItem {
            tree: Tree::Files,
            id: id.0.clone(),
            change: Update { status: ItemStatus::Condemned },
        });
    }

    events.push(get_garbage_size(&media));
    events
}

pub fn undelete_title(media: &MediaState, id: FileBackedTitleId) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut events = Vec::new();

    let mut title_to_update = None;
    {
        let titles = media.file_backed_titles.borrow();
        if let Some(title) = titles.iter().find(|t| t.id == id) {
            if title.file_name.ends_with(".d") {
                title_to_update = Some((title.path.clone(), title.file_name.clone(), title.is_mapped()));
            }
        }
    }

    if let Some((old_path, old_file_name, _is_mapped)) = title_to_update {
        let new_file_name = old_file_name[..old_file_name.len() - 2].to_owned();
        let mut new_path = old_path.clone();
        new_path.set_file_name(&new_file_name);

        println!("[rust] Renaming {:?} to {:?}", old_path, new_path);
        if let Err(e) = fs::rename(&old_path, &new_path) {
            println!("Error renaming file: {:?}", e);
            return vec![];
        }

        // Update state
        if let Some(title) = media.file_backed_titles.borrow_mut().iter_mut().find(|t| t.id == id) {
            title.path = new_path;
            title.file_name = new_file_name;
        }

        events.push(UiEvent::ChangeTreeItem {
            tree: Tree::Files,
            id: id.0.clone(),
            change: Update { status: ItemStatus::Idle },
        });
    }

    events.push(get_garbage_size(&media));
    events
}

pub fn unidentify_tv_episode(media: &MediaState, id: TvEpisodeId) -> Vec<UiEvent> {
    let id = TvEpisodeId(strip_id_prefix(&id.0));
    let media = unlock_media!(media);
    let mut events = Vec::new();

    let mut info = None;
    {
        let mappable_id = MappableMediaId::TvEpisode(id.clone());
        if let Some(title_id) = media.get_title_id_for_mappable(&mappable_id) {
            let episodes = media.tv_show_episodes.borrow();
            if let Some(episode) = episodes.iter().find(|e| e.id == id) {
                let titles = media.file_backed_titles.borrow();
                if let Some(title) = titles.iter().find(|t| t.id == title_id) {
                    // Use the file's own stem so a combined `S01E01-E02` keeps its range.
                    let stem = title.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| episode.series_key.clone());
                    info = Some((title.id.clone(), title.path.clone(), episode.show_name.clone(), stem));
                }
            }
        }
    }

    if let Some((title_id, source_path, show_name, series_key)) = info {
        let dest_folder = media.media_dir.join("Lost & Found");
        if let Err(e) = fs::create_dir_all(&dest_folder) {
            println!("Error creating directory {:?}: {:?}", dest_folder, e);
            return vec![];
        }

        let dest_file_name = format!("{} - {}.mkv", show_name, series_key);
        let dest_path = dest_folder.join(dest_file_name);

        println!("Moving {:?} to {:?}", source_path, dest_path);
        if let Err(e) = fs::rename(&source_path, &dest_path) {
            println!("Error moving file {:?} to {:?}: {:?}", source_path, dest_path, e);
            return vec![];
        }

        // Update state
        if let Some(title) = media.file_backed_titles.borrow_mut().iter_mut().find(|t| t.id == title_id) {
            title.path = dest_path;
            title.mapped_media = None;
            title.collection = "Lost & Found".to_owned();
            title.file_name = format!("{} - {}.mkv", show_name, series_key);
        }

        // UI events
        events.push(UiEvent::RemoveTreeItemById {
            tree: Tree::TvShows,
            id: id.0.clone(),
        });

        if let Some(title) = media.file_backed_titles.borrow().iter().find(|t| t.id == title_id) {
             let confirmed = media.confirmed_plays.borrow();
             events.push(UiEvent::AddTreeItem {
                tree: Tree::Files,
                item: TreeItem {
                    id: title.id.0.clone(),
                    parent_id: None,
                    parent_text: title.collection.clone(),
                    label: RowLabel::plain(title.file_name.clone()).with_runtime(crate::ui::probe_runtime_secs(&title.path)),
                    status: if title.marked_for_deletion(&confirmed, &media.media_dir) { ItemStatus::Condemned } else { ItemStatus::Idle },
                },
                after: None,
            });
        }
    }

    events.push(get_garbage_size(&media));
    events
}

/// Renames the file holding `id` (e.g. `S01E01.mkv`) to also cover the following episode
/// (`S01E01-E02.mkv`), for episodes that were ripped catenated together. Repeating it on a
/// combined file extends the range (`S01E01-E03.mkv`). The `originals/` backup and portable
/// copy, if present, follow along, as does a confirmed play.
pub fn combine_with_next(media: &MediaState, id: TvEpisodeId) -> Vec<UiEvent> {
    let id = TvEpisodeId(strip_id_prefix(&id.0));
    let media = unlock_media!(media);

    let target = match media.get_combine_target(&id) {
        Ok(target) => target,
        Err(message) => return vec![UiEvent::ShowError { message }],
    };
    let Some(show_key) = media.tv_show_key(&target.show_id) else {
        return vec![];
    };

    let old_path = target.path.clone();
    let old_stem = old_path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let new_stem = format!("{}{}", format_episode_range(target.season, target.first, target.last), target.suffix);
    let new_path = old_path.with_file_name(format!("{}.mkv", new_stem));

    if new_path.exists() {
        return vec![UiEvent::ShowError { message: format!("Can't combine, {} already exists.", new_path.to_string_lossy()) }];
    }

    println!("Combining {:?} into {:?}", old_path, new_path);
    if let Err(e) = fs::rename(&old_path, &new_path) {
        return vec![UiEvent::ShowError { message: format!("Failed to rename {} to {}: {}", old_path.to_string_lossy(), new_path.to_string_lossy(), e) }];
    }

    // Companion files keyed off the output file's name.
    let output_dir = media.media_dir.join("output");
    if let (Ok(old_rel), Ok(new_rel)) = (old_path.strip_prefix(&output_dir), new_path.strip_prefix(&output_dir)) {
        let originals_dir = media.media_dir.join("originals");
        let (old_original, new_original) = (originals_dir.join(old_rel), originals_dir.join(new_rel));
        if old_original.exists() {
            if let Err(e) = fs::rename(&old_original, &new_original) {
                println!("Error renaming original {:?} to {:?}: {:?}", old_original, new_original, e);
            }
        }
    }
    let old_portable = old_path.with_file_name(format!("{} - Portable.mkv", old_stem));
    if old_portable.exists() {
        let new_portable = new_path.with_file_name(format!("{} - Portable.mkv", new_stem));
        if let Err(e) = fs::rename(&old_portable, &new_portable) {
            println!("Error renaming portable {:?} to {:?}: {:?}", old_portable, new_portable, e);
        }
    }

    let was_confirmed = media.confirmed_plays.borrow_mut().remove(&old_path);
    if was_confirmed {
        media.confirmed_plays.borrow_mut().insert(new_path.clone());
        media.save_confirmed_plays();
    }

    for title in media.file_backed_titles.borrow_mut().iter_mut() {
        if title.path == old_path {
            title.path = new_path.clone();
            title.file_name = format!("{}.mkv", new_stem);
            title.mapped_media = Some(MediaId::SemanticNameKey(format!("{} - {}", show_key, new_stem)));
        }
    }

    let covered: Vec<TvEpisodeId> = media.tv_show_episodes.borrow().iter()
        .filter(|e| e.show_id == target.show_id && e.season_number == target.season && (target.first..=target.last).contains(&e.number) && e.version == target.version)
        .map(|e| e.id.clone())
        .collect();

    let mut events = Vec::new();
    for episode_id in covered {
        events.extend(get_tree_change_action_for_mappable(&media, MappableMediaId::TvEpisode(episode_id)));
    }
    events.push(get_garbage_size(&media));
    events
}

fn split_shell_command(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut quote_char = None;
    let mut escaped = false;

    for c in cmd.chars() {
        if escaped {
            current.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if in_quotes {
            if Some(c) == quote_char {
                in_quotes = false;
                quote_char = None;
            } else {
                current.push(c);
            }
        } else if c == '"' || c == '\'' {
            in_quotes = true;
            quote_char = Some(c);
        } else if c.is_whitespace() {
            if !current.is_empty() {
                args.push(current.clone());
                current.clear();
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

// Probes the duration (in seconds) of a media file via ffprobe, used to turn
// ffmpeg's "time=" progress field into a percentage and an ETA.
fn probe_duration_seconds(path: &std::path::Path) -> Option<f64> {
    let output = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse::<f64>().ok()
}

// Extracts the value of a `key=value` field from an ffmpeg -stats line.
// ffmpeg pads some fields with spaces after the `=` (e.g. "size= 123KiB"),
// so this skips whitespace before taking the value token.
fn parse_ffmpeg_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("{}=", key);
    let idx = line.find(&pat)?;
    let rest = line[idx + pat.len()..].trim_start();
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    if end == 0 { None } else { Some(&rest[..end]) }
}

fn parse_ffmpeg_timestamp(s: &str) -> Option<f64> {
    let mut parts = s.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let sec: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

fn format_hms(total_secs: f64) -> String {
    let total_secs = total_secs.max(0.0).round() as u64;
    format!("{:02}:{:02}:{:02}", total_secs / 3600, (total_secs % 3600) / 60, total_secs % 60)
}

// Appends "progress=NN.N%" and, when speed is available, "eta=HH:MM:SS" to a
// qualifying ffmpeg -stats line, using the known total duration of the input.
fn augment_ffmpeg_line(line: &str, total_duration_secs: Option<f64>) -> String {
    let Some(total) = total_duration_secs.filter(|d| *d > 0.0) else { return line.to_string() };
    let Some(current) = parse_ffmpeg_field(line, "time").and_then(parse_ffmpeg_timestamp) else { return line.to_string() };

    let pct = (current / total * 100.0).clamp(0.0, 100.0);
    let mut extra = format!(" progress={:.1}%", pct);
    if let Some(speed) = parse_ffmpeg_field(line, "speed").and_then(|s| s.trim_end_matches('x').parse::<f64>().ok()) {
        if speed > 0.0 {
            extra.push_str(&format!(" eta={}", format_hms((total - current).max(0.0) / speed)));
        }
    }
    format!("{}{}", line, extra)
}

fn handle_ffmpeg_progress(stderr: std::process::ChildStderr, on_progress: &impl Fn(UiEvent), total_duration_secs: Option<f64>) {
    let mut reader = BufReader::new(stderr);
    let mut current_line = Vec::new();
    let mut buffer = [0u8; 1024];

    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buffer[..n] {
                    if b == b'\r' || b == b'\n' {
                        if !current_line.is_empty() {
                            let line = String::from_utf8_lossy(&current_line).trim().to_string();
                            if (line.contains("frame=") || line.contains("size=")) && line.contains("time=") {
                                on_progress(UiEvent::FfmpegOutput(augment_ffmpeg_line(&line, total_duration_secs)));
                            } else if !line.starts_with("ffmpeg version") && !line.starts_with("built with") && !line.starts_with("configuration:") && !line.starts_with("lib") {
                                // If it's not version spam, send it. It might be an error or useful info.
                                if !line.is_empty() {
                                    on_progress(UiEvent::FfmpegOutput(line));
                                }
                            }
                            current_line.clear();
                        }
                    } else {
                        current_line.push(b);
                    }
                }
            }
            Err(_) => break,
        }
    }

    if !current_line.is_empty() {
        let line = String::from_utf8_lossy(&current_line).trim().to_string();
        if (line.contains("frame=") || line.contains("size=")) && line.contains("time=") {
            on_progress(UiEvent::FfmpegOutput(augment_ffmpeg_line(&line, total_duration_secs)));
        } else if !line.starts_with("ffmpeg version") && !line.starts_with("built with") && !line.starts_with("configuration:") && !line.starts_with("lib") {
            if !line.is_empty() {
                on_progress(UiEvent::FfmpegOutput(line));
            }
        }
    }
}

// rsync's -P per-file progress lines look like:
//   "  1,610,612,736  73%   45.67MB/s    0:00:12 (xfr#1, to-check=3/10)"
// i.e. bytes, percent, rate, then time *remaining* (already an ETA, unlike
// ffmpeg's elapsed-time stats). Appends "progress=" / "eta=" tokens, in the
// same shape the ffmpeg status line uses, so the UI can parse both the same
// way. Lines that aren't progress lines (filenames, summary stats) pass
// through unchanged.
fn augment_rsync_line(line: &str) -> String {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let Some(pct_idx) = tokens.iter().position(|t| t.ends_with('%') && t.trim_end_matches('%').parse::<f64>().is_ok()) else {
        return line.to_string();
    };
    // Rate token (e.g. "45.67MB/s") must follow immediately, or this isn't a progress line.
    if !tokens.get(pct_idx + 1).is_some_and(|t| t.contains("/s")) {
        return line.to_string();
    }
    let pct: f64 = tokens[pct_idx].trim_end_matches('%').parse().unwrap();
    let mut extra = format!(" progress={:.1}%", pct);
    if let Some(eta_tok) = tokens.get(pct_idx + 2) {
        if eta_tok.contains(':') {
            extra.push_str(&format!(" eta={}", eta_tok));
        }
    }
    format!("{}{}", line, extra)
}

fn handle_rsync_progress(stdout: std::process::ChildStdout, on_progress: &impl Fn(UiEvent)) {
    let mut reader = BufReader::new(stdout);
    let mut current_line = Vec::new();
    let mut buffer = [0u8; 1024];

    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buffer[..n] {
                    if b == b'\r' || b == b'\n' {
                        if !current_line.is_empty() {
                            let line = String::from_utf8_lossy(&current_line).trim().to_string();
                            if !line.is_empty() {
                                on_progress(UiEvent::RsyncOutput(augment_rsync_line(&line)));
                            }
                            current_line.clear();
                        }
                    } else {
                        current_line.push(b);
                    }
                }
            }
            Err(_) => break,
        }
    }

    if !current_line.is_empty() {
        let line = String::from_utf8_lossy(&current_line).trim().to_string();
        if !line.is_empty() {
            on_progress(UiEvent::RsyncOutput(augment_rsync_line(&line)));
        }
    }
}

// Checks how much of the source's duration a freshly-encoded video track
// actually covers, by counting the video stream's packets directly rather
// than trusting the file's own container metadata or seek index (Cues).
// NVENC has been observed to silently hang partway through a long encode:
// ffmpeg's other streams (audio/subtitles, on a separate copy path) keep
// flowing to real EOF and the process still exits successfully, producing a
// file whose video track is truncated but whose overall declared duration
// still claims the full runtime. Packet counting is unaffected by that,
// since it doesn't rely on seeking or on the file's own Cues table.
// Returns the encoded/source duration ratio, or None if it can't be determined.
// Measures the encoded video's real extent as the timestamp of its last
// packet, rather than inferring duration from packet-count * a nominal frame
// rate. r_frame_rate is not reliable for that: on soft-telecined/NTSC-mastered
// sources (common on Blu-ray) it can report the container's nominal 30000/1001
// timebase while the true average frame rate is 24000/1001, a 1.25x
// mismatch that made every complete encode look like it was truncated to
// exactly 80% - a false failure, confirmed by checking the actual last-packet
// timestamp against the source duration. Taking the max pts across every
// packet (not just the last line) also sidesteps B-frame reordering, where
// the last packet in file order isn't guaranteed to carry the latest PTS.
fn probe_video_coverage_ratio(encoded_path: &std::path::Path, source_duration_secs: f64) -> Option<f64> {
    if source_duration_secs <= 0.0 {
        return None;
    }

    let output = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0",
               "-show_entries", "packet=pts_time", "-of", "csv=p=0"])
        .arg(encoded_path)
        .output()
        .ok()?;

    let text = String::from_utf8_lossy(&output.stdout);
    let last_pts = text.lines()
        .filter_map(|l| l.trim().parse::<f64>().ok())
        .fold(f64::NEG_INFINITY, f64::max);
    if !last_pts.is_finite() {
        return None;
    }

    Some(last_pts / source_duration_secs)
}

// Runs a user-supplied mkvmerge command template (supporting ${video}, ${in},
// ${out} placeholders) to remux the passthrough audio/subtitle/chapter tracks
// from the original source onto a freshly ffmpeg-encoded video file. ffmpeg's
// own matroska muxer was found to break seek/audio playback when interleaving
// subtitle tracks alongside certain hevc_nvenc + AC3 combinations; mkvmerge
// doesn't have that problem, so it's used as a second muxing pass instead of
// letting ffmpeg's own -c:a copy/-c:s copy handle those tracks. Writes to a
// temp path (mkvmerge can't read and write the same file) and returns it.
fn run_mkvmerge_remux(video_path: &PathBuf, orig_path: &PathBuf, command_str: &str, on_progress: &impl Fn(UiEvent)) -> Result<PathBuf, String> {
    let args = split_shell_command(command_str);
    if args.is_empty() {
        return Err("Empty mkvmerge command".to_string());
    }

    let stem = video_path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let temp_path = video_path.with_file_name(format!("{}.remux-tmp.mkv", stem));

    let mut cmd = std::process::Command::new(&args[0]);
    for arg in &args[1..] {
        let replaced = arg.replace("${video}", &video_path.to_string_lossy())
                          .replace("${in}", &orig_path.to_string_lossy())
                          .replace("${out}", &temp_path.to_string_lossy());
        cmd.arg(replaced);
    }

    let mut child = match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(child) => child,
        Err(e) => return Err(format!("failed to spawn mkvmerge: {:?}", e)),
    };

    let stderr_handle = child.stderr.take().map(|stderr| thread::spawn(move || {
        let mut s = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = reader.read_to_string(&mut s);
        s
    }));

    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut current_line = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    for &b in &buffer[..n] {
                        if b == b'\r' || b == b'\n' {
                            if !current_line.is_empty() {
                                let line = String::from_utf8_lossy(&current_line).trim().to_string();
                                if !line.is_empty() {
                                    on_progress(UiEvent::FfmpegOutput(format!("Muxing: {line}")));
                                }
                                current_line.clear();
                            }
                        } else {
                            current_line.push(b);
                        }
                    }
                }
                Err(_) => break,
            }
        }
        if !current_line.is_empty() {
            let line = String::from_utf8_lossy(&current_line).trim().to_string();
            if !line.is_empty() {
                on_progress(UiEvent::FfmpegOutput(format!("Muxing: {line}")));
            }
        }
    }

    let stderr_output = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();

    match child.wait() {
        Ok(s) if s.success() => Ok(temp_path),
        Ok(s) => Err(format!("mkvmerge exited with status {:?}: {}", s, stderr_output.trim())),
        Err(e) => Err(format!("failed to wait for mkvmerge: {:?}", e)),
    }
}

pub fn reencode_tv_episode(media: &MediaState, id: TvEpisodeId, command_str: String, mkvmerge_enabled: bool, mkvmerge_command: String, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let id = TvEpisodeId(strip_id_prefix(&id.0));
    let (current_path, originals_path) = {
        let media = unlock_media!(media);

        // 1. Find the episode's current path (may be a combined `S01E01-E02` file)
        let Some(current_path) = media.get_output_path_for_episode(&id) else {
            println!("Episode file not found for reencode: {:?}", id);
            return vec![];
        };

        if !current_path.exists() {
            println!("File not found for reencode: {:?}", current_path);
            return vec![];
        }

        // 2. Determine the "originals" path
        let Ok(current_rel_path) = current_path.strip_prefix(media.media_dir.join("output")) else {
            return vec![];
        };
        let originals_path = media.media_dir.join("originals").join(current_rel_path);

        if originals_path.exists() {
            println!("File already encoded (original exists): {:?}", originals_path);
            on_progress(UiEvent::FfmpegOutput(format!("Error: File already encoded (original exists)")));
            return vec![];
        }

        // 3. Move file to originals
        if let Some(parent) = originals_path.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                println!("Error creating originals directory {:?}: {:?}", parent, e);
                return vec![];
            }
        }

        println!("Moving {:?} to {:?}", current_path, originals_path);
        if let Err(e) = fs::rename(&current_path, &originals_path) {
            println!("Error moving file to originals: {:?}", e);
            return vec![];
        }
        (current_path, originals_path)
    };

    // 4. Run custom command
    println!("Running reencode on {:?}", originals_path);
    let args = split_shell_command(&command_str);
    if args.is_empty() {
        println!("Empty command provided for reencode");
        return vec![];
    }

    let mut cmd = std::process::Command::new(&args[0]);
    for arg in &args[1..] {
        let replaced = arg.replace("${in}", &originals_path.to_string_lossy())
                          .replace("${out}", &current_path.to_string_lossy());
        cmd.arg(replaced);
    }

    // Ensure -stats is present for progress reporting if it's ffmpeg
    if args[0].contains("ffmpeg") {
        if !args.iter().any(|a| a == "-stats") {
            cmd.arg("-stats");
        }
        if !args.iter().any(|a| a == "-y") {
            cmd.arg("-y");
        }
    }

    let total_duration_secs = probe_duration_seconds(&originals_path);
    let child_res = cmd.stderr(Stdio::piped()).spawn();

    match child_res {
        Ok(mut child) => {
            if let Some(stderr) = child.stderr.take() {
                handle_ffmpeg_progress(stderr, &on_progress, total_duration_secs);
            }

            let status = child.wait();

            match status {
                Ok(s) if s.success() => {
                    println!("ffmpeg successful for {:?}", current_path);

                    // 5. Sanity-check the encoded video actually covers the source's
                    // duration. NVENC has been observed to silently hang partway
                    // through a long encode while ffmpeg's audio/subtitle copy
                    // threads keep running to real EOF, so the process still exits
                    // successfully despite producing a truncated video track.
                    let coverage = probe_video_coverage_ratio(&current_path, total_duration_secs.unwrap_or(0.0));
                    let video_ok = matches!(coverage, Some(ratio) if ratio >= 0.90);

                    if !video_ok {
                        let msg = match coverage {
                            Some(ratio) => format!("Error: encoded video only covers {:.1}% of the source's duration (likely a hardware encoder failure). Original restored.", ratio * 100.0),
                            None => "Error: could not verify the encoded video's duration (missing or unreadable video stream). Original restored.".to_string(),
                        };
                        println!("{}", msg);
                        on_progress(UiEvent::FfmpegOutput(msg));
                        let _ = fs::rename(&originals_path, &current_path);
                    } else {
                        // 6. Optional second pass: remux passthrough audio/subtitle/chapter
                        // tracks from the original onto the new video with mkvmerge, since
                        // ffmpeg's own muxer can break seek/audio playback when interleaving
                        // subtitles with certain video/audio combinations.
                        if mkvmerge_enabled {
                            on_progress(UiEvent::FfmpegOutput("Muxing: starting mkvmerge remux...".to_string()));
                            match run_mkvmerge_remux(&current_path, &originals_path, &mkvmerge_command, &on_progress) {
                                Ok(temp_path) => {
                                    if let Err(e) = fs::rename(&temp_path, &current_path) {
                                        println!("Error replacing {:?} with remuxed file: {:?}", current_path, e);
                                        on_progress(UiEvent::FfmpegOutput(format!("Error: failed to finalize mkvmerge remux: {:?}", e)));
                                    }
                                }
                                Err(e) => {
                                    println!("mkvmerge remux failed for {:?}: {}", current_path, e);
                                    on_progress(UiEvent::FfmpegOutput(format!("Error: mkvmerge remux failed: {}", e)));
                                    // Keep the ffmpeg-only output; not worth discarding a
                                    // successful (and possibly lengthy) encode over an
                                    // optional remux failure.
                                }
                            }
                        }

                        // 7. Update state (file size)
                        if let Ok(metadata) = fs::metadata(&current_path) {
                            let media = unlock_media!(media);
                            let mut titles = media.file_backed_titles.borrow_mut();
                            if let Some(title) = titles.iter_mut().find(|t| t.path == current_path) {
                                title.file_size = metadata.len();
                            }
                        }
                    }
                }
                Ok(s) => {
                    println!("ffmpeg failed with status: {:?}", s);
                    on_progress(UiEvent::FfmpegOutput(format!("Error: ffmpeg exited with status {:?}", s)));
                    // Restore original
                    let _ = fs::rename(&originals_path, &current_path);
                }
                Err(e) => {
                    println!("failed to execute ffmpeg: {:?}", e);
                    on_progress(UiEvent::FfmpegOutput(format!("Error: failed to wait for ffmpeg: {:?}", e)));
                    // Restore original
                    let _ = fs::rename(&originals_path, &current_path);
                }
            }
        }
        Err(e) => {
            println!("failed to execute ffmpeg spawn: {:?}", e);
            // Restore the file to original location if spawn failed
            let _ = fs::rename(&originals_path, &current_path);
        }
    }

    let media = unlock_media!(media);
    let mut events = vec![get_garbage_size(&media)];
    events.extend(get_tree_change_action_for_mappable(&media, MappableMediaId::TvEpisode(id)));
    events
}

pub fn unidentify_film_video(media: &MediaState, id: FilmVideoId) -> Vec<UiEvent> {
    let id = FilmVideoId(strip_id_prefix(&id.0));
    let media = unlock_media!(media);
    let mut events = Vec::new();

    let mut info = None;
    {
        let mappable_id = MappableMediaId::FilmVideo(id.clone());
        if let Some(title_id) = media.get_title_id_for_mappable(&mappable_id) {
            let videos = media.film_videos.borrow();
            if let Some(video) = videos.iter().find(|v| v.id == id) {
                let titles = media.file_backed_titles.borrow();
                if let Some(title) = titles.iter().find(|t| t.id == title_id) {
                    info = Some((title.id.clone(), title.path.clone(), video.film_name.clone(), video.name.clone(), video.version.clone()));
                }
            }
        }
    }

    if let Some((title_id, source_path, film_name, video_name, version)) = info {
        let dest_folder = media.media_dir.join("Lost & Found");
        if let Err(e) = fs::create_dir_all(&dest_folder) {
            println!("Error creating directory {:?}: {:?}", dest_folder, e);
            return vec![];
        }

        let dest_file_name = if video_name == "Feature Presentation" {
            format!("{} - {}.mkv", film_name, film_name)
        } else if let Some(version) = version {
            format!("{} - {} - {}.mkv", film_name, film_name, version)
        } else {
            format!("{} - {}.mkv", film_name, video_name)
        };
        let dest_path = dest_folder.join(dest_file_name.clone());

        println!("Moving {:?} to {:?}", source_path, dest_path);
        if let Err(e) = fs::rename(&source_path, &dest_path) {
            println!("Error moving file {:?} to {:?}: {:?}", source_path, dest_path, e);
            return vec![];
        }

        // Update state
        if let Some(title) = media.file_backed_titles.borrow_mut().iter_mut().find(|t| t.id == title_id) {
            title.path = dest_path;
            title.mapped_media = None;
            title.collection = "Lost & Found".to_owned();
            title.file_name = dest_file_name;
        }

        // UI events
        events.push(UiEvent::RemoveTreeItemById {
            tree: Tree::Films,
            id: id.0.clone(),
        });

        if let Some(title) = media.file_backed_titles.borrow().iter().find(|t| t.id == title_id) {
             let confirmed = media.confirmed_plays.borrow();
             events.push(UiEvent::AddTreeItem {
                tree: Tree::Files,
                item: TreeItem {
                    id: title.id.0.clone(),
                    parent_id: None,
                    parent_text: title.collection.clone(),
                    label: RowLabel::plain(title.file_name.clone()).with_runtime(crate::ui::probe_runtime_secs(&title.path)),
                    status: if title.marked_for_deletion(&confirmed, &media.media_dir) { ItemStatus::Condemned } else { ItemStatus::Idle },
                },
                after: None,
            });
        }
    }

    events.push(get_garbage_size(&media));
    events
}

pub fn reencode_film_video(media: &MediaState, id: FilmVideoId, command_str: String, mkvmerge_enabled: bool, mkvmerge_command: String, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let id = FilmVideoId(strip_id_prefix(&id.0));
    let (current_path, originals_path) = {
        let media = unlock_media!(media);

        // 1. Find the video and its current path
        let video_info = {
            let videos = media.film_videos.borrow();
            videos.iter().find(|v| v.id == id).map(|v| v.get_ideal_storage_path())
        };

        let Some(current_rel_path) = video_info else {
            println!("Video info not found for reencode: {:?}", id);
            return vec![];
        };

        let mut current_path = media.media_dir.join("output");
        for part in &current_rel_path {
            current_path = current_path.join(part);
        }

        if !current_path.exists() {
            println!("File not found for reencode: {:?}", current_path);
            return vec![];
        }

        // 2. Determine the "originals" path
        let mut originals_path = media.media_dir.join("originals");
        for part in &current_rel_path {
            originals_path = originals_path.join(part);
        }

        if originals_path.exists() {
            println!("File already encoded (original exists): {:?}", originals_path);
            on_progress(UiEvent::FfmpegOutput(format!("Error: File already encoded (original exists)")));
            return vec![];
        }

        // 3. Move file to originals
        if let Some(parent) = originals_path.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                println!("Error creating originals directory {:?}: {:?}", parent, e);
                return vec![];
            }
        }

        println!("Moving {:?} to {:?}", current_path, originals_path);
        if let Err(e) = fs::rename(&current_path, &originals_path) {
            println!("Error moving file to originals: {:?}", e);
            return vec![];
        }
        (current_path, originals_path)
    };

    // 4. Run custom command
    println!("Running reencode on {:?}", originals_path);
    let args = split_shell_command(&command_str);
    if args.is_empty() {
        println!("Empty command provided for reencode");
        return vec![];
    }

    let mut cmd = std::process::Command::new(&args[0]);
    for arg in &args[1..] {
        let replaced = arg.replace("${in}", &originals_path.to_string_lossy())
                          .replace("${out}", &current_path.to_string_lossy());
        cmd.arg(replaced);
    }

    // Ensure -stats is present for progress reporting if it's ffmpeg
    if args[0].contains("ffmpeg") {
        if !args.iter().any(|a| a == "-stats") {
            cmd.arg("-stats");
        }
        if !args.iter().any(|a| a == "-y") {
            cmd.arg("-y");
        }
    }

    let total_duration_secs = probe_duration_seconds(&originals_path);
    let child_res = cmd.stderr(Stdio::piped()).spawn();

    match child_res {
        Ok(mut child) => {
            if let Some(stderr) = child.stderr.take() {
                handle_ffmpeg_progress(stderr, &on_progress, total_duration_secs);
            }

            let status = child.wait();

            match status {
                Ok(s) if s.success() => {
                    println!("ffmpeg successful for {:?}", current_path);

                    // Sanity-check the encoded video actually covers the source's
                    // duration. NVENC has been observed to silently hang partway
                    // through a long encode while ffmpeg's audio/subtitle copy
                    // threads keep running to real EOF, so the process still exits
                    // successfully despite producing a truncated video track.
                    let coverage = probe_video_coverage_ratio(&current_path, total_duration_secs.unwrap_or(0.0));
                    let video_ok = matches!(coverage, Some(ratio) if ratio >= 0.90);

                    if !video_ok {
                        let msg = match coverage {
                            Some(ratio) => format!("Error: encoded video only covers {:.1}% of the source's duration (likely a hardware encoder failure). Original restored.", ratio * 100.0),
                            None => "Error: could not verify the encoded video's duration (missing or unreadable video stream). Original restored.".to_string(),
                        };
                        println!("{}", msg);
                        on_progress(UiEvent::FfmpegOutput(msg));
                        let _ = fs::rename(&originals_path, &current_path);
                    } else {
                        // Optional second pass: remux passthrough audio/subtitle/chapter
                        // tracks from the original onto the new video with mkvmerge, since
                        // ffmpeg's own muxer can break seek/audio playback when interleaving
                        // subtitles with certain video/audio combinations.
                        if mkvmerge_enabled {
                            on_progress(UiEvent::FfmpegOutput("Muxing: starting mkvmerge remux...".to_string()));
                            match run_mkvmerge_remux(&current_path, &originals_path, &mkvmerge_command, &on_progress) {
                                Ok(temp_path) => {
                                    if let Err(e) = fs::rename(&temp_path, &current_path) {
                                        println!("Error replacing {:?} with remuxed file: {:?}", current_path, e);
                                        on_progress(UiEvent::FfmpegOutput(format!("Error: failed to finalize mkvmerge remux: {:?}", e)));
                                    }
                                }
                                Err(e) => {
                                    println!("mkvmerge remux failed for {:?}: {}", current_path, e);
                                    on_progress(UiEvent::FfmpegOutput(format!("Error: mkvmerge remux failed: {}", e)));
                                    // Keep the ffmpeg-only output; not worth discarding a
                                    // successful (and possibly lengthy) encode over an
                                    // optional remux failure.
                                }
                            }
                        }

                        if let Ok(metadata) = fs::metadata(&current_path) {
                            let media = unlock_media!(media);
                            let mut titles = media.file_backed_titles.borrow_mut();
                            if let Some(title) = titles.iter_mut().find(|t| t.path == current_path) {
                                title.file_size = metadata.len();
                            }
                        }
                    }
                }
                Ok(s) => {
                    println!("ffmpeg failed with status: {:?}", s);
                }
                Err(e) => {
                    println!("failed to execute ffmpeg: {:?}", e);
                }
            }
        }
        Err(e) => {
            println!("failed to execute ffmpeg spawn: {:?}", e);
            // Restore the file to original location if spawn failed
            let _ = fs::rename(&originals_path, &current_path);
        }
    }

    let media = unlock_media!(media);
    let mut events = vec![get_garbage_size(&media)];
    events.extend(get_tree_change_action_for_mappable(&media, MappableMediaId::FilmVideo(id)));
    events
}

pub fn portable_encode(media: &MediaState, id_str: String, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let raw_id = strip_id_prefix(&id_str);
    let (input_path, output_path, mappable_id) = {
        let media = unlock_media!(media);
        
        // Try TV Episode
        let mut resolved = None;
        if let Some(episode) = media.tv_show_episodes.borrow().iter().find(|e| e.id.0 == raw_id || e.id.0 == id_str) {
            let mappable = MappableMediaId::TvEpisode(episode.id.clone());
            if let Some(tid) = media.get_title_id_for_mappable(&mappable) {
                 if let Some(path) = media.get_file_backed_title_path(&tid) {
                     resolved = Some((path, mappable));
                 }
            }
        }
        
        // Try Film Video
        if resolved.is_none() {
            if let Some(video) = media.film_videos.borrow().iter().find(|v| v.id.0 == raw_id || v.id.0 == id_str) {
                let mappable = MappableMediaId::FilmVideo(video.id.clone());
                if let Some(tid) = media.get_title_id_for_mappable(&mappable) {
                    if let Some(path) = media.get_file_backed_title_path(&tid) {
                        resolved = Some((path, mappable));
                    }
                }
            }
        }

        let Some((input_path, mappable)) = resolved else {
            println!("Media not found for portable encode: {:?}", raw_id);
            return vec![];
        };

        let file_stem = input_path.file_stem().unwrap().to_string_lossy();
        let output_path = input_path.with_file_name(format!("{} - Portable.mkv", file_stem));
        
        (input_path, output_path, mappable)
    };

    println!("[rust] portable encode from {:?} to {:?}", input_path, output_path);

    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.arg("-i").arg(&input_path)
       .arg("-c:v").arg("hevc_nvenc")
       .arg("-preset").arg("slow")
       .arg("-cq").arg("28")
       .arg("-rc").arg("vbr")
       .arg("-qmin").arg("24")
       .arg("-qmax").arg("32")
       .arg("-vf").arg("scale=1280:-2")
       .arg("-c:a").arg("aac")
       .arg("-ac").arg("2")
       .arg("-b:a").arg("128k")
       .arg("-stats")
       .arg("-y")
       .arg(&output_path);

    let total_duration_secs = probe_duration_seconds(&input_path);
    let child_res = cmd.stderr(Stdio::piped()).spawn();

    match child_res {
        Ok(mut child) => {
            if let Some(stderr) = child.stderr.take() {
                handle_ffmpeg_progress(stderr, &on_progress, total_duration_secs);
            }

            let status = child.wait();

            match status {
                Ok(s) if s.success() => {
                    println!("portable encode successful for {:?}", output_path);
                }
                Ok(s) => {
                    println!("portable encode failed with status: {:?}", s);
                }
                Err(e) => {
                    println!("failed to wait for portable encode: {:?}", e);
                }
            }
        }
        Err(e) => {
            println!("failed to execute portable encode: {:?}", e);
        }
    }

    let media = unlock_media!(media);
    let mut events = vec![get_garbage_size(&media)];
    events.extend(get_tree_change_action_for_mappable(&media, mappable_id));
    events
}


fn parse_dar(s: &str) -> Option<f64> {
    if s == "N/A" || s.is_empty() || s == "0:1" { return None; }
    if let Some((w, h)) = s.split_once(':') {
        if let (Ok(w), Ok(h)) = (w.parse::<f64>(), h.parse::<f64>()) {
            if h > 0.0 { return Some(w / h); }
        }
    }
    if let Ok(v) = s.parse::<f64>() {
        if v > 0.1 && v < 10.0 { return Some(v); }
    }
    None
}

struct VideoInfo {
    width: u64,
    height: u64,
    codec_name: String,
    dar: f64,
    start_time_ms: u64,
}

fn probe_video(path: &std::path::Path) -> Option<VideoInfo> {
    let output = std::process::Command::new("ffprobe")
        .arg("-v").arg("error")
        .arg("-select_streams").arg("v:0")
        .arg("-show_entries").arg("stream=width,height,codec_name,display_aspect_ratio,start_time")
        .arg("-of").arg("json")
        .arg(path)
        .output();

    if let Ok(output) = output {
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
            if let Some(stream) = json["streams"].as_array().and_then(|a| a.get(0)) {
                let width = stream["width"].as_u64().unwrap_or(0);
                let height = stream["height"].as_u64().unwrap_or(0);
                let codec_name = stream["codec_name"].as_str().unwrap_or("unknown").to_string();
                let dar_str = stream["display_aspect_ratio"].as_str().unwrap_or("");
                let dar = parse_dar(dar_str).unwrap_or_else(|| {
                    if height > 0 { width as f64 / height as f64 } else { 1.77777777 }
                });
                let start_time_secs = stream["start_time"].as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| stream["start_time"].as_f64())
                    .unwrap_or(0.0);
                let start_time_ms = (start_time_secs * 1000.0) as u64;

                return Some(VideoInfo {
                    width,
                    height,
                    codec_name,
                    dar,
                    start_time_ms,
                });
            }
        }
    }
    None
}

/// Extracts chapter start times (ms) via ffprobe. Chapters are advisory: an empty
/// Vec (no chapters, or ffprobe/parse failure) just disables cut-point snapping.
fn probe_chapters(path: &std::path::Path) -> Vec<u64> {
    let output = std::process::Command::new("ffprobe")
        .arg("-v").arg("error")
        .arg("-show_chapters")
        .arg("-of").arg("json")
        .arg(path)
        .output();

    let Ok(output) = output else { return vec![]; };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else { return vec![]; };
    let Some(chapters) = json["chapters"].as_array() else { return vec![]; };

    chapters.iter().filter_map(|c| {
        c["start_time"].as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| c["start_time"].as_f64())
    }).map(|secs| (secs * 1000.0).round() as u64)
      .collect()
}

/// Reference stills for the episodes a file might be, reduced for matching.
struct StillLibrary {
    stills: Vec<(TvShowEpisode, framematch::StillImage)>,
    /// The most common still aspect ratio; the video is also framed against it.
    still_ar: f64,
}

/// Loads (downloading and caching as needed) the reference still of each episode.
fn load_still_library(media: &MediaState, episodes: Vec<TvShowEpisode>, on_progress: &impl Fn(UiEvent)) -> Option<StillLibrary> {
    let total_episodes = episodes.len();
    on_progress(UiEvent::FfmpegOutput(format!("Match Scan: Loading {} reference stills...", total_episodes)));
    let mut stills: Vec<(TvShowEpisode, framematch::StillImage)> = Vec::new();
    for (idx, ep) in episodes.into_iter().enumerate() {
        let cached = ep.still_hash.lock().unwrap().clone()
            .and_then(|b| framematch::StillImage::decode(&b));
        let still = if let Some(s) = cached {
            Some(s)
        } else {
            let still_path = ep.still_path.as_ref().unwrap();
            let on_disk = {
                let m = unlock_media!(media, None);
                m.get_still_hash(still_path)
            }.and_then(|b| framematch::StillImage::decode(&b));

            let still = if let Some(s) = on_disk {
                Some(s)
            } else {
                on_progress(UiEvent::FfmpegOutput(format!("Match Scan: Fetching still {}/{} ({})...", idx + 1, total_episodes, ep.series_key())));
                let url = format!("https://image.tmdb.org/t/p/w500{}", still_path);
                let loaded = framematch::load_still(&url);
                if let Some(s) = &loaded {
                    let m = unlock_media!(media, None);
                    m.save_still_hash(still_path, &s.encode());
                }
                loaded
            };
            if let Some(s) = &still {
                *ep.still_hash.lock().unwrap() = Some(s.encode());
            }
            still
        };
        if let Some(still) = still {
            stills.push((ep, still));
        }
    }

    if stills.is_empty() {
        on_progress(UiEvent::FfmpegOutput("Match Scan: Could not load any reference stills".to_owned()));
        return None;
    }

    // The most common still aspect ratio (to 2 decimals) is the one the video is also
    // framed against.
    let still_ar = {
        let mut counts: std::collections::HashMap<i64, (usize, f64)> = std::collections::HashMap::new();
        for (_, s) in &stills {
            let e = counts.entry((s.ar() * 100.0).round() as i64).or_insert((0, s.ar()));
            e.0 += 1;
        }
        counts.into_values().max_by_key(|(n, _)| *n).map(|(_, ar)| ar).unwrap()
    };
    on_progress(UiEvent::FfmpegOutput(format!("Match Scan: Still aspect ratio: {:.2}", still_ar)));

    Some(StillLibrary { stills, still_ar })
}

/// What scanning one video against a `StillLibrary` found.
struct TitleScan {
    /// Per still, in library order: (correlation, seconds from the start of the video).
    hits: Vec<(f32, f64)>,
    start_time_ms: u64,
    /// Stored resolution of the video, which decides its edition (DVD / Blu-ray / 4K).
    width: u32,
    height: u32,
}

/// Finds, for every still in the library, the best matching moment of the video.
fn scan_title(path: &std::path::Path, library: &StillLibrary, command_str: &str, on_progress: &impl Fn(UiEvent)) -> Option<TitleScan> {
    let stills = &library.stills;
    let still_ar = library.still_ar;
    on_progress(UiEvent::FfmpegOutput("Match Scan: Probing video...".to_owned()));
    let Some(video_info) = probe_video(&path) else {
        on_progress(UiEvent::FfmpegOutput("Match Scan: Failed to probe video".to_owned()));
        return None;
    };
    let start_time_ms = video_info.start_time_ms;
    // Display size with the sample aspect ratio applied (e.g. 720x480 anamorphic -> 640x480).
    let display_h = (video_info.height as u32).max(2) & !1;
    let display_w = ((display_h as f64 * video_info.dar / 2.0).round() as u32 * 2).max(2);

    on_progress(UiEvent::FfmpegOutput("Match Scan: Detecting video picture area...".to_owned()));
    let duration = framematch::probe_duration_secs(&path);
    let content = framematch::detect_video_content(&path, duration, video_info.dar);
    let geometry = framematch::VideoGeometry { display_w, display_h, content };
    on_progress(UiEvent::FfmpegOutput(format!(
        "Match Scan: Video {}x{} display {}x{} (DAR {:.2}), picture area {:.0}%x{:.0}% = AR {:.2}",
        video_info.width, video_info.height, display_w, display_h, video_info.dar,
        content.w * 100.0, content.h * 100.0, geometry.content_ar()
    )));

    let progress = |m: String| on_progress(UiEvent::FfmpegOutput(m));

    // Per still: (correlation, seconds from the start of the video).
    let mut hits: Option<Vec<(f32, f64)>> = None;

    // Fast path: decode only keyframes, then refine around the best candidates. Short
    // files aren't worth it; a full scan of them is already quick.
    if let Some(d) = duration.filter(|&d| d >= 300.0) {
        let refs: Vec<&framematch::StillImage> = stills.iter().map(|(_, s)| s).collect();
        hits = framematch::scan_fast(&path, &geometry, &refs, still_ar, d, &progress);
        if let Some(h) = &hits {
            let best = h.iter().map(|x| x.0).fold(f32::MIN, f32::max);
            if best < framematch::CONFIRM_CORRELATION {
                progress(format!("Match Scan: Fast scan found no confident match (best correlation {:.2}); scanning every frame...", best));
                hits = None;
            }
        } else {
            progress("Match Scan: Fast scan unavailable; scanning every frame...".to_owned());
        }
    }

    let hits = match hits {
        Some(h) => h,
        None => {
            on_progress(UiEvent::FfmpegOutput("Match Scan: Extracting frames (10fps)...".to_owned()));
            let mut attempts: Vec<framematch::Decode> = Vec::new();
            if command_str.contains("nvenc") {
                let cuvid_decoder = match video_info.codec_name.as_str() {
                    "h264" => Some("h264_cuvid"),
                    "hevc" => Some("hevc_cuvid"),
                    "mpeg2video" => Some("mpeg2_cuvid"),
                    "mpeg4" => Some("mpeg4_cuvid"),
                    "vc1" => Some("vc1_cuvid"),
                    "vp8" => Some("vp8_cuvid"),
                    "vp9" => Some("vp9_cuvid"),
                    _ => None,
                };
                attempts.push(framematch::Decode::Cuda(cuvid_decoder));
            }
            attempts.push(framematch::Decode::Software);

            let mut extracted = None;
            let attempt_count = attempts.len();
            for (n, decode) in attempts.into_iter().enumerate() {
                match framematch::extract_frames(&path, &geometry, Some(still_ar), decode, &progress) {
                    Ok(r) => { extracted = Some(r); break; }
                    Err(errors) => {
                        on_progress(UiEvent::FfmpegOutput("Match Scan: Failed to extract frames".to_owned()));
                        for line in errors.lines().filter(|l| !l.trim().is_empty()) {
                            on_progress(UiEvent::FfmpegOutput(format!("ffmpeg: {}", line)));
                        }
                        if n + 1 < attempt_count {
                            on_progress(UiEvent::FfmpegOutput("Match Scan: CUDA extraction failed, retrying with software decoding...".to_owned()));
                        }
                    }
                }
            }
            let Some((raw, variants)) = extracted else { return None; };

            on_progress(UiEvent::FfmpegOutput("Match Scan: Analyzing video frames...".to_owned()));
            let frames = framematch::FrameSet::from_raw(&raw, variants);
            drop(raw);

            on_progress(UiEvent::FfmpegOutput(format!("Match Scan: Comparing {} frames against {} episodes...", frames.len(), stills.len())));
            let video_ar = geometry.content_ar();
            stills.iter().map(|(_, still)| {
                let best = framematch::best_match(&still.descriptors(video_ar), &frames);
                (best.score, best.frame as f64 * 0.1)
            }).collect()
        }
    };

    Some(TitleScan { hits, start_time_ms, width: video_info.width as u32, height: video_info.height as u32 })
}

pub fn match_scan(media: &MediaState, id: FileBackedTitleId, command_str: String, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let path = {
        let media = unlock_media!(media);
        let titles = media.file_backed_titles.borrow();
        titles.iter().find(|t| t.id() == id.0).map(|t| t.path.clone())
    };

    let Some(path) = path else { return vec![]; };

    let episodes_with_stills = {
        let media = unlock_media!(media);
        let episodes = media.tv_show_episodes.borrow();
        episodes.iter().filter(|e| e.still_path.is_some() && e.version.is_none()).cloned().collect::<Vec<_>>()
    };

    if episodes_with_stills.is_empty() {
        on_progress(UiEvent::FfmpegOutput("Match Scan: No episodes with screenshots found".to_owned()));
        return vec![];
    }

    let Some(library) = load_still_library(media, episodes_with_stills, &on_progress) else { return vec![]; };
    let Some(scan) = scan_title(&path, &library, &command_str, &on_progress) else { return vec![]; };

    // Only the single best episode matters: it is selected (and the player seeked to the
    // matching frame) when the match is confident, and nothing changes otherwise.
    let best = library.stills.iter().zip(scan.hits)
        .max_by(|a, b| a.1.0.total_cmp(&b.1.0))
        .map(|((ep, _), (score, time_secs))| (ep.id.clone(), score, time_secs));

    let no_matches = || vec![UiEvent::ShowError { message: "No matches".to_owned() }];

    let Some((ep_id, score, time_secs)) = best else {
        on_progress(UiEvent::FfmpegOutput("Match Scan: No match found".to_owned()));
        return no_matches();
    };

    if score < framematch::CONFIRM_CORRELATION {
        on_progress(UiEvent::FfmpegOutput(format!("Match Scan: No confident match (best correlation {:.2})", score)));
        return no_matches();
    }

    let pos_ms = scan.start_time_ms + (time_secs * 1000.0).round() as u64;
    on_progress(UiEvent::FfmpegOutput(format!("Match Scan: Match confirmed (correlation {:.2})! Seeking to {}ms", score, pos_ms)));
    vec![
        UiEvent::SelectTreeItem { tree: Tree::TvShows, id: ep_id.0.clone() },
        UiEvent::SeekPlayer { position_ms: pos_ms },
    ]
}

/// Picks one episode per file and one file per episode from confident (score, file, episode)
/// candidates, best score first. If two files both look like the same episode, the better
/// one gets it and the other falls back to its next candidate, if it has one.
fn assign_one_to_one(mut pairs: Vec<(f32, usize, usize)>, files: usize, episodes: usize) -> Vec<Option<usize>> {
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut episode_taken = vec![false; episodes];
    let mut assignment: Vec<Option<usize>> = vec![None; files];
    for (_, file, episode) in pairs {
        if assignment[file].is_none() && !episode_taken[episode] {
            episode_taken[episode] = true;
            assignment[file] = Some(episode);
        }
    }
    assignment
}

#[cfg(test)]
mod bulk_match_tests {
    use super::assign_one_to_one;

    #[test]
    fn best_score_wins_a_contested_episode() {
        // Files 0 and 1 both look like episode 5; file 1 is the better match.
        let a = assign_one_to_one(vec![(0.80, 0, 5), (0.95, 1, 5)], 2, 8);
        assert_eq!(a, vec![None, Some(5)]);
    }

    #[test]
    fn loser_falls_back_to_next_candidate() {
        let a = assign_one_to_one(vec![(0.80, 0, 5), (0.95, 1, 5), (0.78, 0, 2)], 2, 8);
        assert_eq!(a, vec![Some(2), Some(5)]);
    }

    #[test]
    fn each_file_gets_at_most_one_episode() {
        let a = assign_one_to_one(vec![(0.9, 0, 1), (0.85, 0, 2), (0.8, 1, 3)], 3, 4);
        assert_eq!(a, vec![Some(1), Some(3), None]);
    }

    #[test]
    fn nothing_confident_means_nothing_assigned() {
        assert_eq!(assign_one_to_one(vec![], 2, 3), vec![None, None]);
    }
}

/// Match Scans every unidentified file of a folder and proposes which episode each one is.
/// Nothing is renamed here: the results go to the user, who confirms (and the front end
/// then identifies the files one by one).
pub fn bulk_match_scan(media: &MediaState, folder: String, command_str: String, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let (files, episodes) = {
        let media = unlock_media!(media);
        let titles = media.file_backed_titles.borrow();
        let files: Vec<(FileBackedTitleId, std::path::PathBuf, String)> = titles.iter()
            .filter(|t| t.collection == folder
                && !t.is_mapped()
                && !t.file_name.ends_with(".d")
                && !media.is_in_originals_dir(t.path()))
            .map(|t| (t.id.clone(), t.path.clone(), t.file_name.clone()))
            .collect();

        // Episodes that already have a file can't be the answer for another one.
        let episodes = media.tv_show_episodes.borrow();
        let episodes: Vec<TvShowEpisode> = episodes.iter()
            .filter(|e| e.still_path.is_some() && e.version.is_none()
                && media.get_title_id_for_mappable(&MappableMediaId::TvEpisode(e.id.clone())).is_none())
            .cloned()
            .collect();
        (files, episodes)
    };

    let error = |message: &str| vec![UiEvent::ShowError { message: message.to_owned() }];
    if files.is_empty() {
        return error("This folder has no unidentified files to match.");
    }
    if episodes.is_empty() {
        return error("There are no episodes with screenshots left to match against. Look up the show first, or the files are already identified.");
    }

    on_progress(UiEvent::FfmpegOutput(format!("Match Scan: {} files in {}", files.len(), folder)));
    let Some(library) = load_still_library(media, episodes, &on_progress) else {
        return error("Couldn't load any reference screenshots to match against.");
    };

    // Scan every file; remember every confident (file, episode) pairing.
    let total = files.len();
    let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
    let mut file_hits: Vec<Vec<(f32, f64)>> = vec![Vec::new(); total];
    let mut file_dims: Vec<Option<(u32, u32)>> = vec![None; total];
    for (i, (_, path, name)) in files.iter().enumerate() {
        let prefix = format!("Match Scan [{}/{}]:", i + 1, total);
        let progress = |e: UiEvent| match e {
            UiEvent::FfmpegOutput(m) => on_progress(UiEvent::FfmpegOutput(m.replacen("Match Scan:", &prefix, 1))),
            other => on_progress(other),
        };
        progress(UiEvent::FfmpegOutput(format!("Match Scan: {}", name)));
        let Some(scan) = scan_title(path, &library, &command_str, &progress) else { continue };
        for (still_idx, (score, _)) in scan.hits.iter().enumerate() {
            if *score >= framematch::CONFIRM_CORRELATION {
                pairs.push((*score, i, still_idx));
            }
        }
        file_dims[i] = Some((scan.width, scan.height));
        file_hits[i] = scan.hits;
    }

    let assignment = assign_one_to_one(pairs, total, library.stills.len());

    // Pictures for the review dialog: the frame each file matched at, and the episode's still.
    on_progress(UiEvent::FfmpegOutput("Match Scan: Preparing previews...".to_owned()));
    let preview_dir = std::env::temp_dir().join("rkwb_match_previews");
    let _ = fs::remove_dir_all(&preview_dir);
    let _ = fs::create_dir_all(&preview_dir);
    let stills_dir = {
        let media = unlock_media!(media);
        media.stills_dir.clone()
    };
    let assigned: Vec<(usize, usize)> = assignment.iter().enumerate()
        .filter_map(|(file, still)| still.map(|s| (file, s)))
        .collect();
    let previews: Vec<(Option<String>, Option<String>)> = assigned.par_iter().map(|&(file, still)| {
        let (title_id, path, _) = &files[file];
        let ep = &library.stills[still].0;
        let frame_out = preview_dir.join(format!("{}.jpg", title_id.0));
        let frame = extract_preview_frame(path, file_hits[file][still].1, &frame_out)
            .then(|| frame_out.to_string_lossy().into_owned());
        (frame, cached_tmdb_still(&stills_dir, ep))
    }).collect();

    let mut matches = Vec::new();
    let mut unmatched = Vec::new();
    let mut previews = previews.into_iter();
    for (file, ((title_id, _, file_name), assigned)) in files.iter().zip(&assignment).enumerate() {
        match assigned {
            Some(still) => {
                let base = &library.stills[*still].0;
                let (frame_path, still_path) = previews.next().unwrap_or((None, None));
                // Identify the file as the edition its resolution calls for, the same way
                // "detect formats" would, so it doesn't end up with no format at all.
                let (target, edition) = episode_for_edition(media, base, file_dims[file]);
                let label = format!("{} {} - {}", target.show_name, target.series_key(), target.name);
                if media_has_file(media, &target) {
                    unmatched.push(format!("{} (this episode already has a {} file)", file_name, edition.unwrap_or("matching")));
                    continue;
                }
                matches.push(BulkMatch {
                    title_id: title_id.0.clone(),
                    file_name: file_name.clone(),
                    episode_id: target.id.0.clone(),
                    episode: match edition {
                        Some(e) => format!("{} [{}]", label, e),
                        None => label,
                    },
                    new_name: format!("{}.mkv", target.file_stem()),
                    frame_path,
                    still_path,
                });
            }
            None => unmatched.push(file_name.clone()),
        }
    }

    on_progress(UiEvent::FfmpegOutput(format!("Match Scan: Matched {} of {} files", matches.len(), total)));
    vec![UiEvent::BulkMatchResults { matches, unmatched }]
}

/// The episode entry a file of the given resolution should be identified as: the edition
/// slot (DVD / Blu-ray / 4K) matching its size, if the episode has one, else the base entry.
fn episode_for_edition(media: &MediaState, base: &TvShowEpisode, dims: Option<(u32, u32)>) -> (TvShowEpisode, Option<&'static str>) {
    let fallback = (base.clone(), None);
    let Some((w, h)) = dims else { return fallback };
    let edition = crate::media::edition_for_resolution(w, h);
    let media = unlock_media!(media, fallback);
    let Some(MappableMediaId::TvEpisode(id)) = media.edition_sibling(&MappableMediaId::TvEpisode(base.id.clone()), edition) else {
        return (base.clone(), None);
    };
    let episodes = media.tv_show_episodes.borrow();
    match episodes.iter().find(|e| e.id == id) {
        Some(e) => (e.clone(), Some(edition)),
        None => (base.clone(), None),
    }
}

fn media_has_file(media: &MediaState, episode: &TvShowEpisode) -> bool {
    let media = unlock_media!(media, false);
    media.get_title_id_for_mappable(&MappableMediaId::TvEpisode(episode.id.clone())).is_some()
}

/// Saves one frame of the video, at its displayed shape, as a small JPEG.
fn extract_preview_frame(video: &std::path::Path, time_secs: f64, out: &std::path::Path) -> bool {
    std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y", "-ss", &format!("{:.3}", time_secs.max(0.0)), "-i"]).arg(video)
        .args(["-frames:v", "1", "-an", "-sn", "-vf", "scale=trunc(iw*sar/2)*2:ih,setsar=1,scale=-2:216", "-q:v", "3"])
        .arg(out)
        .stdout(Stdio::null()).stderr(Stdio::null())
        .status().map(|s| s.success()).unwrap_or(false) && out.exists()
}

/// The episode's TMDB still on disk (downloading it into the stills cache if need be).
fn cached_tmdb_still(stills_dir: &std::path::Path, ep: &TvShowEpisode) -> Option<String> {
    let still_path = ep.still_path.as_ref()?;
    // Same name `fetch_tmdb_still` uses, so the two share the cache.
    let local = stills_dir.join(format!("{}_S{:0>2}E{:0>2}.jpg", ep.id.0, ep.season_number, ep.number));
    if !local.exists() {
        let url = format!("https://image.tmdb.org/t/p/w500{}", still_path);
        let bytes = ureq::get(&url).call().and_then(|res| res.into_body().read_to_vec()).ok()?;
        fs::write(&local, bytes).ok()?;
    }
    Some(local.to_string_lossy().into_owned())
}

pub fn fetch_tmdb_still(media: &MediaState, id: MappableMediaId) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut events = Vec::new();

    let (still_path, name, metadata) = match &id {
        MappableMediaId::TvEpisode(eid) => {
            let episodes = media.tv_show_episodes.borrow();
            let Some(ep) = episodes.iter().find(|e| e.id == *eid) else { return vec![]; };
            let shows = media.tv_shows.borrow();
            let show = shows.iter().find(|s| s.id == ep.show_id);
            let metadata = MediaMetadata {
                title: format!("{} - {} (S{:0>2}E{:0>2})", ep.show_name, ep.name, ep.season_number, ep.number),
                overview: ep.overview.clone(),
                language: show.map(|s| s.original_language.clone()).unwrap_or_default(),
                release_date: ep.air_date.clone().unwrap_or_default(),
                runtime: ep.runtime.or(show.and_then(|s| s.runtime)).map(|r| format!("{} min", r)).unwrap_or_default(),
            };
            (ep.still_path.clone(), format!("S{:0>2}E{:0>2}.jpg", ep.season_number, ep.number), metadata)
        }
        MappableMediaId::FilmVideo(fvid) => {
            let videos = media.film_videos.borrow();
            let Some(video) = videos.iter().find(|v| v.id == *fvid) else { return vec![]; };
            let films = media.films.borrow();
            let Some(film) = films.iter().find(|f| f.id == video.film_id) else { return vec![]; };
            let metadata = MediaMetadata {
                title: if video.version.is_some() || video.name == "Feature Presentation" { film.name.clone() } else { format!("{} - {}", film.name, video.name) },
                overview: film.overview.clone(),
                language: film.original_language.clone(),
                release_date: film.release_date.clone(),
                runtime: film.runtime.map(|r| format!("{} min", r)).unwrap_or_default(),
            };
            (film.poster_path.clone(), "poster.jpg".to_string(), metadata)
        }
    };

    events.push(UiEvent::SetMetadata { metadata });

    if let Some(path) = still_path {
        let filename = format!("{}_{}", id.id(), name);
        let local_path = media.stills_dir.join(&filename);

        if !local_path.exists() {
            let full_url = format!("https://image.tmdb.org/t/p/w500{}", path);
            if let Ok(buf) = ureq::get(&full_url).call().and_then(|res| res.into_body().read_to_vec()) {
                let _ = std::fs::write(&local_path, buf);
            }
        }

        if local_path.exists() {
            events.push(UiEvent::SetTmdbStill {
                path: local_path.to_string_lossy().into_owned(),
            });
        }
    }

    events
}

pub fn delete_film(media: &MediaState, id: String) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let raw_id = strip_id_prefix(&id);
    let film_id = FilmId(raw_id.clone());

    // 1. Identify all videos to be removed and their mappings
    let mut videos_to_remove = Vec::new();
    {
        let videos = media.film_videos.borrow();
        for v in videos.iter() {
            if v.film_id == film_id {
                videos_to_remove.push(v.id.clone());
            }
        }
    }

    {
        let confirmed = media.confirmed_plays.borrow();
        let ids: Vec<MappableMediaId> = videos_to_remove.iter().cloned().map(MappableMediaId::FilmVideo).collect();
        let blocking = files_not_yet_safe_to_delete(&media, &confirmed, &ids);
        if !blocking.is_empty() {
            return vec![metadata_removal_blocked_error("film", blocking)];
        }
    }

    let mut events = Vec::new();

    // 2. Unmap files in Files tree
    {
        let mut titles = media.file_backed_titles.borrow_mut();
        for title in titles.iter_mut() {
            if let Some(MediaId::FilmVideo(v_id)) = &title.mapped_media {
                if videos_to_remove.contains(v_id) {
                    title.mapped_media = None;
                    events.push(get_tree_change_action_for_mapping_file(title.id.clone(), false));
                }
            }
        }
    }

    // 3. Remove film from tree
    events.push(UiEvent::RemoveTreeItemById {
        tree: Tree::Films,
        id: raw_id,
    });

    media.delete_film(&film_id);
    events.push(get_garbage_size(&media));
    events
}

/// Removes a film's trailers, featurettes and other extras, leaving only its feature presentation.
pub fn delete_film_special_features(media: &MediaState, id: String) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let raw_id = strip_id_prefix(&id);
    let film_id = FilmId(raw_id);

    let extras: Vec<FilmVideoId> = media.film_videos.borrow().iter()
        .filter(|v| v.film_id == film_id && v.ty != "FeaturePresentation")
        .map(|v| v.id.clone())
        .collect();
    if extras.is_empty() {
        return Vec::new();
    }

    {
        let confirmed = media.confirmed_plays.borrow();
        let ids: Vec<MappableMediaId> = extras.iter().cloned().map(MappableMediaId::FilmVideo).collect();
        let blocking = files_not_yet_safe_to_delete(&media, &confirmed, &ids);
        if !blocking.is_empty() {
            return vec![metadata_removal_blocked_error("special features", blocking)];
        }
    }

    let mut events = Vec::new();
    {
        let mut titles = media.file_backed_titles.borrow_mut();
        for title in titles.iter_mut() {
            if let Some(MediaId::FilmVideo(v_id)) = &title.mapped_media {
                if extras.contains(v_id) {
                    title.mapped_media = None;
                    events.push(get_tree_change_action_for_mapping_file(title.id.clone(), false));
                }
            }
        }
    }
    for extra in &extras {
        events.push(UiEvent::RemoveTreeItemById { tree: Tree::Films, id: extra.0.clone() });
    }

    media.delete_film_special_features(&film_id);
    events.push(get_garbage_size(&media));
    events
}

pub fn delete_film_video(media: &MediaState, id: String) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let raw_id = strip_id_prefix(&id);
    let video_id = FilmVideoId(raw_id.clone());

    {
        let confirmed = media.confirmed_plays.borrow();
        let blocking = files_not_yet_safe_to_delete(&media, &confirmed, &[MappableMediaId::FilmVideo(video_id.clone())]);
        if !blocking.is_empty() {
            return vec![metadata_removal_blocked_error("video", blocking)];
        }
    }

    let mut events = Vec::new();

    // 1. Unmap files
    {
        let mut titles = media.file_backed_titles.borrow_mut();
        for title in titles.iter_mut() {
            if let Some(MediaId::FilmVideo(v_id)) = &title.mapped_media {
                if *v_id == video_id {
                    title.mapped_media = None;
                    events.push(get_tree_change_action_for_mapping_file(title.id.clone(), false));
                }
            }
        }
    }

    // 2. Remove from tree
    events.push(UiEvent::RemoveTreeItemById {
        tree: Tree::Films,
        id: raw_id,
    });

    media.delete_film_video(&video_id);
    events.push(get_garbage_size(&media));
    events
}

pub fn collect_garbage(media: &MediaState) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut events = Vec::new();

    let to_delete = {
        let confirmed = media.confirmed_plays.borrow();
        let titles = media.file_backed_titles.borrow();
        titles.iter()
            .filter(|t| t.marked_for_deletion(&confirmed, &media.media_dir))
            .map(|t| (t.id.clone(), t.path.clone()))
            .collect::<Vec<_>>()
    };

    let mut confirmed_plays_changed = false;

    for (id, path) in to_delete {
        let mappables = media.get_mappables_for_title(&id);

        println!("[rust] Garbage collecting: {:?}", path);
        if path.exists() {
            if let Err(e) = fs::remove_file(&path) {
                println!("Error removing file {:?}: {:?}", path, e);
                continue;
            }
        }

        // If it was a confirmed play, remove it from the set
        if media.confirmed_plays.borrow_mut().remove(&path) {
            confirmed_plays_changed = true;
        }

        // Remove from memory
        media.file_backed_titles.borrow_mut().retain(|t| t.id != id);

        // Remove from Files tree
        events.push(UiEvent::RemoveTreeItemById {
            tree: Tree::Files,
            id: id.0,
        });

        // Update colors for mappables
        for mappable in mappables {
            let (tree, raw_id) = match mappable {
                MappableMediaId::TvEpisode(id) => (Tree::TvShows, id.0),
                MappableMediaId::FilmVideo(id) => (Tree::Films, id.0),
            };
            events.push(UiEvent::ChangeTreeItem {
                tree,
                id: raw_id,
                change: Update { status: ItemStatus::Idle },
            });
        }
    }

    if confirmed_plays_changed {
        media.save_confirmed_plays();
    }

    // Now remove empty folders in media_dir, except output and originals
    remove_empty_folders(&media.media_dir, false);

    events.push(get_garbage_size(&media));
    events
}

pub fn restore_original(media: &crate::requests::MediaState, id: MappableMediaId) -> Vec<UiEvent> {
    let media = unlock_media!(media);

    let titles = media.file_backed_titles.borrow();
    let mut encoded_path = None;

    if let Some(tid) = media.get_title_id_for_mappable(&id) {
        if let Some(title) = titles.iter().find(|t| t.id == tid && media.is_in_output_dir(&t.path)) {
            encoded_path = Some(title.path.clone());
        }
    }
    drop(titles);

    let Some(encoded_path) = encoded_path else {
        println!("[rust] Cannot restore original: no encoded file found for {:?}", id);
        return vec![];
    };

    let out_dir = media.media_dir.join("output");
    let Ok(rel) = encoded_path.strip_prefix(&out_dir) else {
        println!("[rust] Cannot restore original: encoded path is not in output dir");
        return vec![];
    };

    let originals_dir = media.media_dir.join("originals");
    let original_path = originals_dir.join(rel);

    if !original_path.exists() {
        println!("[rust] Cannot restore original: original file not found at {:?}", original_path);
        return vec![];
    }

    // 1. Move encoded file to Lost & Found with .d extension
    let lost_found_dir = media.media_dir.join("Lost & Found");
    if !lost_found_dir.exists() {
        let _ = fs::create_dir_all(&lost_found_dir);
    }

    let file_name = encoded_path.file_name().unwrap().to_string_lossy();
    let dest_name = format!("{}.d", file_name);
    let dest_path = lost_found_dir.join(dest_name);

    println!("[rust] Moving encoded file {:?} to {:?}", encoded_path, dest_path);
    if let Err(e) = fs::rename(&encoded_path, &dest_path) {
        println!("[rust] Failed to move encoded file: {:?}", e);
        return vec![];
    }

    // 2. Move original file back to output
    println!("[rust] Moving original file {:?} to {:?}", original_path, encoded_path);
    if let Err(e) = fs::rename(&original_path, &encoded_path) {
        println!("[rust] Failed to move original file: {:?}", e);
        // Try to move back encoded file? Probably better to just leave it as is and report error.
        return vec![];
    }

    reload_local_media(&media)
}

fn remove_empty_folders(path: &std::path::Path, can_delete: bool) {
    if !path.is_dir() {
        return;
    }

    let entries = match fs::read_dir(path) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.filter_map(|e| e.ok()) {
        let p = entry.path();
        if p.is_dir() {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let should_exclude = name == "output" || name == "originals";
            remove_empty_folders(&p, !should_exclude);
        }
    }

    if can_delete {
        if let Ok(mut entries) = fs::read_dir(path) {
            if entries.next().is_none() {
                println!("[rust] Removing empty directory: {:?}", path);
                let _ = fs::remove_dir(path);
            }
        }
    }
}

pub fn fetch_mkv_info(_media: &MediaState, path: String) -> Vec<UiEvent> {
    let file_size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

    let output = std::process::Command::new("mkvmerge")
        .args(["-J", &path])
        .output();
    
    let Ok(output) = output else {
        println!("Failed to run mkvmerge -J on {:?}", path);
        return vec![];
    };
    
    if !output.status.success() {
        println!("mkvmerge -J failed for {:?} with status {:?}", path, output.status);
        return vec![];
    }
    
    let val: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null);
    if val.is_null() {
        return vec![];
    }

    // Try to get more info from ffprobe
    let ffprobe_val: Option<serde_json::Value> = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=index,codec_type,codec_name,profile,level,bit_rate:format=duration,size", "-of", "json", &path])
        .output()
        .ok()
        .and_then(|o| if o.status.success() { serde_json::from_slice(&o.stdout).ok() } else { None });
    
    let mut tracks = Vec::new();
    if let Some(tracks_val) = val.get("tracks").and_then(|t| t.as_array()) {
        for track in tracks_val {
            let id = track.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            let type_ = track.get("type").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
            let codec = track.get("codec").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
            let properties = track.get("properties");
            let language = properties.and_then(|p| p.get("language")).and_then(|v| v.as_str()).unwrap_or("und").to_string();
            let name = properties.and_then(|p| p.get("track_name")).and_then(|v| v.as_str()).map(|s| s.to_string());
            let is_default = properties.and_then(|p| p.get("default_track")).and_then(|v| v.as_bool()).unwrap_or(false);
            let is_forced = properties.and_then(|p| p.get("forced_track")).and_then(|v| v.as_bool()).unwrap_or(false);
            let is_hearing_impaired = properties.and_then(|p| p.get("hearing_impaired").or(p.get("hearing_impaired_flag"))).and_then(|v| v.as_bool()).unwrap_or(false);
            let is_commentary = properties.and_then(|p| p.get("commentary").or(p.get("commentary_flag"))).and_then(|v| v.as_bool()).unwrap_or(false);
            
            let mut profile = properties.and_then(|p| p.get("video_codec_profile")).and_then(|v| v.as_str()).map(|s| s.to_string());
            
            // Supplement with ffprobe data if it's a video track
            let mut bitrate = None;
            if type_ == "video" {
                if let Some(ff_streams) = ffprobe_val.as_ref().and_then(|v| v.get("streams")).and_then(|v| v.as_array()) {
                    if let Some(ff_track) = ff_streams.iter().find(|s| s.get("index").and_then(|v| v.as_u64()) == Some(id)) {
                        // Extract profile and level from ffprobe (usually better/more consistent than mkvmerge)
                        if let Some(p) = ff_track.get("profile").and_then(|v| v.as_str()) {
                            if p != "unknown" {
                                let mut p_full = p.to_string();
                                if let Some(l) = ff_track.get("level").and_then(|v| v.as_i64()) {
                                    // Convert level_idc to string
                                    let codec_name = ff_track.get("codec_name").and_then(|v| v.as_str()).unwrap_or("");
                                    let l_str = if codec_name == "hevc" {
                                        match l {
                                            30 => Some("1.0".to_string()),
                                            60 => Some("2.0".to_string()),
                                            63 => Some("2.1".to_string()),
                                            90 => Some("3.0".to_string()),
                                            93 => Some("3.1".to_string()),
                                            120 => Some("4.0".to_string()),
                                            123 => Some("4.1".to_string()),
                                            150 => Some("5.0".to_string()),
                                            153 => Some("5.1".to_string()),
                                            156 => Some("5.2".to_string()),
                                            180 => Some("6.0".to_string()),
                                            183 => Some("6.1".to_string()),
                                            186 => Some("6.2".to_string()),
                                            _ => Some(format!("{:.1}", l as f64 / 30.0)),
                                        }
                                    } else if codec_name == "h264" {
                                        match l {
                                            10 => Some("1.0".to_string()),
                                            11 => Some("1.1".to_string()),
                                            12 => Some("1.2".to_string()),
                                            13 => Some("1.3".to_string()),
                                            20 => Some("2.0".to_string()),
                                            21 => Some("2.1".to_string()),
                                            22 => Some("2.2".to_string()),
                                            30 => Some("3.0".to_string()),
                                            31 => Some("3.1".to_string()),
                                            32 => Some("3.2".to_string()),
                                            40 => Some("4.0".to_string()),
                                            41 => Some("4.1".to_string()),
                                            42 => Some("4.2".to_string()),
                                            50 => Some("5.0".to_string()),
                                            51 => Some("5.1".to_string()),
                                            52 => Some("5.2".to_string()),
                                            _ => Some(format!("{:.1}", l as f64 / 10.0)),
                                        }
                                    } else {
                                        None
                                    };
                                    
                                    if let Some(ls) = l_str {
                                        p_full = format!("{} @L{}", p_full, ls);
                                    }
                                }
                                profile = Some(p_full);
                            }
                        }
                        
                        // Bitrate from ffprobe stream
                        bitrate = ff_track.get("bit_rate").and_then(|v| v.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .map(|bps| {
                                if bps >= 1_000_000.0 {
                                    format!("{:.1} Mbps", bps / 1_000_000.0)
                                } else {
                                    format!("{:.0} kbps", bps / 1_000.0)
                                }
                            });
                    }
                }
                
                // Fallback to mkvmerge tags if ffprobe didn't have bitrate
                if bitrate.is_none() {
                    let bytes = properties.and_then(|p| p.get("tag_statistics_number_of_bytes"))
                        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
                    let duration_val = properties.and_then(|p| p.get("tag_statistics_duration"));
                    
                    let duration_ns = if let Some(v) = duration_val {
                        if let Some(s) = v.as_str() {
                            let parts: Vec<&str> = s.split(':').collect();
                            if parts.len() == 3 {
                                let h: f64 = parts[0].parse().unwrap_or(0.0);
                                let m: f64 = parts[1].parse().unwrap_or(0.0);
                                let s: f64 = parts[2].parse().unwrap_or(0.0);
                                Some(((h * 3600.0 + m * 60.0 + s) * 1_000_000_000.0) as u64)
                            } else {
                                None
                            }
                        } else {
                            v.as_u64()
                        }
                    } else {
                        None
                    };

                    let d_ns = duration_ns.or(val.get("container").and_then(|c| c.get("properties")).and_then(|p| p.get("duration")).and_then(|v| v.as_u64()));
                    
                    if let (Some(b), Some(d)) = (bytes, d_ns) {
                        if d > 0 {
                            let bps = (b as f64 * 8.0) / (d as f64 / 1_000_000_000.0);
                            let mbps = bps / 1_000_000.0;
                            bitrate = Some(format!("{:.1} Mbps", mbps));
                        }
                    } else if let Some(d) = d_ns {
                        // Ultimate fallback: Use total file size and duration
                        if d > 0 && file_size > 0 {
                            let bps = (file_size as f64 * 8.0) / (d as f64 / 1_000_000_000.0);
                            let mbps = bps / 1_000_000.0;
                            bitrate = Some(format!("~{:.1} Mbps", mbps));
                        }
                    }
                }
            }

            tracks.push(MkvTrack {
                id,
                type_,
                codec,
                language,
                name,
                is_default,
                is_forced,
                is_hearing_impaired,
                is_commentary,
                profile,
                bitrate,
            });
        }
    }
    
    vec![UiEvent::SetMkvTracks { tracks }]
}

/// Finds likely removable-drive mount points under the common Linux automount
/// locations (covers both `/media/<label>` and `/media/<user>/<label>` layouts,
/// and their `/run/media` equivalents).
fn find_usb_mounts() -> Vec<PathBuf> {
    let mut mounts = Vec::new();
    for base in &["/media", "/run/media"] {
        if let Ok(entries) = fs::read_dir(base) {
            for entry in entries.filter_map(|e| e.ok()) {
                let path = entry.path();
                if path.is_dir() {
                    // Check if it's /media/user/label
                    if let Ok(user_entries) = fs::read_dir(&path) {
                        for user_entry in user_entries.filter_map(|e| e.ok()) {
                            let user_path = user_entry.path();
                            if user_path.is_dir() {
                                mounts.push(user_path);
                            }
                        }
                    }
                    // Also check if it's /media/label directly
                    mounts.push(path);
                }
            }
        }
    }

    mounts.sort();
    mounts.dedup();

    // /media/<user> is usually just the per-user autofs directory holding the real
    // device mounts underneath it, not a mount point itself - but it still gets
    // added above as a candidate. Drop any candidate that is an ancestor of
    // another one, so the same device isn't scanned twice under two different
    // "mount roots" (which would double-count titles and their sizes, and could
    // even copy a root-level title to two different destinations).
    let candidates = mounts.clone();
    mounts.retain(|m| !candidates.iter().any(|other| other != m && other.starts_with(m)));

    mounts
}

/// Finds every `.mkv` file under the given mounts, paired with the mount root it
/// was found under (so callers can tell whether a title sits directly at the USB's
/// root or under a disk-level subfolder).
fn find_mkv_files_on_mounts(mounts: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    let mut files = Vec::new();

    for mount in mounts {
        for entry in WalkDir::new(mount).follow_links(true).into_iter().filter_map(|e| e.ok()) {
            if entry.file_type().is_file() && entry.path().extension().map(|ext| ext.eq_ignore_ascii_case("mkv")).unwrap_or(false) {
                files.push((mount.clone(), entry.path().to_path_buf()));
            }
        }
    }

    files.sort();
    files.dedup();
    files
}

/// A snapshot of whatever's currently plugged in, used to drive the "Copy from USB"
/// button's enabled state and give feedback before you even click it.
#[derive(Serialize)]
pub struct UsbStatus {
    present: bool,
    label: String,
    title_count: usize,
    total_bytes: u64,
}

/// Hotplugged partitions we've already seen sitting unmounted, keyed by device path.
/// `None` = still inside the grace period (first-seen time); the value flips to
/// "attempted" once we've tried mounting, so a drive the user later unmounts by
/// hand isn't remounted behind their back. Entries vanish when the device does.
static UNMOUNTED_SEEN: OnceLock<Mutex<std::collections::HashMap<String, (std::time::Instant, bool)>>> = OnceLock::new();

/// (device, mountpoint) pairs that rkwb itself mounted, so it only ever unmounts
/// drives it mounted. In-memory only: after a restart rkwb forgets and leaves them be.
static OUR_MOUNTS: Mutex<Vec<(String, PathBuf)>> = Mutex::new(Vec::new());

/// How long to give the desktop's own automounter (KDE, udiskie, ...) to mount a
/// newly inserted drive before we step in.
const AUTOMOUNT_GRACE: std::time::Duration = std::time::Duration::from_secs(4);

/// Mounts removable, filesystem-bearing partitions that nobody else mounted (e.g.
/// under Hyprland, which has no automounter). Uses `udisksctl`, so it needs no root
/// and races harmlessly with other automounters (udisks reports "already mounted").
/// Cheap enough to call from the UI poll; the actual mount runs on a thread.
fn automount_removable() {
    let Ok(out) = std::process::Command::new("lsblk")
        .args(["-J", "-o", "PATH,TYPE,HOTPLUG,FSTYPE,MOUNTPOINTS"])
        .output() else { return };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else { return };
    let Some(devs) = v["blockdevices"].as_array() else { return };

    // Flatten disks and their children; keep hotplug partitions/bare filesystems only.
    let mut candidates: Vec<&serde_json::Value> = Vec::new();
    for d in devs {
        candidates.push(d);
        if let Some(ch) = d["children"].as_array() { candidates.extend(ch.iter()); }
    }
    let mut unmounted = Vec::new();
    for d in candidates {
        let hotplug = d["hotplug"].as_bool().unwrap_or(false);
        let has_fs = d["fstype"].as_str().is_some_and(|f| !f.is_empty() && f != "swap" && f != "crypto_LUKS");
        let mounted = d["mountpoints"].as_array().is_some_and(|m| m.iter().any(|x| !x.is_null()));
        if hotplug && has_fs && !mounted {
            if let Some(path) = d["path"].as_str() { unmounted.push(path.to_string()); }
        }
    }

    let mut seen = UNMOUNTED_SEEN.get_or_init(Default::default).lock().unwrap();
    seen.retain(|path, _| unmounted.contains(path));
    for path in unmounted {
        let entry = seen.entry(path.clone()).or_insert((std::time::Instant::now(), false));
        if !entry.1 && entry.0.elapsed() >= AUTOMOUNT_GRACE {
            entry.1 = true;
            thread::spawn(move || {
                match std::process::Command::new("udisksctl").args(["mount", "--no-user-interaction", "-b", &path]).output() {
                    Ok(o) => {
                        let stdout = String::from_utf8_lossy(&o.stdout);
                        println!("[rust] automount {}: {}{}", path, stdout.trim(), String::from_utf8_lossy(&o.stderr).trim());
                        // "Mounted /dev/sda1 at /run/media/ryan/LABEL" (older versions end with a '.')
                        if o.status.success() {
                            if let Some(mp) = stdout.trim().split_once(" at ").map(|(_, m)| m.trim_end_matches('.')) {
                                OUR_MOUNTS.lock().unwrap().push((path.clone(), PathBuf::from(mp)));
                            }
                        }
                    }
                    Err(e) => println!("[rust] automount {} failed to run udisksctl: {}", path, e),
                }
            });
        }
    }
}

/// Unmounts (via udisks) any of the given mount roots that rkwb mounted itself.
fn unmount_ours(mounts: &[PathBuf], on_progress: &impl Fn(UiEvent)) {
    let ours: Vec<(String, PathBuf)> = {
        let mut guard = OUR_MOUNTS.lock().unwrap();
        let (hit, keep) = guard.drain(..).partition(|(_, mp)| mounts.contains(mp));
        *guard = keep;
        hit
    };
    for (dev, mp) in ours {
        match std::process::Command::new("udisksctl").args(["unmount", "--no-user-interaction", "-b", &dev]).output() {
            Ok(o) if o.status.success() => on_progress(UiEvent::CopyOutput(format!("Unmounted {} - safe to remove", mp.display()))),
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                println!("[rust] unmount {} failed: {}", dev, err.trim());
                on_progress(UiEvent::CopyOutput(format!("Could not unmount {}: {}", mp.display(), err.trim())));
            }
            Err(e) => println!("[rust] unmount {} failed to run udisksctl: {}", dev, e),
        }
    }
}

pub fn usb_status() -> UsbStatus {
    automount_removable();
    let mounts = find_usb_mounts();
    let files = find_mkv_files_on_mounts(&mounts);
    let total_bytes = files.iter()
        .filter_map(|(_, f)| fs::metadata(f).ok())
        .map(|m| m.len())
        .sum();
    let label = mounts.first()
        .and_then(|m| m.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    UsbStatus {
        present: !mounts.is_empty(),
        label,
        title_count: files.len(),
        total_bytes,
    }
}

pub fn copy_from_usb(media: &MediaState, delete_source: bool, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    // Only hold the lock long enough to read media_dir. The copy itself can take a
    // long time, and several "fast" FFI calls (e.g. get_filename_for_title_id) lock
    // this same mutex synchronously from the UI thread, so holding it across the
    // whole copy would freeze the entire app the moment the user touches a tree.
    let target_dir = {
        let m = unlock_media!(media);
        m.media_dir.clone()
    };

    let mounts = find_usb_mounts();
    let files_to_copy = find_mkv_files_on_mounts(&mounts);

    let mut copied_anything = false;
    // Only unmount if every file copied (and deleted, if asked) cleanly.
    let mut all_ok = true;

    if files_to_copy.is_empty() {
        on_progress(UiEvent::CopyOutput("No MKV files found on USB".to_string()));
    }

    for (idx, (mount, src_file)) in files_to_copy.iter().enumerate() {
        let file_name = src_file.file_name().unwrap();

        // A title sitting directly at the USB's root has no disk-level folder to
        // group it under; give it its own folder (named after itself) instead of
        // lumping every root-level title together under the USB's volume label.
        let parent_name = if src_file.parent() == Some(mount.as_path()) {
            src_file.file_stem().unwrap_or(file_name)
        } else {
            src_file.parent().and_then(|p| p.file_name()).unwrap_or(file_name)
        };

        let dest_folder = target_dir.join(parent_name);
        let file_name_str = file_name.to_string_lossy();

        on_progress(UiEvent::CopyOutput(format!("Copying {}/{} ({})", idx + 1, files_to_copy.len(), file_name_str)));

        if !dest_folder.exists() {
            if let Err(e) = fs::create_dir_all(&dest_folder) {
                println!("[rust] Failed to create dest dir {:?}: {:?}", dest_folder, e);
                all_ok = false;
                continue;
            }
        }

        let dest_file = dest_folder.join(file_name);
        match fs::copy(src_file, &dest_file) {
            Ok(bytes_copied) => {
                copied_anything = true;

                if delete_source {
                    // Verify the destination actually landed with the full byte
                    // count before destroying the only other copy.
                    let dest_len = fs::metadata(&dest_file).map(|m| m.len()).unwrap_or(0);
                    if dest_len == bytes_copied {
                        println!("[rust] Deleting source file after verified copy: {:?}", src_file);
                        on_progress(UiEvent::CopyOutput(format!("Deleting {}/{} ({})", idx + 1, files_to_copy.len(), file_name_str)));
                        if let Err(e) = fs::remove_file(src_file) {
                            println!("[rust] Failed to delete {:?}: {:?}", src_file, e);
                            on_progress(UiEvent::CopyOutput(format!("Error: failed to delete {}: {:?}", file_name_str, e)));
                            all_ok = false;
                        } else {
                            // We just deleted a file, not swept the drive - only remove
                            // directories that are now empty as a direct result, walking
                            // up in case that emptied their parent too. Stop at the mount
                            // root so we never touch the USB's top-level structure.
                            let mut dir = src_file.parent();
                            while let Some(d) = dir {
                                if d == mount.as_path() {
                                    break;
                                }
                                match fs::remove_dir(d) {
                                    Ok(()) => {
                                        println!("[rust] Removed now-empty source directory: {:?}", d);
                                        dir = d.parent();
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    } else {
                        println!("[rust] Not deleting {:?}: copy could not be verified ({} vs {} bytes)", src_file, dest_len, bytes_copied);
                        on_progress(UiEvent::CopyOutput(format!("Error: copy of {} could not be verified, not deleting source", file_name_str)));
                        all_ok = false;
                    }
                }
            }
            Err(e) => {
                println!("[rust]   Failed to copy {:?} to {:?}: {:?}", src_file, dest_file, e);
                all_ok = false;
            }
        }
    }

    if all_ok && !files_to_copy.is_empty() {
        unmount_ours(&mounts, &on_progress);
    }

    if copied_anything {
        return read_local_media(media);
    }

    vec![]
}

// Moves `src` to `dest`. Tries a plain rename first (instant, works whenever
// both paths are on the same filesystem); if that fails - most commonly
// because the source is on a different device (an external drive, a fuse
// mount, etc.) - falls back to a recursive copy-then-delete, which is the
// only way to move a file or directory across filesystems.
fn move_path(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    if fs::rename(src, dest).is_ok() {
        return Ok(());
    }

    if src.is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            move_path(&entry.path(), &dest.join(entry.file_name()))?;
        }
        fs::remove_dir(src)
    } else {
        fs::copy(src, dest)?;
        fs::remove_file(src)
    }
}

// Imports a file or folder picked from outside the media directory. A single
// video file lands in "Lost & Found" (same place files land when unidentified
// or extracted from a stitch); a folder is moved into the working dir under
// its own name, mirroring how a disk's rip folder already looks once it's in
// the tree.
pub fn import_path(media: &MediaState, source: String, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let source_path = PathBuf::from(&source);

    let target_dir = {
        let m = unlock_media!(media);
        m.media_dir.clone()
    };

    let is_dir = match fs::metadata(&source_path) {
        Ok(metadata) => metadata.is_dir(),
        Err(e) => {
            on_progress(UiEvent::CopyOutput(format!("Error: could not read {}: {:?}", source, e)));
            return vec![];
        }
    };

    let Some(file_name) = source_path.file_name().map(|n| n.to_owned()) else {
        on_progress(UiEvent::CopyOutput(format!("Error: invalid path {}", source)));
        return vec![];
    };

    let dest_path = if is_dir {
        target_dir.join(&file_name)
    } else {
        let lost_found = target_dir.join("Lost & Found");
        if let Err(e) = fs::create_dir_all(&lost_found) {
            on_progress(UiEvent::CopyOutput(format!("Error: failed to create {}: {:?}", lost_found.display(), e)));
            return vec![];
        }
        lost_found.join(&file_name)
    };

    on_progress(UiEvent::CopyOutput(format!("Importing {}", file_name.to_string_lossy())));

    if let Err(e) = move_path(&source_path, &dest_path) {
        on_progress(UiEvent::CopyOutput(format!("Error: failed to import {}: {:?}", file_name.to_string_lossy(), e)));
        return vec![];
    }

    read_local_media(media)
}

pub fn add_to_stitch(media: &MediaState, path: String) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    media.stitch_list.borrow_mut().push(path);
    vec![UiEvent::SetStitchList { files: media.stitch_list.borrow().clone() }]
}

pub fn remove_from_stitch(media: &MediaState, index: usize) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut list = media.stitch_list.borrow_mut();
    if index < list.len() {
        list.remove(index);
    }
    vec![UiEvent::SetStitchList { files: list.clone() }]
}

pub fn reorder_stitch(media: &MediaState, from: usize, to: usize) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut list = media.stitch_list.borrow_mut();
    if from < list.len() && to < list.len() {
        let item = list.remove(from);
        list.insert(to, item);
    }
    vec![UiEvent::SetStitchList { files: list.clone() }]
}

pub fn clear_stitch(media: &MediaState) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    media.stitch_list.borrow_mut().clear();
    vec![UiEvent::SetStitchList { files: vec![] }]
}

pub fn perform_stitch(media: &MediaState, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let m = unlock_media!(media);
    let list = m.stitch_list.borrow().clone();
    if list.is_empty() {
        return vec![];
    }

    let mut out_dir = m.media_dir.clone();
    out_dir.push("Lost & Found");
    if !out_dir.exists() {
        fs::create_dir_all(&out_dir).ok();
    }

    // Find the first available "Stitch N.mkv"
    let mut n = 1;
    let mut output_path;
    loop {
        output_path = out_dir.clone();
        output_path.push(format!("Stitch {}.mkv", n));
        if !output_path.exists() {
            break;
        }
        n += 1;
    }

    // Clear the stitch list after starting
    m.stitch_list.borrow_mut().clear();
    on_progress(UiEvent::SetStitchList { files: vec![] });

    // mkvmerge -o "output.mkv" "file1.mkv" + "file2.mkv" + "file3.mkv"
    let mut cmd = std::process::Command::new("mkvmerge");
    cmd.arg("-o").arg(&output_path);
    for (i, file) in list.iter().enumerate() {
        if i > 0 {
            cmd.arg("+");
        }
        cmd.arg(file);
    }

    println!("[rust] Executing stitch: {:?}", cmd);
    on_progress(UiEvent::FfmpegOutput(format!("Stitching to {}", output_path.file_name().unwrap().to_string_lossy())));

    let status = cmd.status();

    match status {
        Ok(s) if s.success() => {
            println!("[rust] Stitch successful!");
            // Rename files to .d
            for file in list.iter() {
                let new_path = format!("{}.d", file);
                if let Err(e) = fs::rename(file, &new_path) {
                    println!("[rust] Failed to rename {} to {}: {:?}", file, new_path, e);
                }
            }
            
            // Trigger refresh
            drop(m);
            return read_local_media(media);
        }
        Ok(s) => {
            on_progress(UiEvent::FfmpegOutput(format!("Error: mkvmerge failed with status {:?}", s)));
        }
        Err(e) => {
            on_progress(UiEvent::FfmpegOutput(format!("Error: failed to execute mkvmerge: {:?}", e)));
        }
    }

    vec![]
}

const CUT_SNAP_THRESHOLD_MS: u64 = 2000;
const CUT_MIN_GAP_MS: u64 = 250;

/// Segment boundaries derived from an interior cut-point list, e.g. `[a, b]` with a
/// `duration_ms` of `d` yields `[(0,a), (a,b), (b,d)]`.
fn compute_cut_segment_bounds(duration_ms: u64, cut_points_ms: &[u64]) -> Vec<(u64, u64)> {
    let mut bounds = Vec::with_capacity(cut_points_ms.len() + 1);
    let mut prev = 0u64;
    for &cp in cut_points_ms {
        bounds.push((prev, cp));
        prev = cp;
    }
    bounds.push((prev, duration_ms));
    bounds
}

/// Splits a stem like `"Title - Segment 1.2"` into `("Title", Some("1.2"))` so that re-cutting
/// an already-cut, unassigned segment nests the numbering (e.g. `"Title - Segment 1.2.3"`)
/// instead of stacking repeated `" - Segment N"` suffixes.
fn split_segment_suffix(stem: &str) -> (&str, Option<&str>) {
    const MARKER: &str = " - Segment ";
    if let Some(idx) = stem.rfind(MARKER) {
        let (base, rest) = (&stem[..idx], &stem[idx + MARKER.len()..]);
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return (base, Some(rest));
        }
    }
    (stem, None)
}

fn build_cut_segments(media: &crate::media::MediaState, session: &crate::media::CutSession) -> Vec<CutSegmentInfo> {
    compute_cut_segment_bounds(session.duration_ms, &session.cut_points_ms)
        .into_iter()
        .enumerate()
        .map(|(index, (start_ms, end_ms))| CutSegmentInfo {
            index,
            start_ms,
            end_ms,
            length_ms: end_ms - start_ms,
            assigned_label: session.assignments.get(&index).and_then(|id| media.get_mappable_text(id)),
        })
        .collect()
}

pub fn start_cut(media: &MediaState, title_id: FileBackedTitleId) -> Vec<UiEvent> {
    let media = unlock_media!(media);

    let Some(source_path) = media.get_file_backed_title_path(&title_id) else {
        println!("start_cut: title not found: {:?}", title_id);
        return vec![];
    };

    let Some(duration_secs) = probe_duration_seconds(&source_path) else {
        println!("start_cut: could not probe duration for {:?}", source_path);
        return vec![];
    };
    let duration_ms = (duration_secs * 1000.0) as u64;
    let chapters_ms = probe_chapters(&source_path);

    let session = crate::media::CutSession {
        title_id: title_id.clone(),
        source_path,
        duration_ms,
        chapters_ms: chapters_ms.clone(),
        cut_points_ms: vec![],
        assignments: std::collections::HashMap::new(),
    };

    let segments = build_cut_segments(&media, &session);
    *media.cut_session.borrow_mut() = Some(session);

    vec![
        UiEvent::CutSessionStarted { title_id: title_id.0, duration_ms, chapters_ms },
        UiEvent::SetCutSegments { segments },
    ]
}

pub fn add_cut_point(media: &MediaState, position_ms: u64) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut session_ref = media.cut_session.borrow_mut();
    let Some(session) = session_ref.as_mut() else { return vec![]; };

    // Snap to the nearest chapter within the threshold, if any.
    let mut snapped = position_ms;
    let mut best_dist = CUT_SNAP_THRESHOLD_MS + 1;
    for &c in &session.chapters_ms {
        let dist = c.abs_diff(position_ms);
        if dist < best_dist {
            best_dist = dist;
            snapped = c;
        }
    }
    if best_dist > CUT_SNAP_THRESHOLD_MS {
        snapped = position_ms;
    }

    // Reject degenerate points (too close to 0/duration/an existing cut point).
    if snapped < CUT_MIN_GAP_MS || snapped > session.duration_ms.saturating_sub(CUT_MIN_GAP_MS) {
        return vec![UiEvent::SetCutSegments { segments: build_cut_segments(&media, session) }];
    }
    if session.cut_points_ms.iter().any(|&p| p.abs_diff(snapped) < CUT_MIN_GAP_MS) {
        return vec![UiEvent::SetCutSegments { segments: build_cut_segments(&media, session) }];
    }

    // Insertion index = count of existing points strictly less than `snapped`.
    let ins = session.cut_points_ms.iter().filter(|&&p| p < snapped).count();

    // The segment being split (`ins`) had an assignment that's now ambiguous -- drop
    // it. Everything after it shifts up by one segment index.
    let mut new_assignments = std::collections::HashMap::new();
    for (idx, id) in session.assignments.drain() {
        if idx < ins {
            new_assignments.insert(idx, id);
        } else if idx > ins {
            new_assignments.insert(idx + 1, id);
        }
    }
    session.assignments = new_assignments;
    session.cut_points_ms.insert(ins, snapped);

    vec![UiEvent::SetCutSegments { segments: build_cut_segments(&media, session) }]
}

pub fn remove_cut_point(media: &MediaState, index: usize) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut session_ref = media.cut_session.borrow_mut();
    let Some(session) = session_ref.as_mut() else { return vec![]; };
    if index >= session.cut_points_ms.len() {
        return vec![];
    }

    session.cut_points_ms.remove(index);

    // Segments `index` and `index+1` merge into one segment at `index`. Drop both
    // sides' assignments (ambiguous which should win); shift everything after down by one.
    let mut new_assignments = std::collections::HashMap::new();
    for (idx, id) in session.assignments.drain() {
        if idx < index {
            new_assignments.insert(idx, id);
        } else if idx > index + 1 {
            new_assignments.insert(idx - 1, id);
        }
    }
    session.assignments = new_assignments;

    vec![UiEvent::SetCutSegments { segments: build_cut_segments(&media, session) }]
}

pub fn assign_cut_segment(media: &MediaState, segment_index: usize, to: MappableMediaId) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut session_ref = media.cut_session.borrow_mut();
    let Some(session) = session_ref.as_mut() else { return vec![]; };
    let n_segments = session.cut_points_ms.len() + 1;
    if segment_index >= n_segments {
        return vec![];
    }

    session.assignments.insert(segment_index, to);
    vec![UiEvent::SetCutSegments { segments: build_cut_segments(&media, session) }]
}

pub fn unassign_cut_segment(media: &MediaState, segment_index: usize) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    let mut session_ref = media.cut_session.borrow_mut();
    let Some(session) = session_ref.as_mut() else { return vec![]; };
    session.assignments.remove(&segment_index);
    vec![UiEvent::SetCutSegments { segments: build_cut_segments(&media, session) }]
}

pub fn cancel_cut(media: &MediaState) -> Vec<UiEvent> {
    let media = unlock_media!(media);
    *media.cut_session.borrow_mut() = None;
    vec![UiEvent::CutSessionEnded]
}

/// Runs the user's `${in}`/`${out}` ffmpeg template against a single trimmed segment of
/// `source_path`, writing directly to `dest_path`. Reuses the same `split_shell_command` +
/// substitution convention as `reencode_tv_episode`/`reencode_film_video`, but additionally
/// splices `-ss`/`-t` around the located `-i <input>` pair so only the segment is encoded.
fn run_ffmpeg_segment(
    source_path: &std::path::Path,
    dest_path: &std::path::Path,
    start_ms: u64,
    end_ms: u64,
    command_str: &str,
    on_progress: &impl Fn(UiEvent),
) -> Result<(), String> {
    let args = split_shell_command(command_str);
    if args.is_empty() {
        return Err("Empty ffmpeg command template".to_string());
    }

    let in_str = source_path.to_string_lossy().to_string();
    let out_str = dest_path.to_string_lossy().to_string();

    let substituted: Vec<String> = args.iter().map(|a| {
        a.replace("${in}", &in_str).replace("${out}", &out_str)
    }).collect();

    // Locate the exact "-i <in_str>" pair so -ss/-t can be spliced around it.
    let Some(j) = substituted.iter().position(|a| a == &in_str) else {
        return Err(format!("Could not find input path {:?} in substituted command", in_str));
    };
    if j == 0 || substituted[j - 1] != "-i" {
        return Err(format!(
            "Expected '-i' immediately before the input path (found {:?} instead); cannot splice -ss/-t into this template",
            if j > 0 { substituted[j - 1].as_str() } else { "<nothing>" }
        ));
    }

    let start_s = start_ms as f64 / 1000.0;
    let dur_s = (end_ms - start_ms) as f64 / 1000.0;

    let mut spliced: Vec<String> = Vec::with_capacity(substituted.len() + 4);
    spliced.extend_from_slice(&substituted[..j - 1]);
    spliced.push("-ss".to_string());
    spliced.push(format!("{:.3}", start_s));
    spliced.extend_from_slice(&substituted[j - 1..=j]);
    spliced.push("-t".to_string());
    spliced.push(format!("{:.3}", dur_s));
    spliced.extend_from_slice(&substituted[j + 1..]);

    // Ensure -stats/-y are present for progress reporting, matching reencode's convention.
    if spliced[0].contains("ffmpeg") {
        if !spliced.iter().any(|a| a == "-stats") {
            spliced.push("-stats".to_string());
        }
        if !spliced.iter().any(|a| a == "-y") {
            spliced.push("-y".to_string());
        }
    }

    if let Some(parent) = dest_path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return Err(format!("Could not create {:?}: {:?}", parent, e));
        }
    }

    let mut cmd = std::process::Command::new(&spliced[0]);
    for arg in &spliced[1..] {
        cmd.arg(arg);
    }

    println!("[rust] Executing cut segment: {:?}", cmd);

    match cmd.stderr(Stdio::piped()).spawn() {
        Ok(mut child) => {
            if let Some(stderr) = child.stderr.take() {
                handle_ffmpeg_progress(stderr, on_progress, Some(dur_s));
            }
            match child.wait() {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => {
                    let _ = fs::remove_file(dest_path);
                    Err(format!("ffmpeg exited with status {:?}", s))
                }
                Err(e) => {
                    let _ = fs::remove_file(dest_path);
                    Err(format!("failed to wait for ffmpeg: {:?}", e))
                }
            }
        }
        Err(e) => Err(format!("failed to spawn ffmpeg: {:?}", e)),
    }
}

/// Snapshots and clears the active cut session, encodes each segment (assigned segments go
/// straight to their show/film's canonical output path; unassigned segments get a plain new
/// file alongside the source), and rescans local media once at the end. The original combined
/// source is only retired (renamed to `.d`) if every segment succeeded, so a partial failure
/// leaves it intact for a retry.
pub fn process_cuts(media: &MediaState, command_str: String, on_progress: impl Fn(UiEvent)) -> Vec<UiEvent> {
    let session = {
        let m = unlock_media!(media);
        m.cut_session.borrow_mut().take()
    };
    let Some(session) = session else { return vec![]; };

    on_progress(UiEvent::CutSessionEnded);

    let bounds = compute_cut_segment_bounds(session.duration_ms, &session.cut_points_ms);
    let source_stem = session.source_path.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let (segment_base, segment_prefix) = split_segment_suffix(&source_stem);
    let segment_base = segment_base.to_string();
    let segment_prefix = segment_prefix.map(str::to_string);
    let lost_found_dir = {
        let m = unlock_media!(media);
        m.media_dir.join("Lost & Found")
    };
    if let Err(e) = fs::create_dir_all(&lost_found_dir) {
        on_progress(UiEvent::FfmpegOutput(format!("Error: failed to create {}: {:?}", lost_found_dir.display(), e)));
        return vec![];
    }

    let mut all_succeeded = true;
    let mut unassigned_counter = 0usize;
    let mut upload_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let total_segments = bounds.len();

    for (index, (start_ms, end_ms)) in bounds.into_iter().enumerate() {
        on_progress(UiEvent::CutSegmentStarted { index: index + 1, total: total_segments });

        let assignment = session.assignments.get(&index).cloned();

        // Second element, when present, is the show/film id to rsync after a successful encode.
        let dest: Option<(PathBuf, Option<String>)> = match &assignment {
            Some(MappableMediaId::TvEpisode(ep_id)) => {
                let m = unlock_media!(media);
                let info = {
                    let episodes = m.tv_show_episodes.borrow();
                    episodes.iter().find(|e| e.id == *ep_id)
                        .and_then(|e| m.tv_show_key(&e.show_id).map(|sk| (sk, e.file_stem(), e.show_id.0.clone())))
                };
                match info {
                    Some((show_key, series_key, show_id)) => {
                        Some((m.media_dir.join("output").join(show_key).join(format!("{}.mkv", series_key)), Some(show_id)))
                    }
                    None => {
                        on_progress(UiEvent::FfmpegOutput(format!("Error: could not resolve TV episode for segment {}", index)));
                        all_succeeded = false;
                        None
                    }
                }
            }
            Some(MappableMediaId::FilmVideo(fv_id)) => {
                let m = unlock_media!(media);
                let rel = m.film_videos.borrow().iter().find(|v| v.id == *fv_id)
                    .map(|v| (v.get_ideal_storage_path(), v.film_id.0.clone()));
                match rel {
                    Some((parts, film_id)) => {
                        let mut p = m.media_dir.join("output");
                        for part in parts { p = p.join(part); }
                        Some((p, Some(film_id)))
                    }
                    None => {
                        on_progress(UiEvent::FfmpegOutput(format!("Error: could not resolve film video for segment {}", index)));
                        all_succeeded = false;
                        None
                    }
                }
            }
            None => {
                unassigned_counter += 1;
                let label = match &segment_prefix {
                    Some(prefix) => format!("{}.{}", prefix, unassigned_counter),
                    None => unassigned_counter.to_string(),
                };
                Some((lost_found_dir.join(format!("{} - Segment {}.mkv", segment_base, label)), None))
            }
        };

        let Some((dest_path, upload_id)) = dest else { continue; };

        if dest_path.exists() {
            on_progress(UiEvent::FfmpegOutput(format!(
                "Error: destination already exists, skipping segment {}: {:?}", index, dest_path
            )));
            all_succeeded = false;
            continue;
        }

        on_progress(UiEvent::FfmpegOutput(format!("Cutting segment {} -> {:?}", index, dest_path)));

        if let Err(e) = run_ffmpeg_segment(&session.source_path, &dest_path, start_ms, end_ms, &command_str, &on_progress) {
            on_progress(UiEvent::FfmpegOutput(format!("Error: segment {} failed: {}", index, e)));
            all_succeeded = false;
        } else if let Some(id) = upload_id {
            upload_ids.insert(id);
        }
    }

    if !upload_ids.is_empty() {
        on_progress(UiEvent::CutUploadTargets { ids: upload_ids.into_iter().collect() });
    }

    if all_succeeded {
        let new_path = format!("{}.d", session.source_path.to_string_lossy());
        if let Err(e) = fs::rename(&session.source_path, &new_path) {
            println!("[rust] Failed to rename {:?} to {}: {:?}", session.source_path, new_path, e);
        }
    }

    read_local_media(media)
}
