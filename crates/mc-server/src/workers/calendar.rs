use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use mc_shared::{calendar::time, events::ServerEvent};
use mc_store::{
    change_log::{self, Op},
    db::{Result, StoreError},
    repos::calendar,
};
use rusqlite::params;
use serde_json::json;

use crate::state::AppState;

pub(super) async fn run(state: AppState) {
    let mut shutdown = state.shutdown.subscribe();
    let boot = Timestamp::now();
    let mut last = boot
        .checked_sub(SignedDuration::from_secs(20))
        .unwrap_or(Timestamp::MIN);
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !*shutdown.borrow() {
        tokio::select! {_=shutdown.changed()=>break,_=interval.tick()=>{}}
        let now = Timestamp::now();
        if now <= last {
            continue;
        }
        match due(&state, last, now) {
            Ok(events) => {
                last = now;
                for event in events {
                    state.events.publish(event);
                }
            }
            Err(_) => tracing::warn!("cannot evaluate pending calendar reminders"),
        }
    }
}

fn due(state: &AppState, last: Timestamp, now: Timestamp) -> Result<Vec<ServerEvent>> {
    state.db.transaction(|conn|{
        let mut events=Vec::new();
        let mut instances=Vec::new();
        for item in calendar::list_all(conn)? {
            if item.calendar.reminder_minutes.is_empty() || item.calendar.completed==Some(true) { continue; }
            instances.clear();
            let ahead=item.calendar.reminder_minutes.iter().copied().max().unwrap_or(0);
            time::expand(&item,last,now.checked_add(SignedDuration::from_secs(i64::from(ahead)*60+1)).unwrap_or(Timestamp::MAX),&mut instances)
                .map_err(|_|StoreError::Data("calendar reminder window outside bounds".to_owned()))?;
            for occurrence in instances.drain(..) {
                let start=time::absolute(&occurrence.start_at).map_err(|_|StoreError::Data("invalid reminder start".to_owned()))?;
                for &offset in &item.calendar.reminder_minutes {
                    let at=start.checked_sub(SignedDuration::from_secs(i64::from(offset)*60)).unwrap_or(Timestamp::MIN);
                    if at<=last || at>now {continue;}
                    let reminder_id=format!("{}:{offset}",occurrence.occurrence_id);
                    let reminder_at=time::utc(at);
                    let written=conn.execute("INSERT OR IGNORE INTO calendar_reminders_delivered(item_id,reminder_id,reminder_at) VALUES(?1,?2,?3)",params![item.id,reminder_id,reminder_at])?;
                    if written>0 {
                        change_log::append(conn,"calendar_reminders_delivered",&reminder_id,Op::Insert,&json!({"id":reminder_id}).to_string())?;
                        events.push(ServerEvent::CalendarReminder{item_id:item.id.clone(),occurrence_id:occurrence.occurrence_id.clone(),reminder_id,reminder_at});
                    }
                }
            }
        }
        Ok(events)
    })
}
