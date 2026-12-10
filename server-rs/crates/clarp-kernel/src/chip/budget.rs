//! Live Activity push budget, daily quota accounting, and active registration state.

use super::*;

// ---- the chip's share of the push service's budget -------------------------------------------

/// How many pushes of the chip may go at once, how long one more takes to come back, and
/// how many may go in a day. The push service counts the chip's pushes and the alerts
/// against one window for the whole Host: with these, alerts always keep the larger part.
pub const BURST: f64 = 10.0;
pub const REFILL_S: f64 = 86_400.0 / 300.0;
pub const DAY_MOST: i64 = 300;
/// How long the chip leaves a push service alone that said "too many": from a minute,
/// doubling each time it says so again, to half an hour; a delivered push begins anew.
const FLOOR_LEAST_S: f64 = 60.0;
const FLOOR_MOST_S: f64 = 1800.0;
const DAY_S: f64 = 86_400.0;
/// The last second a reading of the clock may name: the end of the year 9999.
const LAST_WALL_S: f64 = 253_402_300_799.0;

fn a_reading(wall: f64) -> bool {
    wall.is_finite() && (0.0..=LAST_WALL_S).contains(&wall)
}

/// How much of a day's budget is spent, as it is kept: the day (counted from 1970), the
/// pushes that went in it, until when the push service asked to be left alone, and the
/// reading of the clock it was last written at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Day {
    pub count: i64,
    pub day: i64,
    pub last_wall: f64,
    pub paused_until: f64,
    pub version: i64,
}

impl Day {
    /// Whether what was kept can be believed at this reading of the clock. A clock that
    /// went back behind the last writing is not believed: nothing is spent until it is past.
    fn sound(&self, now: f64) -> bool {
        self.version == 1
            && self.day >= 0
            && (0..=DAY_MOST).contains(&self.count)
            && a_reading(self.last_wall)
            && a_reading(self.paused_until)
            && self.day == (self.last_wall / DAY_S).floor() as i64
            && self.last_wall <= now
            && !(self.paused_until != 0.0 && self.paused_until < self.day as f64 * DAY_S)
    }
}

/// What is kept of a day's budget: nothing yet, a day, or something that cannot be read.
/// What cannot be read spends nothing: no push goes on a budget nobody can count.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Spent {
    #[default]
    Nothing,
    Of(Day),
    Unreadable,
}

impl Spent {
    /// From what is kept, as it was written.
    pub fn kept(raw: Option<&[u8]>) -> Self {
        match raw {
            None => Self::Nothing,
            Some(raw) if raw.len() > 1024 => Self::Unreadable,
            Some(raw) => serde_json::from_slice(raw).map_or(Self::Unreadable, Self::Of),
        }
    }

    /// The day, to be kept.
    pub fn day(&self) -> Option<&Day> {
        match self {
            Self::Of(day) => Some(day),
            _ => None,
        }
    }

    /// One push is asked for (`reserve`), or the push service asked to be left alone until
    /// `pause_until`, or both. Answers whether the push may go, and how long to wait.
    /// `Err`: what is kept cannot be believed now, and nothing was written.
    fn update(&mut self, reserve: bool, pause_until: f64, now: f64) -> Result<(bool, f64), ()> {
        if !a_reading(pause_until) || !a_reading(now) {
            return Err(());
        }
        let today = (now / DAY_S).floor() as i64;
        let mut day = match self {
            Self::Nothing => Day {
                count: 0,
                day: today,
                last_wall: now,
                paused_until: 0.0,
                version: 1,
            },
            Self::Of(day) if day.sound(now) => day.clone(),
            _ => return Err(()),
        };
        if day.day < today {
            day.day = today;
            day.count = 0;
            if day.paused_until <= now {
                day.paused_until = 0.0;
            }
        }
        day.last_wall = now;
        day.paused_until = day.paused_until.max(pause_until);
        let allowed = reserve && day.paused_until <= now && day.count < DAY_MOST;
        if allowed {
            day.count += 1;
        }
        let mut wait = (day.paused_until - now).max(0.0);
        if reserve && day.count >= DAY_MOST && !allowed {
            wait = wait.max((today + 1) as f64 * DAY_S - now);
        }
        *self = Self::Of(day);
        Ok((allowed, wait))
    }
}

