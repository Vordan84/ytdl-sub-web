use std::collections::{BTreeMap, VecDeque};

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime, Timelike, Utc};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct Schedules {
    pub entries: Vec<Schedule>,
    pub assignments: BTreeMap<String, Uuid>,
}

impl Schedules {
    pub fn selected(&self, subscription: &str, schedule: &Uuid) -> bool {
        self.assignments.get(subscription) == Some(schedule)
    }

    pub fn contains(&self, id: Uuid) -> bool {
        self.entries.iter().any(|schedule| schedule.id == id)
    }
}

pub(crate) struct Schedule {
    pub id: Uuid,
    pub name: String,
    pub time: NaiveTime,
    pub days: u8,
}

impl Schedule {
    pub fn has_day(&self, index: &usize) -> bool {
        self.days & (1 << index) != 0
    }

    pub fn time_value(&self) -> String {
        self.time.format("%H:%M").to_string()
    }

    fn due(&self, now: DateTime<Local>) -> bool {
        self.has_day(&(now.weekday().num_days_from_monday() as usize))
            && self.time.hour() == now.hour()
            && self.time.minute() == now.minute()
    }
}

pub(crate) struct Clock {
    last_minute: i64,
    last_dates: BTreeMap<Uuid, NaiveDate>,
    pub pending: VecDeque<Uuid>,
}

impl Clock {
    pub fn new(now: DateTime<Local>) -> Self {
        Self {
            last_minute: now.timestamp().div_euclid(60),
            last_dates: BTreeMap::new(),
            pending: VecDeque::new(),
        }
    }

    pub fn tick(&mut self, now: DateTime<Local>, schedules: &Schedules) -> Vec<(Uuid, bool)> {
        let mut due = Vec::new();
        let minute = now.timestamp().div_euclid(60);
        let previous = std::mem::replace(&mut self.last_minute, minute);
        if minute != previous + 1 {
            return due;
        }
        self.last_dates.retain(|id, _| schedules.contains(*id));
        for schedule in &schedules.entries {
            if schedule.due(now) && self.last_dates.get(&schedule.id) != Some(&now.date_naive()) {
                self.last_dates.insert(schedule.id, now.date_naive());
                let queued = self.pending.contains(&schedule.id);
                due.push((schedule.id, queued));
                if !queued {
                    self.pending.push_back(schedule.id);
                }
            }
        }
        due
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivityStatus {
    Successful,
    Failed,
    Warning,
    Running,
}

impl ActivityStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Successful => "Successful",
            Self::Failed => "Failed",
            Self::Warning => "Warning",
            Self::Running => "Running",
        }
    }
}

pub(crate) struct ScheduleActivity {
    pub at: DateTime<Utc>,
    pub name: String,
    pub status: ActivityStatus,
    pub message: String,
    pub run_id: Option<Uuid>,
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Local, Timelike};

    use super::{Clock, Schedule, Schedules, Uuid};

    #[test]
    fn clock_only_queues_live_occurrences_once() {
        let due = Local::now()
            .with_second(0)
            .unwrap()
            .with_nanosecond(0)
            .unwrap();
        let id = Uuid::new_v4();
        let schedules = Schedules {
            entries: vec![Schedule {
                id,
                name: "Daily".into(),
                time: due.time(),
                days: 127,
            }],
            ..Schedules::default()
        };
        let mut active = Clock::new(due - Duration::minutes(1));
        active.tick(due, &schedules);
        active.tick(due + Duration::seconds(20), &schedules);
        assert_eq!(active.pending.pop_front(), Some(id));
        assert!(active.pending.is_empty());

        let mut restart = Clock::new(due);
        restart.tick(due + Duration::seconds(10), &schedules);
        restart.tick(due + Duration::minutes(1), &schedules);
        assert!(restart.pending.is_empty());

        let mut suspended = Clock::new(due - Duration::minutes(5));
        suspended.tick(due + Duration::minutes(1), &schedules);
        assert!(suspended.pending.is_empty());
    }

    #[test]
    fn clock_reports_when_another_occurrence_is_already_queued() {
        let due = chrono::DateTime::from_timestamp(1_768_478_400, 0)
            .unwrap()
            .with_timezone(&Local);
        let id = Uuid::new_v4();
        let schedules = Schedules {
            entries: vec![Schedule {
                id,
                name: "Daily".into(),
                time: due.time(),
                days: 127,
            }],
            ..Schedules::default()
        };
        let mut clock = Clock::new(due - Duration::minutes(1));
        assert_eq!(clock.tick(due, &schedules), vec![(id, false)]);
        // Use the same wall time on the next day, independent of a DST shift.
        let next = due.checked_add_days(chrono::Days::new(1)).unwrap();
        clock.tick(next - Duration::minutes(1), &schedules);
        assert_eq!(clock.tick(next, &schedules), vec![(id, true)]);
        assert_eq!(clock.pending.len(), 1);
    }
}
