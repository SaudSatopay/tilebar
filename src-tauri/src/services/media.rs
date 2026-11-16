//! Now Playing: the current session of Windows' global media transport controls (spec §5.5),
//! which every app that reports to the media flyout publishes (Spotify, browsers, players).
//!
//! A `media` thread owns the session manager. WinRT raises `CurrentSessionChanged` and the
//! current session's `MediaPropertiesChanged` / `PlaybackInfoChanged` on pool threads; the
//! handlers only queue a message, and the thread coalesces a burst into one re-read and one
//! (change-only) emit. Cover art is transcoded to PNG once per distinct thumbnail and served from
//! `cache\art` through the `dockimg` scheme.
//!
//! The service ignores `ServiceCtx::paused`: it does no work between OS events, and
//! [`is_playing`] must stay true while a fullscreen video plays (screen time reads it).

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use ts_rs::TS;
use windows::core::RuntimeType;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapEncoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform,
    ColorManagementMode, ExifOrientationMode,
};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};
use windows::Storage::Streams::{DataReader, DataWriter, IInputStream, IRandomAccessStreamReference, InMemoryRandomAccessStream};

use super::{Service, ServiceCtx};
use crate::dockimg;
use crate::emit::ChangeEmitter;

const EVENT: &str = "widget:now-playing";
/// Longest side of a cached art PNG: the popover's art at 200% scaling, with room to spare.
const ART_MAX_PX: u32 = 320;
/// Art files kept in the cache; the oldest beyond this are deleted.
const ART_KEEP: usize = 64;
/// Thumbnails larger than this are not read.
const ART_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Payload of `widget:now-playing`.
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq, TS)]
#[ts(export)]
pub struct MediaState {
    pub has_session: bool,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    /// Cover art URL (`http://dockimg.localhost/art/<hash>.png`), or none.
    pub art: Option<String>,
}

/// Argument of `media_command`.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum MediaCmd {
    Prev,
    PlayPause,
    Next,
}

static PLAYING: AtomicBool = AtomicBool::new(false);
/// The session manager while the service runs, for `media_command`.
static MANAGER: Mutex<Option<Manager>> = Mutex::new(None);

/// Whether the current media session is playing; false while the service isn't running. Screen
/// time's idle rule reads it (spec §5.5).
pub fn is_playing() -> bool {
    PLAYING.load(Ordering::Acquire)
}

fn shared_manager() -> MutexGuard<'static, Option<Manager>> {
    MANAGER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Skips back, toggles play/pause or skips forward in the current session. Fire-and-forget: the
/// result shows up as a `widget:now-playing` change. Runs on the async pool (a cross-process call).
#[tauri::command(async)]
pub fn media_command(cmd: MediaCmd) {
    let Some(manager) = shared_manager().clone() else { return };
    let sent = manager.GetCurrentSession().and_then(|s| match cmd {
        MediaCmd::Prev => s.TrySkipPreviousAsync(),
        MediaCmd::PlayPause => s.TryTogglePlayPauseAsync(),
        MediaCmd::Next => s.TrySkipNextAsync(),
    });
    if let Err(e) = sent {
        tracing::warn!("media_command {cmd:?}: {e}");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Msg {
    Session,
    Properties,
    Playback,
    Stop,
}

/// What a burst of messages asks the media thread to re-read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Dirty {
    session: bool,
    properties: bool,
    playback: bool,
}

impl Dirty {
    /// Folds in one message; false for `Stop`.
    fn mark(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Session => self.session = true,
            Msg::Properties => self.properties = true,
            Msg::Playback => self.playback = true,
            Msg::Stop => return false,
        }
        true
    }
}

/// Blocks for the next message, then drains whatever else is queued. `None` on `Stop` or when
/// every sender is gone.
fn next_burst(rx: &Receiver<Msg>) -> Option<Dirty> {
    let mut dirty = Dirty::default();
    if !dirty.mark(rx.recv().ok()?) {
        return None;
    }
    while let Ok(msg) = rx.try_recv() {
        if !dirty.mark(msg) {
            return None;
        }
    }
    Some(dirty)
}

/// The current track as last read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Track {
    title: String,
    artist: String,
    art: Option<String>,
}

/// `fresh`, keeping the previous art when `fresh` has none but is the same track: apps often fail
/// to serve a thumbnail for a moment while they update it.
fn keep_art(prev: &Track, fresh: Track) -> Track {
    if fresh.art.is_none() && fresh.title == prev.title && fresh.artist == prev.artist {
        Track { art: prev.art.clone(), ..fresh }
    } else {
        fresh
    }
}

fn media_state(has_session: bool, track: &Track, playing: bool) -> MediaState {
    if !has_session {
        return MediaState::default();
    }
    MediaState {
        has_session,
        title: track.title.clone(),
        artist: track.artist.clone(),
        playing,
        art: track.art.clone(),
    }
}

