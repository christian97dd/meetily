//! Detects meetings: when a meeting app (browser, Zoom, Teams...) keeps the microphone open it either
//! suggests recording (notification + in-app banner) or, in auto mode, starts a recording.
//!
//! When the meeting app releases the microphone the recording is paused within seconds and closed if
//! the microphone doesn't come back within a minute. If it comes back for the same calendar event
//! (rejoining the call, switching headphones) the recording resumes instead of being split.
//!
//! "Meeting app using the mic" is read from CoreAudio's per-process state (macOS 14.2+), so a call
//! is detected no matter which tab or window it runs in. The detector looks after recordings it
//! started, those started from its suggestion and those started by hand once a meeting app holds the
//! mic; a recording the user pauses or resumes by hand is left alone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Runtime};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_store::StoreExt;

const STORE_FILE: &str = "meeting-detection.json";
const STORE_KEY: &str = "settings";

const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// While recording, every audio process is only walked this often: each walk goes through CoreAudio's
/// lock, which the capture also needs. In between, only the processes already seen holding the mic are
/// asked, one property each.
const RECORDING_QUERY_INTERVAL: Duration = Duration::from_secs(10);
/// A query stuck this long is abandoned; the detector keeps the last known state instead of waiting.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// Mic must stay busy this long before recording, so a quick mic test or a dictation doesn't count.
const START_AFTER: Duration = Duration::from_secs(6);
/// Mic must stay free this long before pausing, so a blip in CoreAudio's state doesn't count.
const PAUSE_AFTER: Duration = Duration::from_secs(2);
/// A recording paused because the mic was released is closed if the mic doesn't come back by then.
const RESUME_WINDOW: Duration = Duration::from_secs(60);
/// If the frontend hasn't started recording by then (model not ready, error), give up until the meeting ends.
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// Bundle id prefixes of apps whose mic usage means "in a meeting". Browsers cover Google Meet;
/// Safari captures audio from the shared WebKit GPU process, hence `com.apple.WebKit`.
const MEETING_APP_BUNDLE_PREFIXES: &[&str] = &[
    "com.google.Chrome",
    "com.brave.Browser",
    "com.microsoft.edgemac",
    "company.thebrowser.Browser",
    "org.mozilla.firefox",
    "com.apple.Safari",
    "com.apple.WebKit",
    "us.zoom.xos",
    "com.microsoft.teams",
    "com.tinyspeck.slackmacgap",
    "com.hnc.Discord",
    "com.apple.FaceTime",
];

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum DetectionMode {
    #[default]
    Off,
    Suggest,
    Auto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MeetingDetectionSettings {
    #[serde(default)]
    pub mode: DetectionMode,
    // Settings saved before `mode` existed only had this flag
    #[serde(default, skip_serializing)]
    auto_record: bool,
}

impl MeetingDetectionSettings {
    fn effective_mode(&self) -> DetectionMode {
        if self.mode == DetectionMode::Off && self.auto_record {
            DetectionMode::Auto
        } else {
            self.mode
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DetectorAction {
    StartRecording,
    /// The meeting app released the mic.
    PauseRecording,
    /// The mic came back while paused: resume if it's the same meeting, otherwise close the recording.
    MeetingBack,
    /// The mic didn't come back in time.
    StopRecording,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Starting(Instant),
    /// Recording was suggested to the user, who may still start it from the suggestion.
    Offered,
    /// A recording the detector looks after: started by it or from its suggestion.
    AutoRecording,
    /// Paused by the detector when the mic was released, at that instant.
    PausedByDetector(Instant),
    /// The detector asked to stop; waits for the recording to end.
    Stopping,
    /// A recording started by hand: looked after once a meeting app holds the mic.
    Unwatched,
    /// A recording the user took over (paused or resumed it by hand); never touched by us.
    ManualRecording,
    /// Recording ended while the meeting is still on: don't restart until the mic is released.
    WaitForMeetingEnd,
}

#[derive(Debug)]
pub struct AutoRecordState {
    phase: Phase,
    busy_since: Option<Instant>,
    free_since: Option<Instant>,
}

impl Default for AutoRecordState {
    fn default() -> Self {
        Self { phase: Phase::Idle, busy_since: None, free_since: None }
    }
}

impl AutoRecordState {
    pub fn tick(
        &mut self,
        meeting_mic_busy: bool,
        is_recording: bool,
        is_paused: bool,
        now: Instant,
    ) -> Option<DetectorAction> {
        if meeting_mic_busy {
            self.free_since = None;
            self.busy_since.get_or_insert(now);
        } else {
            self.busy_since = None;
            self.free_since.get_or_insert(now);
        }
        let busy_for = self.busy_since.map_or(Duration::ZERO, |t| now - t);
        let free_for = self.free_since.map_or(Duration::ZERO, |t| now - t);
        let after_recording = if meeting_mic_busy { Phase::WaitForMeetingEnd } else { Phase::Idle };

        let phase = self.phase;
        match phase {
            Phase::Idle => {
                if is_recording {
                    self.phase = Phase::Unwatched;
                } else if busy_for >= START_AFTER {
                    self.phase = Phase::Starting(now);
                    return Some(DetectorAction::StartRecording);
                }
            }
            Phase::Offered => {
                if is_recording {
                    self.phase = Phase::AutoRecording;
                } else if !meeting_mic_busy {
                    self.phase = Phase::Idle;
                }
            }
            Phase::Starting(requested_at) => {
                if is_recording {
                    self.phase = Phase::AutoRecording;
                } else if now - requested_at >= START_TIMEOUT {
                    self.phase = Phase::WaitForMeetingEnd;
                }
            }
            Phase::AutoRecording => {
                if !is_recording {
                    self.phase = after_recording;
                } else if is_paused {
                    self.phase = Phase::ManualRecording;
                } else if free_for >= PAUSE_AFTER {
                    self.phase = Phase::PausedByDetector(now);
                    return Some(DetectorAction::PauseRecording);
                }
            }
            Phase::PausedByDetector(paused_at) => {
                if !is_recording {
                    self.phase = after_recording;
                } else if !is_paused {
                    self.phase = Phase::ManualRecording;
                } else if meeting_mic_busy {
                    // Phase is settled by resumed() or stopping() once the caller knows which meeting it is
                    return Some(DetectorAction::MeetingBack);
                } else if now - paused_at >= RESUME_WINDOW {
                    self.phase = Phase::Stopping;
                    return Some(DetectorAction::StopRecording);
                }
            }
            Phase::Stopping => {
                // Even with the mic busy (another meeting already on): that one gets its own recording
                if !is_recording {
                    self.phase = Phase::Idle;
                }
            }
            Phase::Unwatched => {
                if !is_recording {
                    self.phase = after_recording;
                } else if is_paused {
                    self.phase = Phase::ManualRecording;
                } else if busy_for >= START_AFTER {
                    self.phase = Phase::AutoRecording;
                }
            }
            Phase::ManualRecording => {
                if !is_recording {
                    self.phase = after_recording;
                }
            }
            Phase::WaitForMeetingEnd => {
                if is_recording {
                    self.phase = Phase::Unwatched;
                } else if !meeting_mic_busy {
                    self.phase = Phase::Idle;
                }
            }
        }
        None
    }

    /// The start was offered to the user instead of performed: don't offer it again during this meeting,
    /// and look after a recording the user starts from it.
    pub fn start_handed_to_user(&mut self) {
        self.phase = Phase::Offered;
    }

    /// The paused recording was resumed for the same meeting.
    pub fn resumed(&mut self) {
        self.phase = Phase::AutoRecording;
    }

    /// The recording is being stopped by the caller.
    pub fn stopping(&mut self) {
        self.phase = Phase::Stopping;
    }

    pub fn watching_meeting_end(&self) -> bool {
        matches!(self.phase, Phase::AutoRecording | Phase::PausedByDetector(_))
    }

    /// A recording started by hand, waiting for a meeting app to take the mic.
    pub fn waiting_for_meeting(&self) -> bool {
        self.phase == Phase::Unwatched
    }
}

/// While a recording started by hand waits for a meeting, every audio process is walked as rarely as
/// for a watched one; in between the last answer is kept (there are no processes to check yet).
fn query_while_waiting_for_meeting(since_full_scan: Option<Duration>) -> Query {
    if since_full_scan.map_or(true, |elapsed| elapsed >= RECORDING_QUERY_INTERVAL) {
        Query::AllProcesses
    } else {
        Query::Skip
    }
}

#[derive(Debug, PartialEq)]
enum Query {
    Skip,
    AllProcesses,
    /// Only the processes already seen holding the mic during this recording.
    WatchedProcesses,
}

/// What to ask CoreAudio on this poll.
fn next_query(
    mode: DetectionMode,
    is_recording: bool,
    watching_meeting_end: bool,
    since_full_scan: Option<Duration>,
) -> Query {
    match (is_recording, mode) {
        (_, DetectionMode::Off) => Query::Skip,
        (false, _) => Query::AllProcesses,
        (true, _) if !watching_meeting_end => Query::Skip,
        (true, _) => {
            if since_full_scan.map_or(true, |elapsed| elapsed >= RECORDING_QUERY_INTERVAL) {
                Query::AllProcesses
            } else {
                Query::WatchedProcesses
            }
        }
    }
}

/// Without calendar information about now (no access, no event) the mic coming back is taken as the
/// same meeting: within the resume window, rejoining or switching headphones is the likely reason.
fn same_meeting(
    recording_event: Option<&crate::calendar::EventKey>,
    event_now: Option<&crate::calendar::EventKey>,
) -> bool {
    event_now.is_none() || event_now == recording_event
}

pub fn is_meeting_app(bundle_id: &str) -> bool {
    MEETING_APP_BUNDLE_PREFIXES.iter().any(|prefix| bundle_id.starts_with(prefix))
}

/// A meeting app's audio process capturing the microphone.
#[derive(Debug, Clone, PartialEq)]
struct MicHolder {
    /// CoreAudio object of the process, valid while it runs.
    object_id: u32,
    bundle_id: String,
}

/// Meeting apps currently capturing the microphone, excluding this app.
#[cfg(target_os = "macos")]
fn meeting_apps_using_mic() -> Vec<MicHolder> {
    use cidre::core_audio as ca;

    let own_pid = std::process::id() as i32;
    let processes = match ca::System::processes() {
        Ok(processes) => processes,
        Err(e) => {
            log::warn!("Meeting detector: failed to list audio processes: {:?}", e);
            return Vec::new();
        }
    };

    processes
        .into_iter()
        .filter(|p| p.is_running_input().unwrap_or(false))
        .filter(|p| p.pid().map_or(false, |pid| pid != own_pid))
        .filter_map(|p| {
            let bundle_id = p.bundle_id().ok()?.to_string();
            is_meeting_app(&bundle_id).then(|| MicHolder { object_id: p.0 .0, bundle_id })
        })
        .collect()
}

/// The given processes that still capture the microphone; a process that exited reads as not capturing.
#[cfg(target_os = "macos")]
fn still_using_mic(holders: Vec<MicHolder>) -> Vec<MicHolder> {
    use cidre::core_audio as ca;

    holders
        .into_iter()
        .filter(|h| ca::Process(ca::Obj(h.object_id)).is_running_input().unwrap_or(false))
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn meeting_apps_using_mic() -> Vec<MicHolder> {
    Vec::new()
}

#[cfg(not(target_os = "macos"))]
fn still_using_mic(_holders: Vec<MicHolder>) -> Vec<MicHolder> {
    Vec::new()
}

/// Runs a CoreAudio query off the async runtime. None while the previous query hasn't answered (they
/// never pile up) or when this one takes too long; the caller then keeps the last known state.
async fn query_coreaudio<F>(in_flight: &Arc<AtomicBool>, query: F) -> Option<Vec<MicHolder>>
where
    F: FnOnce() -> Vec<MicHolder> + Send + 'static,
{
    if in_flight.swap(true, Ordering::AcqRel) {
        return None;
    }
    let flag = in_flight.clone();
    let task = tokio::task::spawn_blocking(move || {
        let found = query();
        flag.store(false, Ordering::Release);
        found
    });
    match tokio::time::timeout(QUERY_TIMEOUT, task).await {
        Ok(Ok(found)) => Some(found),
        Ok(Err(_)) => {
            in_flight.store(false, Ordering::Release);
            None
        }
        Err(_) => {
            log::warn!("Meeting detector: CoreAudio didn't answer in {:?}, keeping the last known state", QUERY_TIMEOUT);
            None
        }
    }
}

pub fn load_settings<R: Runtime>(app: &AppHandle<R>) -> MeetingDetectionSettings {
    app.store(STORE_FILE)
        .ok()
        .and_then(|store| store.get(STORE_KEY))
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

fn suggest_recording<R: Runtime>(app: &AppHandle<R>, apps: &[String]) {
    log::info!("Meeting detector: meeting detected ({:?}), suggesting to record", apps);
    let _ = app.emit("meeting-suggested", apps);
    if let Err(e) = app
        .notification()
        .builder()
        .title("Meeting detected")
        .body("Open meetily and press Record to transcribe it")
        .show()
    {
        log::warn!("Meeting detector: failed to show notification: {}", e);
    }
}

/// Polls CoreAudio and drives recording start/pause/resume/stop through the same paths the tray menu
/// and the local API use.
pub fn spawn<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        let mut state = AutoRecordState::default();
        let mut suggestion_shown = false;
        let mut interval = tokio::time::interval(POLL_INTERVAL);
        let mut holders: Vec<MicHolder> = Vec::new();
        // Processes seen holding the mic during the recording being watched; asked between full scans
        let mut watched: Vec<MicHolder> = Vec::new();
        let mut last_full_scan: Option<Instant> = None;
        let query_in_flight = Arc::new(AtomicBool::new(false));
        // Calendar event the watched recording belongs to, looked up once when watching starts
        let mut recording_event: Option<Option<crate::calendar::EventKey>> = None;

        loop {
            interval.tick().await;

            let mode = load_settings(&app).effective_mode();
            if mode == DetectionMode::Off {
                state = AutoRecordState::default();
                holders.clear();
                watched.clear();
                recording_event = None;
                continue;
            }

            let is_recording = crate::audio::recording_commands::is_recording().await;
            let is_paused = is_recording && crate::audio::recording_commands::is_recording_paused().await;

            let since_full_scan = last_full_scan.map(|t| t.elapsed());
            let query = if is_recording && state.waiting_for_meeting() {
                query_while_waiting_for_meeting(since_full_scan)
            } else {
                next_query(mode, is_recording, state.watching_meeting_end(), since_full_scan)
            };
            match query {
                Query::Skip => {}
                Query::AllProcesses => {
                    last_full_scan = Some(Instant::now());
                    if let Some(found) = query_coreaudio(&query_in_flight, meeting_apps_using_mic).await {
                        holders = found;
                    }
                }
                Query::WatchedProcesses => {
                    let candidates = watched.clone();
                    if let Some(found) = query_coreaudio(&query_in_flight, move || still_using_mic(candidates)).await {
                        holders = found;
                    }
                }
            }

            if suggestion_shown && (holders.is_empty() || is_recording) {
                suggestion_shown = false;
                let _ = app.emit("meeting-suggestion-cleared", ());
            }

            match state.tick(!holders.is_empty(), is_recording, is_paused, Instant::now()) {
                Some(DetectorAction::StartRecording) if mode == DetectionMode::Suggest => {
                    state.start_handed_to_user();
                    suggest_recording(&app, &bundle_ids(&holders));
                    suggestion_shown = true;
                }
                Some(DetectorAction::StartRecording) => {
                    if crate::tray::check_can_record(&app).await {
                        log::info!("Meeting detector: meeting detected ({:?}), starting recording", bundle_ids(&holders));
                        crate::tray::start_recording_via_frontend(&app);
                    } else {
                        log::warn!("Meeting detector: meeting detected but recording is not available yet");
                    }
                }
                Some(DetectorAction::PauseRecording) => {
                    log::info!("Meeting detector: microphone released, pausing the recording for up to {:?}", RESUME_WINDOW);
                    if let Err(e) = crate::audio::recording_commands::pause_recording(app.clone()).await {
                        log::warn!("Meeting detector: failed to pause ({}), stopping instead", e);
                        state.stopping();
                        crate::tray::stop_recording_and_save(&app, "Meeting detector").await;
                    }
                }
                Some(DetectorAction::MeetingBack) => {
                    let event_now = crate::calendar::event_happening_now(&app).await;
                    let recorded_event = recording_event.clone().flatten();
                    if same_meeting(recorded_event.as_ref(), event_now.as_ref()) {
                        match crate::audio::recording_commands::resume_recording(app.clone()).await {
                            Ok(()) => {
                                log::info!("Meeting detector: microphone back for the same meeting, recording resumed");
                                state.resumed();
                            }
                            Err(e) => {
                                log::warn!("Meeting detector: failed to resume ({}), stopping instead", e);
                                state.stopping();
                                crate::tray::stop_recording_and_save(&app, "Meeting detector").await;
                            }
                        }
                    } else {
                        log::info!("Meeting detector: microphone back for another calendar event, closing this recording");
                        state.stopping();
                        crate::tray::stop_recording_and_save(&app, "Meeting detector").await;
                    }
                }
                Some(DetectorAction::StopRecording) => {
                    log::info!("Meeting detector: microphone not back within {:?}, stopping the recording", RESUME_WINDOW);
                    crate::tray::stop_recording_and_save(&app, "Meeting detector").await;
                }
                None => {}
            }

            if state.watching_meeting_end() {
                for holder in &holders {
                    if !watched.iter().any(|w| w.object_id == holder.object_id) {
                        watched.push(holder.clone());
                    }
                }
                if recording_event.is_none() {
                    recording_event = Some(crate::calendar::event_happening_now(&app).await);
                }
            } else {
                watched.clear();
                recording_event = None;
            }
        }
    });
}

fn bundle_ids(holders: &[MicHolder]) -> Vec<String> {
    holders.iter().map(|h| h.bundle_id.clone()).collect()
}

#[tauri::command]
pub async fn get_meeting_detection_settings<R: Runtime>(app: AppHandle<R>) -> Result<MeetingDetectionSettings, String> {
    Ok(load_settings(&app))
}

#[tauri::command]
pub async fn set_meeting_detection_settings<R: Runtime>(
    app: AppHandle<R>,
    settings: MeetingDetectionSettings,
) -> Result<(), String> {
    let store = app.store(STORE_FILE).map_err(|e| format!("Failed to access meeting detection store: {}", e))?;
    let value = serde_json::to_value(&settings).map_err(|e| e.to_string())?;
    store.set(STORE_KEY, value);
    store.save().map_err(|e| format!("Failed to save meeting detection settings: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Clock {
        start: Instant,
        state: AutoRecordState,
    }

    impl Clock {
        fn new() -> Self {
            Self { start: Instant::now(), state: AutoRecordState::default() }
        }

        fn at(&mut self, secs: u64, mic_busy: bool, recording: bool) -> Option<DetectorAction> {
            self.state.tick(mic_busy, recording, false, self.start + Duration::from_secs(secs))
        }

        /// A tick while the recording is paused.
        fn paused_at(&mut self, secs: u64, mic_busy: bool) -> Option<DetectorAction> {
            self.state.tick(mic_busy, true, true, self.start + Duration::from_secs(secs))
        }

        /// An auto recording running since second 8 of a meeting that started at 0.
        fn recording() -> Self {
            let mut c = Self::new();
            c.at(0, true, false);
            c.at(6, true, false);
            c.at(8, true, true);
            c
        }
    }

    #[test]
    fn starts_only_after_the_mic_stays_busy() {
        let mut c = Clock::new();
        assert_eq!(c.at(0, true, false), None);
        assert_eq!(c.at(4, true, false), None);
        assert_eq!(c.at(6, true, false), Some(DetectorAction::StartRecording));
    }

    #[test]
    fn a_short_mic_burst_does_not_start() {
        let mut c = Clock::new();
        c.at(0, true, false);
        c.at(3, false, false);
        assert_eq!(c.at(4, true, false), None);
        assert_eq!(c.at(9, true, false), None);
        assert_eq!(c.at(10, true, false), Some(DetectorAction::StartRecording));
    }

    #[test]
    fn does_not_request_start_twice_while_the_frontend_is_starting() {
        let mut c = Clock::new();
        c.at(0, true, false);
        assert_eq!(c.at(6, true, false), Some(DetectorAction::StartRecording));
        assert_eq!(c.at(8, true, false), None);
        assert_eq!(c.at(20, true, false), None);
    }

    #[test]
    fn pauses_an_auto_recording_seconds_after_the_mic_is_released() {
        let mut c = Clock::recording();
        assert_eq!(c.at(100, false, true), None);
        assert_eq!(c.at(101, false, true), None);
        assert_eq!(c.at(102, false, true), Some(DetectorAction::PauseRecording));
        assert!(c.state.watching_meeting_end());
    }

    #[test]
    fn a_release_shorter_than_the_pause_delay_does_nothing() {
        let mut c = Clock::recording();
        c.at(100, false, true);
        assert_eq!(c.at(101, true, true), None);
        assert_eq!(c.at(102, false, true), None);
        assert_eq!(c.at(103, false, true), None);
        assert_eq!(c.at(104, false, true), Some(DetectorAction::PauseRecording));
    }

    #[test]
    fn stops_a_paused_recording_when_the_mic_does_not_come_back() {
        let mut c = Clock::recording();
        c.at(100, false, true);
        assert_eq!(c.at(102, false, true), Some(DetectorAction::PauseRecording));
        assert_eq!(c.paused_at(120, false), None);
        assert_eq!(c.paused_at(161, false), None);
        assert_eq!(c.paused_at(162, false), Some(DetectorAction::StopRecording));
        assert_eq!(c.paused_at(164, false), None);
        assert!(!c.state.watching_meeting_end());
    }

    #[test]
    fn the_mic_coming_back_while_paused_asks_which_meeting_it_is() {
        let mut c = Clock::recording();
        c.at(100, false, true);
        c.at(102, false, true);
        assert_eq!(c.paused_at(110, true), Some(DetectorAction::MeetingBack));
    }

    #[test]
    fn a_resumed_recording_is_paused_again_when_the_mic_is_released_again() {
        let mut c = Clock::recording();
        c.at(100, false, true);
        c.at(102, false, true);
        c.paused_at(110, true);
        c.state.resumed();
        assert_eq!(c.at(112, true, true), None);
        assert_eq!(c.at(300, true, true), None);
        c.at(400, false, true);
        assert_eq!(c.at(402, false, true), Some(DetectorAction::PauseRecording));
        // A new window starts with the new pause
        assert_eq!(c.paused_at(461, false), None);
        assert_eq!(c.paused_at(462, false), Some(DetectorAction::StopRecording));
    }

    #[test]
    fn another_meeting_coming_back_gets_its_own_recording() {
        let mut c = Clock::recording();
        c.at(100, false, true);
        c.at(102, false, true);
        assert_eq!(c.paused_at(110, true), Some(DetectorAction::MeetingBack));
        c.state.stopping();
        assert_eq!(c.paused_at(112, true), None);
        assert_eq!(c.at(114, true, false), None);
        assert_eq!(c.at(116, true, false), Some(DetectorAction::StartRecording));
    }

    #[test]
    fn resuming_a_paused_recording_by_hand_hands_it_to_the_user() {
        let mut c = Clock::recording();
        c.at(100, false, true);
        c.at(102, false, true);
        assert_eq!(c.at(110, false, true), None);
        assert!(!c.state.watching_meeting_end());
        assert_eq!(c.at(300, false, true), None);
    }

    #[test]
    fn pausing_an_auto_recording_by_hand_hands_it_to_the_user() {
        let mut c = Clock::recording();
        assert_eq!(c.paused_at(50, true), None);
        assert!(!c.state.watching_meeting_end());
        assert_eq!(c.paused_at(100, false), None);
        assert_eq!(c.paused_at(300, false), None);
    }

    #[test]
    fn stopping_a_paused_recording_by_hand_is_respected() {
        let mut c = Clock::recording();
        c.at(100, false, true);
        c.at(102, false, true);
        assert_eq!(c.at(110, false, false), None);
        c.at(200, true, false);
        assert_eq!(c.at(206, true, false), Some(DetectorAction::StartRecording));
    }

    #[test]
    fn never_stops_a_manual_recording() {
        let mut c = Clock::new();
        c.at(0, false, true);
        assert_eq!(c.at(10, true, true), None);
        assert_eq!(c.at(100, false, true), None);
        assert_eq!(c.at(200, false, true), None);
    }

    #[test]
    fn a_manual_stop_during_the_meeting_is_respected_until_it_ends() {
        let mut c = Clock::new();
        c.at(0, true, false);
        c.at(6, true, false);
        c.at(8, true, true);
        assert_eq!(c.at(30, true, false), None);
        assert_eq!(c.at(60, true, false), None);
        c.at(70, false, false);
        c.at(80, true, false);
        assert_eq!(c.at(86, true, false), Some(DetectorAction::StartRecording));
    }

    #[test]
    fn gives_up_when_the_frontend_never_starts() {
        let mut c = Clock::new();
        c.at(0, true, false);
        c.at(6, true, false);
        assert_eq!(c.at(40, true, false), None);
        assert_eq!(c.at(100, true, false), None);
    }

    #[test]
    fn a_suggested_start_is_not_repeated() {
        let mut c = Clock::new();
        c.at(0, true, false);
        assert_eq!(c.at(6, true, false), Some(DetectorAction::StartRecording));
        c.state.start_handed_to_user();
        assert_eq!(c.at(20, true, false), None);
        assert_eq!(c.at(200, true, false), None);
    }

    #[test]
    fn a_recording_started_from_the_suggestion_is_paused_when_the_meeting_ends() {
        let mut c = Clock::new();
        c.at(0, true, false);
        c.at(6, true, false);
        c.state.start_handed_to_user();
        assert_eq!(c.at(30, true, true), None);
        assert!(c.state.watching_meeting_end());
        assert_eq!(c.at(100, false, true), None);
        assert_eq!(c.at(102, false, true), Some(DetectorAction::PauseRecording));
    }

    #[test]
    fn an_ignored_suggestion_is_offered_again_for_the_next_meeting() {
        let mut c = Clock::new();
        c.at(0, true, false);
        c.at(6, true, false);
        c.state.start_handed_to_user();
        c.at(50, false, false);
        c.at(60, true, false);
        assert_eq!(c.at(66, true, false), Some(DetectorAction::StartRecording));
    }

    #[test]
    fn a_recording_started_by_hand_before_the_meeting_is_watched_once_the_meeting_holds_the_mic() {
        let mut c = Clock::new();
        c.at(0, false, true);
        assert!(c.state.waiting_for_meeting());
        c.at(10, true, true);
        assert_eq!(c.at(14, true, true), None);
        assert!(!c.state.watching_meeting_end());
        c.at(16, true, true);
        assert!(c.state.watching_meeting_end());
        c.at(100, false, true);
        assert_eq!(c.at(102, false, true), Some(DetectorAction::PauseRecording));
    }

    #[test]
    fn a_recording_started_by_hand_during_the_meeting_is_watched() {
        let mut c = Clock::new();
        c.at(0, true, false);
        c.at(3, true, true);
        c.at(6, true, true);
        assert!(c.state.watching_meeting_end());
    }

    #[test]
    fn a_short_mic_use_does_not_make_a_recording_started_by_hand_watched() {
        let mut c = Clock::new();
        c.at(0, false, true);
        c.at(10, true, true);
        c.at(12, false, true);
        assert_eq!(c.at(30, false, true), None);
        assert!(!c.state.watching_meeting_end());
        assert!(c.state.waiting_for_meeting());
    }

    #[test]
    fn a_recording_started_by_hand_and_paused_by_hand_stays_the_users() {
        let mut c = Clock::new();
        c.at(0, false, true);
        c.paused_at(5, false);
        c.at(10, true, true);
        c.at(30, true, true);
        assert!(!c.state.watching_meeting_end());
        assert!(!c.state.waiting_for_meeting());
    }

    #[test]
    fn restarting_by_hand_after_stopping_mid_meeting_is_watched_again() {
        let mut c = Clock::recording();
        c.at(30, true, false);
        c.at(40, true, true);
        c.at(42, true, true);
        assert!(c.state.watching_meeting_end());
    }

    #[test]
    fn coreaudio_is_walked_rarely_while_a_recording_started_by_hand_waits_for_a_meeting() {
        assert_eq!(query_while_waiting_for_meeting(None), Query::AllProcesses);
        assert_eq!(query_while_waiting_for_meeting(Some(Duration::from_secs(4))), Query::Skip);
        assert_eq!(query_while_waiting_for_meeting(Some(Duration::from_secs(10))), Query::AllProcesses);
    }

    #[test]
    fn a_manual_recording_is_not_watched() {
        let mut c = Clock::new();
        c.at(0, false, true);
        assert!(!c.state.watching_meeting_end());
    }

    #[test]
    fn the_mic_back_without_calendar_information_counts_as_the_same_meeting() {
        assert!(same_meeting(None, None));
    }

    #[test]
    fn legacy_auto_record_flag_maps_to_auto_mode() {
        let legacy: MeetingDetectionSettings = serde_json::from_str(r#"{"auto_record":true}"#).unwrap();
        assert_eq!(legacy.effective_mode(), DetectionMode::Auto);
        let current: MeetingDetectionSettings = serde_json::from_str(r#"{"mode":"suggest"}"#).unwrap();
        assert_eq!(current.effective_mode(), DetectionMode::Suggest);
        assert_eq!(MeetingDetectionSettings::default().effective_mode(), DetectionMode::Off);
    }

    #[test]
    fn while_recording_coreaudio_is_walked_rarely_and_only_for_watched_recordings() {
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(next_query(DetectionMode::Suggest, false, false, secs(1)), Query::AllProcesses);
        assert_eq!(next_query(DetectionMode::Auto, false, false, secs(1)), Query::AllProcesses);
        assert_eq!(next_query(DetectionMode::Off, false, false, None), Query::Skip);
        assert_eq!(next_query(DetectionMode::Auto, true, false, None), Query::Skip);
        assert_eq!(next_query(DetectionMode::Suggest, true, true, None), Query::AllProcesses);
        assert_eq!(next_query(DetectionMode::Suggest, true, true, secs(2)), Query::WatchedProcesses);
        assert_eq!(next_query(DetectionMode::Auto, true, true, secs(9)), Query::WatchedProcesses);
        assert_eq!(next_query(DetectionMode::Auto, true, true, secs(10)), Query::AllProcesses);
    }

    #[test]
    fn recognises_meeting_apps_by_bundle_prefix() {
        assert!(is_meeting_app("com.google.Chrome.helper"));
        assert!(is_meeting_app("us.zoom.xos"));
        assert!(is_meeting_app("com.apple.WebKit.GPU"));
        assert!(!is_meeting_app("com.apple.VoiceMemos"));
        assert!(!is_meeting_app("com.openai.chat"));
    }
}
