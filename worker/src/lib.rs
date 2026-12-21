#[allow(static_mut_refs)]

mod media;
mod ui;
mod requests;
mod framematch;
pub mod tmdb;
pub mod convert;

// lib.rs
use std::ffi::{c_char, CStr, CString};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use crate::media::{MappableMediaId, FileBackedTitleId, MediaState, TvEpisodeId, FilmVideoId};
use crate::requests::IncomingRequest;
use crate::requests::IncomingRequest::*;
use crate::ui::UiEvent;

static SENDER: OnceLock<Mutex<Sender<IncomingRequest>>> = OnceLock::new();
static FFMPEG_SENDER: OnceLock<Mutex<Sender<IncomingRequest>>> = OnceLock::new();
static RSYNC_SENDER: OnceLock<Mutex<Sender<IncomingRequest>>> = OnceLock::new();
static COPY_SENDER: OnceLock<Mutex<Sender<IncomingRequest>>> = OnceLock::new();
static MEDIA: OnceLock<Mutex<MediaState>> = OnceLock::new();

// Recreate the C callback type in Rust
type MessageCallback = Option<unsafe extern "C" fn(usize, *const c_char)>;

fn cstr(str: *const c_char) -> String {
    let message = unsafe {
        CStr::from_ptr(str)
            .to_str()
    };

    match message {
        Ok(message) => message.to_owned(),
        Err(e) => {
            panic!("[rust] Malformed incoming message: {:?}", e);
        }
    }
}

macro_rules! push {
    ($cb: expr, $ptrd: expr, $e: expr) => {
        unsafe {
            let str = serde_json::to_string($e).unwrap();
            let str = CString::new(str).unwrap();
            $cb($ptrd, str.as_ptr());
        }
    };
}

