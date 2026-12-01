//! Your local files folder, like Spotify's "Local Files".
//!
//! str scans the folder, lists it as "Local Files", and recognises the local
//! songs in your Spotify playlists (`spotify:local:…` links) by matching
//! them to files here, so they play without any manual syncing. Soloist can't
//! play files, so str plays them itself with [`Engine`].
//!
//! Adding local songs to playlists happens in the Spotify app: Spotify's Web
//! API doesn't let other apps do that.

use crate::model::{Item, Kind};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Uri of a song from the folder: `file:<absolute path>`.
pub const FILE_PREFIX: &str = "file:";
/// "Image url" of a song's embedded cover: `local-art:<absolute path>`.
pub const ART_PREFIX: &str = "local-art:";
/// Uri of the "Local Files" entry on the home page.
pub const COLLECTION_URI: &str = "str:local-files";

const AUDIO: &[&str] = &["mp3", "m4a", "mp4", "aac", "flac", "wav", "ogg", "oga", "aif", "aiff"];

#[derive(Clone, Debug)]
pub struct Track {
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u64>,
    pub has_art: bool,
}

#[derive(Default, Debug)]
pub struct Library {
    pub tracks: Vec<Track>,
    by_title: HashMap<String, Vec<usize>>,
    by_path: HashMap<PathBuf, usize>,
}

/// `~/Music` style paths from the config.
pub fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None if path == "~" => dirs::home_dir().unwrap_or_default(),
        None => PathBuf::from(path),
    }
}

/// Read every song in `dir` (and its subfolders). Slow for big folders, so
/// run it off the UI thread.
pub fn scan(dir: &Path) -> Result<Library> {
    let meta = std::fs::metadata(dir).with_context(|| format!("can't open {}", dir.display()))?;
    anyhow::ensure!(meta.is_dir(), "{} isn't a folder", dir.display());
    let mut files = Vec::new();
    walk(dir, &mut files);
    let mut tracks: Vec<Track> = files.iter().map(|p| read_track(p)).collect();
    tracks.sort_by_cached_key(|t| {
        (t.artist.to_lowercase(), t.album.to_lowercase(), t.title.to_lowercase())
    });
    Ok(Library::new(tracks))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        // file_type doesn't follow symlinks, so linked folders can't loop
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            walk(&path, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| AUDIO.contains(&e.to_ascii_lowercase().as_str()))
        {
            out.push(path);
        }
    }
}

fn read_track(path: &Path) -> Track {
    use lofty::prelude::*;
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    // "Artist - Title.mp3" when the file has no tags
    let (file_artist, file_title) = match stem.split_once(" - ") {
        Some((a, t)) => (a.trim().to_string(), t.trim().to_string()),
        None => (String::new(), stem.clone()),
    };
    let mut track = Track {
        path: path.to_path_buf(),
        title: file_title,
        artist: file_artist,
        album: String::new(),
        duration_ms: None,
        has_art: false,
    };
    if let Ok(file) = lofty::read_from_path(path) {
        let ms = file.properties().duration().as_millis() as u64;
        track.duration_ms = (ms > 0).then_some(ms);
        if let Some(tag) = file.primary_tag().or_else(|| file.first_tag()) {
            let text = |v: Option<std::borrow::Cow<'_, str>>| {
                v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
            };
            if let Some(t) = text(tag.title()) {
                track.title = t;
            }
            if let Some(a) = text(tag.artist()) {
                track.artist = a;
            }
            if let Some(a) = text(tag.album()) {
                track.album = a;
            }
            track.has_art = !tag.pictures().is_empty();
        }
    }
    track
}

impl Library {
    pub fn new(tracks: Vec<Track>) -> Library {
        let mut lib = Library { tracks, ..Library::default() };
        for (i, t) in lib.tracks.iter().enumerate() {
            lib.by_title.entry(normalize(&t.title)).or_default().push(i);
            lib.by_path.insert(t.path.clone(), i);
        }
        lib
    }

