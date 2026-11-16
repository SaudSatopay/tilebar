//! Now Playing: the current session of Windows' global media transport controls (spec §5.5),
//! which every app that reports to the media flyout publishes (Spotify, browsers, players).
//!
//! A `media` thread owns the session manager, which it requests until it comes (it can be slow
//! at logon): backing off to every 10 min, and at once on resume from sleep. WinRT raises
//! `CurrentSessionChanged` and the current session's `MediaPropertiesChanged` /
//! `PlaybackInfoChanged` on pool threads; the handlers only queue a message, and the thread
//! coalesces a burst into one re-read and one (change-only) emit. Cover art is transcoded to PNG once per distinct thumbnail and served from
//! `cache\art` through the `dockimg` scheme.
//!
//! The service ignores `ServiceCtx::paused`: it does no work between OS events, and
//! [`is_playing`] must stay true while a fullscreen video plays (screen time reads it).

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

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
    GlobalSystemMediaTransportControlsSessionMediaProperties as MediaProperties,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};
use windows::Storage::Streams::{DataReader, DataWriter, IInputStream, InMemoryRandomAccessStream};
use windows_future::{AsyncOperationCompletedHandler, IAsyncOperation};

use super::{Service, ServiceCtx};
use crate::dockimg;
use crate::emit::ChangeEmitter;
use crate::shell::msgwindow::{self, ShellMsg};

const EVENT: &str = "widget:now-playing";
/// Longest side of a cached art PNG: the popover's art at 200% scaling, with room to spare.
const ART_MAX_PX: u32 = 320;
/// Art files kept in the cache; the oldest beyond this are deleted.
const ART_KEEP: usize = 64;
/// Thumbnails larger than this are not read.
const ART_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Longest wait for a cross-process WinRT call (the media broker, or the app behind a session).
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest wait for the session manager, which can be slow to come up at logon.
const MANAGER_TIMEOUT: Duration = Duration::from_secs(10);
/// `PBT_APMRESUMEAUTOMATIC`.
const PBT_APMRESUMEAUTOMATIC: u32 = 0x0012;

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

/// The parts of a WinRT async operation that a bounded wait needs; tests substitute a fake.
trait AsyncOp {
    type Output;
    /// Arranges for `done` to be signalled when the operation finishes (at once if it has).
    fn on_complete(&self, done: SyncSender<()>) -> anyhow::Result<()>;
    fn results(&self) -> anyhow::Result<Self::Output>;
    fn cancel(&self);
}

impl<T: RuntimeType + 'static> AsyncOp for IAsyncOperation<T> {
    type Output = T;

    fn on_complete(&self, done: SyncSender<()>) -> anyhow::Result<()> {
        self.SetCompleted(&AsyncOperationCompletedHandler::new(move |_, _| {
            let _ = done.try_send(());
            Ok(())
        }))?;
        Ok(())
    }

    fn results(&self) -> anyhow::Result<T> {
        Ok(self.GetResults()?)
    }

    fn cancel(&self) {
        let _ = self.Cancel();
    }
}