/// A handler that queues `msg` for the media thread.
fn notify<S: RuntimeType + 'static, A: RuntimeType + 'static>(tx: &Sender<Msg>, msg: Msg) -> TypedEventHandler<S, A> {
    let tx = tx.clone();
    TypedEventHandler::new(move |_, _| {
        let _ = tx.send(msg);
        Ok(())
    })
}

/// The current session and its event registrations.
#[derive(Default)]
struct Watched {
    session: Option<(Session, i64, i64)>,
}

impl Watched {
    /// Follows `manager`'s current session (none when nothing reports media).
    fn rebind(&mut self, manager: &Manager, tx: &Sender<Msg>) {
        self.unbind();
        // A null current session comes back as an error.
        let Ok(session) = manager.GetCurrentSession() else { return };
        let props = session.MediaPropertiesChanged(&notify(tx, Msg::Properties));
        let playback = session.PlaybackInfoChanged(&notify(tx, Msg::Playback));
        match (props, playback) {
            (Ok(p), Ok(b)) => self.session = Some((session, p, b)),
            (p, b) => {
                tracing::warn!("media: session events not registered: {:?} {:?}", p.as_ref().err(), b.as_ref().err());
                if let Ok(p) = p {
                    let _ = session.RemoveMediaPropertiesChanged(p);
                }
                if let Ok(b) = b {
                    let _ = session.RemovePlaybackInfoChanged(b);
                }
            }
        }
    }

    fn unbind(&mut self) {
        if let Some((session, props, playback)) = self.session.take() {
            // Fails harmlessly when the app behind the session has exited.
            let _ = session.RemoveMediaPropertiesChanged(props);
            let _ = session.RemovePlaybackInfoChanged(playback);
        }
    }

    fn session(&self) -> Option<&Session> {
        self.session.as_ref().map(|(s, _, _)| s)
    }
}

/// Title, artist (album artist when the app sets no artist) and art of `session`'s track.
fn read_track(session: &Session) -> anyhow::Result<Track> {
    let props = session.TryGetMediaPropertiesAsync()?.join()?;
    let title = props.Title()?.to_string_lossy();
    let mut artist = props.Artist()?.to_string_lossy();
    if artist.is_empty() {
        artist = props.AlbumArtist().map(|a| a.to_string_lossy()).unwrap_or_default();
    }
    let art = match props.Thumbnail() {
        Ok(thumbnail) => match cache_thumbnail(&thumbnail) {
            Ok(name) => Some(dockimg::url("art", &name)),
            Err(e) => {
                tracing::debug!("media: no art: {e:#}");
                None
            }
        },
        Err(_) => None,
    };
    Ok(Track { title, artist, art })
}

fn read_playing(session: &Session) -> bool {
    session.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()).is_ok_and(|s| s == PlaybackStatus::Playing)
}

/// Reads the first `size` bytes of `input`.
fn read_input(input: &IInputStream, size: u64) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(size > 0 && size <= ART_MAX_BYTES, "unexpected size {size}");
    let reader = DataReader::CreateDataReader(input)?;
    let loaded = reader.LoadAsync(size as u32)?.join()?;
    let mut buf = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut buf)?;
    Ok(buf)
}

fn cache_thumbnail(thumbnail: &IRandomAccessStreamReference) -> anyhow::Result<String> {
    let stream = thumbnail.OpenReadAsync()?.join()?;
    let bytes = read_input(&stream.GetInputStreamAt(0)?, stream.Size()?)?;
    cache_art(&dockimg::cache_dir("art"), &bytes, |b| to_png(b, ART_MAX_PX))
}

/// FNV-1a (64-bit): names art files by content, stable across builds (unlike `DefaultHasher`).
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// `(w, h)` scaled down to fit in `max` × `max`, keeping the aspect ratio; never upscaled.
fn fit_within(w: u32, h: u32, max: u32) -> (u32, u32) {
    if w <= max && h <= max {
        return (w, h);
    }
    let scale = f64::from(max) / f64::from(w.max(h));
    let side = |v: u32| ((f64::from(v) * scale).round() as u32).clamp(1, max);
    (side(w), side(h))
}

/// Any image WIC decodes (JPEG, PNG, BMP, ...) as PNG, scaled down to fit `max_px`.
fn to_png(bytes: &[u8], max_px: u32) -> anyhow::Result<Vec<u8>> {
    let input = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&input)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    input.Seek(0)?;

    let decoder = BitmapDecoder::CreateAsync(&input)?.join()?;
    let (w, h) = fit_within(decoder.PixelWidth()?, decoder.PixelHeight()?, max_px);
    let transform = BitmapTransform::new()?;
    transform.SetScaledWidth(w)?;
    transform.SetScaledHeight(h)?;
    transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    let bitmap = decoder
        .GetSoftwareBitmapTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()?;

    let output = InMemoryRandomAccessStream::new()?;
    let encoder = BitmapEncoder::CreateAsync(BitmapEncoder::PngEncoderId()?, &output)?.join()?;
    encoder.SetSoftwareBitmap(&bitmap)?;
    encoder.FlushAsync()?.join()?;
    read_input(&output.GetInputStreamAt(0)?, output.Size()?)
}