#[unsafe(no_mangle)]
pub extern "C" fn start_rust_processing(ptrd: usize, media_dir: *const c_char, callback: MessageCallback) {
    // Check callback
    let Some(cb) = callback else {
        panic!("Callback not initialized. Background worker panic.");
    };

    // Create communication channel.
    let (send, recv) = channel();
    SENDER.set(Mutex::new(send)).unwrap();

    let (f_send, f_recv) = channel();
    FFMPEG_SENDER.set(Mutex::new(f_send)).unwrap();

    let (r_send, r_recv) = channel();
    RSYNC_SENDER.set(Mutex::new(r_send)).unwrap();

    let (c_send, c_recv) = channel();
    COPY_SENDER.set(Mutex::new(c_send)).unwrap();

    // Initial set up
    let media_dir = cstr(media_dir);
    let path = PathBuf::from_str(&media_dir).unwrap();
    MEDIA.set(Mutex::new(MediaState::new(path))).unwrap();

    // Spawn a new background thread for general requests
    thread::spawn(move || {
        push!(cb, ptrd, &UiEvent::WorkerReady);

        loop {
            let message = match recv.recv() {
                Ok(message) => message,
                Err(x) => panic!("Receiver error. Background worker panic. RecvError: {:?}", x),
            };

            // TODO: I shouldn't have to clone this message everywhere. Serializing to JSON doesn't take ownership.
            //       The problem is the CommandStarted struct takes ownership.
            push!(cb, ptrd, &UiEvent::CommandStarted(message.clone()));

            // Process `message`
            // A panic in one request shouldn't take the worker down with it.
            let events = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match message.clone() {
                PerformInitialLoad => requests::read_local_media(&MEDIA),
                FileInventory => requests::file_inventory(&MEDIA),
                DeleteInventoryFile(id) => requests::delete_inventory_file(&MEDIA, id),
                DetectFormats => requests::detect_formats(&MEDIA),
                MapMedia(from, to) => requests::map_media(&MEDIA, from, to),
                LookupFilm(tmdb_id, tmdb_api_key, skip_special_features) => requests::lookup_film(&MEDIA, tmdb_id, tmdb_api_key, skip_special_features),
                LookupTmdb(tmdb_id, tmdb_api_key, skip_season_0, skip_special_features) => requests::lookup_tmdb(&MEDIA, tmdb_id, tmdb_api_key, skip_season_0, skip_special_features),
                LookupTv(tmdb_id, tmdb_api_key, skip_season_0) => requests::lookup_tv(&MEDIA, tmdb_id, tmdb_api_key, skip_season_0),
                ConfirmPlay(id) => requests::confirm_play(&MEDIA, id),
                DeleteTvShow(id) => requests::delete_tv_show(&MEDIA, id),
                DeleteTvSeason(id, season) => requests::delete_tv_season(&MEDIA, id, season),
                DeleteFilm(id) => requests::delete_film(&MEDIA, id),
                DeleteFilmVideo(id) => requests::delete_film_video(&MEDIA, id),
                DeleteFilmSpecialFeatures(id) => requests::delete_film_special_features(&MEDIA, id),
                DeleteTitle(id) => requests::delete_title(&MEDIA, id),
                UndeleteTitle(id) => requests::undelete_title(&MEDIA, id),
                Unidentify(id) => requests::unidentify_tv_episode(&MEDIA, id),
                CombineWithNext(id) => requests::combine_with_next(&MEDIA, id),
                UnidentifyFilm(id) => requests::unidentify_film_video(&MEDIA, id),
                CollectGarbage => requests::collect_garbage(&MEDIA),
                RestoreOriginal(id) => requests::restore_original(&MEDIA, id),
                MatchScan(id, command) => requests::match_scan(&MEDIA, id, command, |e| push!(cb, ptrd, &e)),
                BulkMatchScan(folder, command) => requests::bulk_match_scan(&MEDIA, folder, command, |e| push!(cb, ptrd, &e)),
                FetchTmdbStill(id) => requests::fetch_tmdb_still(&MEDIA, id),
                FetchMkvInfo(path) => requests::fetch_mkv_info(&MEDIA, path),
                AddToStitch(path) => requests::add_to_stitch(&MEDIA, path),
                RemoveFromStitch(index) => requests::remove_from_stitch(&MEDIA, index),
                ReorderStitch(from, to) => requests::reorder_stitch(&MEDIA, from, to),
                ClearStitch => requests::clear_stitch(&MEDIA),
                StartCut(title_id) => requests::start_cut(&MEDIA, title_id),
                AddCutPoint(position_ms) => requests::add_cut_point(&MEDIA, position_ms),
                RemoveCutPoint(index) => requests::remove_cut_point(&MEDIA, index),
                AssignCutSegment(index, to) => requests::assign_cut_segment(&MEDIA, index, to),
                UnassignCutSegment(index) => requests::unassign_cut_segment(&MEDIA, index),
                CancelCut => requests::cancel_cut(&MEDIA),
                _ => vec![],
            })).unwrap_or_else(|panic| {
                let detail = panic.downcast_ref::<String>().cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown error".to_owned());
                println!("[rust] request panicked: {}", detail);
                vec![UiEvent::ShowError { message: format!("That request failed unexpectedly: {}", detail) }]
            });

            // It'd be nice to send batches of up to ~20 messages in a JSON array.
            for event in events {
                push!(cb, ptrd, &event);
            }

            push!(cb, ptrd, &UiEvent::CommandCompleted(message));
        }
    });

    // Spawn a new background thread for rsync requests
    thread::spawn(move || {
        loop {
            let message = match r_recv.recv() {
                Ok(message) => message,
                Err(x) => panic!("Rsync receiver error. Background worker panic. RecvError: {:?}", x),
            };

            push!(cb, ptrd, &UiEvent::CommandStarted(message.clone()));

            // Process `message`
            let events = match message.clone() {
                RsyncRequest(id, tv_loc, movie_loc) => requests::rsync_show(&MEDIA, id, tv_loc, movie_loc, |e| push!(cb, ptrd, &e)),
                RsyncFromNasRequest(id, tv_loc, movie_loc) => requests::rsync_from_nas(&MEDIA, id, tv_loc, movie_loc, |e| push!(cb, ptrd, &e)),
                _ => vec![],
            };

            for event in events {
                push!(cb, ptrd, &event);
            }

            push!(cb, ptrd, &UiEvent::CommandCompleted(message));
        }
    });

    // Spawn a new background thread for USB copy / import requests. These can run for
    // 20+ minutes, and the general thread has to stay free for fast ops like TMDB lookups.
    thread::spawn(move || {
        loop {
            let message = match c_recv.recv() {
                Ok(message) => message,
                Err(x) => panic!("Copy receiver error. Background worker panic. RecvError: {:?}", x),
            };

            push!(cb, ptrd, &UiEvent::CommandStarted(message.clone()));

            // Process `message`
            let events = match message.clone() {
                CopyFromUsb(delete_source) => requests::copy_from_usb(&MEDIA, delete_source, |e| push!(cb, ptrd, &e)),
                ImportPath(path) => requests::import_path(&MEDIA, path, |e| push!(cb, ptrd, &e)),
                _ => vec![],
            };

            for event in events {
                push!(cb, ptrd, &event);
            }

            push!(cb, ptrd, &UiEvent::CommandCompleted(message));
        }
    });

    // Spawn a new background thread for ffmpeg requests
    thread::spawn(move || {
        loop {
            let message = match f_recv.recv() {
                Ok(message) => message,
                Err(x) => panic!("FFmpeg receiver error. Background worker panic. RecvError: {:?}", x),
            };

            push!(cb, ptrd, &UiEvent::CommandStarted(message.clone()));

            // Process `message`
            let events = match message.clone() {
                ReencodeRequest(id, command, mkvmerge_enabled, mkvmerge_command) => requests::reencode_tv_episode(&MEDIA, id, command, mkvmerge_enabled, mkvmerge_command, |e| push!(cb, ptrd, &e)),
                ReencodeFilmRequest(id, command, mkvmerge_enabled, mkvmerge_command) => requests::reencode_film_video(&MEDIA, id, command, mkvmerge_enabled, mkvmerge_command, |e| push!(cb, ptrd, &e)),
                PortableEncodeRequest(id) => requests::portable_encode(&MEDIA, id, |e| push!(cb, ptrd, &e)),
                PerformStitch => requests::perform_stitch(&MEDIA, |e| push!(cb, ptrd, &e)),
                ProcessCuts(command) => requests::process_cuts(&MEDIA, command, |e| push!(cb, ptrd, &e)),
                _ => vec![],
            };

            for event in events {
                push!(cb, ptrd, &event);
            }

            push!(cb, ptrd, &UiEvent::CommandCompleted(message));
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn initial_load() {
    println!("[rust] initial_load called");

    SENDER.get().map(|s| s.lock().unwrap().send(PerformInitialLoad));
}

#[unsafe(no_mangle)]
pub extern "C" fn detect_formats() {
    println!("[rust] detect_formats called");

    SENDER.get().map(|s| s.lock().unwrap().send(DetectFormats));
}

#[unsafe(no_mangle)]
pub extern "C" fn delete_inventory_file(id: *const c_char) {
    println!("[rust] delete_inventory_file called");

    let id = FileBackedTitleId(cstr(id));
    SENDER.get().map(|s| s.lock().unwrap().send(DeleteInventoryFile(id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn file_inventory() {
    println!("[rust] file_inventory called");

    SENDER.get().map(|s| s.lock().unwrap().send(FileInventory));
}

#[unsafe(no_mangle)]
pub extern "C" fn map_tv_episode(title_id: *const c_char, media_id: *const c_char) {
    println!("[rust] map_tv_episode called");

    let title_id = FileBackedTitleId(cstr(title_id));
    let media_id = MappableMediaId::TvEpisode(TvEpisodeId(cstr(media_id)));

    SENDER.get().map(|s| s.lock().unwrap().send(MapMedia(title_id, media_id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn map_film_video(title_id: *const c_char, media_id: *const c_char) {
    println!("[rust] map_film_video called");

    let title_id = FileBackedTitleId(cstr(title_id));
    let media_id = MappableMediaId::FilmVideo(FilmVideoId(cstr(media_id)));

    SENDER.get().map(|s| s.lock().unwrap().send(MapMedia(title_id, media_id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn lookup_film(tmdb_id: *const c_char, tmdb_api_key: *const c_char, skip_special_features: bool) {
    println!("[rust] lookup_film called");

    let tmdb_id = cstr(tmdb_id);
    let tmdb_api_key = cstr(tmdb_api_key);

    let tmdb_api_key = if tmdb_api_key.is_empty() {
        None
    } else {
        Some(tmdb_api_key)
    };

    SENDER.get().map(|s| s.lock().unwrap().send(LookupFilm(tmdb_id, tmdb_api_key, skip_special_features)));
}

#[unsafe(no_mangle)]
pub extern "C" fn lookup_tmdb(tmdb_id: *const c_char, tmdb_api_key: *const c_char, skip_season_0: bool, skip_special_features: bool) {
    println!("[rust] lookup_tmdb called");

    let tmdb_id = cstr(tmdb_id);
    let tmdb_api_key = cstr(tmdb_api_key);
    let tmdb_api_key = if tmdb_api_key.is_empty() { None } else { Some(tmdb_api_key) };

    SENDER.get().map(|s| s.lock().unwrap().send(LookupTmdb(tmdb_id, tmdb_api_key, skip_season_0, skip_special_features)));
}

#[unsafe(no_mangle)]
pub extern "C" fn lookup_tv(tmdb_id: *const c_char, tmdb_api_key: *const c_char, skip_season_0: bool) {
    println!("[rust] lookup_tv called");

    let tmdb_id = cstr(tmdb_id);
    let tmdb_api_key = cstr(tmdb_api_key);

    let tmdb_api_key = if tmdb_api_key.is_empty() {
        None
    } else {
        Some(tmdb_api_key)
    };

    SENDER.get().map(|s| s.lock().unwrap().send(LookupTv(tmdb_id, tmdb_api_key, skip_season_0)));
}

#[unsafe(no_mangle)]
pub extern "C" fn rsync_show(show_id: *const c_char, tv_location: *const c_char, movie_location: *const c_char) {
    println!("[rust] rsync_show called");

    let show_id = cstr(show_id);
    let tv_location = cstr(tv_location);
    let movie_location = cstr(movie_location);

    RSYNC_SENDER.get().map(|s| s.lock().unwrap().send(RsyncRequest(show_id, tv_location, movie_location)));
}

#[unsafe(no_mangle)]
pub extern "C" fn rsync_from_nas(show_id: *const c_char, tv_location: *const c_char, movie_location: *const c_char) {
    println!("[rust] rsync_from_nas called");

    let show_id = cstr(show_id);
    let tv_location = cstr(tv_location);
    let movie_location = cstr(movie_location);

    RSYNC_SENDER.get().map(|s| s.lock().unwrap().send(RsyncFromNasRequest(show_id, tv_location, movie_location)));
}

#[unsafe(no_mangle)]
pub extern "C" fn confirm_tv_episode_plays(id: *const c_char) {
    println!("[rust] confirm_tv_episode_plays called");

    let id = MappableMediaId::TvEpisode(TvEpisodeId(cstr(id)));

    SENDER.get().map(|s| s.lock().unwrap().send(ConfirmPlay(id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn confirm_film_video_plays(id: *const c_char) {
    println!("[rust] confirm_film_video_plays called");

    let id = MappableMediaId::FilmVideo(FilmVideoId(cstr(id)));

    SENDER.get().map(|s| s.lock().unwrap().send(ConfirmPlay(id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn delete_tv_show(show_id: *const c_char) {
    println!("[rust] delete_tv_show called");

    let show_id = cstr(show_id);

    SENDER.get().map(|s| s.lock().unwrap().send(DeleteTvShow(show_id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn delete_tv_season(show_id: *const c_char, season_number: usize) {
    println!("[rust] delete_tv_season called");

    let show_id = cstr(show_id);

    SENDER.get().map(|s| s.lock().unwrap().send(DeleteTvSeason(show_id, season_number)));
}

#[unsafe(no_mangle)]
pub extern "C" fn delete_film(film_id: *const c_char) {
    println!("[rust] delete_film called");

    let film_id = cstr(film_id);

    SENDER.get().map(|s| s.lock().unwrap().send(DeleteFilm(film_id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn delete_film_special_features(film_id: *const c_char) {
    println!("[rust] delete_film_special_features called");

    let film_id = cstr(film_id);

    SENDER.get().map(|s| s.lock().unwrap().send(DeleteFilmSpecialFeatures(film_id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn delete_film_video(video_id: *const c_char) {
    println!("[rust] delete_film_video called");

    let video_id = cstr(video_id);

    SENDER.get().map(|s| s.lock().unwrap().send(DeleteFilmVideo(video_id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn unidentify_film_video(id: *const c_char) {
    println!("[rust] unidentify_film_video called");

    let id = FilmVideoId(cstr(id));

    SENDER.get().map(|s| s.lock().unwrap().send(UnidentifyFilm(id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn reencode_film_video(id: *const c_char, command: *const c_char, mkvmerge_enabled: bool, mkvmerge_command: *const c_char) {
    println!("[rust] reencode_film_video called");

    let id = FilmVideoId(cstr(id));
    let command = cstr(command);
    let mkvmerge_command = cstr(mkvmerge_command);

    FFMPEG_SENDER.get().map(|s| s.lock().unwrap().send(ReencodeFilmRequest(id, command, mkvmerge_enabled, mkvmerge_command)));
}

#[unsafe(no_mangle)]
pub extern "C" fn unidentify_tv_episode(id: *const c_char) {
    println!("[rust] unidentify_tv_episode called");

    let id = TvEpisodeId(cstr(id));

    SENDER.get().map(|s| s.lock().unwrap().send(Unidentify(id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn combine_tv_episode_with_next(id: *const c_char) {
    println!("[rust] combine_tv_episode_with_next called");

    let id = TvEpisodeId(cstr(id));

    SENDER.get().map(|s| s.lock().unwrap().send(CombineWithNext(id)));
}

/// Returns the series key (e.g. `S01E03`) of the episode that "Combine with Next" would
/// absorb into this episode's file, or null if it can't be combined (no file, last
/// episode of the season, or the next episode has its own file).
#[unsafe(no_mangle)]
pub extern "C" fn get_combine_next_series_key(id: *const c_char) -> *mut c_char {
    let id = TvEpisodeId(cstr(id));
    let media = MEDIA.get().unwrap().lock().unwrap();

    match media.get_combine_target(&id) {
        Ok(target) => CString::new(target.next_series_key).expect("CString::new failed").into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn match_scan(id: *const c_char, command: *const c_char) {
    println!("[rust] match_scan called");

    let id = FileBackedTitleId(cstr(id));
    let command = cstr(command);

    SENDER.get().map(|s| s.lock().unwrap().send(MatchScan(id, command)));
}

#[unsafe(no_mangle)]
pub extern "C" fn bulk_match_scan(folder: *const c_char, command: *const c_char) {
    println!("[rust] bulk_match_scan called");

    let folder = cstr(folder);
    let command = cstr(command);

    SENDER.get().map(|s| s.lock().unwrap().send(BulkMatchScan(folder, command)));
}

#[unsafe(no_mangle)]
pub extern "C" fn fetch_tmdb_still(id: *const c_char, is_tv: bool) {
    println!("[rust] fetch_tmdb_still called");

    let id_str = cstr(id);
    let id = if is_tv {
        MappableMediaId::TvEpisode(TvEpisodeId(id_str))
    } else {
        MappableMediaId::FilmVideo(FilmVideoId(id_str))
    };

    SENDER.get().map(|s| s.lock().unwrap().send(FetchTmdbStill(id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn fetch_mkv_info(path: *const c_char) {
    println!("[rust] fetch_mkv_info called");

    let path = cstr(path);

    SENDER.get().map(|s| s.lock().unwrap().send(FetchMkvInfo(path)));
}

#[unsafe(no_mangle)]
pub extern "C" fn copy_from_usb(delete_source: bool) {
    println!("[rust] copy_from_usb called");
    COPY_SENDER.get().map(|s| s.lock().unwrap().send(CopyFromUsb(delete_source)));
}

#[unsafe(no_mangle)]
pub extern "C" fn import_path(path: *const c_char) {
    let path = cstr(path);
    println!("[rust] import_path called with {}", path);
    COPY_SENDER.get().map(|s| s.lock().unwrap().send(ImportPath(path)));
}

/// Synchronous, lock-free probe of whatever's currently plugged in, meant to be
/// polled from the UI to drive the "Copy from USB" button's enabled state without
/// going through the request queue. Returns a JSON-encoded `UsbStatus`.
#[unsafe(no_mangle)]
pub extern "C" fn usb_status() -> *mut c_char {
    let status = requests::usb_status();
    let json = serde_json::to_string(&status).unwrap();
    CString::new(json).unwrap().into_raw()
}

#[unsafe(no_mangle)]
pub extern "C" fn add_to_stitch(path: *const c_char) {
    let path = cstr(path);
    SENDER.get().map(|s| s.lock().unwrap().send(AddToStitch(path)));
}

#[unsafe(no_mangle)]
pub extern "C" fn remove_from_stitch(index: usize) {
    SENDER.get().map(|s| s.lock().unwrap().send(RemoveFromStitch(index)));
}

#[unsafe(no_mangle)]
pub extern "C" fn reorder_stitch(from: usize, to: usize) {
    SENDER.get().map(|s| s.lock().unwrap().send(ReorderStitch(from, to)));
}

#[unsafe(no_mangle)]
pub extern "C" fn clear_stitch() {
    SENDER.get().map(|s| s.lock().unwrap().send(ClearStitch));
}

#[unsafe(no_mangle)]
pub extern "C" fn perform_stitch() {
    FFMPEG_SENDER.get().map(|s| s.lock().unwrap().send(PerformStitch));
}

#[unsafe(no_mangle)]
pub extern "C" fn start_cut(title_id: *const c_char) {
    let title_id = FileBackedTitleId(cstr(title_id));
    SENDER.get().map(|s| s.lock().unwrap().send(StartCut(title_id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn add_cut_point(position_ms: u64) {
    SENDER.get().map(|s| s.lock().unwrap().send(AddCutPoint(position_ms)));
}

#[unsafe(no_mangle)]
pub extern "C" fn remove_cut_point(index: usize) {
    SENDER.get().map(|s| s.lock().unwrap().send(RemoveCutPoint(index)));
}

#[unsafe(no_mangle)]
pub extern "C" fn assign_cut_segment(segment_index: usize, media_id: *const c_char, is_tv: bool) {
    let id_str = cstr(media_id);
    let to = if is_tv {
        MappableMediaId::TvEpisode(TvEpisodeId(id_str))
    } else {
        MappableMediaId::FilmVideo(FilmVideoId(id_str))
    };
    SENDER.get().map(|s| s.lock().unwrap().send(AssignCutSegment(segment_index, to)));
}

#[unsafe(no_mangle)]
pub extern "C" fn unassign_cut_segment(segment_index: usize) {
    SENDER.get().map(|s| s.lock().unwrap().send(UnassignCutSegment(segment_index)));
}

#[unsafe(no_mangle)]
pub extern "C" fn cancel_cut() {
    SENDER.get().map(|s| s.lock().unwrap().send(CancelCut));
}

#[unsafe(no_mangle)]
pub extern "C" fn process_cuts(command: *const c_char) {
    let command = cstr(command);
    FFMPEG_SENDER.get().map(|s| s.lock().unwrap().send(ProcessCuts(command)));
}

#[unsafe(no_mangle)]
pub extern "C" fn reencode_tv_episode(id: *const c_char, command: *const c_char, mkvmerge_enabled: bool, mkvmerge_command: *const c_char) {
    println!("[rust] reencode_tv_episode called");

    let id = TvEpisodeId(cstr(id));
    let command = cstr(command);
    let mkvmerge_command = cstr(mkvmerge_command);

    FFMPEG_SENDER.get().map(|s| s.lock().unwrap().send(ReencodeRequest(id, command, mkvmerge_enabled, mkvmerge_command)));
}

/// Returns the filename for a given id.
#[unsafe(no_mangle)]
pub extern "C" fn get_filename_for_title_id(title_id: *const c_char) -> *mut c_char {
    let media = MEDIA.get().unwrap().lock().unwrap();
    let title_id = FileBackedTitleId(cstr(title_id));
    let Some(path) = media.get_file_backed_title_path(&title_id) else {
        return CString::new("").expect("CString::new failed").into_raw();
    };

    let rust_string = path.as_os_str().to_str().unwrap().to_owned();
    let c_string = CString::new(rust_string).expect("CString::new failed");
    c_string.into_raw()
}

/// Returns the filename for a given tv episode id.
#[unsafe(no_mangle)]
pub extern "C" fn get_filename_for_tv_episode_id(id: *const c_char) -> *mut c_char {
    let id = TvEpisodeId(cstr(id));
    let media = MEDIA.get().unwrap().lock().unwrap();

    let path = media.get_title_id_for_mappable(&MappableMediaId::TvEpisode(id))
        .and_then(|tid| media.get_file_backed_title_path(&tid));

    match path {
        Some(path) => {
            let rust_string = path.to_string_lossy().to_string();
            let c_string = CString::new(rust_string).expect("CString::new failed");
            c_string.into_raw()
        }
        None => std::ptr::null_mut(),
    }
}

/// Returns the filename for a given film video id.
#[unsafe(no_mangle)]
pub extern "C" fn get_filename_for_film_video_id(id: *const c_char) -> *mut c_char {
    let id = FilmVideoId(cstr(id));
    let media = MEDIA.get().unwrap().lock().unwrap();

    let path = media.get_title_id_for_mappable(&MappableMediaId::FilmVideo(id))
        .and_then(|tid| media.get_file_backed_title_path(&tid));

    match path {
        Some(path) => {
            let rust_string = path.to_string_lossy().to_string();
            let c_string = CString::new(rust_string).expect("CString::new failed");
            c_string.into_raw()
        }
        None => std::ptr::null_mut(),
    }
}

/// Frees the C string allocated in rust land.
///
/// # Safety
/// This function must be called with a valid pointer previously returned by a Rust FFI function
/// and only once for a given pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }

    // Take ownership back from C++ and drop the CString to deallocate memory
    unsafe {
        drop(CString::from_raw(ptr));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn delete_title(title_id: *const c_char) {
    println!("[rust] delete_title called");

    let title_id = FileBackedTitleId(cstr(title_id));

    SENDER.get().map(|s| s.lock().unwrap().send(DeleteTitle(title_id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn has_original_for_tv_episode(id: *const c_char) -> bool {
    let media = match MEDIA.get().unwrap().lock() {
        Ok(m) => m,
        Err(_) => return false,
    };
    let id = MappableMediaId::TvEpisode(TvEpisodeId(cstr(id)));
    media.has_original(&id)
}

#[unsafe(no_mangle)]
pub extern "C" fn has_original_for_film_video(id: *const c_char) -> bool {
    let media = match MEDIA.get().unwrap().lock() {
        Ok(m) => m,
        Err(_) => return false,
    };
    let id = MappableMediaId::FilmVideo(FilmVideoId(cstr(id)));
    media.has_original(&id)
}

#[unsafe(no_mangle)]
pub extern "C" fn restore_original_for_tv_episode(id: *const c_char) {
    let id = MappableMediaId::TvEpisode(TvEpisodeId(cstr(id)));
    SENDER.get().map(|s| s.lock().unwrap().send(RestoreOriginal(id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn restore_original_for_film_video(id: *const c_char) {
    let id = MappableMediaId::FilmVideo(FilmVideoId(cstr(id)));
    SENDER.get().map(|s| s.lock().unwrap().send(RestoreOriginal(id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn undelete_title(title_id: *const c_char) {
    println!("[rust] undelete_title called");

    let title_id = FileBackedTitleId(cstr(title_id));

    SENDER.get().map(|s| s.lock().unwrap().send(UndeleteTitle(title_id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn collect_garbage() {
    println!("[rust] collect_garbage called");

    SENDER.get().map(|s| s.lock().unwrap().send(CollectGarbage));
}

#[unsafe(no_mangle)]
pub extern "C" fn portable_encode(id: *const c_char) {
    println!("[rust] portable_encode called");

    let id = cstr(id);

    FFMPEG_SENDER.get().map(|s| s.lock().unwrap().send(PortableEncodeRequest(id)));
}

#[unsafe(no_mangle)]
pub extern "C" fn has_portable_for_tv_episode(id: *const c_char) -> bool {
    let media = match MEDIA.get().unwrap().lock() {
        Ok(m) => m,
        Err(_) => return false,
    };
    let id = MappableMediaId::TvEpisode(TvEpisodeId(cstr(id)));
    media.has_portable(&id)
}

#[unsafe(no_mangle)]
pub extern "C" fn has_portable_for_film_video(id: *const c_char) -> bool {
    let media = match MEDIA.get().unwrap().lock() {
        Ok(m) => m,
        Err(_) => return false,
    };
    let id = MappableMediaId::FilmVideo(FilmVideoId(cstr(id)));
    media.has_portable(&id)
}
