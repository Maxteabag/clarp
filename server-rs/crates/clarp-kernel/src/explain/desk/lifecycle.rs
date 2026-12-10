use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::super::learned::{self, Row};
use super::super::version;
use super::*;

impl Desk {
    /// Lets go of what nobody wants any more and of what was kept long enough.
    fn tidy(&mut self, now: i64) {
        self.kept.retain(|_, kept| match kept {
            Kept::Ready { until, .. } | Kept::Failed { until, .. } => *until > now,
        });
        self.let_go.retain(|_, until| *until > now);
        self.quiet.retain(|_, until| *until > now);
        for job in &mut self.jobs {
            job.wanted.retain(|_, until| *until > now);
        }
        self.jobs
            .retain(|job| job.running || !job.wanted.is_empty());
        let oldest = now - LEDGER_MS;
        self.ledger.retain(|hour, _| *hour >= oldest);
    }

    /// What the model is to be asked now, if anything: the parts nobody answered of up to
    /// eight things that wait, the longest first, all for one reader and asked of one
    /// janitor. `None`: nothing waits that is due, or the model is being asked already.
    /// `current`: whether a janitor is still what it was when the things were asked of it;
    /// what one that is paused or set otherwise since would have explained is dropped
    /// unasked.
    pub fn claim(&mut self, current: &dyn Fn(&str) -> bool, now: i64) -> Option<Batch> {
        loop {
            self.tidy(now);
            if self.jobs.iter().any(|job| job.running) {
                return None;
            }
            let due = |job: &&Job| job.available_at <= now;
            let first = self
                .jobs
                .iter()
                .filter(due)
                .min_by_key(|job| job.created_at)?;
            let (level, identity, model) =
                (first.level, first.identity.clone(), first.model.clone());
            let sources = first.sources;
            let mut taken: Vec<usize> = (0..self.jobs.len())
                .filter(|place| {
                    let job = &self.jobs[*place];
                    job.available_at <= now && job.level == level && job.identity == identity
                })
                .collect();
            taken.sort_by_key(|place| self.jobs[*place].created_at);
            taken.truncate(AT_ONCE);
            if !current(&identity) {
                // The janitor is paused or set otherwise since: nothing of this is said.
                let keys: Vec<String> = taken
                    .iter()
                    .map(|place| self.jobs[*place].key.clone())
                    .collect();
                self.jobs.retain(|job| !keys.contains(&job.key));
                for _ in keys {
                    self.record("disabled", now, 0);
                }
                continue;
            }
            // Another thing may have taught the table meanwhile.
            self.asking.clear();
            let mut requests = Vec::new();
            for place in &taken {
                let job = &mut self.jobs[*place];
                job.running = true;
                for (number, unit) in job.units.iter_mut().enumerate() {
                    if unit.answer.is_none() {
                        unit.answer = learned::learned(&unit.part, &self.table, level);
                    }
                    if unit.answer.is_some() {
                        continue;
                    }
                    let mut request = Map::new();
                    request.insert("id".to_string(), text(&(requests.len() + 1).to_string()));
                    request.insert(
                        "activity".to_string(),
                        Value::Object(unit.part.activity.clone()),
                    );
                    if !unit.part.slots.is_empty() {
                        let slots = shapes::slot_values(&unit.part.slots);
                        request.insert("slots".to_string(), Value::Object(slots));
                    }
                    requests.push(Value::Object(request));
                    let reason = learned::fallback_reason(&unit.route, level, sources);
                    self.asking.push((job.key.clone(), number, reason));
                }
            }
            if requests.is_empty() {
                // Everything was answered without the model after all.
                self.publish(None, now);
                continue;
            }
            return Some(Batch {
                level,
                model,
                identity,
                requests,
            });
        }
    }

    /// Puts back what [`Desk::claim`] handed out, unasked: the janitor is at another
    /// request. It is due again after `delay_ms`.
    pub fn abandon(&mut self, now: i64, delay_ms: i64) {
        self.asking.clear();
        for job in self.jobs.iter_mut().filter(|job| job.running) {
            job.running = false;
            job.available_at = job.available_at.max(now + delay_ms);
        }
    }

    /// Says what the model answered to what [`Desk::claim`] handed out.
    pub fn complete(&mut self, said: &Said, now: i64) {
        let failure = match said {
            Said::Failed(reason) => Some(*reason),
            Said::Answered(answer) => match learned::answers(answer, self.asking.len()) {
                None => Some("translator_failed"),
                Some(read) => {
                    let asking = std::mem::take(&mut self.asking);
                    for ((key, number, reason), (said, template)) in asking.iter().zip(&read) {
                        let Some(job) = self.jobs.iter_mut().find(|job| job.key == *key) else {
                            continue;
                        };
                        let level = job.level;
                        let Some(unit) = job.units.get_mut(*number) else {
                            continue;
                        };
                        let (answer, row, _) = learned::explained(
                            &unit.part,
                            &unit.route,
                            said,
                            template,
                            level,
                            reason,
                            now,
                        );
                        unit.answer = Some(answer);
                        self.table.store(row.clone());
                        self.changes.push(Change::Learned(row));
                    }
                    None
                }
            },
        };
        self.publish(failure, now);
    }

