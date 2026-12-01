//! Names meetings after the calendar event happening now, read from macOS Calendar (EventKit).
//! Google or Outlook calendars work once their account is added in System Settings > Internet Accounts;
//! nothing is fetched from the network by this app.

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Runtime};
use tauri_plugin_store::StoreExt;

const STORE_FILE: &str = "calendar.json";
const STORE_KEY: &str = "settings";

/// Joining a call this early still counts as being in the upcoming event.
const EARLY_JOIN_SECS: f64 = 5.0 * 60.0;

/// One occurrence of a calendar event.
#[derive(Debug, Clone, PartialEq)]
pub struct EventKey {
    title: String,
    start_unix: i64,
}

/// The event a call happening at `now` belongs to: among the events not over yet, the one that started
/// last, counting one about to start. "Started last" rather than "closest start" so that leaving a
/// meeting near its end and joining the next one gives the next one.
fn event_happening_at(events: impl IntoIterator<Item = (f64, f64, String)>, now: f64) -> Option<EventKey> {
    events
        .into_iter()
        .filter(|(start, end, title)| *end > now && *start <= now + EARLY_JOIN_SECS && !title.trim().is_empty())
        // Same start: break the tie by title so that repeated lookups agree
        .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.2.cmp(&b.2)))
        .map(|(start, _, title)| EventKey { title: title.trim().to_string(), start_unix: start as i64 })
}