/// The gate the chip's pushes go through. What is held back is the newest thing for each
/// token, in the order the tokens came to wait; it goes when the budget allows, and the
/// gate says when to look again ([`Budget::wake_at`]). `T` is what a push carries.
///
/// The clock is read in seconds, as the push service counts.
#[derive(Debug, Clone)]
pub struct Budget<T> {
    /// How many pushes may go at once, and when that was reckoned. `None`: all of them.
    level: Option<(f64, f64)>,
    waiting: Vec<(String, T)>,
    paused_until: f64,
    /// A pause the day's budget has not been told of yet.
    pause_to_keep: f64,
    floor: f64,
    wake: Option<f64>,
    spent: Spent,
}

impl<T: Clone> Budget<T> {
    /// A gate, with what was kept of the day's budget.
    pub fn new(spent: Spent) -> Self {
        Self {
            level: None,
            waiting: Vec::new(),
            paused_until: 0.0,
            pause_to_keep: 0.0,
            floor: 0.0,
            wake: None,
            spent,
        }
    }

    /// What is kept of the day's budget.
    pub fn spent(&self) -> &Spent {
        &self.spent
    }

    /// The tokens that wait, in their order.
    pub fn waiting(&self) -> impl Iterator<Item = &str> {
        self.waiting.iter().map(|(token, _)| token.as_str())
    }

    /// How long the push service is left alone after it next says "too many", as it stands.
    pub fn floor_s(&self) -> f64 {
        self.floor
    }

    /// When the gate is to be looked at again ([`Budget::woken`], then [`Budget::due`]).
    pub fn wake_at(&self) -> Option<f64> {
        self.wake
    }

    /// The time the gate asked to be looked at again has come.
    pub fn woken(&mut self) {
        self.wake = None;
    }

    fn refilled(&self, now: f64) -> f64 {
        match self.level {
            None => BURST,
            Some((level, at)) => BURST.min(level + (now - at) / REFILL_S),
        }
    }

    /// The newest thing for every token there is. Tokens that still wait keep their places;
    /// one that was just sent joins at the back, so none starves; one that is no more drops out.
    pub fn offer(&mut self, tokens: &[String], what: &T) {
        let mut waiting: Vec<(String, T)> = self
            .waiting
            .iter()
            .filter(|(token, _)| tokens.contains(token))
            .map(|(token, _)| (token.clone(), what.clone()))
            .collect();
        for token in tokens {
            if !waiting.iter().any(|(known, _)| known == token) {
                waiting.push((token.clone(), what.clone()));
            }
        }
        self.waiting = waiting;
    }

    fn arm(&mut self, now: f64) {
        if self.waiting.is_empty() || self.wake.is_some() {
            return;
        }
        let level = self.refilled(now);
        let wait = (self.paused_until - now)
            .max((1.0 - level) * REFILL_S)
            .max(0.0);
        self.wake = Some(now + wait);
    }

    /// What may go now, taken from what waits. For the rest the gate asks to be looked at
    /// again.
    pub fn due(&mut self, now: f64) -> Vec<(String, T)> {
        let mut ready = Vec::new();
        while !self.waiting.is_empty() {
            let level = self.refilled(now);
            if now < self.paused_until || level < 1.0 {
                break;
            }
            self.level = Some((level - 1.0, now));
            ready.push(self.waiting.remove(0));
        }
        self.arm(now);
        ready
    }

    /// Whether the push service is being left alone now.
    pub fn paused(&self, now: f64) -> bool {
        now < self.paused_until
    }

    /// One push is about to go: whether the day's budget has it. `changed` is told when
    /// what is kept of the day is to be kept again.
    pub fn reserve(&mut self, now: f64, changed: &mut bool) -> bool {
        let told = self.pause_to_keep;
        let (allowed, wait) = match self.spent.update(true, told, now) {
            Ok(answer) => {
                *changed = true;
                if self.pause_to_keep <= told {
                    self.pause_to_keep = 0.0;
                }
                answer
            }
            // Nothing that can be believed is kept: no push, and another look in a minute.
            Err(()) => (false, 60.0),
        };
        if !allowed {
            self.paused_until = self.paused_until.max(now + wait.max(1.0));
        }
        allowed
    }

    /// A push went through: the push service is not angry any more.
    pub fn delivered(&mut self) {
        self.floor = 0.0;
    }

