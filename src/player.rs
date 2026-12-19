//! Owns the player for one video: YouTube's embedded player, shown by the CouchTube kiosk window
//! itself (the page reports back over HTTP), or, as the fallback and by choice, mpv observed over
//! a persistent IPC connection.
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::{Child, Command},
    sync::Mutex,
    task::JoinHandle,
};

#[derive(Clone)]
pub struct Player(Arc<Mutex<Inner>>);
struct Inner {
    config: PathBuf,
    executable: PathBuf,
    /// Videos play in the browser window that shows CouchTube; otherwise (and as the fallback) in mpv.
    web: bool,
    running: Option<Running>,
    error: Option<String>,
    sequence: u64,
    ended: VecDeque<Ended>,
}
struct Running {
    /// mpv's process; the browser player has none because the kiosk window shows it.
    child: Option<Child>,
    directory: PathBuf,
    id: String,
    sequence: u64,
    details: Arc<StdMutex<Details>>,
    observer: JoinHandle<()>,
    /// Playing in the browser rather than mpv.
    web: bool,
    /// The player page the CouchTube window opens, for a browser session.
    page: Option<String>,
    started: Instant,
    launch: Launch,
}
/// What a video was started with, kept so mpv can take over if Firefox cannot play it.
#[derive(Clone)]
struct Launch {
    start: Option<f64>,
    firefox: Option<PathBuf>,
    subtitles: Option<String>,
    /// Twitch, SVT Play or TVP: always their own browser page, and no mpv to fall back to.
    embedded: bool,
    /// Movies mode: a local file, always played by mpv, with the title to show.
    file: Option<(PathBuf, String)>,
    /// Movies mode: seconds the subtitles are shifted by.
    sub_delay: f64,
}
/// How the Firefox page says playback ended.
#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Eof,
    Next,
    Quit,
    Error(i64),
}
/// A progress report from the player page.
#[derive(Debug, Default, serde::Deserialize)]
pub struct WebReport {
    pub session: u64,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub paused: Option<bool>,
    pub title: Option<String>,
    pub outcome: Option<String>,
    pub code: Option<i64>,
}
/// mpv takes over a video the browser player has not started playing after this long (for example
/// when no CouchTube window is open to show it).
const WEB_START_TIMEOUT: Duration = Duration::from_secs(20);
#[derive(Clone, Default)]
struct Details {
    title: Option<String>,
    position: Option<f64>,
    duration: Option<f64>,
    paused: bool,
    eof: bool,
    /// mpv only: the subtitle offset in seconds, and **G** (get subtitles) pressed in its window.
    sub_delay: Option<f64>,
    get_subs: bool,
    /// Firefox only: how the page ended playback, and commands waiting for its next report.
    outcome: Option<Outcome>,
    commands: Vec<Value>,
}
impl Running {
    fn status(&self) -> Status {
        let details = self
            .details
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        Status {
            playing: true,
            page: self.page.clone(),
            id: Some(self.id.clone()),
            session: Some(self.sequence),
            title: details.title,
            position: details.position,
            duration: details.duration,
            paused: details.paused,
            sub_delay: details.sub_delay,
            error: None,
        }
    }
    async fn finish(&mut self) {
        // Drain final end-file/property events before disposing of the socket.
        if tokio::time::timeout(Duration::from_millis(200), &mut self.observer)
            .await
            .is_err()
        {
            self.observer.abort();
        }
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.observer.abort();
        if !self.web {
            let _ = std::fs::remove_file(self.directory.join("ipc"));
            let _ = std::fs::remove_dir(&self.directory);
        }
    }
}
/// The message for a Twitch page that gave up. `-4` is the page saying the channel is offline;
/// `-3` is the backend's own start timeout; anything else is a player or network problem.
fn twitch_error(id: &str, code: i64) -> String {
    let channel = id.strip_prefix("twitch:").unwrap_or(id);
    match code {
        -4 if channel.starts_with("clip:") || channel.starts_with("vod:") => {
            "Twitch could not play this recording. It may have been deleted.".into()
        }
        -4 => format!("{channel} is offline right now."),
        -3 => "Twitch did not start playing. Check the network and try again.".into(),
        _ => "Twitch could not play this stream. Try again.".into(),
    }
}

/// The message for an SVT Play page that gave up (the codes come from `svt::Playable`, `-5` is the
/// browser not decoding any of the streams, `-3` the backend's own start timeout).
fn svt_error(code: i64) -> String {
    match code {
        -4 => "SVT Play has no stream for this here. Many programmes can only be watched in Sweden.".into(),
        -5 => "This browser cannot play SVT's video format.".into(),
        -6 => "This programme is copy-protected and cannot be played here.".into(),
        -7 => "SVT Play has no stream for this right now. It may not have been shown yet, or it has expired.".into(),
        -8 => "SVT Play does not know this programme.".into(),
        -3 => "SVT Play did not start playing. Check the network and try again.".into(),
        _ => "SVT Play could not play this. Try again.".into(),
    }
}

