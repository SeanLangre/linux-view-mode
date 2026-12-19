//! Playback progress belongs to the profile that started the video, never the current picker.
use crate::{
    db::Database,
    player::{EndReason, Player, Status},
    profiles::Account,
    ytdlp::{self, Video},
};
use anyhow::Result;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct Playback {
    pub player: Player,
    db: Database,
    session: Arc<Mutex<Option<Session>>>,
    /// The Twitch broadcast being watched, if any: only its position is kept.
    twitch: Arc<Mutex<Option<TwitchSession>>>,
    /// The SVT Play video being watched, if any: its position is kept for the whole box.
    svt: Arc<Mutex<Option<SvtSession>>>,
    /// The local file being watched (Movies mode), and the episodes that follow it.
    movie: Arc<Mutex<Option<MovieSession>>>,
}
/// A local file to play (Movies mode).
#[derive(Clone, Debug)]
pub struct MovieStart {
    pub item: String,
    pub path: std::path::PathBuf,
    pub title: String,
}
struct MovieSession {
    token: u64,
    item: String,
    last_saved: Instant,
    /// The subtitle offset as last saved for this file.
    sub_delay: f64,
    subtitles: Option<String>,
    /// The rest of the series, played in turn when an episode ends (or on `n`).
    upcoming: Vec<MovieStart>,
}
struct SvtSession {
    token: u64,
    video: String,
    last_saved: Instant,
}
struct TwitchSession {
    token: u64,
    profile: String,
    video: String,
    last_saved: Instant,
}
struct Session {
    token: u64,
    account: Account,
    video: Video,
    last_tick: Instant,
    last_position: Option<f64>,
    pending_watched: f64,
    last_saved: Instant,
    mark_attempted: bool,
}
impl Playback {
    pub fn new(player: Player, db: Database) -> Self {
        Self {
            player,
            db,
            session: Default::default(),
            twitch: Default::default(),
            svt: Default::default(),
            movie: Default::default(),
        }
    }
    // Callers hold AppState.transition for every mutation/tick.
    pub async fn play(&self, account: Account, id: &str, start: Option<f64>) -> Result<()> {
        self.stop().await?;
        let video = self.db.video(&account.profile.id, id).await?;
        let start = match start {
            Some(start) => Some(start),
            None => self.db.resume(&account.profile.id, id).await?,
        };
        let token = self.player
            .play(id, start, account.cookies(), account.profile.subtitles.as_deref())
            .await?;
        self.db.begin_viewing(&account.profile.id, id).await?;
        self.db.dequeue(&account.profile.id, Some(id)).await?;
        *self.session.lock().await = Some(Session {
            token,
            account,
            video,
            last_tick: Instant::now(),
            last_position: None,
            pending_watched: 0.0,
            last_saved: Instant::now(),
            mark_attempted: false,
        });
        Ok(())
    }
    /// Watch a live Twitch channel. Live streams have no position to resume, no watched sync and no
    /// queue, so no session is kept: only the player runs.
    pub async fn play_twitch(&self, login: &str) -> Result<()> {
        self.stop().await?;
        self.player.play_twitch(login).await?;
        Ok(())
    }
    /// Watch a past broadcast as a Twitch profile, from its saved position unless `start` says otherwise.
    pub async fn play_twitch_video(&self, profile: &str, video: &str, start: Option<f64>) -> Result<()> {
        self.stop().await?;
        let start = match start {
            Some(start) => Some(start),
            None => self.db.twitch_resume(profile, video).await?,
        };
        let token = self.player.play_twitch_video(video, start).await?;
        *self.twitch.lock().await = Some(TwitchSession {
            token,
            profile: profile.to_owned(),
            video: video.to_owned(),
            last_saved: Instant::now(),
        });
        Ok(())
    }
    /// Watch a clip: no position is kept.
    pub async fn play_twitch_clip(&self, slug: &str) -> Result<()> {
        self.stop().await?;
        self.player.play_twitch_clip(slug).await?;
        Ok(())
    }
    /// Watch an SVT Play video from its saved position unless `start` says otherwise.
    pub async fn play_svt(&self, video: &str, start: Option<f64>, title: &str, art: &str) -> Result<()> {
        self.stop().await?;
        let start = match start {
            Some(start) => Some(start),
            None => self.db.svt_resume(video).await?,
        };
        let token = self.player.play_svt(video, start).await?;
        self.db.svt_begin(video, title, art).await?;
        *self.svt.lock().await = Some(SvtSession { token, video: video.to_owned(), last_saved: Instant::now() });
        Ok(())
    }
    /// Play a local file from its saved position unless `start` says otherwise; `upcoming` plays
    /// next, one after the other, when it finishes.
    pub async fn play_movie(&self, file: MovieStart, start: Option<f64>, subtitles: Option<String>, upcoming: Vec<MovieStart>) -> Result<()> {
        self.stop().await?;
        let start = match start {
            Some(start) => Some(start),
            None => self.db.movie_resume(&file.item).await?,
        };
        let sub_delay = self.db.movie_sub_delay(&file.item).await?;
        let token = self.player.play_file(&file.item, &file.path, start, &file.title, subtitles.as_deref(), sub_delay).await?;
        self.db.movie_begin(&file.item).await?;
        *self.movie.lock().await = Some(MovieSession { token, item: file.item, last_saved: Instant::now(), sub_delay, subtitles, upcoming });
        Ok(())
    }
    /// The phone's or the keyboard's "next" while a series plays: the following episode.
    pub async fn next_movie(&self) -> Result<bool> {
        let (subtitles, mut upcoming) = match self.movie.lock().await.as_ref() {
            Some(session) if !session.upcoming.is_empty() => (session.subtitles.clone(), session.upcoming.clone()),
            _ => return Ok(false),
        };
        let file = upcoming.remove(0);
        self.play_movie(file, None, subtitles, upcoming).await?;
        Ok(true)
    }
    /// Watch an SVT live channel: nothing to resume, so no session is kept.
    pub async fn play_svt_channel(&self, channel: &str) -> Result<()> {
        self.stop().await?;
        self.player.play_svt_channel(channel).await?;
        Ok(())
    }
    /// Watch a TVP live channel: nothing to resume either.
    pub async fn play_tvp_channel(&self, channel: &str) -> Result<()> {
        self.stop().await?;
        self.player.play_tvp_channel(channel).await?;
        Ok(())
    }
    pub async fn stop(&self) -> Result<()> {
        let status = self.player.status().await?;
        self.save(&status, true, false).await?;
        self.save_twitch(&status, true, false).await?;
        self.save_svt(&status, true, false).await?;
        self.save_movie(&status, true, false).await?;
        self.player.stop().await?;
        for ended in self.player.take_ended().await? {
            self.save(&ended.status, true, ended.reason == EndReason::Finished)
                .await?;
            self.save_twitch(&ended.status, true, ended.reason == EndReason::Finished).await?;
            self.save_svt(&ended.status, true, ended.reason == EndReason::Finished).await?;
            self.save_movie(&ended.status, true, ended.reason == EndReason::Finished).await?;
        }
        *self.session.lock().await = None;
        *self.twitch.lock().await = None;
        *self.svt.lock().await = None;
        *self.movie.lock().await = None;
        Ok(())
    }
    pub async fn next(&self, account: Account) -> Result<bool> {
        self.stop().await?;
        let queue = self.db.queue(&account.profile.id).await?;
        if let Some(video) = queue.first() {
            self.play(account, &video.id, None).await?;
            return Ok(true);
        }
        Ok(false)
    }
    pub async fn tick(&self) -> Result<()> {
        let status = self.player.status().await?;
        self.save(&status, false, false).await?;
        self.save_twitch(&status, false, false).await?;
        self.save_svt(&status, false, false).await?;
        self.save_movie(&status, false, false).await?;
        for ended in self.player.take_ended().await? {
            self.save(&ended.status, true, ended.reason == EndReason::Finished)
                .await?;
            self.save_twitch(&ended.status, true, ended.reason == EndReason::Finished).await?;
            self.save_svt(&ended.status, true, ended.reason == EndReason::Finished).await?;
            self.save_movie(&ended.status, true, ended.reason == EndReason::Finished).await?;
            // An episode that ended (or `n`) starts the next one in the series.
            let movie = {
                let mut session = self.movie.lock().await;
                if session.as_ref().is_some_and(|s| Some(s.token) == ended.status.session) { session.take() } else { None }
            };
            if matches!(ended.reason, EndReason::Finished | EndReason::Next)
                && let Some(mut movie) = movie
                && !movie.upcoming.is_empty()
            {
                let file = movie.upcoming.remove(0);
                self.play_movie(file, None, movie.subtitles, movie.upcoming).await?;
                continue;
            }
            let account = {
                let mut session = self.session.lock().await;
                if session
                    .as_ref()
                    .is_some_and(|s| Some(s.token) == ended.status.session)
                {
                    session.take().map(|s| s.account)
                } else {
                    None
                }
            };
            if matches!(ended.reason, EndReason::Finished | EndReason::Next)
                && let Some(account) = account
            {
                self.next(account).await?;
            }
        }
        Ok(())
    }
    /// Keeps a broadcast's position for its Twitch profile: every 5 s while it plays, and when it ends.
    async fn save_twitch(&self, status: &Status, force: bool, completed: bool) -> Result<()> {
        let mut session = self.twitch.lock().await;
        let Some(session) = session.as_mut().filter(|s| Some(s.token) == status.session) else {
            return Ok(());
        };
        let Some(position) = status.position else { return Ok(()) };
        if force || session.last_saved.elapsed() >= Duration::from_secs(5) {
            self.db.twitch_save_progress(&session.profile, &session.video, position, status.duration, completed).await?;
            session.last_saved = Instant::now();
        }
        Ok(())
    }
    /// Keeps a local file's position: every 5 s while it plays, and when it ends.
    async fn save_movie(&self, status: &Status, force: bool, completed: bool) -> Result<()> {
        let mut session = self.movie.lock().await;
        let Some(session) = session.as_mut().filter(|s| Some(s.token) == status.session) else {
            return Ok(());
        };
        if let Some(delay) = status.sub_delay.filter(|d| *d != session.sub_delay) {
            self.db.set_movie_sub_delay(&session.item, delay).await?;
            session.sub_delay = delay;
        }
        let Some(position) = status.position else { return Ok(()) };
        if force || session.last_saved.elapsed() >= Duration::from_secs(5) {
            // Stopping in the last minutes (the credits) counts as finished.
            let completed = completed || status.duration.is_some_and(|d| d > 600.0 && position >= d * 0.95);
            self.db.movie_save_progress(&session.item, position, status.duration, completed).await?;
            session.last_saved = Instant::now();
        }
        Ok(())
    }
    /// Keeps an SVT video's position: every 5 s while it plays, and when it ends.
    async fn save_svt(&self, status: &Status, force: bool, completed: bool) -> Result<()> {
        let mut session = self.svt.lock().await;
        let Some(session) = session.as_mut().filter(|s| Some(s.token) == status.session) else {
            return Ok(());
        };
        let Some(position) = status.position else { return Ok(()) };
        if force || session.last_saved.elapsed() >= Duration::from_secs(5) {
            self.db.svt_save_progress(&session.video, position, status.duration, completed).await?;
            session.last_saved = Instant::now();
        }
        Ok(())
    }
    async fn save(&self, status: &Status, force: bool, completed: bool) -> Result<()> {
        let mut session = self.session.lock().await;
        let Some(session) = session.as_mut().filter(|s| Some(s.token) == status.session) else {
            return Ok(());
        };
        let now = Instant::now();
        let delta = now.duration_since(session.last_tick).as_secs_f64().min(2.0);
        session.last_tick = now;
        if let Some(position) = status.position {
            if !status.paused
                && session
                    .last_position
                    .is_some_and(|previous| position > previous)
            {
                // A seek advances position, but counts only the real time elapsed since the last sample.
                session.pending_watched += delta;
            }
            session.last_position = Some(position);
        }
        if let Some(title) = &status.title {
            session.video.title = title.clone();
        }
        if let Some(duration) = status.duration {
            session.video.duration = Some(duration);
        }
        let Some(position) = session.last_position else {
            return Ok(());
        };
        if force || session.last_saved.elapsed() >= Duration::from_secs(5) {
            self.db
                .save_progress(
                    &session.account.profile.id,
                    session.video.clone(),
                    position,
                    status.duration.or(session.video.duration),
                    session.pending_watched,
                    completed,
                )
                .await?;
            session.pending_watched = 0.0;
            session.last_saved = now;
            if !session.mark_attempted
                && session.account.cookies().is_some()
                && self
                    .db
                    .should_mark(&session.account.profile.id, &session.video.id)
                    .await?
            {
                session.mark_attempted = true;
                let account = session.account.clone();
                let video = session.video.id.clone();
                let db = self.db.clone();
                tokio::spawn(async move {
                    let _request = account.gate.lock().await;
                    if let Some(cookies) = account.cookies() {
                        if ytdlp::mark_watched(&video, cookies).await.is_ok() {
                            if let Err(err) = db.set_marked(&account.profile.id, &video).await {
                                tracing::error!("could not save watched status: {err:#}");
                            }
                        } else {
                            tracing::warn!(profile_id=%account.profile.id,video_id=%video,"YouTube watched-history sync failed; it can retry on a later viewing");
                        }
                    }
                });
            }
        }
        Ok(())
    }
}
