use serde::Serialize;
use crate::media::{MappableMediaId, FileBackedTitleId, MediaState, TvEpisodeId, FilmVideoId, FilmVideo, TvShowEpisode};
use crate::requests::IncomingRequest;
use crate::ui::TreeItemChange::Update;

#[derive(Serialize, Clone, Copy)]
pub enum Tree {
    Files,
    TvShows,
    Films,
}

/// What a row is doing, as far as the user cares. Drives the row's styling in the UI.
#[derive(Serialize, Clone, Copy, PartialEq)]
pub enum ItemStatus {
    /// Nothing on disk yet (metadata only), or an unremarkable file.
    Idle,
    /// An encoded file exists on disk.
    OnDisk,
    /// The file exists and its playback has been confirmed.
    Confirmed,
    /// Files tree: leftover that is safe to garbage-collect.
    Garbage,
    /// Files tree: `.d`-marked leftover awaiting deletion.
    Condemned,
}

/// The descriptive part of a row: a one-line title and a sub-line of small details.
#[derive(Serialize, Clone)]
pub(crate) struct RowLabel {
    pub(crate) title: String,
    /// Episode number ("E02") for TV, or the extra's kind ("Trailer") for films.
    pub(crate) tag: Option<String>,
    /// Show the DVD / BD / 4K badge strip on this row.
    pub(crate) show_formats: bool,
    /// Which badge this row's own file corresponds to, if any.
    pub(crate) format: Option<String>,
    /// Rows sharing a group under one parent are editions of the same thing and are shown
    /// as a single line in the UI.
    pub(crate) group: Option<String>,
}

impl RowLabel {
    pub(crate) fn plain(title: impl Into<String>) -> Self {
        RowLabel { title: title.into(), tag: None, show_formats: false, format: None, group: None }
    }

    pub(crate) fn episode(episode: &TvShowEpisode) -> Self {
        RowLabel {
            title: episode.name.clone(),
            tag: Some(episode.series_key.clone()),
            show_formats: true,
            format: episode.version.clone(),
            group: Some(episode.tmdb_id.to_string()),
        }
    }

    pub(crate) fn film_video(video: &FilmVideo) -> Self {
        if video.ty == "FeaturePresentation" {
            RowLabel {
                title: "Feature Presentation".to_owned(),
                tag: None,
                show_formats: true,
                format: video.version.clone(),
                group: Some(video.film_id.0.clone()),
            }
        } else {
            RowLabel { title: video.name.clone(), tag: Some(video.ty.clone()), show_formats: false, format: None, group: None }
        }
    }
}

#[derive(Serialize)]
pub(crate) struct TreeItem {
    pub(crate) id: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) parent_text: String,
    #[serde(flatten)]
    pub(crate) label: RowLabel,
    pub(crate) status: ItemStatus,
}

#[derive(Serialize)]
pub enum TreeItemChange {
    Update { status: ItemStatus },
}

#[derive(Serialize)]
pub struct MatchResult {
    pub diff: u32,
    pub position_ms: u64,
}

#[derive(Serialize)]
pub enum UiEvent {
    AddTreeItem {
        tree: Tree,
        item: TreeItem,
        after: Option<String>,
    },
    RemoveTreeItemById {
        tree: Tree,
        id: String,
    },
    ChangeTreeItem {
        tree: Tree,
        id: String,
        change: TreeItemChange,
    },
    ChangeGarbageSize {
        size: u64,
    },
    ShowError {
        message: String,
    },
    ClearTrees,
    WorkerReady,
    RecalledConfirmedTmdbApiKey,
    CommandStarted(IncomingRequest),
    CommandCompleted(IncomingRequest),
    FfmpegOutput(String),
    RsyncOutput(String),
    CopyOutput(String),
    SelectTreeItem {
        tree: Tree,
        id: String,
    },
    SeekPlayer {
        position_ms: u64,
    },
    MatchResults {
        tree: Tree,
        results: std::collections::HashMap<String, MatchResult>,
    },
    SetTmdbStill {
        path: String,
    },
    SetMetadata {
        metadata: MediaMetadata,
    },
    SetMkvTracks {
        tracks: Vec<MkvTrack>,
    },
    SetStitchList {
        files: Vec<String>,
    },
    CutSessionStarted {
        title_id: String,
        duration_ms: u64,
        chapters_ms: Vec<u64>,
    },
    CutSessionEnded,
    SetCutSegments {
        segments: Vec<CutSegmentInfo>,
    },
    CutSegmentStarted {
        index: usize,
        total: usize,
    },
    /// Identified files that have no DVD / Blu-ray / 4K edition yet.
    /// A TMDB ID turned out to be both a film and a TV show; the user picks which to import.
    ChooseTmdbMatch {
        tmdb_id: String,
        film: crate::tmdb::TmdbPreview,
        tv: crate::tmdb::TmdbPreview,
        skip_season_0: bool,
        skip_special_features: bool,
    },
    /// Every file under the media directory, for the File Inventory dialog.
    FileInventory {
        entries: Vec<InventoryEntry>,
    },
    InventoryFileDeleted {
        id: String,
    },
    UnformattedTitles {
        count: usize,
    },
    FormatDetectionFinished {
        renamed: usize,
        skipped: usize,
    },
    CutUploadTargets {
        ids: Vec<String>,
    },
}

#[derive(Serialize)]
pub struct InventoryEntry {
    pub id: String,
    /// Relative to the media directory.
    pub path: String,
    pub size: u64,
    /// Garbage collection would delete this file.
    pub collectable: bool,
}

