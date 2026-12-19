//! Auto-filter mode: loads a cue file (time ranges per media title *and
//! streaming service* -- see `MediaEntry::service` -- each cue tagged with
//! an action -- mute or skip -- and a free-form content category like
//! "language" or "gore") and decides what to do about it as playback
//! position advances. Deliberately kept out of `libs/appletv` -- that crate
//! is the reusable, protocol-only Apple TV library (its own repo/
//! submodule); a cue list is app-specific business logic, same reasoning
//! `control.rs`'s Tauri commands aren't in `libs` either.
//!
//! The actual mute/unmute/skip calls stay in `control.rs`, next to the live
//! session and Companion session that make them -- this module only decides
//! *what* should happen (`evaluate`), as a pure function of the loaded list,
//! the running state, and one playback snapshot, so the decision logic is
//! testable without a real device.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// Sidecar file remembering the last filter file the user picked, so it
/// reloads automatically on the next launch -- mirrors
/// `libs/appletv/src/storage.rs`'s `pairing.store`, but this one is app-
/// specific (just a path, not credentials) so it lives here instead.
const FILTER_PATH_STORE: &str = "filter_path.store";

/// Sidecar file remembering the master auto-filter on/off toggle across
/// launches -- same idea as `FILTER_PATH_STORE`, just a `"true"`/`"false"`
/// (or anything else, tolerated the same way) instead of a path. Read back
/// by `control::check_saved_filter_file` on startup so the mode comes back
/// exactly how it was left, rather than always defaulting off.
const FILTER_ENABLED_STORE: &str = "filter_enabled.store";

/// Minimum time to wait before re-dispatching a seek for the *same* cue --
/// without this, a poll tick landing inside `[start, end)` again before the
/// device has caught up to the previous seek (or actually applied it --
/// worth retrying if it silently dropped) would re-dispatch every poll
/// interval until it does. Every retry targets the exact same absolute
/// position (`cue.end` -- see `FilterCommand::Seek`), so unlike a relative
/// skip there's no "remaining amount" to recompute between attempts, and
/// no risk of compounding overshoot from retrying.
const SKIP_RETRY_COOLDOWN: Duration = Duration::from_secs(3);

/// How far ahead of a mute cue's real `start` to send `Mute`, compensating
/// for heartbeat tick delay + MRP/Companion dispatch + Apple TV + CEC/IR +
/// TV audio path latency so the audible mute lands on time instead of late.
const MUTE_LEAD: f64 = 0.5;

/// How far ahead of a mute cue's real `end` to send `Unmute`. Smaller than
/// `MUTE_LEAD` so mutes don't release noticeably early while still covering
/// dispatch + CEC latency.
const MUTE_RELEASE_LEAD: f64 = 0.3;

/// How far ahead of a skip cue's real `start` to dispatch `Seek(cue.end)`.
const SKIP_LEAD: f64 = 0.15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CueAction {
    Mute,
    Skip,
}

/// Also `Serialize` (not just `Deserialize`, needed for parsing the filter
/// file itself) so a `Cue` can be handed straight to the frontend as-is --
/// see `PlaybackStatus::filter_cues` -- rather than needing a separate wire
/// type just to expose the schedule for display.
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub action: CueAction,
    /// Free-form content-type label (e.g. "language", "nudity", "gore") --
    /// not an enum, so a filter file can introduce new categories without a
    /// code change; the UI just renders one toggle per distinct value it
    /// finds (see `FilterList::categories`).
    pub category: String,
    /// The actual word/phrase this cue mutes, for a "language" (or
    /// "language-*") cue -- e.g. `"shit"`. `None` for any cue nothing has
    /// recorded a word for yet (every cue predating this field, plus any
    /// non-language cue, which has no use for it). Shown censored (first
    /// letter, then a grawlix run of symbols for the rest) on the Filters
    /// tab in place of a generic MUTE pill when present -- see
    /// `format.ts`'s `censorWord`. `skip_serializing_if` keeps every other
    /// cue's JSON exactly as compact as before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word: Option<String>,
    /// Free-text note on a skip cue -- what the scene was, in the
    /// recorder's own words ("bar fight, brief"). Purely descriptive: the
    /// category is what `evaluate` matches on, this is for whoever reads
    /// the list later. `None` for any cue nobody wrote a note for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct MediaEntry {
    pub title: String,
    /// Which streaming service this specific cue list applies to (e.g.
    /// "Netflix", "Disney+") -- required going forward, since different
    /// services commonly cut/pace the same title differently (different
    /// intro length, ad breaks, a scene trimmed on one platform but not
    /// another), so their cue timings can't be shared. A title can have
    /// more than one `MediaEntry` -- one per service -- each with its own
    /// independent cue list.
    ///
    /// The empty string is a deliberate third state, "generic/unspecified"
    /// -- both for filter files written before this field existed
    /// (`#[serde(default)]` parses those as `""`) and for a title recorded
    /// while playing in an app this build's `control::app_display_name`
    /// table doesn't recognize. A generic entry is used as a fallback by
    /// `FilterList::find_entry_for_playback` when no exact-service entry
    /// matches, rather than being treated as "no match".
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub cues: Vec<Cue>,
    /// Whether this entry's cue list has been checked against a full
    /// viewing -- the Select Filter grid shows a gold star on its tile.
    /// Tolerant of `"true"`/`"yes"` strings as well as a real JSON bool
    /// (see `deserialize_loose_bool`), since hand-edited files and online
    /// rows aren't always strict about it. `false` for anything else,
    /// including files written before this field existed, and left out of
    /// the serialized JSON in that case so they stay byte-for-byte as before.
    #[serde(
        default,
        deserialize_with = "deserialize_loose_bool",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub confirmed: bool,
    #[serde(default)]
    pub release_year: String,
}

/// Accepts a JSON bool, a `"true"`/`"yes"`/`"1"` string (case-insensitive),
/// a number (non-zero is `true`), or `null` (`false`) -- see
/// `MediaEntry::confirmed`.
fn deserialize_loose_bool<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    use serde::Deserialize;
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Bool(b) => b,
        serde_json::Value::String(s) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1")
        }
        serde_json::Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        _ => false,
    })
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct FilterList {
    pub media: Vec<MediaEntry>,
}

/// Renders a cue time as zero-padded "HH:MM:SS.ss" for on-disk filter
/// files -- lines up with a video's own on-screen timestamp, so a cue can be
/// eyeballed/hand-edited against what's playing instead of a raw second
/// count. Keeps two-decimal fractional seconds (the precision cues have
/// always been authored at) rather than dropping them like a video's own
/// display does: a mute/skip boundary landing even a few hundred ms off is
/// audible. Only ever used for the file's on-disk text -- `Cue`'s actual
/// `start`/`end` fields stay plain `f64` seconds, which is what every other
/// consumer (evaluation, the creation-mode UI, the frontend over Tauri IPC)
/// still works in; see `convert_seconds_to_hms_strings`/
/// `convert_hms_strings_to_seconds` for where the two formats meet.
fn seconds_to_hms(total: f64) -> String {
    let total = if total.is_finite() {
        total.max(0.0)
    } else {
        0.0
    };
    // Rounds to whole centiseconds *before* decomposing into h/m/s/cs via
    // integer division -- doing that arithmetic in f64 risked e.g. 59.999999
    // seconds (float imprecision) formatting as "60.00" instead of rolling
    // over into the next minute.
    let total_centis = (total * 100.0).round() as u64;
    let centis = total_centis % 100;
    let total_secs = total_centis / 100;
    let secs = total_secs % 60;
    let total_mins = total_secs / 60;
    let mins = total_mins % 60;
    let hours = total_mins / 60;
    format!("{hours:02}:{mins:02}:{secs:02}.{centis:02}")
}

/// Inverse of `seconds_to_hms`. Also tolerates "MM:SS[.ss]" (no hours) and a
/// bare number of seconds as a string, so a hand-typed cue doesn't have to
/// spell out "00:" every time.
fn hms_to_seconds(s: &str) -> Result<f64> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    let parse = |p: &str| p.parse::<f64>().ok();
    let value = match parts.as_slice() {
        [h, m, sec] => parse(h)
            .zip(parse(m))
            .zip(parse(sec))
            .map(|((h, m), sec)| h * 3600.0 + m * 60.0 + sec),
        [m, sec] => parse(m).zip(parse(sec)).map(|(m, sec)| m * 60.0 + sec),
        [sec] => parse(sec),
        _ => None,
    };
    value.with_context(|| {
        format!(
            "invalid cue time {s:?}, expected \"HH:MM:SS\"/\"MM:SS\" or a plain number of seconds"
        )
    })
}