    /// Settles the things the model was asked about: each is answered, or failed.
    fn publish(&mut self, failure: Option<&str>, now: i64) {
        self.asking.clear();
        let (running, waiting): (Vec<Job>, Vec<Job>) = std::mem::take(&mut self.jobs)
            .into_iter()
            .partition(|job| job.running);
        self.jobs = waiting;
        for job in running {
            let answers: Vec<Value> = job
                .units
                .iter()
                .filter_map(|unit| unit.answer.clone())
                .collect();
            let latency = (now - job.created_at).max(0);
            if answers.len() < job.units.len() {
                let reason = failure.unwrap_or("translator_failed").to_string();
                let until = now + self.pace.failure_ms;
                self.kept.insert(job.key, Kept::Failed { reason, until });
                self.record("failed", now, latency);
                continue;
            }
            for answer in &answers {
                self.hit(answer, now);
            }
            let mut whole = learned::assemble(&answers);
            let tier = whole["tier"].as_str().unwrap_or_default().to_string();
            whole["signature"] = text(&job.signature);
            let until = now + KEPT_MS;
            self.kept.insert(
                job.key.clone(),
                Kept::Ready {
                    answer: whole,
                    until,
                },
            );
            self.record(&tier, now, latency);
            // Whoever picks this up is not counted again.
            self.quiet.insert(job.key, now + DELIVERED_MS);
        }
    }

    /// Takes away what was learned under a library or a prompt that is no more, a month
    /// after it last answered, and of what holds for one text alone all but the hundred
    /// thousand most recently used. For now and then, not for every call.
    pub fn prune(&mut self, now: i64) {
        let gone = self.table.prune(now, 30 * 24 * HOUR_MS, 100_000);
        let forgotten = gone.into_iter().map(|row| Change::Forgotten {
            signature: row.signature,
            level: row.level,
        });
        self.changes.extend(forgotten);
    }

    // ---- how it went ---------------------------------------------------------------------

    /// How the explaining went: how many answers of each tier in each hour or day of a
    /// window, and what was learned. `Err`: no such window, or no such size of a bucket.
    pub fn stats(&self, window: &str, bucket: &str, now: i64) -> Result<Value, String> {
        let windows = [("24h", 24), ("7d", 7 * 24), ("30d", 30 * 24)];
        let buckets = [("hour", 1), ("day", 24)];
        let names = |known: &[(&str, i64)]| {
            let names: Vec<&str> = known.iter().map(|(name, _)| *name).collect();
            names.join(", ")
        };
        let Some((_, hours)) = windows.iter().find(|(name, _)| *name == window) else {
            return Err(format!("window must be one of {}", names(&windows)));
        };
        let Some((_, each)) = buckets.iter().find(|(name, _)| *name == bucket) else {
            return Err(format!("bucket must be one of {}", names(&buckets)));
        };
        let size = each * HOUR_MS;
        let first = (now - hours * HOUR_MS).div_euclid(size) * size + size;
        let rate = |counts: &[u64; 8]| {
            let lookups: u64 = counts[..7].iter().sum();
            let hits: u64 = counts[..3].iter().sum();
            let share = (lookups > 0).then(|| {
                let share = format!("{:.4}", hits as f64 / lookups as f64);
                share.parse::<f64>().unwrap_or(0.0)
            });
            (lookups, hits, share)
        };
        let counted = |counts: &[u64; 8]| {
            let by_tier: Map<String, Value> = TIERS
                .iter()
                .zip(counts)
                .map(|(tier, count)| ((*tier).to_string(), json!(count)))
                .collect();
            Value::Object(by_tier)
        };
        let mut total = [0u64; 8];
        let mut told = Vec::new();
        let mut start = first;
        while start <= now.div_euclid(size) * size {
            let mut of = Hour::default();
            for (_, hour) in self.ledger.range(start..start + size) {
                for (sum, count) in of.counts.iter_mut().zip(hour.counts) {
                    *sum += count;
                }
                of.latency_ms += hour.latency_ms;
            }
            for (sum, count) in total.iter_mut().zip(of.counts) {
                *sum += count;
            }
            let (lookups, hits, share) = rate(&of.counts);
            let answered: u64 = of.counts.iter().sum();
            let mean = (answered > 0)
                .then(|| (of.latency_ms as f64 / answered as f64).round_ties_even() as u64);
            told.push(json!({
                "start": start, "counts": counted(&of.counts), "lookups": lookups, "hits": hits,
                "hit_rate": share, "mean_latency_ms": mean,
            }));
            start += size;
        }
        let current = |row: &&Row| {
            row.prompt_version == learned::PROMPT_VERSION && row.templates_version == version()
        };
        let rows: Vec<&Row> = self.table.rows().filter(current).collect();
        let with_places = rows.iter().filter(|row| row.parameterised).count();
        let mut by: BTreeMap<&str, u64> = BTreeMap::new();
        for row in &rows {
            *by.entry(row.producer.as_str()).or_default() += 1;
        }
        let answered_again: u64 = rows.iter().map(|row| row.hits).sum();
        let (lookups, hits, share) = rate(&total);
        Ok(json!({
            "window": window, "bucket": bucket, "now": now, "tiers": TIERS, "buckets": told,
            "totals": {
                "counts": counted(&total), "lookups": lookups, "hits": hits, "hit_rate": share,
                "learned_entries": rows.len(), "learned_parameterised": with_places,
                "learned_exact_only": rows.len() - with_places, "learned_by_producer": by,
                "learned_hits": answered_again, "jev_picks": total[3], "llm_calls": total[4],
            },
        }))
    }
}