#[derive(Serialize)]
pub struct CutSegmentInfo {
    pub index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub length_ms: u64,
    pub assigned_label: Option<String>,
}

#[derive(Serialize)]
pub struct MediaMetadata {
    pub title: String,
    pub overview: String,
    pub language: String,
    pub release_date: String,
    pub runtime: String,
}

#[derive(Serialize)]
pub struct MkvTrack {
    pub id: u64,
    pub type_: String,
    pub codec: String,
    pub language: String,
    pub name: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
    pub is_commentary: bool,
    pub profile: Option<String>,
    pub bitrate: Option<String>,
}

enum Mode {
    Tv,
    Film,
}

/// The files tree is a 2-layer tree view that shows disks > titles, e.g. Rush Hour 2 > JB1_t00.
/// Mapped media shouldn't appear in the media tree but rather a colored entry on the media tree.
pub fn build_files_tree(state: &MediaState) -> Vec<UiEvent> {
    let confirmed = state.confirmed_plays.borrow();
    state.file_backed_titles().iter().filter(|n| !n.is_mapped() && !state.is_in_originals_dir(n.path())).map(|file| {
        let status = if file.marked_for_deletion(&confirmed, &state.media_dir) {
            if file.file_name.contains(".d") { ItemStatus::Condemned } else { ItemStatus::Garbage }
        } else {
            ItemStatus::Idle
        };

        UiEvent::AddTreeItem {
            tree: Tree::Files,
            item: TreeItem {
                id: file.id().to_owned(),
                parent_id: None,
                parent_text: file.collection().to_owned(),
                label: RowLabel::plain(file.name()),
                status,
            },
            after: None,
        }
    }).collect()
}

pub fn build_tv_shows_tree(state: &MediaState) -> Vec<UiEvent> {
    state.tv_show_episodes().iter().map(|episode| {
        let id = MappableMediaId::TvEpisode(episode.id.clone());
        let status = mappable_status(state, &id);

        UiEvent::AddTreeItem {
            tree: Tree::TvShows,
            item: TreeItem {
                id: episode.id().to_owned(),
                parent_id: Some(episode.show_id.0.clone()),
                parent_text: episode.show_name.clone(),
                label: RowLabel::episode(episode),
                status,
            },
            after: None,
        }
    }).collect()
}

pub fn build_films_tree(state: &MediaState) -> Vec<UiEvent> {
    state.film_videos().iter().map(|film| {
        let id = MappableMediaId::FilmVideo(film.id.clone());
        let status = mappable_status(state, &id);

        UiEvent::AddTreeItem {
            tree: Tree::Films,
            item: TreeItem {
                id: film.id().to_owned(),
                parent_id: Some(film.film_id.0.clone()),
                parent_text: film.film_name.clone(),
                label: RowLabel::film_video(film),
                status,
            },
            after: None,
        }
    }).collect()
}

pub fn get_garbage_size(state: &MediaState) -> UiEvent {
    let confirmed = state.confirmed_plays.borrow();
    UiEvent::ChangeGarbageSize {
        size: state.file_backed_titles().iter()
            .filter(|t| t.marked_for_deletion(&confirmed, &state.media_dir))
            .fold(0u64, |t, a| t + a.size())
    }
}

/// Status of a TV episode or film video, from what's on disk.
fn mappable_status(state: &MediaState, id: &MappableMediaId) -> ItemStatus {
    if state.is_confirmed_play(id) {
        ItemStatus::Confirmed
    } else if state.is_on_disk(id) {
        ItemStatus::OnDisk
    } else {
        ItemStatus::Idle
    }
}

pub fn get_tree_change_action_for_mappable(state: &MediaState, id: MappableMediaId) -> Vec<UiEvent> {
    let tree = match &id {
        MappableMediaId::TvEpisode(_) => Tree::TvShows,
        MappableMediaId::FilmVideo(_) => Tree::Films,
    };
    let status = mappable_status(state, &id);

    vec![UiEvent::ChangeTreeItem {
        tree,
        id: id.id().to_owned(),
        change: Update { status },
    }]
}

pub fn get_tree_change_action_for_mapping_file(id: FileBackedTitleId, _is_mapped: bool) -> UiEvent {
    UiEvent::ChangeTreeItem {
        tree: Tree::Files,
        id: id.0.to_owned(),
        change: Update { status: ItemStatus::Idle },
    }
}

pub(crate) fn get_add_tree_item_for_film(state: &MediaState, id: String, parent_id: String, film_name: String, label: RowLabel) -> UiEvent {
    let mappable_id = MappableMediaId::FilmVideo(FilmVideoId(id.clone()));
    let status = mappable_status(state, &mappable_id);

    UiEvent::AddTreeItem {
        tree: Tree::Films,
        item: TreeItem { id, parent_id: Some(parent_id), parent_text: film_name, label, status },
        after: None
    }
}

pub(crate) fn get_add_tree_item_for_tv_show(state: &MediaState, id: String, parent_id: String, show_name: String, label: RowLabel) -> UiEvent {
    let mappable_id = MappableMediaId::TvEpisode(TvEpisodeId(id.clone()));
    let status = mappable_status(state, &mappable_id);

    UiEvent::AddTreeItem {
        tree: Tree::TvShows,
        item: TreeItem { id, parent_id: Some(parent_id), parent_text: show_name, label, status },
        after: None
    }
}

pub fn get_tmdb_key_event() -> UiEvent {
    UiEvent::RecalledConfirmedTmdbApiKey
}