/// Rewrites every cue's `start`/`end` in a filter file's parsed `Value` from
/// an "HH:MM:SS.ss"-style string to the equivalent number of seconds, so
/// `serde_json::from_value` afterward can land straight into `Cue`'s plain
/// `f64` fields regardless of which format the file was written in. A
/// numeric start/end (older files, or a hand-written one like
/// `test_filter.json`) passes through untouched -- both formats are always
/// accepted on read; only `FilterList::save` picks one to write back out.
fn convert_hms_strings_to_seconds(value: &mut serde_json::Value) -> Result<()> {
    let Some(media) = value.get_mut("media").and_then(|m| m.as_array_mut()) else {
        return Ok(());
    };
    for entry in media {
        let Some(cues) = entry.get_mut("cues").and_then(|c| c.as_array_mut()) else {
            continue;
        };
        for cue in cues {
            for field in ["start", "end"] {
                if let Some(s) = cue.get(field).and_then(|v| v.as_str()) {
                    let secs = hms_to_seconds(s)?;
                    cue[field] = serde_json::json!(secs);
                }
            }
        }
    }
    Ok(())
}

/// Parses a lone `MediaEntry` JSON value -- the shape `online.rs` gets back
/// per row from the `online_filters` table's `media` column, as opposed to
/// a whole `{"media": [...]}` filter file -- tolerating the same "HH:MM:
/// SS.ss"-or-plain-seconds ambiguity `convert_hms_strings_to_seconds`
/// handles for a full file. Without this, a row published from a file
/// already in the human-readable format (anything published after the
/// convert-to-HH:MM:SS change) would fail to deserialize here -- `Cue::
/// start`/`end` are plain `f64`, which serde_json refuses to pull out of a
/// JSON string -- and silently vanish from the Online grid, while an
/// older, still-numeric row kept showing. Used by both `list_online_
/// filters`'s per-row validity check and its cue-count badge lookup, so
/// the two can never disagree about which rows are parseable.
pub fn media_entry_from_value(mut value: serde_json::Value) -> Result<MediaEntry> {
    if let Some(cues) = value.get_mut("cues").and_then(|c| c.as_array_mut()) {
        for cue in cues {
            for field in ["start", "end"] {
                if let Some(s) = cue.get(field).and_then(|v| v.as_str()) {
                    let secs = hms_to_seconds(s)?;
                    cue[field] = serde_json::json!(secs);
                }
            }
        }
    }
    serde_json::from_value(value).context("invalid media entry JSON")
}

/// Inverse of `convert_hms_strings_to_seconds` -- rewrites every cue's
/// numeric `start`/`end` in a serialized filter-file `Value` to
/// "HH:MM:SS.ss" strings before it's written to disk, so a saved file reads
/// like a video's own timestamp rather than a raw second count.
fn convert_seconds_to_hms_strings(value: &mut serde_json::Value) {
    let Some(media) = value.get_mut("media").and_then(|m| m.as_array_mut()) else {
        return;
    };
    for entry in media {
        let Some(cues) = entry.get_mut("cues").and_then(|c| c.as_array_mut()) else {
            continue;
        };
        for cue in cues {
            for field in ["start", "end"] {
                if let Some(n) = cue.get(field).and_then(|v| v.as_f64()) {
                    cue[field] = serde_json::json!(seconds_to_hms(n));
                }
            }
        }
    }
}

/// Serializes one `MediaEntry` to the canonical on-disk JSON shape -- cue
/// `start`/`end` as "HH:MM:SS.ss" strings, same as what `FilterList::save`
/// writes for a whole file -- for a caller (`online::publish_media_entry`)
/// publishing a single entry rather than a whole file. Routes through
/// `convert_seconds_to_hms_strings` (which expects a whole `{"media":
/// [...]}` document) via a one-element wrapper, rather than duplicating its
/// cue-walking logic here -- so this and `FilterList::save` can never drift
/// on what "canonical" means.
pub fn media_entry_to_hms_value(entry: &MediaEntry) -> Result<serde_json::Value> {
    let mut wrapper = serde_json::json!({ "media": [serde_json::to_value(entry).context("failed to serialize media entry")?] });
    convert_seconds_to_hms_strings(&mut wrapper);
    Ok(wrapper["media"][0].take())
}

/// Identifies one cue for the individual-cue on/off toggle: the entry's
/// normalized title and service, plus its index within that entry's
/// (sorted-by-start) `cues` -- stable for as long as one `FilterList` stays
/// loaded, since cues are sorted once at parse time and never reordered
/// after. Scoped by title+service (not just index) so toggling cue #2 off
/// for one movie-on-one-service can't accidentally affect cue #2 of an
/// unrelated entry -- including a *different service's* entry for the same
/// title, which has its own independent cue list.
pub type CueKey = (String, String, usize);

/// `pub(crate)` rather than private: `control.rs` needs it too, to build the
/// same key when the frontend reports which cue (by title + index) got
/// toggled.
///
/// Also drops trademark/registered/copyright marks: some apps report the
/// now-playing title with them (e.g. Disney+'s "Spider-Man™: Far From
/// Home"), while filter files are written without -- an exact comparison
/// would otherwise never match.
pub(crate) fn normalize_title(t: &str) -> String {
    t.chars()
        .filter(|c| !matches!(c, '™' | '®' | '©'))
        .collect::<String>()
        .trim()
        .to_lowercase()
}