    /// The file a uri plays: a song from the folder, or a `spotify:local:`
    /// song from a playlist that matches one.
    pub fn resolve(&self, uri: &str) -> Option<&Track> {
        if let Some(path) = uri.strip_prefix(FILE_PREFIX) {
            return self.by_path.get(Path::new(path)).map(|&i| &self.tracks[i]);
        }
        let s = SpotifyLocal::parse(uri)?;
        self.find(&s.title, &s.artist, &s.album, s.duration_ms)
    }

    /// Best file for a song, by title + artist (+ album and length to break
    /// ties). Without an artist match, only an unambiguous title with the
    /// same length counts.
    pub fn find(&self, title: &str, artist: &str, album: &str, duration_ms: Option<u64>) -> Option<&Track> {
        let candidates = self.by_title.get(&normalize(title))?;
        let artists = split_artists(artist);
        let album = normalize(album);
        let close = |t: &Track, within: u64| match (t.duration_ms, duration_ms) {
            (Some(a), Some(b)) => a.abs_diff(b) <= within,
            _ => false,
        };
        let plausible = |t: &&Track| match (t.duration_ms, duration_ms) {
            (Some(a), Some(b)) => a.abs_diff(b) <= 10_000,
            _ => true,
        };
        let tracks = candidates.iter().map(|&i| &self.tracks[i]).filter(plausible);
        let with_artist = tracks
            .clone()
            .filter(|t| split_artists(&t.artist).iter().any(|a| artists.contains(a)))
            .max_by_key(|t| (u8::from(!album.is_empty() && normalize(&t.album) == album), u8::from(close(t, 3_000))));
        with_artist.or_else(|| {
            let mut same_length = tracks.filter(|t| close(t, 2_000));
            match (same_length.next(), same_length.next()) {
                (Some(t), None) => Some(t),
                _ => None,
            }
        })
    }

    /// Give a playlist's local songs (which come from Spotify without
    /// artwork) the cover of their matching file.
    pub fn add_covers(&self, items: &mut [Item]) {
        for item in items.iter_mut().filter(|i| i.image.is_none() && i.uri.starts_with("spotify:local:")) {
            if let Some(track) = self.resolve(&item.uri).filter(|t| t.has_art) {
                item.image = Some(format!("{ART_PREFIX}{}", track.path.display()));
            }
        }
    }

    /// The entry for "Local Files" on the home page.
    pub fn collection_item(&self) -> Item {
        let mut it = Item::new(Kind::LocalFiles, COLLECTION_URI, "Local Files");
        it.sub = "on this computer".into();
        it.extra = format!("{} songs", self.tracks.len());
        it
    }
}

impl Track {
    /// A list row for this file. `uri` keeps a playlist's `spotify:local:`
    /// link, so the queue and history treat it as that playlist song.
    pub fn item(&self, uri: Option<&str>) -> Item {
        let own = format!("{FILE_PREFIX}{}", self.path.display());
        let mut it = Item::new(Kind::Track, uri.unwrap_or(&own), self.title.clone());
        it.sub = self.artist.clone();
        it.extra = self.album.clone();
        it.duration_ms = self.duration_ms;
        if self.has_art {
            it.image = Some(format!("{ART_PREFIX}{}", self.path.display()));
        }
        it
    }
}

/// The parts of a `spotify:local:{artist}:{album}:{title}:{seconds}` link.
#[derive(Debug, PartialEq)]
pub struct SpotifyLocal {
    pub artist: String,
    pub album: String,
    pub title: String,
    pub duration_ms: Option<u64>,
}

impl SpotifyLocal {
    pub fn parse(uri: &str) -> Option<SpotifyLocal> {
        let rest = uri.strip_prefix("spotify:local:")?;
        let parts: Vec<&str> = rest.split(':').collect();
        let [artist, album, title, secs] = parts[..] else { return None };
        Some(SpotifyLocal {
            artist: decode(artist),
            album: decode(album),
            title: decode(title),
            duration_ms: secs.parse::<u64>().ok().filter(|s| *s > 0).map(|s| s * 1000),
        })
    }
}