/// Invitees without a contact name come through as their email; "ana.gomez@x.com" reads as "Ana Gomez".
fn display_name(raw: &str) -> String {
    let raw = raw.trim();
    let Some((local, _domain)) = raw.split_once('@') else {
        return raw.to_string();
    };
    local
        .split(['.', '_', '-', '+'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// People invited to a calendar event. `me` is the invitee marked as the current macOS user.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EventAttendees {
    pub me: Option<String>,
    pub others: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CalendarNamingSettings {
    pub enabled: bool,
}

fn load_settings<R: Runtime>(app: &AppHandle<R>) -> CalendarNamingSettings {
    app.store(STORE_FILE)
        .ok()
        .and_then(|store| store.get(STORE_KEY))
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

fn save_settings<R: Runtime>(app: &AppHandle<R>, settings: &CalendarNamingSettings) -> Result<(), String> {
    let store = app.store(STORE_FILE).map_err(|e| format!("Failed to access calendar store: {}", e))?;
    store.set(STORE_KEY, serde_json::to_value(settings).map_err(|e| e.to_string())?);
    store.save().map_err(|e| format!("Failed to save calendar settings: {}", e))
}

#[cfg(target_os = "macos")]
mod eventkit {
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_event_kit::{EKAuthorizationStatus, EKEntityType, EKEventStore, EKParticipantType};
    use objc2_foundation::{NSDate, NSError};

    use super::EventAttendees;

    /// Events that started up to this long ago are still candidates (long meetings).
    const LOOKBACK_SECS: f64 = 3.0 * 3600.0;
    /// Joining a few minutes early still picks the upcoming event.
    const LOOKAHEAD_SECS: f64 = 15.0 * 60.0;

    pub fn has_access() -> bool {
        let status = unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Event) };
        status == EKAuthorizationStatus::FullAccess
    }

    /// Shows the macOS permission prompt the first time; later calls return the stored answer.
    pub fn request_access() -> bool {
        let store = unsafe { EKEventStore::new() };
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(Some(tx));
        let completion = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
            if let Some(tx) = tx.lock().ok().and_then(|mut guard| guard.take()) {
                let _ = tx.send(granted.as_bool());
            }
        });
        unsafe { store.requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&completion)) };
        // The store and block must stay alive until the user answers the prompt
        rx.recv_timeout(Duration::from_secs(120)).unwrap_or(false)
    }

    /// Title of the non all-day event whose start is closest to now among those not yet over.
    pub fn current_event_title() -> Option<String> {
        if !has_access() {
            return None;
        }
        unsafe {
            let store = EKEventStore::new();
            let from = NSDate::dateWithTimeIntervalSinceNow(-LOOKBACK_SECS);
            let to = NSDate::dateWithTimeIntervalSinceNow(LOOKAHEAD_SECS);
            let predicate = store.predicateForEventsWithStartDate_endDate_calendars(&from, &to, None);

            store
                .eventsMatchingPredicate(&predicate)
                .iter()
                .filter(|event| !event.isAllDay())
                .filter(|event| event.endDate().timeIntervalSinceNow() > 0.0)
                .filter(|event| event.startDate().timeIntervalSinceNow() <= LOOKAHEAD_SECS)
                .map(|event| (event.startDate().timeIntervalSinceNow().abs(), event.title().to_string()))
                .filter(|(_, title)| !title.trim().is_empty())
                .min_by(|(a, _), (b, _)| a.total_cmp(b))
                .map(|(_, title)| title.trim().to_string())
        }
    }

    /// Non all-day events from the last few hours up to `ahead_secs` from now, as (start, end, title)
    /// in unix seconds.
    pub fn events_around_now(ahead_secs: f64) -> Vec<(f64, f64, String)> {
        if !has_access() {
            return Vec::new();
        }
        unsafe {
            let store = EKEventStore::new();
            let from = NSDate::dateWithTimeIntervalSinceNow(-LOOKBACK_SECS);
            let to = NSDate::dateWithTimeIntervalSinceNow(ahead_secs);
            let predicate = store.predicateForEventsWithStartDate_endDate_calendars(&from, &to, None);

            store
                .eventsMatchingPredicate(&predicate)
                .iter()
                .filter(|event| !event.isAllDay())
                .map(|event| {
                    (
                        event.startDate().timeIntervalSince1970(),
                        event.endDate().timeIntervalSince1970(),
                        event.title().to_string(),
                    )
                })
                .collect()
        }
    }

    /// Invitees of the non all-day event overlapping [start, end] (unix seconds) the most.
    pub fn attendees_between(start_unix: f64, end_unix: f64) -> Option<EventAttendees> {
        if !has_access() || end_unix <= start_unix {
            return None;
        }
        unsafe {
            let store = EKEventStore::new();
            let from = NSDate::dateWithTimeIntervalSince1970(start_unix);
            let to = NSDate::dateWithTimeIntervalSince1970(end_unix);
            let predicate = store.predicateForEventsWithStartDate_endDate_calendars(&from, &to, None);

            let event = store
                .eventsMatchingPredicate(&predicate)
                .iter()
                .filter(|event| !event.isAllDay())
                .map(|event| {
                    let overlap = event.endDate().timeIntervalSince1970().min(end_unix)
                        - event.startDate().timeIntervalSince1970().max(start_unix);
                    (overlap, event)
                })
                .filter(|(overlap, _)| *overlap > 0.0)
                .max_by(|(a, _), (b, _)| a.total_cmp(b))
                .map(|(_, event)| event)?;

            let mut attendees = EventAttendees::default();
            for participant in event.attendees()?.iter() {
                if participant.participantType() != EKParticipantType::Person {
                    continue;
                }
                let Some(name) = participant.name().map(|n| super::display_name(&n.to_string())) else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                if participant.isCurrentUser() {
                    attendees.me = Some(name);
                } else if !attendees.others.contains(&name) {
                    attendees.others.push(name);
                }
            }
            Some(attendees)
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod eventkit {
    pub fn has_access() -> bool {
        false
    }
    pub fn request_access() -> bool {
        false
    }
    pub fn current_event_title() -> Option<String> {
        None
    }
    pub fn events_around_now(_ahead_secs: f64) -> Vec<(f64, f64, String)> {
        Vec::new()
    }
    pub fn attendees_between(_start_unix: f64, _end_unix: f64) -> Option<super::EventAttendees> {
        None
    }
}

/// Whether the user enabled calendar naming and macOS still grants calendar access.
pub fn naming_enabled<R: Runtime>(app: &AppHandle<R>) -> bool {
    load_settings(app).enabled && eventkit::has_access()
}

/// Invitees of the calendar event that overlapped a meeting, when calendar naming is enabled.
pub async fn attendees_between<R: Runtime>(app: &AppHandle<R>, start_unix: f64, end_unix: f64) -> Option<EventAttendees> {
    if !load_settings(app).enabled {
        return None;
    }
    tokio::task::spawn_blocking(move || eventkit::attendees_between(start_unix, end_unix))
        .await
        .ok()
        .flatten()
}

/// The calendar event a call happening now belongs to, when calendar naming is enabled.
pub async fn event_happening_now<R: Runtime>(app: &AppHandle<R>) -> Option<EventKey> {
    if !load_settings(app).enabled {
        return None;
    }
    tokio::task::spawn_blocking(|| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
        event_happening_at(eventkit::events_around_now(EARLY_JOIN_SECS), now)
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub async fn get_calendar_naming_settings<R: Runtime>(app: AppHandle<R>) -> Result<CalendarNamingSettings, String> {
    let settings = load_settings(&app);
    // Access revoked in System Settings: report it as off instead of silently doing nothing
    Ok(CalendarNamingSettings { enabled: settings.enabled && eventkit::has_access() })
}

/// Enabling asks for calendar access; returns whether naming is enabled afterwards.
#[tauri::command]
pub async fn set_calendar_naming_enabled<R: Runtime>(app: AppHandle<R>, enabled: bool) -> Result<bool, String> {
    let enabled = enabled
        && tokio::task::spawn_blocking(eventkit::request_access)
            .await
            .map_err(|e| format!("Calendar access request failed: {}", e))?;
    save_settings(&app, &CalendarNamingSettings { enabled })?;
    Ok(enabled)
}

#[tauri::command]
pub async fn get_current_calendar_event_title<R: Runtime>(app: AppHandle<R>) -> Result<Option<String>, String> {
    if !load_settings(&app).enabled {
        return Ok(None);
    }
    tokio::task::spawn_blocking(eventkit::current_event_title)
        .await
        .map_err(|e| format!("Calendar lookup failed: {}", e))
}

#[cfg(test)]
mod tests {
    use super::{display_name, event_happening_at, EventKey};

    const MIN: f64 = 60.0;

    fn event(start_min: f64, end_min: f64, title: &str) -> (f64, f64, String) {
        (start_min * MIN, end_min * MIN, title.to_string())
    }

    fn key(start_min: f64, title: &str) -> Option<EventKey> {
        Some(EventKey { title: title.to_string(), start_unix: (start_min * MIN) as i64 })
    }

    #[test]
    fn a_call_mid_meeting_belongs_to_that_meeting() {
        let events = [event(0.0, 30.0, "Daily"), event(30.0, 60.0, "Review")];
        assert_eq!(event_happening_at(events.clone(), 15.0 * MIN), key(0.0, "Daily"));
        assert_eq!(event_happening_at(events, 24.0 * MIN), key(0.0, "Daily"));
    }

    #[test]
    fn joining_the_next_meeting_early_belongs_to_the_next_meeting() {
        let events = [event(0.0, 30.0, "Daily"), event(30.0, 60.0, "Review")];
        assert_eq!(event_happening_at(events, 28.0 * MIN), key(30.0, "Review"));
    }

    #[test]
    fn a_meeting_running_late_with_nothing_after_has_no_event() {
        assert_eq!(event_happening_at([event(0.0, 30.0, "Daily")], 35.0 * MIN), None);
    }

    #[test]
    fn untitled_events_are_ignored() {
        let events = [event(0.0, 60.0, "Planning"), event(10.0, 20.0, "  ")];
        assert_eq!(event_happening_at(events, 15.0 * MIN), key(0.0, "Planning"));
    }

    #[test]
    fn events_starting_together_resolve_the_same_way_in_any_order() {
        let a = event(0.0, 30.0, "Alpha");
        let b = event(0.0, 30.0, "Beta");
        assert_eq!(event_happening_at([a.clone(), b.clone()], 10.0 * MIN), event_happening_at([b, a], 10.0 * MIN));
    }

    #[test]
    fn emails_become_readable_names() {
        assert_eq!(display_name("ana.gomez@example.com"), "Ana Gomez");
        assert_eq!(display_name(" juan_perez-2@example.com "), "Juan Perez 2");
    }

    #[test]
    fn real_names_are_kept() {
        assert_eq!(display_name("  María López "), "María López");
    }
}