/// Stores `thumbnail` as `<dir>/<content hash>.png` (via `transcode`) unless it is already there,
/// and returns the file name. Keeps the newest [`ART_KEEP`] files.
fn cache_art(dir: &Path, thumbnail: &[u8], transcode: impl FnOnce(&[u8]) -> anyhow::Result<Vec<u8>>) -> anyhow::Result<String> {
    let name = format!("{:016x}.png", fnv1a64(thumbnail));
    let path = dir.join(&name);
    if path.is_file() {
        // Touch it, so pruning counts it as recent.
        let _ = fs::File::options().write(true).open(&path).and_then(|f| f.set_modified(SystemTime::now()));
        return Ok(name);
    }
    let png = transcode(thumbnail)?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.tmp"));
    fs::write(&tmp, &png)?;
    fs::rename(&tmp, &path)?;
    prune(dir, ART_KEEP);
    Ok(name)
}

/// Deletes all but the `keep` most recently modified PNGs in `dir`.
fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, std::path::PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "png"))
        .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, p) in files.drain(keep..) {
        let _ = fs::remove_file(p);
    }
}

/// Backs the `now-playing` widget.
#[derive(Default)]
pub struct MediaService {
    /// The media thread's queue while it runs.
    tx: Mutex<Option<Sender<Msg>>>,
}

impl Service for MediaService {
    fn widget_id(&self) -> &'static str {
        "now-playing"
    }

    /// Spawns the media thread; the session manager is requested there, off the setup path.
    fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()> {
        let mut slot = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        let thread_tx = tx.clone();
        std::thread::Builder::new().name("media".into()).spawn(move || run(ctx, thread_tx, rx))?;
        *slot = Some(tx);
        Ok(())
    }

    fn stop(&self) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = tx.send(Msg::Stop);
        }
    }
}