    /// The push service said "too many" (to the chip or to an alert) and to come back after
    /// `retry_after` seconds. `whole_day`: it is the day's window that is spent, so it is
    /// left alone until the day is over at the least. Never sooner than it asked.
    pub fn rate_limited(
        &mut self,
        retry_after: f64,
        whole_day: bool,
        now: f64,
        changed: &mut bool,
    ) {
        let mut wait = if retry_after.is_finite() && retry_after > 0.0 {
            retry_after
        } else {
            0.0
        };
        if whole_day {
            wait = wait.max(DAY_S - now.rem_euclid(DAY_S));
        }
        self.floor = if self.floor == 0.0 {
            FLOOR_LEAST_S
        } else {
            (self.floor * 2.0).min(FLOOR_MOST_S)
        };
        self.paused_until = self.paused_until.max(now + wait.max(self.floor));
        if whole_day {
            self.pause_to_keep = self.pause_to_keep.max(now + wait);
            let told = self.pause_to_keep;
            if self.spent.update(false, told, now).is_ok() {
                *changed = true;
                if self.pause_to_keep <= told {
                    self.pause_to_keep = 0.0;
                }
            }
        }
    }

    /// What was taken and did not go is put back (a newer thing for its token stays), and
    /// its place in the budget with it.
    pub fn requeue(&mut self, items: Vec<(String, T)>, now: f64) {
        let back = items.len() as f64;
        for (token, what) in items {
            if !self.waiting.iter().any(|(known, _)| *known == token) {
                self.waiting.push((token, what));
            }
        }
        if let Some((level, at)) = self.level {
            self.level = Some((BURST.min(level + back), at));
        }
        self.arm(now);
    }
}

/// An activity a phone left: the token its pushes go to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub token: String,
    pub activity_id: String,
    pub kind: String,
    #[serde(default)]
    pub environment: String,
    /// The paired phone that left it; empty when nobody's. A phone that was taken off the
    /// Host gets no more pushes for it.
    #[serde(default)]
    pub principal: String,
    #[serde(default)]
    pub registered_at: i64,
}

/// What a phone says to leave an activity.
#[derive(Debug, Clone, Copy, Default)]
pub struct Left<'a> {
    pub token: &'a str,
    pub activity_id: &'a str,
    pub kind: &'a str,
    pub environment: &'a str,
    pub principal: &'a str,
}

/// The activities phones left, each under its id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Register {
    activities: BTreeMap<String, Activity>,
}

impl Register {
    /// From what is kept.
    pub fn kept(activities: Vec<Activity>) -> Self {
        let by_id = activities
            .into_iter()
            .filter(|activity| !activity.token.is_empty())
            .map(|activity| (activity.activity_id.clone(), activity));
        Self {
            activities: by_id.collect(),
        }
    }

    /// The activities, by their ids.
    pub fn activities(&self) -> impl Iterator<Item = &Activity> {
        self.activities.values()
    }

    /// A phone leaves an activity, or the token an activity it left has now: the same id
    /// takes the place of what was there. `Err` says why not, in the Python Host's words.
    pub fn register(&mut self, left: &Left, now_ms: i64) -> Result<&Activity, &'static str> {
        let token = python::strip(left.token).to_lowercase();
        let hex = token
            .chars()
            .all(|sign| sign.is_ascii_digit() || ('a'..='f').contains(&sign));
        if token.is_empty() || !hex || token.chars().count() > 400 {
            return Err("token must be a hex ActivityKit push token");
        }
        if !matches!(left.kind, "" | "agents-working" | "agents") {
            return Err("kind must be agents-working");
        }
        if !matches!(
            left.environment,
            "" | "sandbox" | "production" | "development"
        ) {
            return Err("environment must be sandbox or production");
        }
        let named: String = python::strip(left.activity_id).chars().take(128).collect();
        let activity_id = if named.is_empty() {
            token.chars().take(32).collect()
        } else {
            named
        };
        let before = self.activities.get(&activity_id);
        let environment = match left.environment {
            "" => before.map_or_else(String::new, |before| before.environment.clone()),
            given => given.to_string(),
        };
        let activity = Activity {
            token,
            activity_id: activity_id.clone(),
            kind: "agents-working".to_string(),
            environment,
            principal: left.principal.to_string(),
            registered_at: now_ms,
        };
        self.activities.insert(activity_id.clone(), activity);
        self.activities
            .get(&activity_id)
            .ok_or("token must be a hex ActivityKit push token")
    }

    /// The activity of this id, and every activity with this token, are a phone's no more.
    /// Answers how many were taken off.
    pub fn unregister(&mut self, activity_id: &str, token: &str) -> usize {
        let token = python::strip(token).to_lowercase();
        let before = self.activities.len();
        self.activities.retain(|_, activity| {
            let by_id = !activity_id.is_empty() && activity.activity_id == activity_id;
            let by_token = !token.is_empty() && activity.token == token;
            !(by_id || by_token)
        });
        before - self.activities.len()
    }
}