/// URL-decoding as Spotify does it (`+` for spaces).
fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push(hi << 4 | lo);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Lowercase letters and digits only, minus "(feat. …)" style credits.
pub fn normalize(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    let lower = s.to_lowercase();
    let mut rest = lower.as_str();
    // "Song feat. X" / "Song ft. X" without brackets
    for marker in [" feat. ", " feat ", " ft. ", " featuring "] {
        if let Some(i) = rest.find(marker) {
            rest = &rest[..i];
        }
    }
    let mut chunk = String::new();
    for c in rest.chars() {
        match c {
            '(' | '[' => {
                if depth == 0 {
                    out.push_str(&chunk);
                    chunk.clear();
                }
                depth += 1;
            }
            ')' | ']' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let inner = chunk.trim_start();
                    let credit = ["feat", "ft.", "ft ", "with ", "prod"].iter().any(|m| inner.starts_with(m));
                    if !credit {
                        out.push(' ');
                        out.push_str(&chunk);
                    }
                    chunk.clear();
                }
            }
            c => chunk.push(c),
        }
    }
    out.push_str(&chunk);
    out.chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_artists(s: &str) -> Vec<String> {
    let lower = s.to_lowercase();
    let mut parts = vec![lower.as_str()];
    for sep in [",", "&", ";", " x ", " and ", " feat. ", " feat ", " ft. ", " with "] {
        parts = parts.iter().flat_map(|p| p.split(sep)).collect();
    }
    parts.into_iter().map(normalize).filter(|p| !p.is_empty()).collect()
}

/// A song's embedded cover, for `local-art:` urls.
pub fn art(path: &Path) -> Option<image::DynamicImage> {
    image::load_from_memory(&art_bytes(path)?).ok()
}

/// The embedded cover exactly as stored in the file (JPEG or PNG).
fn art_bytes(path: &Path) -> Option<Vec<u8>> {
    use lofty::prelude::*;
    let file = lofty::read_from_path(path).ok()?;
    let tag = file.primary_tag().or_else(|| file.first_tag())?;
    Some(tag.pictures().first()?.data().to_vec())
}

/// The cover of the song behind a `local-art:` url, saved as a file (for
/// macOS Now Playing, which loads covers by url). Written once per version
/// of the song file.
pub fn cover_file(art_url: &str) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let path = Path::new(art_url.strip_prefix(ART_PREFIX)?);
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (path, modified).hash(&mut hasher);
    let dir = crate::config::cache_dir().join("local-art");
    let file = dir.join(format!("{:016x}", hasher.finish()));
    if !file.is_file() {
        let bytes = art_bytes(path)?;
        std::fs::create_dir_all(&dir).ok()?;
        let temp = dir.join(format!("{:016x}.{}.tmp", hasher.finish(), std::process::id()));
        std::fs::write(&temp, bytes).ok()?;
        std::fs::rename(&temp, &file).ok()?;
    }
    Some(file)
}

/// `file://` url for a path, percent-encoded so `NSURL` accepts it.
pub fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

// ------------------------------------------------------------ playback --

pub enum Cmd {
    Play { id: u64, path: PathBuf },
    Pause,
    Resume,
    Seek(u64),
    Volume(u8),
    Stop,
}

/// What the player reports back. `id` is the [`Cmd::Play`] it's about.
#[derive(Debug)]
pub enum Event {
    Started { id: u64, duration_ms: Option<u64> },
    Position { id: u64, ms: u64, playing: bool },
    Ended { id: u64 },
    Failed { id: u64, error: String },
}

/// Plays local files on its own thread. The sound device is opened on the
/// first song, so str never touches it unless you play a local file.
pub struct Engine {
    tx: std::sync::mpsc::Sender<Cmd>,
}