fn run(ctx: ServiceCtx, tx: Sender<Msg>, rx: Receiver<Msg>) {
    let emitter = ChangeEmitter::<MediaState>::new(ctx.app, EVENT, ctx.snapshots);
    emitter.emit(MediaState::default());
    let manager = match Manager::RequestAsync().and_then(|op| op.join()) {
        Ok(m) => m,
        Err(e) => {
            tracing::error!("media: session manager unavailable: {e}");
            return;
        }
    };
    let session_changed = manager.CurrentSessionChanged(&notify(&tx, Msg::Session));
    if let Err(e) = &session_changed {
        tracing::warn!("media: CurrentSessionChanged not registered: {e}");
    }
    *shared_manager() = Some(manager.clone());

    let mut watched = Watched::default();
    let mut track = Track::default();
    let mut playing = false;
    let mut dirty = Dirty { session: true, properties: true, playback: true };
    loop {
        if dirty.session {
            watched.rebind(&manager, &tx);
            track = Track::default();
            dirty.properties = true;
            dirty.playback = true;
        }
        if dirty.properties {
            let fresh = watched.session().map(read_track);
            track = match fresh {
                Some(Ok(fresh)) => keep_art(&track, fresh),
                Some(Err(e)) => {
                    tracing::debug!("media: properties unavailable: {e:#}");
                    Track::default()
                }
                None => Track::default(),
            };
        }
        if dirty.playback {
            playing = watched.session().is_some_and(read_playing);
        }
        let state = media_state(watched.session().is_some(), &track, playing);
        PLAYING.store(state.playing, Ordering::Release);
        emitter.emit(state);
        match next_burst(&rx) {
            Some(d) => dirty = d,
            None => break,
        }
    }

    watched.unbind();
    if let Ok(token) = session_changed {
        let _ = manager.RemoveCurrentSessionChanged(token);
    }
    *shared_manager() = None;
    PLAYING.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn not_playing_while_the_service_is_not_running() {
        assert!(!is_playing());
    }

    #[test]
    fn payload_wire_format() {
        let s = MediaState { has_session: true, title: "T".into(), artist: "A".into(), playing: true, art: None };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({ "has_session": true, "title": "T", "artist": "A", "playing": true, "art": null })
        );
        assert_eq!(serde_json::from_str::<MediaCmd>("\"prev\"").unwrap(), MediaCmd::Prev);
        assert_eq!(serde_json::from_str::<MediaCmd>("\"play_pause\"").unwrap(), MediaCmd::PlayPause);
        assert_eq!(serde_json::from_str::<MediaCmd>("\"next\"").unwrap(), MediaCmd::Next);
    }

    #[test]
    fn no_session_publishes_an_empty_state() {
        let track = Track { title: "T".into(), artist: "A".into(), art: Some("u".into()) };
        assert_eq!(media_state(false, &track, true), MediaState::default());
        assert_eq!(
            media_state(true, &track, true),
            MediaState { has_session: true, title: "T".into(), artist: "A".into(), playing: true, art: Some("u".into()) }
        );
    }

    #[test]
    fn missing_art_keeps_the_previous_art_only_for_the_same_track() {
        let prev = Track { title: "T".into(), artist: "A".into(), art: Some("old".into()) };
        let same = Track { art: None, ..prev.clone() };
        assert_eq!(keep_art(&prev, same).art.as_deref(), Some("old"));
        let next = Track { title: "U".into(), artist: "A".into(), art: None };
        assert_eq!(keep_art(&prev, next).art, None);
        let new_art = Track { art: Some("new".into()), ..prev.clone() };
        assert_eq!(keep_art(&prev, new_art).art.as_deref(), Some("new"));
    }

    #[test]
    fn a_burst_of_messages_is_one_re_read() {
        let (tx, rx) = mpsc::channel();
        for m in [Msg::Properties, Msg::Properties, Msg::Playback] {
            tx.send(m).unwrap();
        }
        assert_eq!(next_burst(&rx), Some(Dirty { session: false, properties: true, playback: true }));
        tx.send(Msg::Session).unwrap();
        tx.send(Msg::Stop).unwrap();
        assert_eq!(next_burst(&rx), None);
        drop(tx);
        assert_eq!(next_burst(&rx), None);
    }

    #[test]
    fn fnv1a64_matches_the_reference_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn fit_within_scales_down_only() {
        assert_eq!(fit_within(300, 300, 320), (300, 300));
        assert_eq!(fit_within(1280, 720, 320), (320, 180));
        assert_eq!(fit_within(720, 1280, 320), (180, 320));
        assert_eq!(fit_within(2, 5000, 320), (1, 320));
    }

    #[test]
    fn art_is_transcoded_once_per_distinct_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let mut calls = 0;
        let name = cache_art(dir.path(), b"thumb", |_| {
            calls += 1;
            Ok(b"png".to_vec())
        })
        .unwrap();
        assert_eq!(name, format!("{:016x}.png", fnv1a64(b"thumb")));
        assert_eq!(fs::read(dir.path().join(&name)).unwrap(), b"png");
        let again = cache_art(dir.path(), b"thumb", |_| panic!("cached art must not be transcoded again")).unwrap();
        assert_eq!(again, name);
        assert_eq!(calls, 1);
        assert!(cache_art(dir.path(), b"bad", |_| anyhow::bail!("not an image")).is_err());
        assert!(!dir.path().join(format!("{:016x}.png", fnv1a64(b"bad"))).exists());
    }

    #[test]
    fn prune_keeps_the_newest_files() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        for i in 0..5u64 {
            let p = dir.path().join(format!("{i}.png"));
            fs::write(&p, b"x").unwrap();
            let f = fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(now - Duration::from_secs(100 - i)).unwrap();
        }
        fs::write(dir.path().join("keep.txt"), b"x").unwrap();
        prune(dir.path(), 2);
        let mut left: Vec<String> =
            fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, vec!["3.png", "4.png", "keep.txt"]);
    }

    /// A `w`×`h` 24-bit BMP, every pixel `bgr`: a non-PNG input for the transcoder.
    fn bmp(w: u32, h: u32, bgr: [u8; 3]) -> Vec<u8> {
        let row = (w * 3).div_ceil(4) * 4;
        let size = 54 + row * h;
        let mut b = Vec::with_capacity(size as usize);
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&54u32.to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&(w as i32).to_le_bytes());
        b.extend_from_slice(&(h as i32).to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&24u16.to_le_bytes());
        b.extend_from_slice(&[0; 24]);
        for _ in 0..h {
            for _ in 0..w {
                b.extend_from_slice(&bgr);
            }
            b.resize(b.len() + (row - w * 3) as usize, 0);
        }
        b
    }

    #[test]
    fn transcodes_any_image_to_a_scaled_down_png() {
        let png = to_png(&bmp(640, 320, [0x30, 0x60, 0x90]), 320).unwrap();
        let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (320, 160));
        assert_eq!(img.get_pixel(160, 80).0, [0x90, 0x60, 0x30, 0xff]);

        let small = to_png(&bmp(4, 2, [0, 0, 0xff]), 320).unwrap();
        let img = image::load_from_memory_with_format(&small, image::ImageFormat::Png).unwrap();
        assert_eq!((img.width(), img.height()), (4, 2));

        assert!(to_png(b"not an image", 320).is_err());
    }
}
