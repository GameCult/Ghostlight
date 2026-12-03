//! Many timelines in one daemon.
//!
//! Each timeline is its own kernel store with its own mailbox, play table and
//! controller work; every one shares the single routed inference port and the
//! one concurrency pool. A timeline opens on first use and stays warm.

use crate::{
    catalog::timeline_directory_name,
    knobs::{KnobLog, KnobStore},
    play::PlayTable,
    state_layout::prepare_timeline_directory,
    waves::{WaveLog, WaveStore},
};
use ghostlight::{
    CallRecordError, CallRecordStore, ControllerModels, ControllerPort, ControllerRunner,
    InferencePort, LaneTokens, PersonaLane, RecordingInferencePort, RunId, RunStart, WorldMailbox,
    WorldSnapshot, open_controller_work,
};
use anyhow::Context;
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tokio::sync::{Mutex, Semaphore, broadcast, mpsc};

/// What every timeline shares: the one inference port all lanes route through,
/// the model each lane runs on, and the concurrency pool sized to the
/// connector's quota.
pub(crate) struct Shared {
    pub(crate) inference: Arc<dyn InferencePort>,
    pub(crate) models: ControllerModels,
    pub(crate) play_model: String,
    pub(crate) permits: Arc<Semaphore>,
}

/// One opened timeline.
pub(crate) struct TimelineHost {
    pub(crate) world: WorldMailbox,
    pub(crate) controllers: ControllerRunner,
    pub(crate) play: Arc<PlayTable>,
    /// Pulsed whenever this timeline's turn changes; the stream wakes on it.
    pub(crate) changes: broadcast::Sender<()>,
    /// Held while a run-ahead sweep runs: one at a time per timeline.
    pub(crate) sweeping: Mutex<()>,
    /// The spend ledgers of this timeline's background windows, one run each.
    /// The play turn's own calls never reach it.
    pub(crate) background: Arc<CallRecordStore>,
    /// The world waves this timeline's closed turns planned, and what the DM
    /// has been shown of them.
    pub(crate) waves: WaveLog,
    /// The DM's standing knobs for this timeline's world beyond the room.
    pub(crate) knobs: KnobLog,
    inference: Arc<dyn InferencePort>,
}

impl TimelineHost {
    /// The port of the post-turn window that follows world revision
    /// `revision`: the one port the background lanes call a provider
    /// through, reserving each call in the window's ledger first. The window's
    /// cap is its allowances together. A window at the same revision is the same
    /// ledger, so a trigger that finds nothing changed spends no new allowance,
    /// and a wave resumed after a restart reopens the ledger it opened in. The
    /// caller passes the knobs' allowances every time and the ledger follows them,
    /// keeping its spend: a tune binds the window already open.
    /// `world` is the world the window is opened over now.
    pub(crate) fn window(
        &self,
        revision: u64,
        world: &WorldSnapshot,
        allowances: LaneTokens,
    ) -> Result<RecordingInferencePort, CallRecordError> {
        let run = RunId::new(&format!("window-{revision}"))?;
        RecordingInferencePort::open_following(
            self.inference.clone(),
            self.background.clone(),
            run,
            allowances.total(),
            allowances,
            &RunStart::of(world),
        )
    }
}

pub(crate) struct Timelines {
    root: PathBuf,
    shared: Shared,
    hosts: Mutex<HashMap<String, Arc<TimelineHost>>>,
    fatal: mpsc::UnboundedSender<String>,
}

impl Timelines {
    pub(crate) fn new(root: PathBuf, shared: Shared, fatal: mpsc::UnboundedSender<String>) -> Self {
        Self {
            root,
            shared,
            hosts: Mutex::new(HashMap::new()),
            fatal,
        }
    }

    pub(crate) fn shared(&self) -> &Shared {
        &self.shared
    }

    /// The host for `id`, opened on first use. Refuses an id that is not
    /// exactly `timeline:<canonical uuid>`.
    pub(crate) async fn host(&self, id: &str) -> anyhow::Result<Arc<TimelineHost>> {
        let name = timeline_directory_name(id).context("timeline id is not canonical")?;
        let mut hosts = self.hosts.lock().await;
        if let Some(host) = hosts.get(id) {
            return Ok(host.clone());
        }
        let directory = prepare_timeline_directory(&self.root, &name)?;
        let (world, owner) = WorldMailbox::open(directory.join("world.cc"))?;
        let fatal = self.fatal.clone();
        let label = id.to_owned();
        tokio::spawn(async move {
            let _ = owner.await;
            let _ = fatal.send(format!("world owner of {label} stopped while serving"));
        });
        let work = open_controller_work(directory.join("controller-work.cc"))?;
        let background = Arc::new(
            CallRecordStore::open(directory.join("calls.cc"))
                .context("the background call ledger could not be opened")?,
        );
        let waves: WaveLog = Arc::new(Mutex::new(
            WaveStore::open(directory.join("waves.cc")).context("the wave store could not be opened")?,
        ));
        let knobs: KnobLog = Arc::new(Mutex::new(
            KnobStore::open(directory.join("gestalt-knobs.cc")).context("the knob store could not be opened")?,
        ));
        let controllers = ControllerRunner::open(
            world.clone(),
            self.shared.inference.clone(),
            work,
            self.shared.models.clone(),
        )?;
        let personas = PersonaLane::new(
            ControllerPort::new(world.clone()),
            self.shared.inference.clone(),
            self.shared.models.projector.clone(),
            self.shared.models.persona.clone(),
        )?;
        let play = PlayTable::new(
            world.clone(),
            personas,
            self.shared.inference.clone(),
            self.shared.play_model.clone(),
            self.shared.permits.clone(),
            directory.join("play-turn-v1.cc"),
        )?
        .with_gears(waves.clone(), knobs.clone());
        let (changes, _) = broadcast::channel(16);
        let host = Arc::new(TimelineHost {
            world,
            controllers,
            play: Arc::new(play),
            changes,
            sweeping: Mutex::new(()),
            background,
            waves,
            knobs,
            inference: self.shared.inference.clone(),
        });
        hosts.insert(id.to_owned(), host.clone());
        Ok(host)
    }

    /// Every timeline opened so far; readiness probes these.
    pub(crate) async fn opened(&self) -> Vec<(String, Arc<TimelineHost>)> {
        self.hosts
            .lock()
            .await
            .iter()
            .map(|(id, host)| (id.clone(), host.clone()))
            .collect()
    }
}