/// Waits at most `timeout` for `op`, then cancels it and fails. `join()` waits forever, so a hung
/// source app (a stalled thumbnail, a "Not responding" player) would freeze Now Playing, leave
/// [`is_playing`] stale and keep the service from stopping.
fn wait<O: AsyncOp>(op: &O, timeout: Duration) -> anyhow::Result<O::Output> {
    let (done, finished) = mpsc::sync_channel(1);
    op.on_complete(done)?;
    match finished.recv_timeout(timeout) {
        Ok(()) => op.results(),
        Err(e) => {
            op.cancel();
            anyhow::bail!("no result within {timeout:?} ({e})")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Msg {
    Session,
    Properties,
    Playback,
    /// The art worker's result for art request `.0`: the art URL, or none if the fetch failed.
    Art(u64, Option<String>),
    /// Resumed from sleep (only forwarded while the session manager is still being retried).
    Resume,
    Stop,
}

/// The wait before the next session-manager request after `failures` failed ones in a row:
/// 10 s, 30 s, 2 min, then every 10 min. Never tighter: each request already waits up to
/// [`MANAGER_TIMEOUT`].
fn manager_retry_delay(failures: u32) -> Duration {
    Duration::from_secs(match failures {
        0 | 1 => 10,
        2 => 30,
        3 => 120,
        _ => 600,
    })
}

/// How a wait between session-manager requests ended.
#[derive(Debug, PartialEq, Eq)]
enum RetryWake {
    /// Its timer ran out: next request, on schedule.
    Retry,
    /// Resumed from sleep: request at once and start the backoff over.
    RetryNow,
    /// Something that doesn't end the wait.
    KeepWaiting,
    /// The service stopped.
    Stop,
}

fn retry_wake(r: Result<Msg, RecvTimeoutError>) -> RetryWake {
    match r {
        Err(RecvTimeoutError::Timeout) => RetryWake::Retry,
        Ok(Msg::Resume) => RetryWake::RetryNow,
        Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => RetryWake::Stop,
        Ok(_) => RetryWake::KeepWaiting,
    }
}

/// Forwards resume-from-sleep to the media thread as [`Msg::Resume`] while it lives. Started
/// only after a failed manager request; dropping it stops the forwarding, and the forwarder
/// thread ends (unsubscribing) at the next shell message.
struct ResumeWatch(Arc<AtomicBool>);

impl ResumeWatch {
    fn start(tx: Sender<Msg>) -> Option<ResumeWatch> {
        let active = Arc::new(AtomicBool::new(true));
        let alive = active.clone();
        let shell = msgwindow::subscribe();
        let spawned = std::thread::Builder::new().name("media-resume".into()).spawn(move || {
            while let Ok(msg) = shell.recv() {
                if !alive.load(Ordering::Acquire) {
                    return;
                }
                if matches!(msg, ShellMsg::Power(PBT_APMRESUMEAUTOMATIC)) && tx.send(Msg::Resume).is_err() {
                    return;
                }
            }
        });
        match spawned {
            Ok(_) => Some(ResumeWatch(active)),
            Err(e) => {
                tracing::warn!("media: no resume watch, retries stay on their timer: {e}");
                None
            }
        }
    }
}

impl Drop for ResumeWatch {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Requests the session manager until it comes, or `None` if the service stops first. After a
/// failure it waits per [`manager_retry_delay`], or less if the PC resumes from sleep. The
/// first try (the usual case) needs no thread or timer, and none is left once it is obtained.
fn obtain_manager(tx: &Sender<Msg>, rx: &Receiver<Msg>) -> Option<Manager> {
    let mut failures = 0u32;
    let mut resume_watch: Option<ResumeWatch> = None;
    loop {
        let err = match Manager::RequestAsync().map_err(anyhow::Error::from).and_then(|op| wait(&op, MANAGER_TIMEOUT)) {
            Ok(m) => {
                if failures > 0 {
                    tracing::info!("media: session manager available after {failures} failed request(s)");
                }
                return Some(m);
            }
            Err(e) => e,
        };
        failures += 1;
        let delay = manager_retry_delay(failures);
        tracing::warn!("media: session manager unavailable ({err:#}); retrying in {delay:?} or on resume");
        if resume_watch.is_none() {
            resume_watch = ResumeWatch::start(tx.clone());
        }
        let deadline = Instant::now() + delay;
        loop {
            match retry_wake(rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))) {
                RetryWake::Retry => break,
                RetryWake::RetryNow => {
                    failures = 0;
                    break;
                }
                RetryWake::KeepWaiting => {}
                RetryWake::Stop => return None,
            }
        }
    }
}

/// What a burst of messages asks the media thread to do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Dirty {
    session: bool,
    properties: bool,
    playback: bool,
    /// The newest art result in the burst.
    art: Option<(u64, Option<String>)>,
}

impl Dirty {
    /// Folds in one message; false for `Stop`.
    fn mark(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Session => self.session = true,
            Msg::Properties => self.properties = true,
            Msg::Playback => self.playback = true,
            Msg::Art(generation, art) => self.art = Some((generation, art)),
            // Only meaningful while the manager is retried; a late one is harmless.
            Msg::Resume => {}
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

/// What the media thread publishes, built from what it has read so far. Text and play state are
/// published as soon as they are read; art follows from the art worker as a later update, tagged
/// with the read it belongs to so a stale fetch can't land on a newer track.
#[derive(Debug, Default)]
struct Model {
    has_session: bool,
    track: Track,
    playing: bool,
    /// Bumped by every properties read and session change; art results carry the value they were
    /// requested under.
    art_generation: u64,
}

impl Model {
    fn session_changed(&mut self, has_session: bool) {
        self.has_session = has_session;
        self.track = Track::default();
        self.art_generation += 1;
    }

    /// A properties read: the new text, publishable at once. The art carries over only for the
    /// same track (apps often serve no thumbnail for a moment while they update it); a new track
    /// has none until its fetch lands. Returns the generation to tag that fetch with.
    fn text_read(&mut self, title: String, artist: String) -> u64 {
        let same = self.track.title == title && self.track.artist == artist;
        let art = if same { self.track.art.take() } else { None };
        self.track = Track { title, artist, art };
        self.art_generation += 1;
        self.art_generation
    }

    fn read_failed(&mut self) {
        self.track = Track::default();
        self.art_generation += 1;
    }

    /// The art worker's result: applied only to the read it was requested for. A failed fetch
    /// keeps the art the track already has.
    fn art_fetched(&mut self, generation: u64, art: Option<String>) {
        if generation == self.art_generation && art.is_some() {
            self.track.art = art;
        }
    }

    fn state(&self) -> MediaState {
        if !self.has_session {
            return MediaState::default();
        }
        MediaState {
            has_session: true,
            title: self.track.title.clone(),
            artist: self.track.artist.clone(),
            playing: self.playing,
            art: self.track.art.clone(),
        }
    }
}

/// A handler that queues `msg` for the media thread.
fn notify<S: RuntimeType + 'static, A: RuntimeType + 'static>(tx: &Sender<Msg>, msg: Msg) -> TypedEventHandler<S, A> {
    let tx = tx.clone();
    TypedEventHandler::new(move |_, _| {
        let _ = tx.send(msg.clone());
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

/// Title and artist (album artist when the app sets no artist) of `session`'s track, plus the
/// properties object the art worker reads the thumbnail from.
fn read_properties(session: &Session) -> anyhow::Result<(String, String, MediaProperties)> {
    let props = wait(&session.TryGetMediaPropertiesAsync()?, CALL_TIMEOUT)?;
    let title = props.Title()?.to_string_lossy();
    let mut artist = props.Artist()?.to_string_lossy();
    if artist.is_empty() {
        artist = props.AlbumArtist().map(|a| a.to_string_lossy()).unwrap_or_default();
    }
    Ok((title, artist, props))
}

fn read_playing(session: &Session) -> bool {
    session.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()).is_ok_and(|s| s == PlaybackStatus::Playing)
}

/// Reads the first `size` bytes of `input`, waiting at most [`CALL_TIMEOUT`] (a thumbnail stream
/// is served by the source app).
fn read_input(input: &IInputStream, size: u64) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(size > 0 && size <= ART_MAX_BYTES, "unexpected size {size}");
    let reader = DataReader::CreateDataReader(input)?;
    let loaded = wait(&reader.LoadAsync(size as u32)?, CALL_TIMEOUT)?;
    let mut buf = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut buf)?;
    Ok(buf)
}

/// The track's cover art as a cached PNG; returns its file name.
fn cache_thumbnail(props: &MediaProperties) -> anyhow::Result<String> {
    let stream = wait(&props.Thumbnail()?.OpenReadAsync()?, CALL_TIMEOUT)?;
    let bytes = read_input(&stream.GetInputStreamAt(0)?, stream.Size()?)?;
    cache_art(&dockimg::cache_dir("art"), &bytes, |b| to_png(b, ART_MAX_PX))
}

/// Fetches cover art off the media thread, so a slow thumbnail never holds back title or play
/// state. Takes `(generation, properties)` requests, skips any a newer one has replaced, and posts
/// `Msg::Art` back. Ends when the request sender is dropped.
fn spawn_art_worker(results: Sender<Msg>) -> std::io::Result<Sender<(u64, MediaProperties)>> {
    let (requests, rx) = mpsc::channel::<(u64, MediaProperties)>();
    std::thread::Builder::new().name("media-art".into()).spawn(move || {
        while let Ok(mut request) = rx.recv() {
            while let Ok(newer) = rx.try_recv() {
                request = newer;
            }
            let (generation, props) = request;
            let art = match cache_thumbnail(&props) {
                Ok(name) => Some(dockimg::url("art", &name)),
                Err(e) => {
                    tracing::debug!("media: no art: {e:#}");
                    None
                }
            };
            if results.send(Msg::Art(generation, art)).is_err() {
                break;
            }
        }
    })?;
    Ok(requests)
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

/// Any image WIC decodes (JPEG, PNG, BMP, ...) as PNG, scaled down to fit `max_px`. Its `join()`s
/// wait on in-process WIC work over in-memory streams, never on another app.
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
    let Some(manager) = obtain_manager(&tx, &rx) else { return };
    let session_changed = manager.CurrentSessionChanged(&notify(&tx, Msg::Session));
    if let Err(e) = &session_changed {
        tracing::warn!("media: CurrentSessionChanged not registered: {e}");
    }
    *shared_manager() = Some(manager.clone());
    let art_requests = spawn_art_worker(tx.clone())
        .inspect_err(|e| tracing::warn!("media: no art worker, art disabled: {e}"))
        .ok();

    let mut watched = Watched::default();
    let mut model = Model::default();
    let mut dirty = Dirty { session: true, properties: true, playback: true, art: None };
    loop {
        if dirty.session {
            watched.rebind(&manager, &tx);
            model.session_changed(watched.session().is_some());
            dirty.properties = true;
            dirty.playback = true;
        }
        if dirty.playback {
            model.playing = watched.session().is_some_and(read_playing);
        }
        if dirty.properties {
            match watched.session().map(read_properties) {
                Some(Ok((title, artist, props))) => {
                    let generation = model.text_read(title, artist);
                    if let Some(requests) = &art_requests {
                        let _ = requests.send((generation, props));
                    }
                }
                Some(Err(e)) => {
                    tracing::debug!("media: properties unavailable: {e:#}");
                    model.read_failed();
                }
                None => model.read_failed(),
            }
        }
        if let Some((generation, art)) = dirty.art.take() {
            model.art_fetched(generation, art);
        }
        let state = model.state();
        PLAYING.store(state.playing, Ordering::Release);
        emitter.emit(state);
        match next_burst(&rx) {
            Some(d) => dirty = d,
            None => break,
        }
    }

    // Dropping `art_requests` ends the art worker after its current (bounded) fetch.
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
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    #[test]
    fn not_playing_while_the_service_is_not_running() {
        assert!(!is_playing());
    }

    // Final review I2: the session manager is retried, never in a tight loop.
    #[test]
    fn manager_retries_back_off_to_every_ten_minutes() {
        let s = |n: u64| Duration::from_secs(n);
        let waits: Vec<Duration> = (1..=6).map(manager_retry_delay).collect();
        assert_eq!(waits, vec![s(10), s(30), s(120), s(600), s(600), s(600)]);
        assert_eq!(manager_retry_delay(u32::MAX), s(600));
    }

    #[test]
    fn a_retry_wait_ends_on_its_timer_a_resume_or_stop() {
        use RecvTimeoutError::{Disconnected, Timeout};
        assert_eq!(retry_wake(Err(Timeout)), RetryWake::Retry);
        // Resume from sleep: retry at once, with the backoff started over.
        assert_eq!(retry_wake(Ok(Msg::Resume)), RetryWake::RetryNow);
        assert_eq!(retry_wake(Ok(Msg::Stop)), RetryWake::Stop);
        assert_eq!(retry_wake(Err(Disconnected)), RetryWake::Stop);
        // Nothing else is sent before the manager exists; a stray message just keeps waiting.
        assert_eq!(retry_wake(Ok(Msg::Session)), RetryWake::KeepWaiting);
        assert_eq!(retry_wake(Ok(Msg::Art(1, None))), RetryWake::KeepWaiting);
    }

    #[test]
    fn a_stray_resume_after_the_manager_came_changes_nothing() {
        let mut d = Dirty::default();
        assert!(d.mark(Msg::Resume));
        assert_eq!(d, Dirty::default());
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

    /// An async operation that completes at once, later on another thread, or never.
    struct FakeOp {
        after: Option<Duration>,
        result: Result<u32, &'static str>,
        cancels: AtomicUsize,
        /// Holds the completion signal of an operation that never completes, so the wait sees a
        /// silent operation rather than a dropped one.
        parked: Mutex<Option<SyncSender<()>>>,
    }

    impl FakeOp {
        fn new(after: Option<Duration>, result: Result<u32, &'static str>) -> Self {
            FakeOp { after, result, cancels: AtomicUsize::new(0), parked: Mutex::new(None) }
        }
        fn cancels(&self) -> usize {
            self.cancels.load(Ordering::SeqCst)
        }
    }

    impl AsyncOp for FakeOp {
        type Output = u32;
        fn on_complete(&self, done: SyncSender<()>) -> anyhow::Result<()> {
            match self.after {
                Some(d) if d.is_zero() => {
                    let _ = done.try_send(());
                }
                Some(d) => {
                    std::thread::spawn(move || {
                        std::thread::sleep(d);
                        let _ = done.try_send(());
                    });
                }
                None => *self.parked.lock().unwrap() = Some(done),
            }
            Ok(())
        }
        fn results(&self) -> anyhow::Result<u32> {
            self.result.map_err(anyhow::Error::msg)
        }
        fn cancel(&self) {
            self.cancels.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn wait_returns_the_result_of_an_operation_that_completes() {
        let now = FakeOp::new(Some(Duration::ZERO), Ok(7));
        assert_eq!(wait(&now, Duration::from_secs(5)).unwrap(), 7);
        let later = FakeOp::new(Some(Duration::from_millis(30)), Ok(8));
        assert_eq!(wait(&later, Duration::from_secs(5)).unwrap(), 8);
        let failed = FakeOp::new(Some(Duration::ZERO), Err("boom"));
        assert_eq!(wait(&failed, Duration::from_secs(5)).unwrap_err().to_string(), "boom");
        assert_eq!(now.cancels() + later.cancels() + failed.cancels(), 0);
    }

    #[test]
    fn wait_gives_up_on_a_hung_operation_and_cancels_it() {
        let hung = FakeOp::new(None, Ok(1));
        let started = Instant::now();
        let err = wait(&hung, Duration::from_millis(50)).unwrap_err();
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(50) && waited < Duration::from_secs(2), "{waited:?}");
        assert!(err.to_string().starts_with("no result within 50ms"), "{err}");
        assert_eq!(hung.cancels(), 1);
    }

    #[test]
    fn wait_completes_a_real_winrt_operation() {
        let stream = InMemoryRandomAccessStream::new().unwrap();
        let writer = DataWriter::CreateDataWriter(&stream).unwrap();
        writer.WriteBytes(b"abc").unwrap();
        assert_eq!(wait(&writer.StoreAsync().unwrap(), Duration::from_secs(5)).unwrap(), 3);
    }

    fn playing_session() -> Model {
        let mut m = Model::default();
        m.session_changed(true);
        m.playing = true;
        m
    }

    #[test]
    fn title_and_play_state_publish_before_the_art_arrives() {
        let mut m = playing_session();
        let generation = m.text_read("T".into(), "A".into());
        assert_eq!(
            m.state(),
            MediaState { has_session: true, title: "T".into(), artist: "A".into(), playing: true, art: None }
        );
        m.art_fetched(generation, Some("art-t".into()));
        assert_eq!(m.state().art.as_deref(), Some("art-t"));
    }

    #[test]
    fn a_new_track_never_shows_the_previous_tracks_art() {
        let mut m = playing_session();
        let first = m.text_read("T".into(), "A".into());
        m.art_fetched(first, Some("art-t".into()));
        let second = m.text_read("U".into(), "A".into());
        assert_eq!(m.state().art, None);
        // A late result for the earlier read is dropped.
        m.art_fetched(first, Some("art-t".into()));
        assert_eq!(m.state().art, None);
        m.art_fetched(second, Some("art-u".into()));
        assert_eq!(m.state().art.as_deref(), Some("art-u"));
    }

    #[test]
    fn the_same_track_keeps_its_art_across_re_reads_and_failed_fetches() {
        let mut m = playing_session();
        let generation = m.text_read("T".into(), "A".into());
        m.art_fetched(generation, Some("art-t".into()));
        let generation = m.text_read("T".into(), "A".into());
        assert_eq!(m.state().art.as_deref(), Some("art-t"));
        m.art_fetched(generation, None);
        assert_eq!(m.state().art.as_deref(), Some("art-t"));
    }

    #[test]
    fn no_session_or_a_failed_read_publishes_no_track() {
        let mut m = playing_session();
        let generation = m.text_read("T".into(), "A".into());
        m.read_failed();
        m.art_fetched(generation, Some("art-t".into()));
        assert_eq!(m.state(), MediaState { has_session: true, playing: true, ..MediaState::default() });
        m.session_changed(false);
        assert_eq!(m.state(), MediaState::default());
    }

    #[test]
    fn a_burst_of_messages_is_one_re_read() {
        let (tx, rx) = mpsc::channel();
        for m in [Msg::Properties, Msg::Art(1, None), Msg::Properties, Msg::Playback, Msg::Art(2, Some("a".into()))] {
            tx.send(m).unwrap();
        }
        assert_eq!(
            next_burst(&rx),
            Some(Dirty { session: false, properties: true, playback: true, art: Some((2, Some("a".into()))) })
        );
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
