//! The turn log: what the player was shown, turn by turn, kept for as long as
//! the timeline lives.
//!
//! The kernel journal records what happened in the world, not the prose the
//! storyteller wrote about it, and the play row holds only the current turn.
//! So the narration a player read exists in one place until the next turn
//! replaces it. This log is where it stays. It sits next to the timeline's
//! other state and is written by `PlayTable` from the row the screen is drawn
//! from, right after that row is committed, so an entry can never say
//! something the screen did not. It is append-only: nothing here edits or
//! deletes an entry, and a Retry is a new entry that names the one it retries.

use anyhow::{Context, bail, ensure};
use chrono::{DateTime, Utc};
use cultcache_rs::{CacheBackingStore, CultCacheEnvelope, OwnedRedbMessagePackBackingStore};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::Path};

const TYPE: &str = "ghostlight.dungeon_turn_log.v1";

/// How a submission ended, as the player was told.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TurnStatus {
    /// The turn closed and narrated.
    Committed,
    /// The world refused an act of the turn; `refusal` holds the line.
    Refused,
    /// The turn died on its model; `fault` holds the line shown.
    Faulted,
    /// The storyteller asked a question and is waiting; `question` holds it.
    Asked,
}

/// One submission and what it produced. `seq` is its place in the log, from 1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LogEntry {
    pub(crate) seq: u64,
    pub(crate) turn_id: String,
    /// Which submission of that turn this is: 1 opens it, each answer adds one.
    pub(crate) submission: u32,
    /// The player's text exactly as sent.
    pub(crate) text: String,
    pub(crate) narration: Option<String>,
    pub(crate) question: Option<String>,
    pub(crate) refusal: Option<String>,
    pub(crate) fault: Option<String>,
    pub(crate) status: TurnStatus,
    /// The world revision the entry rests on, or `None` when the kernel could
    /// not be read at the moment the entry was written.
    pub(crate) world_revision: Option<u64>,
    /// The entry this one retries.
    pub(crate) retry_of: Option<u64>,
    pub(crate) recorded_at: DateTime<Utc>,
}

/// An entry before it has a place in the log.
pub(crate) struct NewEntry {
    pub(crate) turn_id: String,
    pub(crate) submission: u32,
    pub(crate) text: String,
    pub(crate) narration: Option<String>,
    pub(crate) question: Option<String>,
    pub(crate) refusal: Option<String>,
    pub(crate) fault: Option<String>,
    pub(crate) status: TurnStatus,
    pub(crate) world_revision: Option<u64>,
    pub(crate) retry_of: Option<u64>,
}

/// A page of the log, oldest first, newest last.
pub(crate) struct Page {
    pub(crate) entries: Vec<(LogEntry, Option<u64>)>,
    /// Pass as `before` to read the page of older entries; `None` at the start.
    pub(crate) older: Option<u64>,
}

pub(crate) struct TurnLog {
    store: OwnedRedbMessagePackBackingStore,
    /// Every entry, `entries[n]` having `seq == n + 1`.
    entries: Vec<LogEntry>,
}

fn key_of(seq: u64) -> String {
    format!("{seq:012}")
}

impl TurnLog {
    pub(crate) fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let store = OwnedRedbMessagePackBackingStore::new(path.as_ref())?;
        store.validate_path_identity().context("turn log path identity is invalid")?;
        let mut entries = Vec::new();
        for row in store.pull_all()? {
            ensure!(row.r#type == TYPE, "turn log holds a foreign record");
            let entry: LogEntry = rmp_serde::from_slice(&row.payload).context("a turn log entry did not decode")?;
            ensure!(row.key == key_of(entry.seq), "a turn log entry sits under the wrong key");
            entries.push(entry);
        }
        entries.sort_by_key(|entry| entry.seq);
        for (index, entry) in entries.iter().enumerate() {
            if entry.seq != index as u64 + 1 {
                bail!("the turn log has a gap before entry {}", entry.seq);
            }
        }
        Ok(Self { store, entries })
    }

    /// The `seq` of the newest entry; 0 for an empty log.
    pub(crate) fn last_seq(&self) -> u64 {
        self.entries.len() as u64
    }

    pub(crate) fn contains(&self, seq: u64) -> bool {
        seq >= 1 && seq <= self.entries.len() as u64
    }

    pub(crate) fn recorded(&self, turn_id: &str, submission: u32) -> bool {
        self.entries
            .iter()
            .rev()
            .any(|entry| entry.turn_id == turn_id && entry.submission == submission)
    }