impl Engine {
    pub fn start(report: impl Fn(Event) + Send + 'static) -> Engine {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("str-local-audio".into())
            .spawn(move || run(rx, report))
            .expect("spawn the local audio thread");
        Engine { tx }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

fn run(rx: std::sync::mpsc::Receiver<Cmd>, report: impl Fn(Event)) {
    use std::sync::mpsc::RecvTimeoutError;
    let mut device: Option<rodio::MixerDeviceSink> = None;
    let mut player: Option<(u64, rodio::Player)> = None;
    let mut volume = 0.16;
    let mut last_report = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(cmd) => {
                last_report = Instant::now();
                match cmd {
                    Cmd::Play { id, path } => {
                        player = None;
                        match start(&mut device, &path, volume) {
                            Ok((p, duration_ms)) => {
                                report(Event::Started { id, duration_ms });
                                player = Some((id, p));
                            }
                            Err(e) => report(Event::Failed { id, error: format!("{e:#}") }),
                        }
                    }
                    Cmd::Stop => player = None,
                    Cmd::Volume(v) => {
                        // a gentle curve, so low settings stay usable
                        volume = (f32::from(v.min(100)) / 100.0).powi(2);
                        if let Some((_, p)) = &player {
                            p.set_volume(volume);
                        }
                    }
                    Cmd::Pause | Cmd::Resume | Cmd::Seek(_) => {
                        if let Some((id, p)) = &player {
                            match cmd {
                                Cmd::Pause => p.pause(),
                                Cmd::Resume => p.play(),
                                Cmd::Seek(ms) => {
                                    let _ = p.try_seek(Duration::from_millis(ms));
                                }
                                _ => {}
                            }
                            report(Event::Position {
                                id: *id,
                                ms: p.get_pos().as_millis() as u64,
                                playing: !p.is_paused(),
                            });
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if let Some((id, p)) = &player {
            if p.empty() {
                report(Event::Ended { id: *id });
                player = None;
            } else if !p.is_paused() && last_report.elapsed() >= Duration::from_secs(2) {
                last_report = Instant::now();
                report(Event::Position {
                    id: *id,
                    ms: p.get_pos().as_millis() as u64,
                    playing: true,
                });
            }
        }
    }
}

fn start(
    device: &mut Option<rodio::MixerDeviceSink>,
    path: &Path,
    volume: f32,
) -> Result<(rodio::Player, Option<u64>)> {
    use rodio::Source;
    let file = std::fs::File::open(path).with_context(|| format!("can't open {}", path.display()))?;
    let decoder = rodio::Decoder::try_from(file).context("can't play this file")?;
    let duration_ms = decoder.total_duration().map(|d| d.as_millis() as u64);
    if device.is_none() {
        let mut d = rodio::DeviceSinkBuilder::open_default_sink().context("no sound output")?;
        d.log_on_drop(false);
        *device = Some(d);
    }
    let mixer = device.as_ref().expect("opened above").mixer();
    let p = rodio::Player::connect_new(mixer);
    p.set_volume(volume);
    p.append(decoder);
    p.play();
    Ok((p, duration_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str, artist: &str, album: &str, secs: u64) -> Track {
        Track {
            path: PathBuf::from(format!("/music/{artist} - {title}.mp3")),
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            duration_ms: Some(secs * 1000),
            has_art: false,
        }
    }

    /// Scans and plays real files at volume 0:
    /// `STR_TEST_MUSIC=/folder/with/songs cargo test plays_real_files -- --ignored`
    #[test]
    #[ignore = "needs STR_TEST_MUSIC and a sound device"]
    fn plays_real_files() {
        let dir = std::env::var("STR_TEST_MUSIC").expect("STR_TEST_MUSIC");
        let lib = scan(Path::new(&dir)).unwrap();
        assert!(!lib.tracks.is_empty());
        if let Ok(links) = std::env::var("STR_TEST_LINKS") {
            for link in links.split_whitespace() {
                eprintln!("{link} → {:?}", lib.resolve(link).map(|t| &t.path));
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let engine = Engine::start(move |e| {
            let _ = tx.send(e);
        });
        engine.send(Cmd::Volume(0));
        let wait = |want: &dyn Fn(&Event) -> bool| loop {
            let e = rx.recv_timeout(Duration::from_secs(20)).expect("an event from the player");
            if let Event::Failed { error, .. } = &e {
                panic!("{error}");
            }
            if want(&e) {
                return e;
            }
        };
        for (id, t) in lib.tracks.iter().enumerate() {
            eprintln!("{} — {} [{}] {:?} art: {}", t.artist, t.title, t.album, t.duration_ms, art(&t.path).is_some());
            engine.send(Cmd::Play { id: id as u64, path: t.path.clone() });
            wait(&|e| matches!(e, Event::Started { .. }));
            engine.send(Cmd::Seek(500));
            match wait(&|e| matches!(e, Event::Position { .. })) {
                Event::Position { ms, .. } => assert!(ms >= 400, "seeked to {ms}"),
                _ => unreachable!(),
            }
            wait(&|e| matches!(e, Event::Ended { .. }));
        }
    }

    #[test]
    fn playlist_local_songs_get_their_files_covers() {
        let mut with_art = track("Hurt", "Johnny Cash", "", 218);
        with_art.has_art = true;
        let lib = Library::new(vec![with_art, track("Intro", "Someone", "", 60)]);
        let mut items = vec![
            Item::new(Kind::Track, "spotify:local:Johnny+Cash::Hurt:218", "Hurt"),
            Item::new(Kind::Track, "spotify:local:Someone::Intro:60", "Intro"),
            Item::new(Kind::Track, "spotify:track:abc", "Song"),
        ];
        lib.add_covers(&mut items);
        assert_eq!(items[0].image.as_deref(), Some("local-art:/music/Johnny Cash - Hurt.mp3"));
        assert_eq!(items[1].image, None);
        assert_eq!(items[2].image, None);
        assert_eq!(
            file_url(Path::new("/Users/me/Library/Caches/str/local-art/0a é")),
            "file:///Users/me/Library/Caches/str/local-art/0a%20%C3%A9"
        );
    }

    #[test]
    fn parses_spotify_local_links() {
        let s = SpotifyLocal::parse("spotify:local:James+Blake:Trying+Times:Through+The+High+Wire%21:222").unwrap();
        assert_eq!(s.artist, "James Blake");
        assert_eq!(s.album, "Trying Times");
        assert_eq!(s.title, "Through The High Wire!");
        assert_eq!(s.duration_ms, Some(222_000));
        let s = SpotifyLocal::parse("spotify:local:::Untitled:0").unwrap();
        assert_eq!((s.artist.as_str(), s.duration_ms), ("", None));
        assert!(SpotifyLocal::parse("spotify:track:abc").is_none());
    }

    #[test]
    fn normalizes_titles() {
        assert_eq!(normalize("Save The Savior (feat. Lil Yachty)"), "save the savior");
        assert_eq!(normalize("BULLY ft. CeeLo Green"), "bully");
        assert_eq!(normalize("Hurt (Live)"), "hurt live");
        assert_eq!(normalize("  Don't   Stop!  "), "don t stop");
    }

    #[test]
    fn matches_playlist_songs_to_files() {
        let lib = Library::new(vec![
            track("Through The High Wire", "James Blake", "Trying Times", 222),
            track("Hurt", "Johnny Cash", "American IV", 218),
            track("Hurt", "Nine Inch Nails", "The Downward Spiral", 373),
            track("Intro", "Someone", "", 60),
        ]);
        let found = |uri: &str| lib.resolve(uri).map(|t| t.artist.as_str());
        assert_eq!(found("spotify:local:James+Blake:Trying+Times:Through+The+High+Wire:221"), Some("James Blake"));
        // artist tags differ in shape but share an artist
        assert_eq!(found("spotify:local:Johnny+Cash%2C+Rick+Rubin::Hurt:218"), Some("Johnny Cash"));
        // no artist: only an unambiguous title + length
        assert_eq!(found("spotify:local:::Intro:60"), Some("Someone"));
        assert_eq!(found("spotify:local:::Hurt:300"), None);
        // same title, wrong length
        assert_eq!(found("spotify:local:James+Blake::Through+The+High+Wire:400"), None);
        assert_eq!(found("spotify:local:Nobody::Missing:100"), None);
        let path = "file:/music/Johnny Cash - Hurt.mp3";
        assert_eq!(found(path), Some("Johnny Cash"));
    }
}
