use crate::media::{Film, FilmId, FilmVideo, FilmVideoId, TvEpisodeId, TvShow, TvShowEpisode, TvShowId};
/// ` (YYYY)` from a TMDB date, or nothing when TMDB has no (or a malformed) date, which
/// happens for incomplete entries. Emby accepts folder names without a year.
fn year_suffix(date: &str) -> String {
    match date.get(0..4) {
        Some(year) if year.bytes().all(|b| b.is_ascii_digit()) => format!(" ({})", year),
        _ => String::new(),
    }
}

use crate::tmdb::{TmdbFilm, TmdbFilmVideo, TmdbTvShow, TmdbTvShowEpisode};

impl From<TmdbFilm> for Film {
    fn from(value: TmdbFilm) -> Self {
        Film {
            id: FilmId(value.id.to_string()),
            tmdb_id: value.id,
            name: value.title.clone(),
            overview: value.overview.clone(),
            original_language: value.original_language.clone(),
            release_date: value.release_date.clone(),
            runtime: value.runtime,
            film_key: format!("{}{} [tmdb={}]", value.original_title, year_suffix(&value.release_date), value.id),
            poster_path: value.poster_path,
        }
    }
}

impl From<TmdbTvShow> for TvShow {
    fn from(value: TmdbTvShow) -> Self {
        TvShow {
            show_key: format!("{}{} [tmdb={}]", value.original_name, year_suffix(&value.first_air_date), value.id),
            id: TvShowId(value.id.to_string()),
            tmdb_id: value.id,
            name: value.name,
            overview: value.overview,
            original_language: value.original_language,
            first_air_date: value.first_air_date,
            runtime: value.episode_run_time.as_ref().and_then(|v| v.first().cloned()),
            poster_path: value.poster_path,
        }
    }
}

/// Implements a transient struct for building a FilmVideo when you do not have all the data
/// required to build a FilmVideo.
pub struct FilmVideoBuilder {
    id: FilmVideoId,
    tmdb_id: String,
    name: String,
    ty: String,
}

impl From<TmdbFilmVideo> for FilmVideoBuilder {
    fn from(value: TmdbFilmVideo) -> Self {
        FilmVideoBuilder {
            id: FilmVideoId(value.id.to_string()),
            tmdb_id: value.id,
            name: value.name,
            ty: value.r#type,
        }
    }
}

impl FilmVideoBuilder {
    pub fn build_with_film(self, film: &Film) -> FilmVideo {
        FilmVideo {
            id: self.id,
            tmdb_id: self.tmdb_id,
            film_key: film.film_key().to_owned(),
            film_id: film.id.clone(),
            name: self.name,
            ty: self.ty,
            film_name: film.name.clone(),
            version: None,
        }
    }
}

/// Implements a transient struct for building a TvShowEpisode when you do not have all the data
/// required to build a TvShowEpisode.
pub struct TvShowEpisodeBuilder {
    id: TvEpisodeId,
    tmdb_id: usize,
    season_number: usize,
    number: usize,
    name: String,
    overview: String,
    air_date: Option<String>,
    runtime: Option<usize>,
    series_key: String,
    still_path: Option<String>,
}

impl From<TmdbTvShowEpisode> for TvShowEpisodeBuilder {
    fn from(value: TmdbTvShowEpisode) -> Self {
        TvShowEpisodeBuilder {
            id: TvEpisodeId(value.id.to_string()),
            tmdb_id: value.id,
            season_number: value.season_number,
            number: value.episode_number,
            name: value.name,
            overview: value.overview,
            air_date: value.air_date,
            runtime: value.runtime,
            series_key: format!("S{:0>2}E{:0>2}", value.season_number, value.episode_number),
            still_path: value.still_path,
        }
    }
}

impl TvShowEpisodeBuilder {
    pub fn build_with_show(self, show: &TvShow) -> TvShowEpisode {
        TvShowEpisode {
            id: self.id,
            tmdb_id: self.tmdb_id,
            season_number: self.season_number,
            number: self.number,
            name: self.name,
            overview: self.overview,
            air_date: self.air_date,
            runtime: self.runtime,
            show_name: show.name.clone(),
            show_id: show.id.clone(),
            series_key: self.series_key,
            still_path: self.still_path,
            still_hash: std::sync::Arc::new(std::sync::Mutex::new(None)),
            version: None,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::year_suffix;

    #[test]
    fn year_suffix_tolerates_incomplete_dates() {
        assert_eq!(year_suffix("1999-03-31"), " (1999)");
        assert_eq!(year_suffix(""), "");
        assert_eq!(year_suffix("19"), "");
        assert_eq!(year_suffix("TBA!"), "");
    }
}