/// The message for a TVP channel that gave up; the same page and codes as SVT Play.
fn tvp_error(code: i64) -> String {
    match code {
        -4 => "TVP only shows this channel in Poland right now.".into(),
        -5 => "This browser cannot play TVP's video format.".into(),
        -7 => "TVP has no stream for this channel right now.".into(),
        -3 => "TVP did not start playing. Check the network and try again.".into(),
        _ => "TVP could not play this. Try again.".into(),
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub playing: bool,
    /// Player page the CouchTube window must show (browser playback only).
    pub page: Option<String>,
    pub id: Option<String>,
    pub session: Option<u64>,
    pub title: Option<String>,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub paused: bool,
    pub sub_delay: Option<f64>,
    pub error: Option<String>,
}
#[derive(Debug, PartialEq)]
pub enum EndReason {
    Finished,
    Next,
    Stopped,
    Failed,
}
pub struct Ended {
    pub status: Status,
    pub reason: EndReason,
}

impl Player {
    pub fn new(config: PathBuf) -> Result<Self> {
        let config = config
            .canonicalize()
            .context("could not find mpv config directory")?;
        Ok(Self(Arc::new(Mutex::new(Inner {
            config,
            executable: "mpv".into(),
            web: false,
            running: None,
            error: None,
            sequence: 0,
            ended: VecDeque::new(),
        }))))
    }
    /// Plays videos in the browser window that shows CouchTube instead of mpv. mpv still takes
    /// over for a video that YouTube will not play in an embedded player.
    pub async fn use_browser(&self) {
        self.0.lock().await.web = true;
    }
    pub async fn play(
        &self,
        id: &str,
        start: Option<f64>,
        firefox: Option<&Path>,
        subtitles: Option<&str>,
    ) -> Result<u64> {
        if !crate::ytdlp::is_video_id(id) || start.is_some_and(|v| !v.is_finite() || v < 0.0) {
            bail!("invalid video id or start position");
        }
        if subtitles.is_some_and(|language| !crate::profiles::valid_language(language)) {
            bail!("invalid subtitle language");
        }
        let mut inner = self.0.lock().await;
        inner.stop().await?;
        inner.error = None;
        let launch = Launch {
            start,
            firefox: firefox.map(Path::to_path_buf),
            subtitles: subtitles.map(str::to_owned),
            embedded: false,
            file: None,
            sub_delay: 0.0,
        };
        let sequence = inner.sequence + 1;
        let running = if inner.web {
            inner.launch_page(id, sequence, &launch)
        } else {
            inner.launch_mpv(id, sequence, &launch)?
        };
        inner.sequence = sequence;
        inner.running = Some(running);
        Ok(sequence)
    }
    /// Plays a live Twitch channel on `/twitch.html`, shown by the CouchTube window. Twitch always
    /// plays in the browser (the embedded player is the only route), whatever `COUCHTUBE_PLAYER` says.
    pub async fn play_twitch(&self, login: &str) -> Result<u64> {
        if !crate::helix::is_login(login) {
            bail!("invalid Twitch channel name");
        }
        self.start_embedded(format!("twitch:{login}"), |sequence| format!("/twitch.html?c={login}&s={sequence}")).await
    }
    /// Plays a past broadcast (digits only) from `start` seconds. Its id is `twitch:vod:<id>` (not `twitch:v<id>`, which could be a channel called v1).
    pub async fn play_twitch_video(&self, video: &str, start: Option<f64>) -> Result<u64> {
        if !crate::helix::is_id(video) {
            bail!("invalid Twitch video id");
        }
        let start = start.filter(|s| s.is_finite() && *s >= 1.0).map_or(0, |s| s as u64);
        self.start_embedded(format!("twitch:vod:{video}"), |sequence| format!("/twitch.html?v={video}&t={start}&s={sequence}")).await
    }
    /// Plays a clip. Its id is `twitch:clip:<slug>`; clips have no position to resume.
    pub async fn play_twitch_clip(&self, slug: &str) -> Result<u64> {
        if !crate::gql::is_slug(slug) {
            bail!("invalid Twitch clip");
        }
        self.start_embedded(format!("twitch:clip:{slug}"), |sequence| format!("/twitch.html?clip={slug}&s={sequence}")).await
    }
    /// Plays an SVT Play video on `/svt.html` from `start` seconds. Its id is `svt:<video id>`.
    pub async fn play_svt(&self, video: &str, start: Option<f64>) -> Result<u64> {
        if !crate::svt::is_id(video) {
            bail!("invalid SVT video id");
        }
        let start = start.filter(|s| s.is_finite() && *s >= 1.0).map_or(0, |s| s as u64);
        self.start_embedded(format!("svt:{video}"), |sequence| format!("/svt.html?v={video}&t={start}&s={sequence}")).await
    }
    /// Plays an SVT live channel (`ch-svt1`, …). Its id is `svt:live:<channel>`.
    pub async fn play_svt_channel(&self, channel: &str) -> Result<u64> {
        if !crate::svt::is_channel(channel) {
            bail!("invalid SVT channel");
        }
        self.start_embedded(format!("svt:live:{channel}"), |sequence| format!("/svt.html?c={channel}&s={sequence}")).await
    }
    /// Plays a TVP live channel on SVT Play's player page. Its id is `tvp:live:<channel>`.
    pub async fn play_tvp_channel(&self, channel: &str) -> Result<u64> {
        if !crate::tvp::is_channel(channel) {
            bail!("invalid TVP channel");
        }
        self.start_embedded(format!("tvp:live:{channel}"), |sequence| format!("/svt.html?tvp={channel}&s={sequence}")).await
    }
    /// Plays a local file (Movies mode) in mpv, whatever `COUCHTUBE_PLAYER` says: the browser
    /// cannot decode most of what is on disk (HEVC, DTS, AC-3). Its id is `movies:<item id>`.
    /// `subtitles` is `off`, a language code, or `None` for the file's own default.
    pub async fn play_file(&self, item: &str, path: &Path, start: Option<f64>, title: &str, subtitles: Option<&str>, sub_delay: f64) -> Result<u64> {
        if !sub_delay.is_finite() || !crate::movies_library::is_id(item) || !path.is_absolute() || start.is_some_and(|v| !v.is_finite() || v < 0.0) {
            bail!("invalid file or start position");
        }
        if subtitles.is_some_and(|language| language != "off" && !crate::profiles::valid_language(language)) {
            bail!("invalid subtitle language");
        }
        let title: String = title.chars().filter(|c| !c.is_control()).take(200).collect();
        let mut inner = self.0.lock().await;
        inner.stop().await?;
        inner.error = None;
        let launch = Launch {
            start: start.filter(|s| *s >= 1.0),
            firefox: None,
            subtitles: subtitles.map(str::to_owned),
            embedded: false,
            file: Some((path.to_path_buf(), title)),
            sub_delay,
        };
        let sequence = inner.sequence + 1;
        let running = inner.launch_mpv(&format!("movies:{item}"), sequence, &launch)?;
        inner.sequence = sequence;
        inner.running = Some(running);
        Ok(sequence)
    }
    async fn start_embedded(&self, id: String, page: impl FnOnce(u64) -> String) -> Result<u64> {
        let mut inner = self.0.lock().await;
        inner.stop().await?;
        inner.error = None;
        let launch = Launch { start: None, firefox: None, subtitles: None, embedded: true, file: None, sub_delay: 0.0 };
        let sequence = inner.sequence + 1;
        let running = inner.launch_embedded_page(id, page(sequence), sequence, &launch);
        inner.sequence = sequence;
        inner.running = Some(running);
        Ok(sequence)
    }
    /// A report from the Firefox player page; returns the commands waiting for it.
    pub async fn web_report(&self, report: WebReport) -> Vec<Value> {
        let inner = self.0.lock().await;
        let Some(running) = inner.running.as_ref().filter(|r| r.web && r.sequence == report.session) else {
            return vec![];
        };
        let mut details = running.details.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(value) = report.position.filter(|v| v.is_finite() && *v >= 0.0) {
            details.position = Some(value);
        }
        if let Some(value) = report.duration.filter(|v| v.is_finite() && *v > 0.0) {
            details.duration = Some(value);
        }
        if let Some(paused) = report.paused {
            details.paused = paused;
        }
        if let Some(title) = report.title.filter(|t| !t.is_empty()) {
            details.title = Some(title);
        }
        match report.outcome.as_deref() {
            Some("eof") => { details.eof = true; details.outcome = Some(Outcome::Eof) }
            Some("next") => details.outcome = Some(Outcome::Next),
            Some("quit") => details.outcome = Some(Outcome::Quit),
            Some("error") => details.outcome = Some(Outcome::Error(report.code.unwrap_or(0))),
            _ => {}
        }
        std::mem::take(&mut details.commands)
    }
    pub async fn stop(&self) -> Result<()> {
        self.0.lock().await.stop().await
    }
    /// Send one command to the running mpv over a second IPC connection (mpv accepts several).
    pub async fn command(&self, command: &[Value]) -> Result<()> {
        let socket = {
            let inner = self.0.lock().await;
            let running = inner.running.as_ref().context("nothing is playing")?;
            if running.web {
                // The Firefox page picks these up with its next report.
                let mut details = running.details.lock().unwrap_or_else(|p| p.into_inner());
                if details.commands.len() < 50 {
                    details.commands.push(Value::Array(command.to_vec()));
                }
                return Ok(());
            }
            running.directory.join("ipc")
        };
        let line = format!("{}\n", json!({ "command": command }));
        let send = async {
            let mut stream = UnixStream::connect(&socket).await?;
            stream.write_all(line.as_bytes()).await?;
            stream.flush().await
        };
        tokio::time::timeout(Duration::from_secs(2), send)
            .await
            .context("mpv did not answer")?
            .context("could not send the command to mpv")
    }
    /// True once after **G** was pressed in mpv's window.
    pub async fn take_subs_request(&self) -> bool {
        let inner = self.0.lock().await;
        inner.running.as_ref().is_some_and(|r| std::mem::take(&mut r.details.lock().unwrap_or_else(|p| p.into_inner()).get_subs))
    }
    pub async fn status(&self) -> Result<Status> {
        let mut inner = self.0.lock().await;
        inner.reap().await?;
        Ok(inner
            .running
            .as_ref()
            .map(Running::status)
            .unwrap_or_else(|| Status {
                error: inner.error.clone(),
                ..Status::default()
            }))
    }
    pub async fn take_ended(&self) -> Result<Vec<Ended>> {
        let mut inner = self.0.lock().await;
        inner.reap().await?;
        Ok(inner.ended.drain(..).collect())
    }
}
impl Inner {
    fn runtime_directory(&self) -> Result<PathBuf> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory = base.join(format!("couchtube-{}-{nonce:x}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        Ok(directory)
    }

    fn launch_mpv(&self, id: &str, sequence: u64, launch: &Launch) -> Result<Running> {
        let directory = self.runtime_directory()?;
        let socket = directory.join("ipc");
        let mut command = Command::new(&self.executable);
        command
            .arg(format!("--config-dir={}", self.config.display()))
            .arg("--fullscreen")
            .arg("--idle=no")
            .arg("--keep-open=no")
            .arg("--input-terminal=no")
            .arg(format!("--input-ipc-server={}", socket.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some((file, title)) = &launch.file {
            // A local file: no yt-dlp; subtitles next to it (`Movie.sv.srt`) are picked up too.
            command.arg("--ytdl=no").arg("--sub-auto=fuzzy").arg(format!("--force-media-title={title}"));
            match launch.subtitles.as_deref() {
                Some("off") => {
                    command.arg("--sid=no");
                }
                Some(language) => {
                    command.arg(format!("--slang={language}")).arg("--sid=auto");
                }
                None => {}
            }
            if launch.sub_delay != 0.0 {
                command.arg(format!("--sub-delay={}", launch.sub_delay));
            }
            if let Some(start) = launch.start {
                command.arg(format!("--start={start}"));
            }
            command.arg("--").arg(file);
        } else {
            Self::youtube_arguments(&mut command, id, launch);
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = std::fs::remove_dir(directory);
                return Err(err).context("could not start mpv (is it installed?)");
            }
        };
        let details = Arc::new(StdMutex::new(Details::default()));
        let observer = tokio::spawn(observe(socket, details.clone()));
        Ok(Running {
            child: Some(child),
            directory,
            id: id.into(),
            sequence,
            details,
            observer,
            web: false,
            page: None,
            started: Instant::now(),
            launch: launch.clone(),
        })
    }

    fn youtube_arguments(command: &mut Command, id: &str, launch: &Launch) {
        command.arg("--ytdl-raw-options=ignore-config=");
        if let Some(folder) = &launch.firefox {
            command.arg(format!(
                "--ytdl-raw-options-append=cookies-from-browser=firefox:{}",
                folder.display()
            ));
        }
        match launch.subtitles.as_deref() {
            Some(language) => {
                // yt-dlp fetches the track (manual, else automatic); mpv shows it.
                command
                    .arg("--ytdl-raw-options-append=write-subs=")
                    .arg("--ytdl-raw-options-append=write-auto-subs=")
                    .arg(format!("--ytdl-raw-options-append=sub-langs={language}.*,{language}"))
                    .arg(format!("--slang={language}"))
                    .arg("--sid=auto");
            }
            None => {
                command.arg("--sid=no");
            }
        }
        if let Some(start) = launch.start {
            command.arg(format!("--start={start}"));
        }
        command.arg("--").arg(format!("https://www.youtube.com/watch?v={id}"));
    }

    /// Starts a browser session: the CouchTube window opens the player page named in the status.
    fn launch_page(&self, id: &str, sequence: u64, launch: &Launch) -> Running {
        let mut page = format!("/watch.html?v={id}&s={sequence}");
        if let Some(start) = launch.start {
            page.push_str(&format!("&start={start}"));
        }
        if let Some(language) = &launch.subtitles {
            page.push_str(&format!("&sub={language}"));
        }
        Running {
            child: None,
            directory: PathBuf::new(),
            id: id.into(),
            sequence,
            details: Arc::new(StdMutex::new(Details::default())),
            observer: tokio::spawn(async {}),
            web: true,
            page: Some(page),
            started: Instant::now(),
            launch: launch.clone(),
        }
    }

    /// A Twitch, SVT Play or TVP session: the page plays the stream and reports like the YouTube page does.
    fn launch_embedded_page(&self, id: String, page: String, sequence: u64, launch: &Launch) -> Running {
        Running {
            child: None,
            directory: PathBuf::new(),
            id,
            sequence,
            details: Arc::new(StdMutex::new(Details::default())),
            observer: tokio::spawn(async {}),
            web: true,
            page: Some(page),
            started: Instant::now(),
            launch: launch.clone(),
        }
    }

    async fn reap(&mut self) -> Result<()> {
        let mut web_outcome = None;
        let exit = match self.running.as_mut() {
            Some(running) if running.web => {
                let (outcome, position) = {
                    let details = running.details.lock().unwrap_or_else(|p| p.into_inner());
                    (details.outcome.clone(), details.position)
                };
                web_outcome = match outcome {
                    Some(outcome) => Some(outcome),
                    None if position.is_none() && running.started.elapsed() > WEB_START_TIMEOUT => {
                        Some(Outcome::Error(-3))
                    }
                    None => None,
                };
                None
            }
            Some(running) => running.child.as_mut().map(|c| c.try_wait()).transpose()?.flatten(),
            None => None,
        };
        if let Some(outcome) = web_outcome {
            let mut running = self.running.take().expect("running player");
            running.finish().await;
            if let Outcome::Error(code) = outcome {
                if running.launch.embedded {
                    // There is no mpv fallback for Twitch, SVT Play or TVP: say what went wrong and stop.
                    tracing::warn!(stream=%running.id, code, "the embedded player could not play this stream");
                    self.error = Some(match running.id.split(':').next() {
                        Some("svt") => svt_error(code),
                        Some("tvp") => tvp_error(code),
                        _ => twitch_error(&running.id, code),
                    });
                    self.ended.push_back(Ended { status: running.status(), reason: EndReason::Failed });
                    return Ok(());
                }
                tracing::warn!(video_id=%running.id, code, "the browser could not play this video; using mpv");
                let mut launch = running.launch.clone();
                let position = running.status().position.filter(|p| *p >= 5.0);
                launch.start = position.or(launch.start);
                match self.launch_mpv(&running.id, running.sequence, &launch) {
                    Ok(fallback) => {
                        self.running = Some(fallback);
                        return Ok(());
                    }
                    Err(err) => tracing::warn!("mpv fallback failed: {err:#}"),
                }
                self.error = Some("Playback failed. Check the server log and try again.".into());
                self.ended.push_back(Ended { status: running.status(), reason: EndReason::Failed });
                return Ok(());
            }
            let reason = match outcome {
                Outcome::Eof => EndReason::Finished,
                Outcome::Next => EndReason::Next,
                _ => EndReason::Stopped,
            };
            tracing::debug!(video_id=%running.id, ?reason, "browser session ended");
            self.ended.push_back(Ended { status: running.status(), reason });
            return Ok(());
        }
        if let Some(exit) = exit {
            let mut running = self.running.take().expect("running process");
            running.finish().await;
            let eof = running
                .details
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .eof;
            let reason = if exit.code() == Some(5) {
                EndReason::Next
            } else if !exit.success() {
                EndReason::Failed
            } else if eof {
                EndReason::Finished
            } else {
                EndReason::Stopped
            };
            if reason == EndReason::Failed {
                tracing::warn!("mpv exited with {exit}");
                self.error = Some("Playback failed. Check the server log and try again.".into());
            }
            tracing::debug!(video_id=%running.id, ?reason, "mpv session ended");
            self.ended.push_back(Ended {
                status: running.status(),
                reason,
            });
        }
        Ok(())
    }
    async fn stop(&mut self) -> Result<()> {
        self.reap().await?;
        if let Some(mut running) = self.running.take() {
            if let Some(child) = running.child.as_mut()
                && child.try_wait()?.is_none()
            {
                child.kill().await.context("could not stop mpv")?;
            }
            running.finish().await;
            self.ended.push_back(Ended {
                status: running.status(),
                reason: EndReason::Stopped,
            });
        }
        self.error = None;
        Ok(())
    }
}

async fn observe(socket: PathBuf, details: Arc<StdMutex<Details>>) {
    // mpv starts the IPC server asynchronously, before or while resolving yt-dlp.
    let stream = loop {
        match UnixStream::connect(&socket).await {
            Ok(stream) => break stream,
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    };
    let mut stream = BufReader::new(stream);
    for (id, name) in ["media-title", "time-pos", "duration", "pause", "sub-delay"]
        .iter()
        .enumerate()
    {
        let line = format!("{}\n", json!({"command":["observe_property",id,name]}));
        if stream.get_mut().write_all(line.as_bytes()).await.is_err() {
            return;
        }
    }
    let mut line = String::new();
    loop {
        line.clear();
        match stream.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let mut details = details.lock().unwrap_or_else(|p| p.into_inner());
        if event["event"] == "end-file" && event["reason"] == "eof" {
            details.eof = true;
        }
        if event["event"] == "client-message" && event["args"][0] == "couchtube-get-subs" {
            details.get_subs = true;
        }
        if event["event"] == "property-change" {
            match event["name"].as_str() {
                Some("media-title") => details.title = event["data"].as_str().map(str::to_owned),
                Some("time-pos") => {
                    if let Some(value) = event["data"]
                        .as_f64()
                        .filter(|v| v.is_finite() && *v >= 0.0)
                    {
                        details.position = Some(value);
                    }
                }
                Some("duration") => {
                    if let Some(value) =
                        event["data"].as_f64().filter(|v| v.is_finite() && *v > 0.0)
                    {
                        details.duration = Some(value);
                    }
                }
                Some("sub-delay") => {
                    // Steps of 0.1 add up to 0.30000000000000004.
                    if let Some(value) = event["data"].as_f64().filter(|v| v.is_finite()) {
                        details.sub_delay = Some((value * 1000.0).round() / 1000.0);
                    }
                }
                Some("pause") => details.paused = event["data"].as_bool().unwrap_or(false),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ipc_observer_retains_final_properties_and_records_eof() {
        let directory = std::env::temp_dir().join(format!("ct-ipc-test-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let socket = directory.join("ipc");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            for _ in 0..5 {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["command"][0], "observe_property");
            }
            for event in [
                json!({"event":"property-change","name":"pause","data":true}),
                json!({"event":"property-change","name":"time-pos","data":12.5}),
                json!({"event":"property-change","name":"duration","data":120}),
                json!({"event":"property-change","name":"media-title","data":"Video"}),
                json!({"event":"property-change","name":"sub-delay","data":0.30000000000000004}),
                json!({"event":"client-message","args":["couchtube-get-subs"]}),
                json!({"event":"end-file","reason":"eof"}),
                json!({"event":"property-change","name":"time-pos","data":null}),
                json!({"event":"property-change","name":"duration","data":null}),
            ] {
                stream
                    .get_mut()
                    .write_all(format!("{event}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let details = Arc::new(StdMutex::new(Details::default()));
        tokio::time::timeout(
            Duration::from_secs(3),
            observe(socket.clone(), details.clone()),
        )
        .await
        .unwrap();
        server.await.unwrap();
        let details = details.lock().unwrap().clone();
        assert_eq!(details.position, Some(12.5));
        assert_eq!(details.duration, Some(120.0));
        assert_eq!(details.title.as_deref(), Some("Video"));
        assert!(details.paused && details.eof && details.get_subs);
        assert_eq!(details.sub_delay, Some(0.3));
        std::fs::remove_file(socket).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[tokio::test]
    async fn lifecycle_replaces_stops_and_reports_failed_processes() {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("ct-process-test-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let executable = directory.join("fake-mpv");
        std::fs::write(&executable, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let player = Player::new("config/mpv".into()).unwrap();
        player.0.lock().await.executable = executable.clone();
        player.play("aqz-KE-bpKQ", Some(12.0), None, None).await.unwrap();
        let (first_pid, first_socket_dir) = {
            let inner = player.0.lock().await;
            let running = inner.running.as_ref().unwrap();
            (running.child.as_ref().unwrap().id().unwrap(), running.directory.clone())
        };
        assert!(player.status().await.unwrap().playing);
        player.play("rFZHOHl-L8A", None, None, None).await.unwrap();
        assert!(!PathBuf::from(format!("/proc/{first_pid}")).exists());
        assert!(!first_socket_dir.exists());
        assert_eq!(
            player.status().await.unwrap().id.as_deref(),
            Some("rFZHOHl-L8A")
        );
        player.stop().await.unwrap();
        player.stop().await.unwrap();
        assert!(!player.status().await.unwrap().playing);
        std::fs::write(&executable, "#!/bin/sh\nexit 1\n").unwrap();
        player.play("aqz-KE-bpKQ", None, None, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = player.status().await.unwrap();
                if !status.playing {
                    assert!(status.error.is_some());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        std::fs::remove_file(executable).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    fn fake(directory: &Path, name: &str, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let executable = directory.join(name);
        std::fs::write(&executable, script).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        executable
    }

    #[tokio::test]
    async fn browser_reports_drive_status_commands_and_the_end() {
        let directory = std::env::temp_dir().join(format!("ct-web-test-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let player = Player::new("config/mpv".into()).unwrap();
        player.use_browser().await;
        let session = player.play("aqz-KE-bpKQ", Some(30.0), None, Some("en")).await.unwrap();
        let status = player.status().await.unwrap();
        assert!(status.playing);
        assert_eq!(status.page, Some(format!("/watch.html?v=aqz-KE-bpKQ&s={session}&start=30&sub=en")));
        // A report for another session is ignored.
        assert!(player.web_report(WebReport { session: session + 1, position: Some(9.0), ..Default::default() }).await.is_empty());
        player.command(&[json!("cycle"), json!("pause")]).await.unwrap();
        let report = WebReport {
            session, position: Some(12.5), duration: Some(120.0), paused: Some(true), title: Some("Video".into()), ..Default::default()
        };
        assert_eq!(player.web_report(report).await, vec![json!(["cycle", "pause"])]);
        assert!(player.web_report(WebReport { session, ..Default::default() }).await.is_empty());
        let status = player.status().await.unwrap();
        assert_eq!((status.position, status.duration, status.paused), (Some(12.5), Some(120.0), true));
        assert_eq!(status.title.as_deref(), Some("Video"));
        player.web_report(WebReport { session, position: Some(119.0), outcome: Some("eof".into()), ..Default::default() }).await;
        assert!(!player.status().await.unwrap().playing);
        let ended = player.take_ended().await.unwrap();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].reason, EndReason::Finished);
        assert_eq!(ended[0].status.position, Some(119.0));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn an_embed_error_hands_the_video_to_mpv_with_the_same_session() {
        let directory = std::env::temp_dir().join(format!("ct-fallback-test-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let player = Player::new("config/mpv".into()).unwrap();
        {
            let mut inner = player.0.lock().await;
            inner.executable = fake(&directory, "fake-mpv", "#!/bin/sh\nexec sleep 60\n");
        }
        player.use_browser().await;
        let session = player.play("aqz-KE-bpKQ", Some(30.0), None, None).await.unwrap();
        player.web_report(WebReport { session, outcome: Some("error".into()), code: Some(150), ..Default::default() }).await;
        let status = player.status().await.unwrap();
        assert!(status.playing);
        assert_eq!(status.session, Some(session));
        assert!(!player.0.lock().await.running.as_ref().unwrap().web);
        assert!(player.take_ended().await.unwrap().is_empty());
        // A page that never starts (no window open to show it) also falls back to mpv.
        player.play("rFZHOHl-L8A", None, None, None).await.unwrap();
        assert!(player.0.lock().await.running.as_ref().unwrap().web);
        player.0.lock().await.running.as_mut().unwrap().started = Instant::now() - WEB_START_TIMEOUT - Duration::from_secs(1);
        assert!(player.status().await.unwrap().playing);
        assert!(!player.0.lock().await.running.as_ref().unwrap().web);
        player.stop().await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn a_twitch_channel_plays_on_its_own_page_and_never_falls_back_to_mpv() {
        let player = Player::new("config/mpv".into()).unwrap();
        // Twitch is browser-only, even when mpv is the chosen player for YouTube.
        let session = player.play_twitch("shroud").await.unwrap();
        let status = player.status().await.unwrap();
        assert!(status.playing);
        assert_eq!(status.page, Some(format!("/twitch.html?c=shroud&s={session}")));
        assert_eq!(status.id.as_deref(), Some("twitch:shroud"));
        // Reports and remote commands travel the same way as for YouTube.
        player.command(&[json!("cycle"), json!("mute")]).await.unwrap();
        let report = WebReport { session, position: Some(3.0), paused: Some(false), title: Some("shroud".into()), ..Default::default() };
        assert_eq!(player.web_report(report).await, vec![json!(["cycle", "mute"])]);
        // The page says the channel is offline: no mpv, a clear message, and the session is over.
        player.web_report(WebReport { session, outcome: Some("error".into()), code: Some(-4), ..Default::default() }).await;
        let status = player.status().await.unwrap();
        assert!(!status.playing);
        assert_eq!(status.error.as_deref(), Some("shroud is offline right now."));
        let ended = player.take_ended().await.unwrap();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].reason, EndReason::Failed);
        // A stream that never starts (no CouchTube window to show the page) fails the same way after the timeout.
        player.play_twitch("lirik").await.unwrap();
        player.0.lock().await.running.as_mut().unwrap().started = Instant::now() - WEB_START_TIMEOUT - Duration::from_secs(1);
        let status = player.status().await.unwrap();
        assert!(!status.playing);
        assert!(status.error.unwrap().contains("did not start"));
        // Pressing Esc on the page is a normal stop.
        let session = player.play_twitch("lirik").await.unwrap();
        player.web_report(WebReport { session, outcome: Some("quit".into()), ..Default::default() }).await;
        assert!(!player.status().await.unwrap().playing);
        assert!(player.status().await.unwrap().error.is_none());
        // Names that are not Twitch logins are refused before anything starts.
        for bad in ["", "a b", "x/../y", "a?b=c&d", &"a".repeat(26)] {
            assert!(player.play_twitch(bad).await.is_err(), "{bad:?}");
        }
        assert!(!player.status().await.unwrap().playing);
    }

    #[tokio::test]
    async fn svt_videos_and_channels_play_on_their_own_page_without_mpv() {
        let player = Player::new("config/mpv".into()).unwrap();
        let session = player.play_svt("eyBd9aj", Some(61.9)).await.unwrap();
        let status = player.status().await.unwrap();
        assert_eq!(status.page, Some(format!("/svt.html?v=eyBd9aj&t=61&s={session}")));
        assert_eq!(status.id.as_deref(), Some("svt:eyBd9aj"));
        // No stream here (for example "only in Sweden"): SVT's message, no mpv, the session is over.
        player.web_report(WebReport { session, outcome: Some("error".into()), code: Some(-4), ..Default::default() }).await;
        let status = player.status().await.unwrap();
        assert!(!status.playing);
        assert!(status.error.unwrap().contains("Sweden"));
        player.take_ended().await.unwrap();
        let session = player.play_svt_channel("ch-svt1").await.unwrap();
        let status = player.status().await.unwrap();
        assert_eq!(status.page, Some(format!("/svt.html?c=ch-svt1&s={session}")));
        assert_eq!(status.id.as_deref(), Some("svt:live:ch-svt1"));
        player.stop().await.unwrap();
        for bad in ["", "a/b", "a&b=c", "ab"] {
            assert!(player.play_svt(bad, None).await.is_err(), "{bad:?}");
        }
        for bad in ["svt1", "ch-a&b", "ch-"] {
            assert!(player.play_svt_channel(bad).await.is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn tvp_channels_share_the_svt_page_and_have_their_own_messages() {
        let player = Player::new("config/mpv".into()).unwrap();
        let session = player.play_tvp_channel("399723").await.unwrap();
        let status = player.status().await.unwrap();
        assert_eq!(status.page, Some(format!("/svt.html?tvp=399723&s={session}")));
        assert_eq!(status.id.as_deref(), Some("tvp:live:399723"));
        player.web_report(WebReport { session, outcome: Some("error".into()), code: Some(-4), ..Default::default() }).await;
        assert!(player.status().await.unwrap().error.unwrap().contains("Poland"));
        for bad in ["", "399697", "399723&v=x"] {
            assert!(player.play_tvp_channel(bad).await.is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn twitch_broadcasts_and_clips_get_their_own_pages_and_ids() {
        let player = Player::new("config/mpv".into()).unwrap();
        let session = player.play_twitch_video("2914038727", Some(125.7)).await.unwrap();
        let status = player.status().await.unwrap();
        assert_eq!(status.page, Some(format!("/twitch.html?v=2914038727&t=125&s={session}")));
        assert_eq!(status.id.as_deref(), Some("twitch:vod:2914038727"));
        // A deleted broadcast gets the recording message, not "is offline".
        player.web_report(WebReport { session, outcome: Some("error".into()), code: Some(-4), ..Default::default() }).await;
        assert!(player.status().await.unwrap().error.unwrap().contains("recording"));
        player.take_ended().await.unwrap();
        let session = player.play_twitch_clip("Tangential-ccA2_oB").await.unwrap();
        let status = player.status().await.unwrap();
        assert_eq!(status.page, Some(format!("/twitch.html?clip=Tangential-ccA2_oB&s={session}")));
        assert_eq!(status.id.as_deref(), Some("twitch:clip:Tangential-ccA2_oB"));
        player.stop().await.unwrap();
        for bad in ["", "12a", "1 2", "../1"] {
            assert!(player.play_twitch_video(bad, None).await.is_err(), "{bad:?}");
        }
        for bad in ["", "a b", "a/b", "a&b=c", &"a".repeat(101)] {
            assert!(player.play_twitch_clip(bad).await.is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn local_files_play_in_mpv_even_with_the_browser_player() {
        let directory = std::env::temp_dir().join(format!("ct-file-test-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let log = directory.join("args");
        let player = Player::new("config/mpv".into()).unwrap();
        player.use_browser().await;
        player.0.lock().await.executable =
            fake(&directory, "fake-mpv", &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexec sleep 60\n", log.display()));
        let file = directory.join("-Alien (1979).mkv");
        // Another test forking while the fake was being written can briefly keep it "busy" (ETXTBSY).
        let mut tries = 0;
        let session = loop {
            match player.play_file("0123456789abcdef", &file, Some(125.0), "Alien\n", Some("sv"), 0.0).await {
                Ok(session) => break session,
                Err(err) if tries < 20 && format!("{err:#}").contains("busy") => tries += 1,
                Err(err) => panic!("{err:#}"),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let status = player.status().await.unwrap();
        assert_eq!((status.id.as_deref(), status.session, status.page), (Some("movies:0123456789abcdef"), Some(session), None));
        let args = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&log) && text.contains(".mkv") { break text; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let args: Vec<&str> = args.lines().collect();
        for wanted in ["--ytdl=no", "--force-media-title=Alien", "--slang=sv", "--start=125"] {
            assert!(args.contains(&wanted), "{wanted} in {args:?}");
        }
        // The path comes after `--`, so a name starting with `-` is never an option.
        assert_eq!(&args[args.len() - 2..], ["--", file.to_str().unwrap()]);
        player.stop().await.unwrap();
        assert!(player.play_file("not-an-id", &file, None, "x", None, 0.0).await.is_err());
        assert!(player.play_file("0123456789abcdef", Path::new("relative.mkv"), None, "x", None, 0.0).await.is_err());
        assert!(player.play_file("0123456789abcdef", &file, None, "x", Some("sv;x"), 0.0).await.is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn rejects_invalid_playback_before_spawning() {
        let player = Player::new("config/mpv".into()).unwrap();
        assert!(player.play("--bad", None, None, None).await.is_err());
        assert!(player.play("aqz-KE-bpKQ", Some(-1.0), None, None).await.is_err());
        assert!(
            player
                .play("aqz-KE-bpKQ", Some(f64::INFINITY), None, None)
                .await
                .is_err()
        );
        assert!(player.play("aqz-KE-bpKQ", None, None, Some("en;rm")).await.is_err());
        assert!(!player.status().await.unwrap().playing);
        player.stop().await.unwrap();
    }
}