/// Lookup key for deciding whether a playback title and a stored entry
/// refer to the same movie: [`normalize_title`] plus dropping one leading
/// article ("the "/"a "/"an "). Streaming services, metadata sources and
/// human memory routinely disagree about leading articles ("The Man with
/// the Bag" vs "Man with the Bag"), and an exact-match-only lookup makes a
/// filter silently never arm over that one word. Deliberately *not* folded
/// into `normalize_title` itself: that one is the storage/dedupe identity
/// (the DB's `normalized_title` uniqueness key, tile-grid dedupe, online
/// row grouping), and changing it under existing rows would split the
/// publish-time upsert from what's already in the database. Stripped from
/// *both* sides of a comparison, and only at the front -- an article
/// elsewhere in the title ("Man with the Bag") is part of the name.
fn match_key(t: &str) -> String {
    let n = normalize_title(t);
    for article in ["the ", "a ", "an "] {
        if let Some(rest) = n.strip_prefix(article) {
            let rest = rest.trim_start();
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    n
}

/// Same normalization as `normalize_title`, kept as its own function (rather
/// than reusing that one under a generic name) so call sites read clearly
/// about which field they're normalizing.
pub(crate) fn normalize_service(s: &str) -> String {
    s.trim().to_lowercase()
}

impl MediaEntry {
    /// Sorts `cues` by start and re-validates every invariant load-time
    /// parsing already enforces (finite/non-negative start, end > start,
    /// non-empty category) -- shared by
    /// `FilterList::parse_and_validate` and the creation-mode mutation
    /// methods below (`FilterList::add_cue`/`update_cue`), so both paths can
    /// never drift apart on what counts as a valid cue list.
    pub(crate) fn sort_and_validate(&mut self) -> Result<()> {
        self.cues.sort_by(|a, b| {
            a.start
                .partial_cmp(&b.start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for cue in &self.cues {
            if !(cue.start.is_finite() && cue.end.is_finite()) {
                bail!(
                    "{:?} ({:?}) has a non-finite cue start/end",
                    self.title,
                    self.service,
                );
            }
            if cue.start < 0.0 || cue.end <= cue.start {
                bail!(
                    "{:?} ({:?}) has a cue with start >= end ({} >= {})",
                    self.title,
                    self.service,
                    cue.start,
                    cue.end,
                );
            }
            if cue.category.trim().is_empty() {
                bail!(
                    "{:?} ({:?}) has a cue with an empty category",
                    self.title,
                    self.service,
                );
            }
        }
        Ok(())
    }

    /// This entry's contribution to a `CueKey` -- the normalized title and
    /// service, shared by every cue in it.
    fn key_prefix(&self) -> (String, String) {
        (
            normalize_title(&self.title),
            normalize_service(&self.service),
        )
    }

    /// Whether cue `idx` is currently eligible to fire at all -- neither its
    /// category nor the cue itself has been individually disabled.
    fn cue_enabled(
        &self,
        idx: usize,
        cue: &Cue,
        disabled_categories: &HashSet<String>,
        disabled_cues: &HashSet<CueKey>,
    ) -> bool {
        let (title, service) = self.key_prefix();
        !disabled_categories.contains(&cue.category)
            && !disabled_cues.contains(&(title, service, idx))
    }

    /// Whether a mute cue is active at `pos` under asymmetric lead margins
    /// (`MUTE_LEAD` on entry, `MUTE_RELEASE_LEAD` on exit).
    fn mute_cue_is_active_at(
        &self,
        idx: usize,
        cue: &Cue,
        pos: f64,
        disabled_categories: &HashSet<String>,
        disabled_cues: &HashSet<CueKey>,
    ) -> bool {
        cue.action == CueAction::Mute
            && (pos + MUTE_LEAD) >= cue.start
            && (pos + MUTE_RELEASE_LEAD) < cue.end
            && self.cue_enabled(idx, cue, disabled_categories, disabled_cues)
    }

    /// The enabled mute cue active at `pos`, if any. Looked up independently
    /// of `skip_cue_at` so an overlapping skip cue never shadows a mute cue
    /// (and vice versa). When `currently_muted` is already active, keeps that
    /// index rather than switching to a different overlapping mute cue.
    fn mute_cue_at(
        &self,
        pos: f64,
        disabled_categories: &HashSet<String>,
        disabled_cues: &HashSet<CueKey>,
        currently_muted: Option<usize>,
    ) -> Option<(usize, &Cue)> {
        if let Some(curr) = currently_muted {
            if let Some(cue) = self.cues.get(curr) {
                if self.mute_cue_is_active_at(curr, cue, pos, disabled_categories, disabled_cues) {
                    return Some((curr, cue));
                }
            }
        }
        self.cues.iter().enumerate().find(|(idx, c)| {
            self.mute_cue_is_active_at(*idx, c, pos, disabled_categories, disabled_cues)
        })
    }

    /// The enabled skip cue containing `pos + SKIP_LEAD` (`start <= p < end`),
    /// looked up independently of `mute_cue_at` so overlapping mute and skip
    /// cues never shadow each other.
    fn skip_cue_at(
        &self,
        pos: f64,
        disabled_categories: &HashSet<String>,
        disabled_cues: &HashSet<CueKey>,
    ) -> Option<(usize, &Cue)> {
        let p = pos + SKIP_LEAD;
        self.cues.iter().enumerate().find(|(idx, c)| {
            c.action == CueAction::Skip
                && c.start <= p
                && p < c.end
                && self.cue_enabled(*idx, c, disabled_categories, disabled_cues)
        })
    }
}

impl FilterList {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        Self::parse_and_validate(&text)
    }

    fn parse_and_validate(json: &str) -> Result<Self> {
        let mut value: serde_json::Value =
            serde_json::from_str(json).context("invalid filter file JSON")?;
        convert_hms_strings_to_seconds(&mut value)?;
        let mut list: FilterList =
            serde_json::from_value(value).context("invalid filter file JSON")?;

        let mut seen = HashSet::new();
        for entry in &mut list.media {
            if entry.title.trim().is_empty() {
                bail!("a media entry has an empty title");
            }
            if !seen.insert((
                normalize_title(&entry.title),
                normalize_service(&entry.service),
            )) {
                bail!(
                    "duplicate title+service {:?}/{:?} in filter file",
                    entry.title,
                    entry.service
                );
            }
            entry.sort_and_validate()?;
        }

        Ok(list)
    }

    /// (title, service) lookup -- `service` is normalized the same
    /// way stored entries are, so callers can pass a raw display name
    /// (e.g. straight from `control::app_display_name`) without
    /// normalizing it themselves first. Pass `""` to look up the generic
    /// (service-unspecified) entry specifically. Titles are compared
    /// through `match_key`, so a leading article missing on either side
    /// ("The Man with the Bag" vs "Man with the Bag") still finds the
    /// entry.
    pub fn find_entry(&self, title: &str, service: &str) -> Option<&MediaEntry> {
        let t = match_key(title);
        let s = normalize_service(service);
        self.media
            .iter()
            .find(|e| match_key(&e.title) == t && normalize_service(&e.service) == s)
    }

    /// The entry to actually apply for `title` currently playing on
    /// `service` (`None` if the service couldn't be determined -- e.g. an
    /// unrecognized app): an exact match if the file has one, else the
    /// generic (service-unspecified) entry for the title if the file has
    /// *that* instead. Falling back rather than requiring an exact match
    /// keeps filter files written before per-service entries existed (or
    /// deliberately service-agnostic ones) working -- but an exact match
    /// always wins when both exist, since it's the more accurate timing for
    /// what's actually playing.
    pub fn find_entry_for_playback(
        &self,
        title: &str,
        service: Option<&str>,
    ) -> Option<&MediaEntry> {
        if let Some(s) = service {
            if let Some(entry) = self.find_entry(title, s) {
                return Some(entry);
            }
        }
        self.find_entry(title, "")
    }

    /// Every service variant registered for `title`, in file order --
    /// what the Select Filter service picker (after tapping a title's
    /// poster) and the "a filter is available" auto-detect check both
    /// enumerate. Includes the generic (`service == ""`) entry, if any.
    /// Same `match_key` title comparison as `find_entry`, so a leading
    /// article difference still enumerates the entry's variants.
    pub fn entries_for_title(&self, title: &str) -> Vec<&MediaEntry> {
        let t = match_key(title);
        self.media
            .iter()
            .filter(|e| match_key(&e.title) == t)
            .collect()
    }

    /// Distinct categories across every entry, in first-seen order -- what
    /// the frontend renders one on/off toggle per.
    pub fn categories(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for entry in &self.media {
            for cue in &entry.cues {
                if seen.insert(cue.category.clone()) {
                    out.push(cue.category.clone());
                }
            }
        }
        out
    }

    /// Same lookup as `find_entry`, but mutable -- private since only the
    /// creation-mode mutation methods below need write access; everything
    /// else (including the frontend, via Tauri commands) goes through those
    /// instead of poking `media` directly.
    fn find_entry_mut(&mut self, title: &str, service: &str) -> Option<&mut MediaEntry> {
        let t = normalize_title(title);
        let s = normalize_service(service);
        self.media
            .iter_mut()
            .find(|e| normalize_title(&e.title) == t && normalize_service(&e.service) == s)
    }

    /// Same lookup as `find_entry_mut`, but creates a new (empty-cues) entry
    /// under `(title, service)` first if none exists yet -- lets the
    /// creation-mode mutation methods below record a title's very first cue
    /// without having to special-case "this is a new title/service pair"
    /// themselves.
    fn entry_mut(&mut self, title: &str, service: &str) -> &mut MediaEntry {
        if self.find_entry_mut(title, service).is_none() {
            self.media.push(MediaEntry {
                title: title.to_string(),
                service: service.to_string(),
                cues: Vec::new(),
                confirmed: false,
                release_year: String::new(),
            });
        }
        self.find_entry_mut(title, service)
            .expect("just inserted if it was absent")
    }

    /// Corrects a mis-detected (or never-detected) service after the fact --
    /// e.g. a title recorded while playing in an app this build's
    /// `control::app_display_name` table doesn't recognize lands as the
    /// generic `""` entry; this renames it once the right name is known.
    /// Rejects the rename if `(title, new_service)` already has its own
    /// entry -- renaming into an existing entry would silently merge two
    /// independent cue lists, which is never what's wanted here.
    pub fn set_entry_service(
        &mut self,
        title: &str,
        old_service: &str,
        new_service: &str,
    ) -> Result<()> {
        if self.find_entry(title, new_service).is_some() {
            bail!(
                "{:?} already has an entry for service {:?}",
                title,
                new_service
            );
        }
        let entry = self
            .find_entry_mut(title, old_service)
            .with_context(|| format!("no entry for {:?} on service {:?}", title, old_service))?;
        entry.service = new_service.to_string();
        Ok(())
    }

    /// Creates an empty (no-cues-yet) entry under `(title, service)` if one
    /// doesn't already exist -- the public counterpart to `entry_mut`, for
    /// callers (creation mode's draft-start commands) that want a title's
    /// entry to exist and be persisted the moment recording starts, rather
    /// than only appearing once its first cue is marked via `add_cue`.
    /// A no-op (not an error) if the entry already exists, so it's safe to
    /// call unconditionally whenever a draft opens with something already
    /// playing.
    pub fn ensure_entry(&mut self, title: &str, service: &str) -> Result<()> {
        if title.trim().is_empty() {
            bail!("a media entry has an empty title");
        }
        self.entry_mut(title, service);
        Ok(())
    }

    /// Adds one cue under `(title, service)` (creating the entry if this is
    /// its first cue), then re-sorts and re-validates that entry. On
    /// failure, the entry's cues are restored to their pre-call state so a
    /// rejected mark never leaves partial data behind. Returns the new cue's
    /// index after sorting -- looked up by `start` alone.
    ///
    /// Its cues may overlap; different categories/words can legitimately fire
    /// at the same time.
    pub fn add_cue(&mut self, title: &str, service: &str, cue: Cue) -> Result<usize> {
        let start = cue.start;
        let entry = self.entry_mut(title, service);
        let backup = entry.cues.clone();
        entry.cues.push(cue);
        if let Err(e) = entry.sort_and_validate() {
            entry.cues = backup;
            return Err(e);
        }
        Ok(entry
            .cues
            .iter()
            .position(|c| c.start == start)
            .expect("just inserted"))
    }

    /// Changes cue `index`'s start/end in place, then re-sorts/re-validates
    /// (its position in the list may shift). `word` also updates the cue's
    /// recorded word -- bundled in here rather than a separate call, same
    /// "commit the whole draft at once" reasoning as `control::
    /// update_filter_cue`'s doc comment gives for start/end -- with
    /// `Some("")` (an edited-down-to-empty text field) clearing it back to
    /// `None` rather than storing an empty string. Pass `None` from a caller
    /// that has no word field to edit in the first place (creation-mode's
    /// sheet, or a non-language cue) to leave whatever's already there
    /// untouched. On failure, the entry's cues are restored to their
    /// pre-call state, same as `add_cue`.
    pub fn update_cue(
        &mut self,
        title: &str,
        service: &str,
        index: usize,
        start: f64,
        end: f64,
        word: Option<String>,
    ) -> Result<()> {
        let entry = self
            .find_entry_mut(title, service)
            .with_context(|| format!("no entry for {:?} on service {:?}", title, service))?;
        if index >= entry.cues.len() {
            bail!(
                "cue index {} out of range for {:?} ({} cues)",
                index,
                title,
                entry.cues.len()
            );
        }
        let backup = entry.cues.clone();
        entry.cues[index].start = start;
        entry.cues[index].end = end;
        if let Some(w) = word {
            entry.cues[index].word = if w.trim().is_empty() { None } else { Some(w) };
        }
        if let Err(e) = entry.sort_and_validate() {
            entry.cues = backup;
            return Err(e);
        }
        Ok(())
    }

    /// Rewrites cue `index`'s label -- what it *is*, as opposed to
    /// `update_cue`'s when-it-happens. Each field is optional and
    /// independently applied: `None` leaves that field alone (so the sheet
    /// can change a language kind without touching its words), while
    /// `Some("")` on `note`/`word` clears it back to `None` rather than
    /// storing an empty string, matching `update_cue`'s handling of `word`.
    /// `category` is never cleared -- a cue with no category at all would
    /// be unfilterable, so an empty string is rejected. No re-sort or
    /// re-validate: a label can't move a cue, so it can't create an
    /// overlap either.
    pub fn set_cue_label(
        &mut self,
        title: &str,
        service: &str,
        index: usize,
        category: Option<String>,
        note: Option<String>,
        word: Option<String>,
    ) -> Result<()> {
        let entry = self
            .find_entry_mut(title, service)
            .with_context(|| format!("no entry for {:?} on service {:?}", title, service))?;
        if index >= entry.cues.len() {
            bail!(
                "cue index {} out of range for {:?} ({} cues)",
                index,
                title,
                entry.cues.len()
            );
        }
        if let Some(c) = category {
            if c.trim().is_empty() {
                bail!("a cue's category can't be empty");
            }
            entry.cues[index].category = c;
        }
        if let Some(n) = note {
            entry.cues[index].note = if n.trim().is_empty() { None } else { Some(n) };
        }
        if let Some(w) = word {
            entry.cues[index].word = if w.trim().is_empty() { None } else { Some(w) };
        }
        Ok(())
    }

    /// Removes cue `index` outright. No re-validation needed -- removing a
    /// cue can't create an overlap or invalid range among what's left.
    pub fn delete_cue(&mut self, title: &str, service: &str, index: usize) -> Result<()> {
        let entry = self
            .find_entry_mut(title, service)
            .with_context(|| format!("no entry for {:?} on service {:?}", title, service))?;
        if index >= entry.cues.len() {
            bail!(
                "cue index {} out of range for {:?} ({} cues)",
                index,
                title,
                entry.cues.len()
            );
        }
        entry.cues.remove(index);
        Ok(())
    }

    /// Serializes and writes this list to `path`, pretty-printed for a
    /// human-readable filter file -- used to autosave a creation-mode draft
    /// after every mutation. Cue `start`/`end` are written as "HH:MM:SS.ss"
    /// strings (see `convert_seconds_to_hms_strings`) rather than raw
    /// seconds, so a saved file reads like a video's own timestamp; `load`
    /// accepts that format or plain numbers (like `test_filter.json`'s)
    /// equally, so this never breaks a file written before this existed.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut value = serde_json::to_value(self).context("failed to serialize filter list")?;
        convert_seconds_to_hms_strings(&mut value);
        let json =
            serde_json::to_string_pretty(&value).context("failed to serialize filter list")?;
        fs::write(path, json).with_context(|| format!("failed to write {}", path.display()))
    }
}

pub fn load_saved_filter_path() -> Option<PathBuf> {
    let text = fs::read_to_string(crate::paths::data_dir().join(FILTER_PATH_STORE)).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

pub fn save_filter_path(path: &Path) -> Result<()> {
    let dir = crate::paths::data_dir();
    fs::create_dir_all(&dir).context("failed to create app data directory")?;
    fs::write(
        dir.join(FILTER_PATH_STORE),
        path.to_string_lossy().as_bytes(),
    )
    .context("failed to write filter_path.store")
}

/// Clears `filter_path.store` -- the counterpart to `save_filter_path`, for
/// `control::delete_filter_file` removing whatever file that store was
/// pointing at. A no-op (not an error) if the store doesn't exist to begin
/// with. Best-effort by the same convention every other write here follows
/// at its call site: a failure just means next launch still tries (and,
/// tolerantly, fails) to reload a file that's already gone -- see
/// `check_saved_filter_file`'s own "returns None if the saved path no
/// longer parses" handling.
pub fn clear_saved_filter_path() -> Result<()> {
    let path = crate::paths::data_dir().join(FILTER_PATH_STORE);
    if path.exists() {
        fs::remove_file(&path).context("failed to clear filter_path.store")?;
    }
    Ok(())
}

/// `false` (never on by default) if the store is missing or unparseable --
/// same "nothing to offer yet" tolerance `load_saved_filter_path` has, and
/// the safer of the two defaults regardless: a corrupt/absent store should
/// never be the reason auto-filter mode silently turns itself on.
pub fn load_saved_filter_enabled() -> bool {
    fs::read_to_string(crate::paths::data_dir().join(FILTER_ENABLED_STORE))
        .ok()
        .map(|s| s.trim() == "true")
        .unwrap_or(false)
}

pub fn save_filter_enabled(enabled: bool) -> Result<()> {
    let dir = crate::paths::data_dir();
    fs::create_dir_all(&dir).context("failed to create app data directory")?;
    fs::write(
        dir.join(FILTER_ENABLED_STORE),
        if enabled { "true" } else { "false" },
    )
    .context("failed to write filter_enabled.store")
}

/// Per-session bookkeeping the evaluation engine carries across poll ticks --
/// which title+service it last saw, which cue (if any) currently holds an
/// auto-applied mute, when a skip was last dispatched for which cue (to
/// throttle re-dispatch while the device catches up), and the position last
/// seen (to detect a skip cue's window being jumped clean over).
#[derive(Debug, Default)]
pub struct FilterRuntime {
    active_title: Option<String>,
    /// Tracked alongside `active_title` -- switching service for the same
    /// title (e.g. resuming the same movie in a different app) points at a
    /// *different* entry with its own independent cue list, so it needs the
    /// same "this invalidates everything below" treatment as a title change
    /// does, not just a title-alone comparison.
    active_service: Option<String>,
    muted_cue: Option<usize>,
    last_skip: Option<(usize, Instant)>,
    /// The position observed on the *previous* `evaluate` call for the
    /// current `active_title`/`active_service`. `None` right after a
    /// change, which deliberately disables the catch-up pass for that
    /// entry's very first poll: with no prior position to compare against,
    /// there's no way to tell "we were tracking this and missed a cue"
    /// apart from "playback just started already past one" -- only the
    /// former should trigger a catch-up skip.
    last_position: Option<f64>,
}

impl FilterRuntime {
    /// Whether a cue is currently holding an auto-applied mute -- callers
    /// that force a mode/category off outside the normal per-poll
    /// `evaluate` flow use this to decide whether they owe the device an
    /// explicit `unmute()` before discarding this state.
    pub fn is_muted(&self) -> bool {
        self.muted_cue.is_some()
    }

    /// Which cue index (if any) currently holds an auto-applied mute.
    pub fn muted_cue(&self) -> Option<usize> {
        self.muted_cue
    }

    /// Drops all tracked state (matched title/service, active mute, skip
    /// cooldown). Callers are responsible for issuing an `unmute()` first if
    /// `is_muted()` was true -- this alone doesn't touch the device.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FilterCommand {
    Mute,
    Unmute,
    /// Absolute seek target, in seconds -- always `cue.end` for whichever
    /// skip cue is in play. Dispatched as `LiveSession::seek` (MRP's
    /// `SendCommandMessage`/`SeekToPlaybackPosition`), *not* Companion's
    /// relative `_mcc` SkipBy: some apps (confirmed against Disney+) only
    /// ever honor a fixed, much shorter interval than a SkipBy actually
    /// requests, so a cue longer than that landed as several under-shot
    /// hops instead of clearing in one go -- an absolute "go to this
    /// position" command doesn't have that problem, since there's no
    /// "requested amount" for the device to substitute its own fixed one
    /// for.
    Seek(f64),
}

/// What `evaluate` decided for one poll tick: which commands (if any) the
/// caller should issue against the live/Companion sessions, plus display
/// info for the frontend.
#[derive(Debug, Clone, Default)]
pub struct FilterOutcome {
    /// The matched media entry's title, or `None` if nothing in the loaded
    /// list matches the current now-playing title+service (including
    /// "nothing is playing").
    pub filter_match: Option<String>,
    pub commands: Vec<FilterCommand>,
    pub filter_action: Option<&'static str>,
    pub filter_category: Option<String>,
}

/// Pure decision function: given the loaded list, the running state, which
/// categories and individual cues are currently disabled, and one playback
/// snapshot (title + service + position + whether it's actually advancing),
/// decides what (if anything) should happen. `service` is whichever app is
/// currently "now playing" -- see `control::app_display_name` -- or `None`
/// if that couldn't be determined, in which case only a generic
/// (service-unspecified) entry can match (see
/// `FilterList::find_entry_for_playback`). `is_playing` should be `false`
/// for anything other than actively playing (paused, stopped, seeking,
/// unknown) -- see the guard below for why, and `continuing_in_flight_skip`
/// just past it for the one narrow exception. No I/O -- the caller
/// (`control.rs`) is responsible for actually issuing the returned commands
/// against the live/Companion sessions, which is what makes this testable
/// without a real device.
pub fn evaluate(
    list: &FilterList,
    runtime: &mut FilterRuntime,
    disabled_categories: &HashSet<String>,
    disabled_cues: &HashSet<CueKey>,
    title: Option<&str>,
    service: Option<&str>,
    position: Option<f64>,
    is_playing: bool,
    now: Instant,
) -> FilterOutcome {
    let mut outcome = FilterOutcome::default();

    let key_changed = (
        runtime.active_title.as_deref().map(normalize_title),
        runtime.active_service.as_deref().map(normalize_service),
    ) != (title.map(normalize_title), service.map(normalize_service));
    if key_changed {
        // Never leave audio stuck muted across a title/service change --
        // whatever cue held the mute no longer applies once the entry we're
        // tracking changes, so release it immediately rather than waiting
        // for the next (now-irrelevant) cue lookup to notice.
        if runtime.muted_cue.take().is_some() {
            outcome.commands.push(FilterCommand::Unmute);
        }
        runtime.last_skip = None;
        runtime.last_position = None;
        runtime.active_title = title.map(str::to_string);
        runtime.active_service = service.map(str::to_string);
    }

    let Some(entry) = title.and_then(|t| list.find_entry_for_playback(t, service)) else {
        return outcome;
    };
    outcome.filter_match = Some(entry.title.clone());

    let Some(pos) = position else {
        return outcome;
    };

    let mute_found = entry.mute_cue_at(pos, disabled_categories, disabled_cues, runtime.muted_cue);
    let skip_found = entry.skip_cue_at(pos, disabled_categories, disabled_cues);

    // Paused (or stopped/seeking/unknown) -- don't apply, re-apply, or
    // release any cue action while playback isn't actually advancing.
    if !is_playing {
        runtime.last_position = Some(pos);
        return outcome;
    }

    // Mute/unmute: compare whether a mute cue should be holding a mute right
    // now against whether one currently is. Crucially, transitioning straight
    // from one mute cue (`Some(a)`) to another (`Some(b)`) keeps the mute
    // held instead of emitting an open-loop `Unmute` + `Mute` pair (whose
    // second toggle could be dropped/coalesced and invert the TV's state).
    let desired_mute_idx = mute_found.map(|(idx, _)| idx);
    match (runtime.muted_cue, desired_mute_idx) {
        (None, Some(_)) => {
            let (_, cue) = mute_found.expect("desired_mute_idx only Some when mute_found is Some");
            outcome.commands.push(FilterCommand::Mute);
            outcome.filter_action = Some("auto-muted");
            outcome.filter_category = Some(cue.category.clone());
        }
        (Some(_), None) => {
            outcome.commands.push(FilterCommand::Unmute);
        }
        (Some(_), Some(_)) | (None, None) => {}
    }
    runtime.muted_cue = desired_mute_idx;

    if let Some((idx, cue)) = skip_found {
        let should_dispatch = match runtime.last_skip {
            Some((last_idx, at)) if last_idx == idx => {
                now.duration_since(at) >= SKIP_RETRY_COOLDOWN
            }
            _ => true,
        };
        if should_dispatch {
            outcome.commands.push(FilterCommand::Seek(cue.end));
            outcome.filter_action = Some("auto-skipped");
            outcome.filter_category = Some(cue.category.clone());
            runtime.last_skip = Some((idx, now));
        }
    }

    // No catch-up pass for a skip cue whose entire window got jumped clean
    // over since the last poll (see `skipped_over_cues`) -- unlike the old
    // relative-skip design (a "best-effort forward nudge" was always safe,
    // since it could only ever move forward), an absolute `Seek` to
    // `cue.end` here would be *backward*: `skipped_over_cues` only reports a
    // cue once `pos` is already at or past its `end`, so there's nothing
    // left ahead to seek to, and seeking back into a cue whose content
    // either already played (missed between two poll ticks) or was
    // deliberately scrubbed past by the user would be actively wrong in
    // both cases. `runtime.last_position` is still tracked below regardless
    // -- other bookkeeping (e.g. a future entry's very first poll) still
    // depends on it.
    runtime.last_position = Some(pos);

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start: f64, end: f64, action: CueAction, category: &str) -> Cue {
        Cue {
            start,
            end,
            action,
            category: category.to_string(),
            word: None,
            note: None,
        }
    }

    fn entry(title: &str, service: &str, cues: Vec<Cue>) -> MediaEntry {
        MediaEntry {
            title: title.to_string(),
            service: service.to_string(),
            cues,
            confirmed: false,
            release_year: String::new(),
        }
    }

    /// A single generic (service-unspecified) entry -- what most of the
    /// existing tests exercise, unrelated to the per-service matching
    /// behavior covered separately below.
    fn sample_list() -> FilterList {
        FilterList {
            media: vec![entry(
                "Some Movie",
                "",
                vec![
                    cue(10.0, 20.0, CueAction::Mute, "language"),
                    cue(30.0, 40.0, CueAction::Skip, "gore"),
                ],
            )],
        }
    }

    fn empty_disabled() -> HashSet<String> {
        HashSet::new()
    }

    fn empty_disabled_cues() -> HashSet<CueKey> {
        HashSet::new()
    }

    #[test]
    fn parses_valid_file() {
        let json = r#"{
            "media": [
                { "title": "Some Movie", "cues": [
                    { "start": 10.0, "end": 20.0, "action": "mute", "category": "language" },
                    { "start": 30.0, "end": 40.0, "action": "skip", "category": "gore" }
                ] }
            ]
        }"#;
        let list = FilterList::parse_and_validate(json).unwrap();
        assert_eq!(list.media.len(), 1);
        assert_eq!(list.media[0].cues.len(), 2);
        assert_eq!(list.media[0].service, ""); // omitted field parses as the generic entry
    }

    #[test]
    fn parses_a_service_field() {
        let json = r#"{
            "media": [
                { "title": "Some Movie", "service": "Netflix", "cues": [] }
            ]
        }"#;
        let list = FilterList::parse_and_validate(json).unwrap();
        assert_eq!(list.media[0].service, "Netflix");
    }

    #[test]
    fn parses_overlapping_cues() {
        let json = r#"{
            "media": [
                { "title": "X", "cues": [
                    { "start": 10.0, "end": 20.0, "action": "mute", "category": "language" },
                    { "start": 15.0, "end": 25.0, "action": "skip", "category": "gore" }
                ] }
            ]
        }"#;
        let list = FilterList::parse_and_validate(json).unwrap();
        assert_eq!(list.media[0].cues.len(), 2);
    }

    #[test]
    fn rejects_start_after_end() {
        let json = r#"{
            "media": [
                { "title": "X", "cues": [
                    { "start": 20.0, "end": 20.0, "action": "mute", "category": "language" }
                ] }
            ]
        }"#;
        assert!(FilterList::parse_and_validate(json).is_err());
    }

    #[test]
    fn allows_same_start_timestamp_across_cues() {
        let json = r#"{
            "media": [
                { "title": "X", "cues": [
                    { "start": 10.0, "end": 20.0, "action": "mute", "category": "language" },
                    { "start": 10.0, "end": 15.0, "action": "skip", "category": "gore" }
                ] }
            ]
        }"#;
        let list = FilterList::parse_and_validate(json).unwrap();
        assert_eq!(list.media[0].cues.len(), 2);
    }

    #[test]
    fn rejects_unknown_action() {
        let json = r#"{
            "media": [
                { "title": "X", "cues": [
                    { "start": 1.0, "end": 2.0, "action": "bleep", "category": "language" }
                ] }
            ]
        }"#;
        assert!(FilterList::parse_and_validate(json).is_err());
    }

    #[test]
    fn rejects_empty_category() {
        let json = r#"{
            "media": [
                { "title": "X", "cues": [
                    { "start": 1.0, "end": 2.0, "action": "mute", "category": "" }
                ] }
            ]
        }"#;
        assert!(FilterList::parse_and_validate(json).is_err());
    }

    #[test]
    fn rejects_duplicate_title_and_service() {
        let json = r#"{
            "media": [
                { "title": "Same", "service": "Netflix", "cues": [] },
                { "title": "  same ", "service": " NETFLIX ", "cues": [] }
            ]
        }"#;
        assert!(FilterList::parse_and_validate(json).is_err());
    }

    #[test]
    fn allows_same_title_on_different_services() {
        let json = r#"{
            "media": [
                { "title": "Same", "service": "Netflix", "cues": [] },
                { "title": "Same", "service": "Disney+", "cues": [] }
            ]
        }"#;
        let list = FilterList::parse_and_validate(json).unwrap();
        assert_eq!(list.media.len(), 2);
    }

    #[test]
    fn find_entry_is_case_insensitive_and_trims_title_and_service() {
        let list = FilterList {
            media: vec![entry("Some Movie", "Netflix", vec![])],
        };
        assert!(list.find_entry("  some movie ", " NETFLIX ").is_some());
        assert!(list.find_entry("SOME MOVIE", "netflix").is_some());
        assert!(list.find_entry("Some Other Movie", "Netflix").is_none());
        assert!(list.find_entry("Some Movie", "Disney+").is_none());
    }

    #[test]
    fn find_entry_for_playback_prefers_exact_service_match() {
        let list = FilterList {
            media: vec![
                entry(
                    "Some Movie",
                    "",
                    vec![cue(0.0, 1.0, CueAction::Mute, "language")],
                ),
                entry(
                    "Some Movie",
                    "Netflix",
                    vec![cue(5.0, 6.0, CueAction::Mute, "language")],
                ),
            ],
        };
        let found = list
            .find_entry_for_playback("Some Movie", Some("Netflix"))
            .unwrap();
        assert_eq!(found.service, "Netflix");
        assert_eq!(found.cues[0].start, 5.0);
    }

    #[test]
    fn find_entry_for_playback_falls_back_to_generic_when_no_exact_match() {
        let list = sample_list(); // generic-only
        let found = list
            .find_entry_for_playback("Some Movie", Some("Netflix"))
            .unwrap();
        assert_eq!(found.service, "");
    }

    #[test]
    fn find_entry_for_playback_falls_back_to_generic_when_service_unknown() {
        let list = sample_list();
        let found = list.find_entry_for_playback("Some Movie", None).unwrap();
        assert_eq!(found.service, "");
    }

    #[test]
    fn find_entry_for_playback_ignores_trademark_symbols() {
        let list = FilterList {
            media: vec![entry("Spider-Man: Far From Home", "Disney+", vec![])],
        };
        let found = list.find_entry_for_playback("Spider-Man™: Far From Home", Some("Disney+"));
        assert!(found.is_some());
    }

    #[test]
    fn match_key_drops_one_leading_article() {
        assert_eq!(match_key("The Man with the Bag"), "man with the bag");
        assert_eq!(match_key("  THE Man with the Bag "), "man with the bag");
        assert_eq!(match_key("A Beautiful Mind"), "beautiful mind");
        assert_eq!(match_key("An Example"), "example");
        // Titles without a leading article are unchanged.
        assert_eq!(match_key("Man with the Bag"), "man with the bag");
        // Only the front of the title: an article elsewhere is part of
        // the name ("man with bag" != "man with the bag").
        assert_eq!(match_key("The Man with Bag"), "man with bag");
        // A title that is nothing but an article has nothing left to key
        // on once stripped, so it keeps itself.
        assert_eq!(match_key("The"), "the");
    }

    #[test]
    fn find_entry_for_playback_tolerates_a_missing_leading_article() {
        // The live title carries the leading "The" the stored entry lacks
        // -- the mismatch that kept "The Man with the Bag" from ever
        // auto-arming against a "Man with the Bag" entry.
        let list = FilterList {
            media: vec![entry("Man with the Bag", "Apple TV", vec![])],
        };
        assert!(
            list.find_entry_for_playback("The Man with the Bag", Some("Apple TV"))
                .is_some()
        );
        // ...and the reverse direction: entry has "The", playback lacks it.
        let list = FilterList {
            media: vec![entry("The Man with the Bag", "Apple TV", vec![])],
        };
        assert!(
            list.find_entry_for_playback("Man with the Bag", Some("Apple TV"))
                .is_some()
        );
        // A genuinely different title still doesn't match.
        assert!(
            list.find_entry_for_playback("Bag Man", Some("Apple TV"))
                .is_none()
        );
    }

    #[test]
    fn find_entry_for_playback_none_when_neither_exists() {
        let list = FilterList {
            media: vec![entry("Some Movie", "Netflix", vec![])],
        };
        assert!(
            list.find_entry_for_playback("Some Movie", Some("Disney+"))
                .is_none()
        );
    }

    #[test]
    fn entries_for_title_returns_every_service_variant() {
        let list = FilterList {
            media: vec![
                entry("Some Movie", "Netflix", vec![]),
                entry("Some Movie", "Disney+", vec![]),
                entry("A Different Movie", "Netflix", vec![]),
            ],
        };
        let variants = list.entries_for_title("Some Movie");
        assert_eq!(variants.len(), 2);
        assert!(variants.iter().any(|e| e.service == "Netflix"));
        assert!(variants.iter().any(|e| e.service == "Disney+"));
    }

    #[test]
    fn categories_dedupes_in_first_seen_order() {
        let list = FilterList {
            media: vec![
                entry(
                    "A",
                    "",
                    vec![
                        cue(0.0, 1.0, CueAction::Mute, "language"),
                        cue(2.0, 3.0, CueAction::Skip, "gore"),
                    ],
                ),
                entry("B", "", vec![cue(0.0, 1.0, CueAction::Mute, "language")]),
            ],
        };
        assert_eq!(
            list.categories(),
            vec!["language".to_string(), "gore".to_string()]
        );
    }

    #[test]
    fn no_title_produces_no_match_or_commands() {
        let list = sample_list();
        let mut runtime = FilterRuntime::default();
        let outcome = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            None,
            None,
            None,
            true,
            Instant::now(),
        );
        assert!(outcome.filter_match.is_none());
        assert!(outcome.commands.is_empty());
    }

    #[test]
    fn entering_and_leaving_a_mute_range() {
        let list = sample_list();
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();

        // Before the cue: no commands.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(5.0),
            true,
            now,
        );
        assert_eq!(o.filter_match.as_deref(), Some("Some Movie"));
        assert!(o.commands.is_empty());

        // Enters the mute range.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(12.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Mute]);
        assert_eq!(o.filter_category.as_deref(), Some("language"));

        // Still inside: idempotent, no repeated Mute.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(15.0),
            true,
            now,
        );
        assert!(o.commands.is_empty());

        // Leaves the range: unmute.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(25.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Unmute]);
    }

    #[test]
    fn mute_lead_engages_mute_before_the_cues_real_start() {
        let list = sample_list(); // mute cue at [10.0, 20.0)
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();

        // Just before the mute-lead window opens: still nothing.
        let just_before = 10.0 - MUTE_LEAD - 0.01;
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(just_before),
            true,
            now,
        );
        assert!(o.commands.is_empty());

        // Just inside it: mute engages ahead of the cue's real start --
        // compensating for detection + dispatch + CEC/TV latency.
        let just_after = 10.0 - MUTE_LEAD + 0.01;
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(just_after),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Mute]);
    }

    #[test]
    fn mute_release_lead_releases_mute_before_the_cues_real_end() {
        let list = sample_list(); // mute cue at [10.0, 20.0)
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();
        evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(12.0),
            true,
            now,
        );
        assert!(runtime.is_muted());

        // Just before the release-lead point: still muted.
        let just_before = 20.0 - MUTE_RELEASE_LEAD - 0.01;
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(just_before),
            true,
            now,
        );
        assert!(o.commands.is_empty());
        assert!(runtime.is_muted());

        // Just past it: releases ahead of the cue's real end.
        let just_after = 20.0 - MUTE_RELEASE_LEAD + 0.01;
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(just_after),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Unmute]);
    }

    #[test]
    fn skip_lead_dispatches_a_skip_early_but_still_targets_the_real_end() {
        let list = sample_list(); // skip cue at [30.0, 40.0)
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();

        let just_after = 30.0 - SKIP_LEAD + 0.01;
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(just_after),
            true,
            now,
        );
        // Fires ahead of the cue's real start but still seeks to its actual,
        // unshifted end -- the margin only changes *when* this dispatches,
        // never *where* it lands.
        assert_eq!(o.commands, vec![FilterCommand::Seek(40.0)]);
    }

    #[test]
    fn overlapping_skip_and_mute_cues_do_not_shadow_each_other() {
        let list = FilterList {
            media: vec![entry(
                "Some Movie",
                "",
                vec![
                    cue(10.0, 20.0, CueAction::Skip, "violence"),
                    cue(12.0, 15.0, CueAction::Mute, "language"),
                ],
            )],
        };
        let mut runtime = FilterRuntime::default();
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(13.0),
            true,
            Instant::now(),
        );
        assert!(o.commands.contains(&FilterCommand::Mute));
        assert!(o.commands.contains(&FilterCommand::Seek(20.0)));
    }

    #[test]
    fn back_to_back_mute_cues_stay_muted_without_double_toggle() {
        let list = FilterList {
            media: vec![entry(
                "Some Movie",
                "",
                vec![
                    cue(10.0, 20.0, CueAction::Mute, "language"),
                    cue(20.0, 30.0, CueAction::Mute, "language"),
                ],
            )],
        };
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(15.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Mute]);

        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(22.0),
            true,
            now,
        );
        assert!(o.commands.is_empty());
        assert!(runtime.is_muted());
    }

    #[test]
    fn skip_dispatches_once_then_cools_down() {
        let list = sample_list();
        let mut runtime = FilterRuntime::default();
        let t0 = Instant::now();

        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(32.0),
            true,
            t0,
        );
        assert_eq!(o.commands, vec![FilterCommand::Seek(40.0)]); // cue.end, regardless of pos

        // Immediately again (device hasn't caught up yet): no re-dispatch.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(32.0),
            true,
            t0,
        );
        assert!(o.commands.is_empty());

        // After the cooldown, still stuck in range: dispatch again.
        let later = t0 + Duration::from_secs(4);
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(32.0),
            true,
            later,
        );
        assert_eq!(o.commands, vec![FilterCommand::Seek(40.0)]);
    }

    #[test]
    fn paused_skip_cue_does_not_dispatch_until_playing_resumes() {
        let list = sample_list(); // skip cue at [30.0, 40.0)
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();

        // Paused inside the skip window: no dispatch, even though the
        // position alone would normally trigger one.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(32.0),
            false,
            now,
        );
        assert_eq!(o.filter_match.as_deref(), Some("Some Movie"));
        assert!(o.commands.is_empty());

        // Still paused, same position: still nothing.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(32.0),
            false,
            now,
        );
        assert!(o.commands.is_empty());

        // Resumes at the same position: now it fires.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(32.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Seek(40.0)]);
    }

    #[test]
    fn paused_mute_cue_does_not_engage_until_playing_resumes() {
        let list = sample_list(); // mute cue at [10.0, 20.0)
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();

        // Paused inside the mute window: no Mute command, and nothing ends
        // up tracked as muted either -- there's nothing to release later.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(12.0),
            false,
            now,
        );
        assert!(o.commands.is_empty());
        assert!(!runtime.is_muted());

        // Resumes at the same position: mute engages now.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(12.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Mute]);
    }

    #[test]
    fn pausing_leaves_an_already_engaged_mute_untouched() {
        let list = sample_list(); // mute cue at [10.0, 20.0)
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();

        // Engages the mute while playing.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(12.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Mute]);
        assert!(runtime.is_muted());

        // Paused, now past the mute range -- if this weren't paused, the
        // range ending would normally release the mute. It shouldn't while
        // paused.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(25.0),
            false,
            now,
        );
        assert!(o.commands.is_empty());
        assert!(runtime.is_muted());

        // Resumes: now it releases.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(25.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Unmute]);
    }

    #[test]
    fn jumping_over_a_skip_window_does_not_seek_backward() {
        let list = sample_list(); // skip cue at [30.0, 40.0)
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();

        // Establishes a "previous position" before the skip cue's start.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(25.0),
            true,
            now,
        );
        assert!(o.commands.is_empty());

        // Next poll lands past the *entire* window (e.g. a background gap,
        // or the user scrubbing past it themselves) -- `cue_at` alone never
        // catches this, since `pos` is already past `end`. Unlike the old
        // relative-skip design (a "best-effort forward nudge" was always
        // safe here), there's nothing to dispatch now: seeking to `cue.end`
        // would move backward, either replaying content already shown or
        // undoing the user's own scrub -- both wrong. See `evaluate`'s doc
        // just above the (removed) catch-up pass.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(45.0),
            true,
            now,
        );
        assert!(o.commands.is_empty());
    }

    #[test]
    fn disabling_a_category_mid_mute_forces_unmute() {
        let list = sample_list();
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();
        evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(12.0),
            true,
            now,
        );

        let mut disabled = HashSet::new();
        disabled.insert("language".to_string());
        let o = evaluate(
            &list,
            &mut runtime,
            &disabled,
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(13.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Unmute]);
    }

    #[test]
    fn disabled_category_never_triggers_a_skip() {
        let list = sample_list();
        let mut runtime = FilterRuntime::default();
        let mut disabled = HashSet::new();
        disabled.insert("gore".to_string());
        let o = evaluate(
            &list,
            &mut runtime,
            &disabled,
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(32.0),
            true,
            Instant::now(),
        );
        assert!(o.commands.is_empty());
    }

    #[test]
    fn title_change_while_muted_forces_unmute_and_resets() {
        let list = sample_list();
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();
        evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(12.0),
            true,
            now,
        );

        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("A Different Movie"),
            None,
            Some(1.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Unmute]);
        assert!(o.filter_match.is_none());
    }

    #[test]
    fn service_change_for_the_same_title_forces_unmute_and_resets() {
        // Two services' entries for the same title, each with a mute cue
        // covering position 12 -- switching from one to the other mid-mute
        // must unmute (the old entry's cue index is meaningless against the
        // new entry) rather than silently carrying the mute over.
        let list = FilterList {
            media: vec![
                entry(
                    "Some Movie",
                    "Netflix",
                    vec![cue(10.0, 20.0, CueAction::Mute, "language")],
                ),
                entry(
                    "Some Movie",
                    "Disney+",
                    vec![cue(10.0, 20.0, CueAction::Mute, "language")],
                ),
            ],
        };
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            Some("Netflix"),
            Some(12.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Mute]);

        // Switches service, same title, same position -- still inside the
        // new entry's mute range too, but the runtime must not assume the
        // mute is already accounted for.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            Some("Disney+"),
            Some(12.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Unmute, FilterCommand::Mute]);
    }

    #[test]
    fn exact_service_entry_is_preferred_over_generic_when_both_exist() {
        let list = FilterList {
            media: vec![
                entry(
                    "Some Movie",
                    "",
                    vec![cue(10.0, 20.0, CueAction::Mute, "language")],
                ),
                entry(
                    "Some Movie",
                    "Netflix",
                    vec![cue(30.0, 40.0, CueAction::Skip, "gore")],
                ),
            ],
        };
        let mut runtime = FilterRuntime::default();
        // At position 12 the generic entry would mute, but the Netflix
        // entry (which should win) has no cue there -- no command either
        // way confirms the generic entry's cue isn't the one being used.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            Some("Netflix"),
            Some(12.0),
            true,
            Instant::now(),
        );
        assert!(o.commands.is_empty());
    }

    #[test]
    fn disabling_one_cue_leaves_other_cues_in_the_same_category_alone() {
        // Two mute/"language" cues, back to back, so disabling just the
        // first one's index shouldn't touch the second.
        let list = FilterList {
            media: vec![entry(
                "Some Movie",
                "",
                vec![
                    cue(10.0, 20.0, CueAction::Mute, "language"),
                    cue(20.0, 30.0, CueAction::Mute, "language"),
                ],
            )],
        };
        let mut runtime = FilterRuntime::default();
        let mut disabled_cues = HashSet::new();
        disabled_cues.insert(("some movie".to_string(), String::new(), 0));

        // The disabled cue (index 0) never fires.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &disabled_cues,
            Some("Some Movie"),
            None,
            Some(12.0),
            true,
            Instant::now(),
        );
        assert!(o.commands.is_empty());

        // The still-enabled cue (index 1) fires normally.
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &disabled_cues,
            Some("Some Movie"),
            None,
            Some(22.0),
            true,
            Instant::now(),
        );
        assert_eq!(o.commands, vec![FilterCommand::Mute]);
    }

    #[test]
    fn disabling_a_cue_mid_mute_forces_unmute() {
        let list = sample_list();
        let mut runtime = FilterRuntime::default();
        let now = Instant::now();
        evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &empty_disabled_cues(),
            Some("Some Movie"),
            None,
            Some(12.0),
            true,
            now,
        );

        let mut disabled_cues = HashSet::new();
        disabled_cues.insert(("some movie".to_string(), String::new(), 0)); // the mute cue is index 0
        let o = evaluate(
            &list,
            &mut runtime,
            &empty_disabled(),
            &disabled_cues,
            Some("Some Movie"),
            None,
            Some(13.0),
            true,
            now,
        );
        assert_eq!(o.commands, vec![FilterCommand::Unmute]);
    }

    #[test]
    fn add_cue_creates_entry_when_title_unseen() {
        let mut list = FilterList::default();
        let index = list
            .add_cue(
                "New Movie",
                "",
                cue(10.0, 20.0, CueAction::Mute, "language"),
            )
            .unwrap();
        assert_eq!(index, 0);
        assert_eq!(list.media.len(), 1);
        assert_eq!(list.find_entry("New Movie", "").unwrap().cues.len(), 1);
    }

    #[test]
    fn add_cue_creates_a_separate_entry_per_service() {
        let mut list = FilterList::default();
        list.add_cue(
            "New Movie",
            "Netflix",
            cue(10.0, 20.0, CueAction::Mute, "language"),
        )
        .unwrap();
        list.add_cue(
            "New Movie",
            "Disney+",
            cue(5.0, 6.0, CueAction::Skip, "gore"),
        )
        .unwrap();
        assert_eq!(list.media.len(), 2);
        assert_eq!(
            list.find_entry("New Movie", "Netflix").unwrap().cues.len(),
            1
        );
        assert_eq!(
            list.find_entry("New Movie", "Disney+").unwrap().cues.len(),
            1
        );
    }

    #[test]
    fn add_cue_appends_and_resorts_existing_entry() {
        let mut list = sample_list(); // has cues at [10,20) and [30,40)
        let index = list
            .add_cue("Some Movie", "", cue(0.0, 5.0, CueAction::Mute, "language"))
            .unwrap();
        assert_eq!(index, 0); // sorts before the existing two
        assert_eq!(list.find_entry("Some Movie", "").unwrap().cues.len(), 3);
    }

    #[test]
    fn add_cue_accepts_overlap() {
        let mut list = sample_list();
        let before = list.find_entry("Some Movie", "").unwrap().cues.clone();
        let index = list
            .add_cue(
                "Some Movie",
                "",
                cue(15.0, 22.0, CueAction::Mute, "language"),
            )
            .unwrap();
        assert_eq!(index, 1); // sorted into the middle
        assert_eq!(list.media[0].cues.len(), 3);
    }

    #[test]
    fn add_cue_rejects_end_before_start() {
        let mut list = FilterList::default();
        assert!(
            list.add_cue("X", "", cue(10.0, 10.0, CueAction::Mute, "language"))
                .is_err()
        );
    }

    #[test]
    fn add_cue_rejects_empty_category() {
        let mut list = FilterList::default();
        assert!(
            list.add_cue("X", "", cue(1.0, 2.0, CueAction::Mute, ""))
                .is_err()
        );
    }

    #[test]
    fn update_cue_changes_times_and_resorts() {
        let mut list = sample_list(); // [10,20) mute, [30,40) skip
        list.update_cue("Some Movie", "", 1, 0.0, 5.0, None)
            .unwrap(); // move the skip cue (index 1) earliest
        let cues = &list.find_entry("Some Movie", "").unwrap().cues;
        assert_eq!(cues[0].start, 0.0);
        assert_eq!(cues[0].action, CueAction::Skip);
    }

    #[test]
    fn update_cue_accepts_new_overlap() {
        let mut list = sample_list();
        // Overlapping update is now allowed; the cue just gets re-sorted.
        list.update_cue("Some Movie", "", 1, 15.0, 22.0, None)
            .unwrap();
        let cues = &list.find_entry("Some Movie", "").unwrap().cues;
        assert_eq!(cues.len(), 2);
    }

    #[test]
    fn update_cue_rejects_out_of_range_index() {
        let mut list = sample_list();
        assert!(
            list.update_cue("Some Movie", "", 5, 0.0, 1.0, None)
                .is_err()
        );
    }

    #[test]
    fn delete_cue_removes_cue() {
        let mut list = sample_list();
        list.delete_cue("Some Movie", "", 0).unwrap();
        let cues = &list.find_entry("Some Movie", "").unwrap().cues;
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].action, CueAction::Skip);
    }

    #[test]
    fn delete_cue_rejects_out_of_range_index() {
        let mut list = sample_list();
        assert!(list.delete_cue("Some Movie", "", 5).is_err());
    }

    #[test]
    fn delete_cue_rejects_unknown_title() {
        let mut list = sample_list();
        assert!(list.delete_cue("Nonexistent", "", 0).is_err());
    }

    #[test]
    fn set_entry_service_renames() {
        let mut list = sample_list(); // generic entry
        list.set_entry_service("Some Movie", "", "Netflix").unwrap();
        assert!(list.find_entry("Some Movie", "").is_none());
        assert_eq!(
            list.find_entry("Some Movie", "Netflix").unwrap().cues.len(),
            2
        );
    }

    #[test]
    fn set_entry_service_rejects_collision_with_an_existing_entry() {
        let mut list = FilterList {
            media: vec![
                entry("Some Movie", "", vec![]),
                entry("Some Movie", "Netflix", vec![]),
            ],
        };
        assert!(list.set_entry_service("Some Movie", "", "Netflix").is_err());
    }

    #[test]
    fn set_entry_service_rejects_unknown_source_entry() {
        let mut list = sample_list();
        assert!(
            list.set_entry_service("Some Movie", "Netflix", "Disney+")
                .is_err()
        );
    }

    #[test]
    fn save_round_trips_through_parse_and_validate() {
        let list = sample_list();
        let json = serde_json::to_string(&list).unwrap();
        let reloaded = FilterList::parse_and_validate(&json).unwrap();
        assert_eq!(reloaded.media.len(), list.media.len());
        assert_eq!(reloaded.find_entry("Some Movie", "").unwrap().cues.len(), 2);
    }

    #[test]
    fn seconds_to_hms_formats_hh_mm_ss_hundredths() {
        assert_eq!(seconds_to_hms(0.0), "00:00:00.00");
        assert_eq!(seconds_to_hms(1071.02), "00:17:51.02");
        assert_eq!(seconds_to_hms(3765.78), "01:02:45.78");
        // Float imprecision near a whole-second boundary must still round
        // over into the next second/minute rather than printing "60.00".
        assert_eq!(seconds_to_hms(59.999_999), "00:01:00.00");
    }

    #[test]
    fn hms_to_seconds_parses_hh_mm_ss_mm_ss_and_bare_seconds() {
        assert_eq!(hms_to_seconds("00:17:51.02").unwrap(), 1071.02);
        assert_eq!(hms_to_seconds("17:51.02").unwrap(), 1071.02);
        assert_eq!(hms_to_seconds("51.02").unwrap(), 51.02);
        assert!(hms_to_seconds("not a time").is_err());
    }

    #[test]
    fn parse_and_validate_accepts_hms_strings_for_start_and_end() {
        let json = r#"{
            "media": [
                { "title": "Some Movie", "cues": [
                    { "start": "00:00:10.00", "end": "00:00:20.00", "action": "mute", "category": "language" }
                ] }
            ]
        }"#;
        let list = FilterList::parse_and_validate(json).unwrap();
        assert_eq!(list.media[0].cues[0].start, 10.0);
        assert_eq!(list.media[0].cues[0].end, 20.0);
    }

    #[test]
    fn parse_and_validate_still_accepts_plain_numbers() {
        // test_filter.json and every pre-existing filter file use bare
        // seconds -- these must keep loading unchanged.
        let json = r#"{
            "media": [
                { "title": "Some Movie", "cues": [
                    { "start": 10.0, "end": 20.0, "action": "mute", "category": "language" }
                ] }
            ]
        }"#;
        let list = FilterList::parse_and_validate(json).unwrap();
        assert_eq!(list.media[0].cues[0].start, 10.0);
    }

    #[test]
    fn save_writes_hms_strings_to_disk() {
        let dir = std::env::temp_dir().join(format!("family_filter_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.json");
        let list = sample_list(); // mute cue at [10.0, 20.0)
        list.save(&path).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("\"00:00:10.00\""));
        assert!(written.contains("\"00:00:20.00\""));
        // And it must load back to the exact same seconds.
        let reloaded = FilterList::load(&path).unwrap();
        assert_eq!(
            reloaded.find_entry("Some Movie", "").unwrap().cues[0].start,
            10.0
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn confirmed_parses_loosely_and_defaults_false() {
        let base = |c: serde_json::Value| {
            let mut v = serde_json::json!({ "title": "T", "cues": [] });
            if !c.is_null() {
                v["confirmed"] = c;
            }
            media_entry_from_value(v).unwrap().confirmed
        };
        assert!(base(serde_json::json!(true)));
        assert!(base(serde_json::json!("true")));
        assert!(base(serde_json::json!("Yes")));
        assert!(base(serde_json::json!(1)));
        assert!(!base(serde_json::json!(false)));
        assert!(!base(serde_json::json!("no")));
        assert!(!base(serde_json::Value::Null));
    }
}