    /// Appends `new` unless that turn's submission is already recorded.
    /// Returns the new entry's `seq`, or `None` when it was already there.
    pub(crate) fn record(&mut self, new: NewEntry) -> anyhow::Result<Option<u64>> {
        if self.recorded(&new.turn_id, new.submission) {
            return Ok(None);
        }
        if let Some(target) = new.retry_of {
            ensure!(self.contains(target), "a retry names an entry the log does not hold");
        }
        let seq = self.entries.len() as u64 + 1;
        let entry = LogEntry {
            seq,
            turn_id: new.turn_id,
            submission: new.submission,
            text: new.text,
            narration: new.narration,
            question: new.question,
            refusal: new.refusal,
            fault: new.fault,
            status: new.status,
            world_revision: new.world_revision,
            retry_of: new.retry_of,
            recorded_at: Utc::now(),
        };
        let row = CultCacheEnvelope {
            key: key_of(seq),
            r#type: TYPE.into(),
            payload: rmp_serde::to_vec_named(&entry)?,
            stored_at: entry.recorded_at.to_rfc3339(),
            schema_id: Some(TYPE.into()),
        };
        self.store.validate_path_identity().context("turn log ownership was lost")?;
        if !self.store.compare_and_swap_batch(&[], vec![row])? {
            bail!("turn log entry {seq} already exists on disk");
        }
        self.entries.push(entry);
        Ok(Some(seq))
    }

    /// Up to `limit` entries older than `before` (the newest when `None`),
    /// each with the `seq` of the entry that retried it, if one did.
    pub(crate) fn page(&self, before: Option<u64>, limit: usize) -> Page {
        let end = before.map_or(self.entries.len(), |before| (before.saturating_sub(1) as usize).min(self.entries.len()));
        let start = end.saturating_sub(limit.max(1));
        let retried_by: HashMap<u64, u64> = self
            .entries
            .iter()
            .rev()
            .filter_map(|entry| entry.retry_of.map(|target| (target, entry.seq)))
            .collect();
        let entries = self.entries[start..end]
            .iter()
            .map(|entry| (entry.clone(), retried_by.get(&entry.seq).copied()))
            .collect();
        Page { entries, older: (start > 0).then_some(start as u64 + 1) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(turn: &str, submission: u32, text: &str) -> NewEntry {
        NewEntry {
            turn_id: turn.into(),
            submission,
            text: text.into(),
            narration: Some(format!("story of {text}")),
            question: None,
            refusal: None,
            fault: None,
            status: TurnStatus::Committed,
            world_revision: Some(7),
            retry_of: None,
        }
    }

    #[test]
    fn entries_append_page_newest_last_and_survive_a_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("turn-log-v1.cc");
        {
            let mut log = TurnLog::open(&path).unwrap();
            assert_eq!(log.last_seq(), 0);
            for n in 1..=5 {
                assert_eq!(log.record(new(&format!("t{n}"), 1, &format!("say {n}"))).unwrap(), Some(n));
                assert_eq!(log.last_seq(), n);
            }
            assert_eq!(log.record(new("t3", 1, "say 3 again")).unwrap(), None, "a recorded submission is never rewritten");
            let newest = log.page(None, 2);
            assert_eq!(newest.entries.iter().map(|(e, _)| e.seq).collect::<Vec<_>>(), [4, 5]);
            assert_eq!(newest.older, Some(4));
            let older = log.page(newest.older, 2);
            assert_eq!(older.entries.iter().map(|(e, _)| e.seq).collect::<Vec<_>>(), [2, 3]);
            let oldest = log.page(older.older, 2);
            assert_eq!(oldest.entries.iter().map(|(e, _)| e.seq).collect::<Vec<_>>(), [1]);
            assert_eq!(oldest.older, None);
        }
        let log = TurnLog::open(&path).unwrap();
        let all = log.page(None, 50);
        assert_eq!(all.entries.len(), 5);
        assert_eq!(all.entries[2].0.text, "say 3", "the first write stands");
        assert_eq!(all.entries[2].0.narration.as_deref(), Some("story of say 3"));
    }

    #[test]
    fn a_retry_is_a_new_entry_and_the_old_one_reads_as_superseded() {
        let directory = tempfile::tempdir().unwrap();
        let mut log = TurnLog::open(directory.path().join("turn-log-v1.cc")).unwrap();
        let mut faulted = new("t1", 1, "I knock");
        faulted.status = TurnStatus::Faulted;
        faulted.narration = None;
        faulted.fault = Some("the storyteller lost the thread".into());
        log.record(faulted).unwrap();
        let mut retry = new("t2", 1, "I knock");
        retry.retry_of = Some(1);
        log.record(retry).unwrap();
        let page = log.page(None, 10);
        assert_eq!(page.entries[0].0.status, TurnStatus::Faulted, "the old entry stays as it was");
        assert_eq!(page.entries[0].1, Some(2), "and reads as superseded by the retry");
        assert_eq!(page.entries[1].1, None);
        let mut bad = new("t3", 1, "x");
        bad.retry_of = Some(99);
        assert!(log.record(bad).is_err(), "a retry must name an entry the log holds");
    }
}
